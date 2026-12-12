//! The simulated trade of a test decision, priced from historical 1-minute
//! bars instead of live quotes.
//!
//! The session rules are the live ones: the entry, the exit after `HOLD` and
//! the observation horizons come from [`crate::trading`] and the exchange
//! calendar, in the exchange's own time zone. The decision is taken at the
//! release instant. Prices are pessimistic stand-ins for ask and bid: a buy
//! enters at the high (ask high) of its minute and every sell, the exit and
//! each observation, is the low (bid low) of its minute. A minute with no bar
//! takes the next bar at most five minutes later, else it is `no_bar`.

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, DurationRound, Utc};
use model::session::Sessions;
use rust_decimal::Decimal;

use crate::config::Horizon;
use crate::pnl::compute;
use crate::testrun::bars::{Bar, BarSource, Bars, BarsError, PriceKind};
use crate::trading::{exit_target, observation_slots, plan_entry, session_cutoff, EntryPlan, Slot};

/// A missing minute takes the next bar that starts at most this much later.
pub const MISSING_BAR_WINDOW: ChronoDuration = ChronoDuration::minutes(5);
/// How often a failed bars request is tried in all.
pub const BARS_ATTEMPTS: u32 = 3;

/// What the simulation needs to know about the trade rules.
#[derive(Debug, Clone)]
pub struct SimSettings {
    /// How long a trade is held, in trading time.
    pub hold: Duration,
    /// When, after entry, the bid is observed.
    pub horizons: Vec<Horizon>,
    /// Continuous trading ends this long before the close.
    pub close_buffer: Duration,
    /// The pause between two attempts to read the bars.
    pub retry_pause: Duration,
}

/// How a simulated trade ended; the value stored in `test_trades.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeOutcome {
    /// Entered and exited with a result.
    Closed,
    /// The entry or the exit minute has no bar within the window.
    NoBar,
    /// Saxo has no minute bars that far back.
    NoHistory,
    /// The exchange or the year is not in the calendar.
    CalendarUnknown,
    /// The entry is not before the session cutoff, or its price is unusable.
    InvalidEntry,
    /// The bars could not be read.
    BarsError,
}

impl TradeOutcome {
    /// The stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            TradeOutcome::Closed => "closed",
            TradeOutcome::NoBar => "no_bar",
            TradeOutcome::NoHistory => "no_history",
            TradeOutcome::CalendarUnknown => "calendar_unknown",
            TradeOutcome::InvalidEntry => "invalid_entry",
            TradeOutcome::BarsError => "bars_error",
        }
    }
}

/// How one observation ended; the value stored in `test_observations.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationOutcome {
    /// Priced from a bar.
    Observed,
    /// No bar within the window.
    NoBar,
    /// The horizon is past the session cutoff.
    BeyondClose,
}

impl ObservationOutcome {
    /// The stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            ObservationOutcome::Observed => "observed",
            ObservationOutcome::NoBar => "no_bar",
            ObservationOutcome::BeyondClose => "beyond_close",
        }
    }
}

/// A price and the start of the bar it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fill {
    /// The start of the bar.
    pub at: DateTime<Utc>,
    /// The price.
    pub price: Decimal,
}

/// One observation of a simulated trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimObservation {
    /// The horizon's label.
    pub horizon: String,
    /// When it was to be taken; none when it is beyond the close.
    pub planned_at: Option<DateTime<Utc>>,
    /// The start of the bar the price comes from.
    pub observed_at: Option<DateTime<Utc>>,
    /// The low (bid low) of the minute.
    pub price: Option<Decimal>,
    /// `(price - entry) / entry * 100`, four decimals.
    pub pnl_pct: Option<Decimal>,
    /// How it ended.
    pub outcome: ObservationOutcome,
}

