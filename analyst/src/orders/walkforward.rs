//! The walk-forward check (NEX-354): given limits are applied to the orders a
//! company announced **after** a date, where they were not chosen from.
//!
//! It is read-only and creates no live rows: the histories are read with
//! [`OrderLimits::history_read_only`], minute-bar moves not cached yet are
//! simulated from bars (as the test runs do) but never written, and no
//! decision or trade is stored. For an order with no minute-bar move at the
//! limits' hold, the daily `move_pct` is used and the line says so.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;

use super::checks::{check, horizon_for, statistics, CheckReport, CheckSettings};
use super::decide::{decide, Decision, Limits};
use super::history::{History, HistoryRow};
use super::limits::{OrderError, OrderLimits};
use super::money::Money;

/// The weaknesses every walk-forward result states.
pub const WEAKNESSES: [&str; 4] = [
    "Limits proposed today were made with knowledge of the later period: a fair test uses limits fixed before the date (the version active then, or limits set without looking at later orders).",
    "Companies that were delisted are missing: only currently registered companies have a history, which flatters the result.",
    "Fees are not included, and where only minute bars exist the spread is not either: bars carry trade or mid prices, not the ask paid and the bid received.",
    "A line marked daily uses the close-to-close move of the reaction day, which includes whatever happened before an intraday release.",
];

/// Below this many orders a group's figures are too few to conclude from.
pub const TOO_FEW: usize = 10;

/// One later order and what the limits would have done.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Line {
    /// MFN's news id.
    pub news_id: String,
    /// When it was published.
    pub published_at: DateTime<Utc>,
    /// The title.
    pub title: String,
    /// The order's kind.
    pub kind: String,
    /// The value the parser read.
    pub value: Option<Money>,
    /// `buy`, `no_buy` or `undetermined`.
    pub decision: &'static str,
    /// The move used, in percent.
    #[serde(with = "super::money::optional_decimal_string")]
    pub move_pct: Option<Decimal>,
    /// Where the move comes from: `minute bars at <horizon>`, `daily move_pct
    /// (no minute bars)`, or `no move`.
    pub basis: String,
    /// Why the order is left out of the figures, if it is.
    pub excluded: Option<String>,
}

/// The figures of one group of later orders.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Figures {
    /// Orders with a move.
    pub count: usize,
    /// Their mean move, in percent.
    #[serde(with = "super::money::optional_decimal_string")]
    pub mean_pct: Option<Decimal>,
    /// Their median move.
    #[serde(with = "super::money::optional_decimal_string")]
    pub median_pct: Option<Decimal>,
    /// The share with a move above 0, in percent.
    #[serde(with = "super::money::optional_decimal_string")]
    pub hit_rate_pct: Option<Decimal>,
    /// "too few to conclude from (n)" below [`TOO_FEW`], else "n = <count>".
    pub note: String,
}

/// A walk-forward result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WalkForward {
    /// The date the history ends and the later orders begin.
    pub split_at: DateTime<Utc>,
    /// The limits applied.
    pub limits: Limits,
    /// The checks on the history up to the date: what choosing these limits
    /// then would have seen (in-sample).
    pub before: CheckReport,
    /// Later orders the limits would have bought (out of sample).
    pub bought: Figures,
    /// Later orders the limits would not have bought.
    pub not_bought: Figures,
    /// Later orders without a readable or convertible value.
    pub undetermined: Figures,
    /// Every later order, oldest first.
    pub lines: Vec<Line>,
    /// What the figures cannot show.
    pub weaknesses: Vec<&'static str>,
}

fn figures(moves: &[Decimal]) -> Figures {
    let count = moves.len();
    let stats = statistics(moves);
    let hits = moves.iter().filter(|m| **m > Decimal::ZERO).count();
    let hit_rate = (count > 0)
        .then(|| Decimal::from(hits) * Decimal::from(100) / Decimal::from(count))
        .map(|h| h.round_dp(1));
    Figures {
        count,
        mean_pct: stats.map(|(mean, _, _)| mean.round_dp(4)),
        median_pct: stats.map(|(_, median, _)| median.round_dp(4)),
        hit_rate_pct: hit_rate,
        note: if count < TOO_FEW {
            format!("too few to conclude from ({count})")
        } else {
            format!("n = {count}")
        },
    }
}

fn line(row: &HistoryRow, limits: &Limits, horizon: &str) -> Line {
    let decision = match decide(limits, &row.parsed) {
        Decision::Buy { .. } => "buy",
        Decision::NoBuy { .. } => "no_buy",
        Decision::Undetermined { .. } => "undetermined",
    };
    let (move_pct, basis) = match (row.move_at(horizon), row.move_pct) {
        (Some(pct), _) => (Some(pct), format!("minute bars at {horizon}")),
        (None, Some(pct)) => (Some(pct), "daily move_pct (no minute bars)".to_owned()),
        (None, None) => (None, "no move".to_owned()),
    };
    Line {
        news_id: row.news_id.clone(),
        published_at: row.published_at,
        title: row.title.clone(),
        kind: row.kind.as_str().to_owned(),
        value: row.value,
        decision,
        move_pct,
        basis,
        excluded: row.excluded.map(|e| e.as_str().to_owned()),
    }
}