/// The result of simulating one decision's trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimTrade {
    /// How it ended.
    pub outcome: TradeOutcome,
    /// Which prices the bars carried, when they were read.
    pub price_kind: Option<PriceKind>,
    /// When the entry was planned.
    pub entry_planned_at: Option<DateTime<Utc>>,
    /// The entry fill.
    pub entry: Option<Fill>,
    /// When the exit was planned.
    pub exit_planned_at: Option<DateTime<Utc>>,
    /// The exit fill.
    pub exit: Option<Fill>,
    /// `exit - entry`, per share.
    pub pnl_per_share: Option<Decimal>,
    /// `(exit - entry) / entry * 100`, four decimals.
    pub pnl_pct: Option<Decimal>,
    /// Every observation, in horizon order.
    pub observations: Vec<SimObservation>,
    /// Why there is no result, in words.
    pub detail: Option<String>,
}

impl SimTrade {
    fn nothing(outcome: TradeOutcome, detail: impl Into<String>) -> SimTrade {
        SimTrade {
            outcome,
            price_kind: None,
            entry_planned_at: None,
            entry: None,
            exit_planned_at: None,
            exit: None,
            pnl_per_share: None,
            pnl_pct: None,
            observations: Vec::new(),
            detail: Some(detail.into()),
        }
    }

    fn planned(mut self, plan: &Plan) -> SimTrade {
        self.entry_planned_at = Some(plan.entry_at);
        self.exit_planned_at = Some(plan.exit_at);
        self
    }
}

/// When the trade enters, exits and is observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The entry minute.
    pub entry_at: DateTime<Utc>,
    /// The exit minute: `HOLD` after the entry but never past the cutoff.
    pub exit_at: DateTime<Utc>,
    /// The end of continuous trading on the entry day.
    pub cutoff: DateTime<Utc>,
    /// Every observation slot with its label.
    pub slots: Vec<(String, Slot)>,
}

/// The start of the minute `at` falls in.
pub fn minute_of(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(ChronoDuration::minutes(1)).unwrap_or(at)
}

/// Plans the trade of a decision taken at `decided_at` on `mic`.
///
/// # Errors
///
/// [`TradeOutcome::CalendarUnknown`] when the calendar does not say,
/// [`TradeOutcome::InvalidEntry`] when the entry is not before the cutoff.
pub fn plan(
    sessions: &Sessions,
    mic: &str,
    decided_at: DateTime<Utc>,
    settings: &SimSettings,
) -> Result<Plan, TradeOutcome> {
    let plan = plan_entry(sessions, mic, decided_at, settings.close_buffer);
    if plan == EntryPlan::CalendarUnknown {
        return Err(TradeOutcome::CalendarUnknown);
    }
    let entry_instant = plan
        .target(decided_at)
        .ok_or(TradeOutcome::CalendarUnknown)?;
    let cutoff = session_cutoff(sessions, mic, entry_instant, settings.close_buffer)
        .ok_or(TradeOutcome::CalendarUnknown)?;
    let exit_instant =
        exit_target(entry_instant, settings.hold, cutoff).ok_or(TradeOutcome::InvalidEntry)?;
    Ok(Plan {
        entry_at: minute_of(entry_instant),
        exit_at: minute_of(exit_instant),
        cutoff,
        slots: observation_slots(entry_instant, cutoff, &settings.horizons)
            .into_iter()
            .map(|(label, slot)| {
                let slot = match slot {
                    Slot::At(at) => Slot::At(minute_of(at)),
                    Slot::BeyondClose => Slot::BeyondClose,
                };
                (label, slot)
            })
            .collect(),
    })
}

/// The range of bars a plan needs: from the entry minute to the last minute it
/// prices, plus the window a missing minute may borrow from.
pub fn range_of(plan: &Plan) -> (DateTime<Utc>, DateTime<Utc>) {
    let last = plan
        .slots
        .iter()
        .filter_map(|(_, slot)| match slot {
            Slot::At(at) => Some(*at),
            Slot::BeyondClose => None,
        })
        .chain([plan.exit_at])
        .max()
        .unwrap_or(plan.exit_at);
    (
        plan.entry_at,
        last + MISSING_BAR_WINDOW + ChronoDuration::minutes(1),
    )
}

fn pick(bars: &[Bar], minute: DateTime<Utc>, price: fn(&Bar) -> Option<Decimal>) -> Option<Fill> {
    bars.iter()
        .filter(|bar| bar.time >= minute && bar.time <= minute + MISSING_BAR_WINDOW)
        .find_map(|bar| {
            price(bar).map(|price| Fill {
                at: bar.time,
                price,
            })
        })
}

fn entry_price(bar: &Bar) -> Option<Decimal> {
    bar.entry
}

fn exit_price(bar: &Bar) -> Option<Decimal> {
    bar.exit
}

/// Prices `plan` from `bars`.
pub fn price(plan: &Plan, bars: &Bars) -> SimTrade {
    let mut trade = SimTrade {
        outcome: TradeOutcome::NoBar,
        price_kind: Some(bars.kind),
        entry_planned_at: Some(plan.entry_at),
        entry: None,
        exit_planned_at: Some(plan.exit_at),
        exit: None,
        pnl_per_share: None,
        pnl_pct: None,
        observations: Vec::new(),
        detail: None,
    };
    let Some(entry) = pick(&bars.bars, plan.entry_at, entry_price) else {
        trade.detail = Some(format!("no bar with an entry price at {}", plan.entry_at));
        return trade;
    };
    trade.entry = Some(entry);
    for (label, slot) in &plan.slots {
        trade.observations.push(match slot {
            Slot::BeyondClose => SimObservation {
                horizon: label.clone(),
                planned_at: None,
                observed_at: None,
                price: None,
                pnl_pct: None,
                outcome: ObservationOutcome::BeyondClose,
            },
            Slot::At(at) => {
                let fill = pick(&bars.bars, *at, exit_price);
                let pct = fill
                    .and_then(|fill| compute(entry.price, fill.price, None, None).ok())
                    .map(|pnl| pnl.pct);
                SimObservation {
                    horizon: label.clone(),
                    planned_at: Some(*at),
                    observed_at: fill.map(|fill| fill.at),
                    price: fill.map(|fill| fill.price),
                    pnl_pct: pct,
                    outcome: if fill.is_some() {
                        ObservationOutcome::Observed
                    } else {
                        ObservationOutcome::NoBar
                    },
                }
            }
        });
    }
    let Some(exit) = pick(&bars.bars, plan.exit_at, exit_price) else {
        trade.detail = Some(format!("no bar with an exit price at {}", plan.exit_at));
        return trade;
    };
    trade.exit = Some(exit);
    match compute(entry.price, exit.price, None, None) {
        Ok(pnl) => {
            trade.outcome = TradeOutcome::Closed;
            trade.pnl_per_share = Some(pnl.per_share);
            trade.pnl_pct = Some(pnl.pct);
        }
        Err(problem) => {
            trade.outcome = TradeOutcome::InvalidEntry;
            trade.detail = Some(format!("no result: {problem:?}"));
        }
    }
    trade
}