/// Applies `limits` to the orders of `after` published after `split_at`
/// (those in `before` are the history up to the date). Pure.
pub fn walk_forward(
    limits: &Limits,
    before: &History,
    after: &History,
    split_at: DateTime<Utc>,
    settings: &CheckSettings,
) -> WalkForward {
    let horizon = horizon_for(limits.hold_minutes, settings.hold_max_minutes);
    let mut lines: Vec<Line> = after
        .rows
        .iter()
        .filter(|row| row.published_at > split_at)
        .map(|row| line(row, limits, horizon))
        .collect();
    lines.sort_by_key(|l| l.published_at);
    let moves_of = |decision: &str| -> Vec<Decimal> {
        lines
            .iter()
            .filter(|l| l.decision == decision && l.excluded.is_none())
            .filter_map(|l| l.move_pct)
            .collect()
    };
    WalkForward {
        split_at,
        limits: limits.clone(),
        before: check(limits, before, settings),
        bought: figures(&moves_of("buy")),
        not_bought: figures(&moves_of("no_buy")),
        undetermined: figures(&moves_of("undetermined")),
        lines,
        weaknesses: WEAKNESSES.to_vec(),
    }
}

impl OrderLimits {
    /// The walk-forward check of `limits` for a registered company from
    /// `split_at` to now. Reads only; stores nothing.
    pub async fn walk_forward(
        &self,
        ticker: &str,
        exchange_mic: &str,
        split_at: DateTime<Utc>,
        limits: &Limits,
    ) -> Result<WalkForward, OrderError> {
        if !self.is_registered(ticker, exchange_mic).await? {
            return Err(OrderError::Unregistered(ticker.into(), exchange_mic.into()));
        }
        let now = self.now();
        let before = self
            .history_read_only(ticker, exchange_mic, split_at)
            .await?;
        let after = self.history_read_only(ticker, exchange_mic, now).await?;
        Ok(walk_forward(
            limits,
            &before,
            &after,
            split_at,
            &self.settings().checks,
        ))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::orders::history::PostMove;
    use crate::orders::{parse_order, Currency, OrderInput, OrderKind};

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, day, 7, 0, 0)
            .single()
            .expect("instant")
    }

    fn row(day: u32, msek: u32, daily: &str, minute: Option<&str>) -> HistoryRow {
        let title = format!("AAA erhåller order värd {msek} MSEK");
        let text = format!("AAA har erhållit en order. Ordervärdet uppgår till {msek} MSEK.");
        let parsed = parse_order(&OrderInput {
            title: &title,
            text: &text,
            lang: Some("sv"),
            home_currency: Currency::SEK,
        });
        let (kind, value) = match &parsed {
            crate::orders::Parsed::Order(order) => (order.kind, order.value),
            _ => (OrderKind::Firm, None),
        };
        HistoryRow {
            news_id: format!("n{day}"),
            published_at: at(day),
            title,
            kind,
            value,
            parsed,
            move_pct: Some(daily.parse().expect("decimal")),
            release_session: Some("pre_open".into()),
            reaction_date: None,
            moves: minute
                .map(|m| {
                    vec![PostMove {
                        horizon: "120m".into(),
                        at: at(day),
                        pct: m.parse().expect("decimal"),
                    }]
                })
                .unwrap_or_default(),
            excluded: None,
        }
    }

    fn limits() -> Limits {
        Limits {
            currency: Currency::SEK,
            min_firm_value: Decimal::from(30_000_000),
            min_framework_value: None,
            hold_minutes: 120,
            fx_rates: Vec::new(),
        }
    }

    fn history(rows: Vec<HistoryRow>, as_of: DateTime<Utc>) -> History {
        History {
            as_of,
            rows,
            exclusions: Default::default(),
            not_orders: 0,
        }
    }

    #[test]
    fn only_orders_after_the_date_count_and_each_line_says_its_basis() {
        let early = vec![row(2, 40, "5", None), row(3, 10, "-1", None)];
        let mut all = early.clone();
        all.extend([
            row(10, 50, "2", Some("3.5")),
            row(11, 60, "-4", None),
            row(12, 20, "1", None),
        ]);
        let split = at(5);
        let result = walk_forward(
            &limits(),
            &history(early, split),
            &history(all, at(20)),
            split,
            &CheckSettings::default(),
        );
        assert_eq!(
            result.lines.len(),
            3,
            "the orders before the date are left out"
        );
        assert_eq!(result.lines[0].decision, "buy");
        assert_eq!(result.lines[0].basis, "minute bars at 120m");
        assert_eq!(result.lines[0].move_pct, Some(Decimal::new(35, 1)));
        assert_eq!(result.lines[1].basis, "daily move_pct (no minute bars)");
        assert_eq!(result.lines[2].decision, "no_buy");
        assert_eq!(result.bought.count, 2);
        assert_eq!(
            result.bought.mean_pct,
            Some(Decimal::new(-25, 2)),
            "(3.5 - 4) / 2"
        );
        assert_eq!(result.bought.hit_rate_pct, Some(Decimal::new(500, 1)));
        assert_eq!(result.bought.note, "too few to conclude from (2)");
        assert_eq!(result.not_bought.count, 1);
        assert_eq!(
            result.before.orders_with_value, 2,
            "the history up to the date"
        );
        assert_eq!(result.weaknesses.len(), 4);
        assert!(result.weaknesses[0].contains("knowledge of the later period"));
        assert!(result.weaknesses[1].contains("delisted"));
        assert!(result.weaknesses[2].contains("Fees") && result.weaknesses[2].contains("spread"));
    }
}