/// Plans and prices the trade of a decision taken at `decided_at`, reading the
/// bars it needs from `source`.
pub async fn simulate(
    source: &dyn BarSource,
    sessions: &Sessions,
    ticker: &str,
    mic: &str,
    decided_at: DateTime<Utc>,
    settings: &SimSettings,
) -> SimTrade {
    let plan = match plan(sessions, mic, decided_at, settings) {
        Ok(plan) => plan,
        Err(TradeOutcome::CalendarUnknown) => {
            return SimTrade::nothing(
                TradeOutcome::CalendarUnknown,
                "the exchange calendar does not cover the release",
            )
        }
        Err(other) => {
            return SimTrade::nothing(other, "the entry is not before the session cutoff");
        }
    };
    let (from, to) = range_of(&plan);
    let mut last = String::new();
    for attempt in 1..=BARS_ATTEMPTS {
        match source.bars(ticker, mic, from, to).await {
            Ok(bars) => return price(&plan, &bars),
            Err(BarsError::BeforeHistory { earliest_available }) => {
                return SimTrade::nothing(
                    TradeOutcome::NoHistory,
                    format!("Saxo has no minute bars before {earliest_available:?}"),
                )
                .planned(&plan);
            }
            Err(BarsError::Unavailable(reason)) => {
                last = reason;
                if attempt < BARS_ATTEMPTS {
                    tokio::time::sleep(settings.retry_pause).await;
                }
            }
        }
    }
    SimTrade::nothing(TradeOutcome::BarsError, format!("no bars: {last}")).planned(&plan)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chrono::{NaiveDate, NaiveTime, TimeZone};
    use chrono_tz::Tz;
    use model::session::{Calendar, Exchange};

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("date")
    }

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).expect("time")
    }

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).expect("decimal")
    }

    fn sessions() -> Sessions {
        let tz: Tz = chrono_tz::Europe::Stockholm;
        Sessions::new(vec![(
            Exchange {
                mic: "XSTO".into(),
                country: "SE".into(),
                timezone: tz,
                open: t(9, 0),
                close: t(17, 30),
                half_day_close: Some(t(13, 0)),
            },
            Calendar::from_holidays(
                [d(2026, 12, 25)].into_iter().collect(),
                [d(2026, 12, 24)].into_iter().collect(),
            )
            .expect("calendar"),
        )])
    }

    fn sto(m: u32, day: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        chrono_tz::Europe::Stockholm
            .with_ymd_and_hms(2026, m, day, h, mi, s)
            .single()
            .expect("instant")
            .with_timezone(&Utc)
    }

    fn settings() -> SimSettings {
        SimSettings {
            hold: Duration::from_secs(30 * 60),
            horizons: crate::config::parse_horizons("1m,5m,15m,30m,60m,close").expect("valid"),
            close_buffer: Duration::from_secs(5 * 60),
            retry_pause: Duration::ZERO,
        }
    }

    fn bar(time: DateTime<Utc>, entry: &str, exit: &str) -> Bar {
        Bar {
            time,
            entry: Some(dec(entry)),
            exit: Some(dec(exit)),
        }
    }

    fn flat_minutes(from: DateTime<Utc>, count: i64, entry: &str, exit: &str) -> Vec<Bar> {
        (0..count)
            .map(|i| bar(from + ChronoDuration::minutes(i), entry, exit))
            .collect()
    }

    fn trade_bars(bars: Vec<Bar>) -> Bars {
        Bars {
            kind: PriceKind::Trade,
            bars,
        }
    }

    #[test]
    fn a_pre_open_release_enters_at_the_open_and_exits_hold_later() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 7, 30, 0), &settings()).expect("plan");
        assert_eq!(plan.entry_at, sto(11, 10, 9, 0, 0));
        assert_eq!(plan.exit_at, sto(11, 10, 9, 30, 0));
        assert_eq!(plan.cutoff, sto(11, 10, 17, 25, 0));
        let mut bars = flat_minutes(sto(11, 10, 9, 0, 0), 70, "100", "99");
        bars[0] = bar(sto(11, 10, 9, 0, 0), "101.50", "98");
        bars[30] = bar(sto(11, 10, 9, 30, 0), "103", "102.25");
        let trade = price(&plan, &trade_bars(bars));
        assert_eq!(trade.outcome, TradeOutcome::Closed);
        assert_eq!(trade.entry.expect("entry").price, dec("101.50"), "the high");
        assert_eq!(trade.exit.expect("exit").price, dec("102.25"), "the low");
        assert_eq!(trade.pnl_per_share, Some(dec("0.75")));
        assert_eq!(trade.pnl_pct.expect("pct").to_string(), "0.7389");
        let horizons: Vec<_> = trade
            .observations
            .iter()
            .map(|o| o.horizon.as_str())
            .collect();
        assert_eq!(horizons, ["1m", "5m", "15m", "30m", "60m", "close"]);
        assert_eq!(trade.observations[3].price, Some(dec("102.25")));
        assert_eq!(trade.observations[0].price, Some(dec("99")));
        assert_eq!(
            trade.observations[0].pnl_pct.expect("pct").to_string(),
            "-2.4631"
        );
    }

    #[test]
    fn an_intraday_release_enters_in_its_own_minute() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 11, 0, 47), &settings()).expect("plan");
        assert_eq!(plan.entry_at, sto(11, 10, 11, 0, 0));
        assert_eq!(plan.exit_at, sto(11, 10, 11, 30, 0));
    }

    #[test]
    fn an_after_close_release_enters_the_next_trading_day_at_the_open() {
        let evening = plan(&sessions(), "XSTO", sto(11, 10, 18, 0, 0), &settings()).expect("plan");
        assert_eq!(evening.entry_at, sto(11, 11, 9, 0, 0));
        let friday = plan(&sessions(), "XSTO", sto(11, 13, 17, 45, 0), &settings()).expect("plan");
        assert_eq!(friday.entry_at, sto(11, 16, 9, 0, 0), "over the weekend");
    }

    #[test]
    fn a_late_entry_exits_at_the_cutoff_and_later_horizons_are_beyond_close() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 17, 10, 0), &settings()).expect("plan");
        assert_eq!(plan.exit_at, sto(11, 10, 17, 25, 0));
        let bars = flat_minutes(sto(11, 10, 17, 10, 0), 20, "50", "49");
        let trade = price(&plan, &trade_bars(bars));
        assert_eq!(trade.outcome, TradeOutcome::Closed);
        let outcomes: Vec<_> = trade.observations.iter().map(|o| o.outcome).collect();
        assert_eq!(
            outcomes,
            [
                ObservationOutcome::Observed,
                ObservationOutcome::Observed,
                ObservationOutcome::Observed,
                ObservationOutcome::BeyondClose,
                ObservationOutcome::BeyondClose,
                ObservationOutcome::Observed,
            ]
        );
        assert_eq!(trade.observations[3].price, None);
    }

    #[test]
    fn a_missing_minute_takes_the_next_bar_within_five_minutes_else_no_bar() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 11, 0, 0), &settings()).expect("plan");
        let mut bars = flat_minutes(sto(11, 10, 11, 0, 0), 40, "10", "9");
        bars.retain(|b| b.time != sto(11, 10, 11, 0, 0) && b.time != sto(11, 10, 11, 30, 0));
        let trade = price(
            &plan,
            &Bars {
                kind: PriceKind::BidAsk,
                bars,
            },
        );
        assert_eq!(trade.outcome, TradeOutcome::Closed);
        assert_eq!(trade.entry.expect("entry").at, sto(11, 10, 11, 1, 0));
        assert_eq!(trade.exit.expect("exit").at, sto(11, 10, 11, 31, 0));
        assert_eq!(trade.price_kind, Some(PriceKind::BidAsk));

        let mut gap = flat_minutes(sto(11, 10, 11, 0, 0), 40, "10", "9");
        gap.retain(|b| b.time < sto(11, 10, 11, 25, 0) || b.time > sto(11, 10, 11, 36, 0));
        let trade = price(&plan, &trade_bars(gap));
        assert_eq!(
            trade.outcome,
            TradeOutcome::NoBar,
            "the exit has no bar within five minutes"
        );
        assert!(trade.entry.is_some() && trade.exit.is_none());
        assert!(trade.pnl_pct.is_none());

        let none = price(&plan, &trade_bars(Vec::new()));
        assert_eq!(none.outcome, TradeOutcome::NoBar);
        assert!(none.entry.is_none());
        assert!(none.detail.expect("detail").contains("entry"));
    }

    #[test]
    fn exactly_five_minutes_later_still_counts() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 11, 0, 0), &settings()).expect("plan");
        let mut bars = flat_minutes(sto(11, 10, 11, 0, 0), 40, "10", "9");
        bars.retain(|b| b.time < sto(11, 10, 11, 25, 0) || b.time >= sto(11, 10, 11, 35, 0));
        let trade = price(&plan, &trade_bars(bars));
        assert_eq!(trade.exit.expect("exit").at, sto(11, 10, 11, 35, 0));
    }

    #[test]
    fn the_calendar_is_never_guessed() {
        assert_eq!(
            plan(&sessions(), "XOSL", sto(11, 10, 11, 0, 0), &settings()),
            Err(TradeOutcome::CalendarUnknown)
        );
        assert_eq!(
            plan(&sessions(), "XSTO", sto(12, 31, 18, 0, 0), &settings()),
            Err(TradeOutcome::CalendarUnknown)
        );
    }

    type Asked = Mutex<Vec<(DateTime<Utc>, DateTime<Utc>)>>;

    struct Fixed(Mutex<Vec<Result<Bars, BarsError>>>, Asked);

    impl Fixed {
        fn new(answers: Vec<Result<Bars, BarsError>>) -> Fixed {
            Fixed(Mutex::new(answers), Mutex::new(Vec::new()))
        }

        fn asked(&self) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
            self.1.lock().expect("lock").clone()
        }
    }

    #[async_trait]
    impl BarSource for Fixed {
        async fn bars(
            &self,
            _ticker: &str,
            _mic: &str,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> Result<Bars, BarsError> {
            self.1.lock().expect("lock").push((from, to));
            let mut answers = self.0.lock().expect("lock");
            if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0].clone()
            }
        }
    }

    async fn run(source: &Fixed, decided_at: DateTime<Utc>) -> SimTrade {
        simulate(source, &sessions(), "AAA", "XSTO", decided_at, &settings()).await
    }

    #[tokio::test]
    async fn history_that_is_not_there_gives_no_history_without_retrying() {
        let source = Fixed::new(vec![Err(BarsError::BeforeHistory {
            earliest_available: None,
        })]);
        let trade = run(&source, sto(11, 10, 11, 0, 0)).await;
        assert_eq!(trade.outcome, TradeOutcome::NoHistory);
        assert_eq!(source.asked().len(), 1);
        assert_eq!(trade.entry_planned_at, Some(sto(11, 10, 11, 0, 0)));
    }

    #[tokio::test]
    async fn a_failing_read_is_tried_three_times_then_bars_error() {
        let source = Fixed::new(vec![Err(BarsError::Unavailable(
            "Saxo chart API 404 Not Found".into(),
        ))]);
        let trade = run(&source, sto(11, 10, 11, 0, 0)).await;
        assert_eq!(trade.outcome, TradeOutcome::BarsError);
        assert_eq!(source.asked().len(), BARS_ATTEMPTS as usize);
        assert_eq!(
            trade.detail.as_deref(),
            Some("no bars: Saxo chart API 404 Not Found")
        );
        let recovered = Fixed::new(vec![
            Err(BarsError::Unavailable("HTTP 503".into())),
            Ok(trade_bars(flat_minutes(
                sto(11, 10, 11, 0, 0),
                90,
                "10",
                "9",
            ))),
        ]);
        let trade = run(&recovered, sto(11, 10, 11, 0, 0)).await;
        assert_eq!(trade.outcome, TradeOutcome::Closed);
    }

    #[tokio::test]
    async fn the_request_covers_the_entry_to_the_last_priced_minute_in_one_range() {
        let source = Fixed::new(vec![Ok(trade_bars(Vec::new()))]);
        run(&source, sto(11, 10, 11, 0, 30)).await;
        let asked = source.asked();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, sto(11, 10, 11, 0, 0));
        assert_eq!(
            asked[0].1,
            sto(11, 10, 17, 31, 0),
            "the close horizon (the 17:25 cutoff) plus the window and a minute"
        );
        assert!(asked[0].1 - asked[0].0 < ChronoDuration::days(7));
    }

    #[test]
    fn a_zero_entry_price_is_an_invalid_entry_not_a_division() {
        let plan = plan(&sessions(), "XSTO", sto(11, 10, 11, 0, 0), &settings()).expect("plan");
        let trade = price(
            &plan,
            &trade_bars(flat_minutes(sto(11, 10, 11, 0, 0), 90, "0", "0")),
        );
        assert_eq!(trade.outcome, TradeOutcome::InvalidEntry);
    }
}
