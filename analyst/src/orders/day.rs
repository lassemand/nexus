//! The day total (NEX-373): several firm orders of one company on one trading
//! day that together reach `min_day_value`, though none reaches
//! `min_firm_value` alone, are a buy at the announcement that crosses it.
//!
//! [`decide_in_day`] is the one decision function on top of
//! [`decide`](super::decide::decide): the live path calls it with the running
//! sum of a [`DayLedger`], the history checks with the sum of a past day, so
//! the two cannot differ. Without `min_day_value` it decides exactly as
//! `decide` does.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use model::session::{plan, Sessions};
use rust_decimal::Decimal;

use super::decide::{decide, Decision, Limits, NoBuy};
use super::parse::{OrderKind, Parsed};

/// The trading day an announcement published at `published_at` counts toward:
/// its reaction day as signal defines it (`model::session::plan`). Before the
/// open or during the session it is that day, after the close or on a
/// non-trading day the next trading day. `None` when the exchange or the year
/// is not in the calendar: never guessed, and nothing is summed.
pub fn order_day(
    sessions: &Sessions,
    exchange_mic: &str,
    published_at: DateTime<Utc>,
) -> Option<NaiveDate> {
    let (exchange, calendar) = sessions.get(exchange_mic)?;
    plan(published_at, calendar, exchange).map(|p| p.reaction_date)
}

/// One order in a day's sum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountedOrder {
    /// MFN's news id.
    pub news_id: String,
    /// Its size in the limits' unit.
    pub value: Decimal,
}

/// The orders of one company on one trading day so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayOrders {
    /// The firm orders counted, each news id once, in the order they came.
    pub counted: Vec<CountedOrder>,
    /// Whether the company was bought that day.
    pub bought: bool,
}

impl DayOrders {
    /// The sum of the counted orders.
    pub fn total(&self) -> Decimal {
        self.counted.iter().fold(Decimal::ZERO, |sum, order| {
            sum.checked_add(order.value).unwrap_or(Decimal::MAX)
        })
    }

    fn count(&mut self, news_id: &str, value: Decimal) {
        if self.counted.iter().all(|c| c.news_id != news_id) {
            self.counted.push(CountedOrder {
                news_id: news_id.to_owned(),
                value,
            });
        }
    }

    /// The news ids and values that make up the sum, for the evidence of a
    /// day-total buy: `n1 100 + n2 150 + n3 300`.
    pub fn listed(&self) -> String {
        self.counted
            .iter()
            .map(|c| format!("{} {}", c.news_id, c.value.normalize()))
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

/// Decides on `parsed` given the company's `day` so far, and updates the day.
///
/// Without `min_day_value` the decision is [`decide`]'s; the day only
/// remembers a buy. With it:
///
/// * every `firm` order with a value in the limits' unit adds to the sum, a
///   news id at most once; nothing else adds;
/// * an order that is a buy alone is that buy;
/// * else the order that brings the sum to `min_day_value` is a
///   [`Decision::DayTotal`];
/// * the company is bought at most once a day: after a buy, an order that
///   would count or would be a buy is [`NoBuy::AlreadyBoughtToday`].
pub fn decide_in_day(
    limits: &Limits,
    parsed: &Parsed,
    news_id: &str,
    day: &mut DayOrders,
) -> Decision {
    let alone = decide(limits, parsed);
    let Some(min_day_value) = limits.min_day_value else {
        day.bought |= alone.is_buy();
        return alone;
    };
    let firm = match parsed {
        Parsed::Order(order) if order.kind == OrderKind::Firm => limits.size_of(order).ok(),
        _ => None,
    };
    if let Some(value) = firm {
        day.count(news_id, value);
    }
    if day.bought {
        return if firm.is_some() || alone.is_buy() {
            Decision::NoBuy {
                reason: NoBuy::AlreadyBoughtToday,
            }
        } else {
            alone
        };
    }
    let total = day.total();
    let decision = if !alone.is_buy() && firm.is_some() && total >= min_day_value {
        Decision::DayTotal { total }
    } else {
        alone
    };
    day.bought = decision.is_buy();
    decision
}

type Company = (String, String);

#[derive(Debug, Default)]
struct LedgerDay {
    bought: bool,
    by_version: HashMap<i64, Vec<CountedOrder>>,
}

/// The running sums of every company, in memory: what the live path reads, so
/// no database call comes before a trade.
///
/// A sum belongs to one limit version, so a new version starts from zero (and
/// one that is restored finds its own sum again), while "bought today" holds
/// for the company whatever the version.
#[derive(Debug, Default)]
pub struct DayLedger {
    days: HashMap<(Company, NaiveDate), LedgerDay>,
}

/// A stored decision, to rebuild the sums at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRow {
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The trading day it counts toward.
    pub day: NaiveDate,
    /// The limit version it was decided under.
    pub version_id: Option<i64>,
    /// MFN's news id.
    pub news_id: String,
    /// What it adds to the sum: the size of a firm order in the version's
    /// unit; `None` for a decision that adds nothing.
    pub counted: Option<Decimal>,
    /// Whether it was a buy.
    pub bought: bool,
}

impl DayLedger {
    /// [`decide_in_day`] on the running sum of the company, `day` and limit
    /// version. Returns the decision and the day as it is after it.
    pub fn decide(
        &mut self,
        company: (&str, &str),
        day: NaiveDate,
        version_id: i64,
        limits: &Limits,
        parsed: &Parsed,
        news_id: &str,
    ) -> (Decision, DayOrders) {
        let entry = self
            .days
            .entry(((company.0.to_owned(), company.1.to_owned()), day))
            .or_default();
        let counted = entry.by_version.entry(version_id).or_default();
        let mut orders = DayOrders {
            counted: std::mem::take(counted),
            bought: entry.bought,
        };
        let decision = decide_in_day(limits, parsed, news_id, &mut orders);
        entry.bought = orders.bought;
        counted.clone_from(&orders.counted);
        (decision, orders)
    }

    /// Adds a stored decision back.
    pub fn restore(&mut self, row: &DayRow) {
        let entry = self
            .days
            .entry(((row.ticker.clone(), row.exchange_mic.clone()), row.day))
            .or_default();
        entry.bought |= row.bought;
        if let (Some(version), Some(value)) = (row.version_id, row.counted) {
            let mut orders = DayOrders {
                counted: std::mem::take(entry.by_version.entry(version).or_default()),
                bought: false,
            };
            orders.count(&row.news_id, value);
            entry.by_version.insert(version, orders.counted);
        }
    }

    /// Forgets the days before `day`.
    pub fn prune(&mut self, day: NaiveDate) {
        self.days.retain(|(_, d), _| *d >= day);
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::super::decide::Undetermined;
    use super::super::money::{Quantity, Unit};
    use super::super::parse::{NoValue, Order};
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    fn limits(day: Option<&str>) -> Limits {
        Limits::new(Unit::Mw, d("500"), None, 120, Vec::new()).with_min_day_value(day.map(d))
    }

    fn order(kind: OrderKind, value: Option<&str>) -> Parsed {
        Parsed::Order(Order {
            kind,
            value: value.map(|v| Quantity {
                amount: d(v),
                unit: Unit::Mw,
            }),
            evidence: None,
            reason: value.is_none().then_some(NoValue::AmbiguousValue),
        })
    }

    fn firm(value: &str) -> Parsed {
        order(OrderKind::Firm, Some(value))
    }

    fn below() -> Decision {
        Decision::NoBuy {
            reason: NoBuy::BelowLimit,
        }
    }

    fn already() -> Decision {
        Decision::NoBuy {
            reason: NoBuy::AlreadyBoughtToday,
        }
    }

    #[test]
    fn the_order_that_crosses_the_day_total_is_the_buy_and_the_only_one() {
        let l = limits(Some("500"));
        let mut day = DayOrders::default();
        assert_eq!(decide_in_day(&l, &firm("100"), "n1", &mut day), below());
        assert_eq!(decide_in_day(&l, &firm("150"), "n2", &mut day), below());
        assert_eq!(
            decide_in_day(&l, &firm("300"), "n3", &mut day),
            Decision::DayTotal { total: d("550") }
        );
        assert_eq!(day.listed(), "n1 100 + n2 150 + n3 300");
        assert_eq!(decide_in_day(&l, &firm("50"), "n4", &mut day), already());
        assert_eq!(
            decide_in_day(&l, &firm("900"), "n5", &mut day),
            already(),
            "large enough alone, but the day is bought"
        );
        assert_eq!(day.total(), d("1500"), "later orders still add");
    }

    #[test]
    fn a_total_exactly_at_the_limit_is_a_buy() {
        let l = limits(Some("500"));
        let mut day = DayOrders::default();
        decide_in_day(&l, &firm("200"), "n1", &mut day);
        assert!(decide_in_day(&l, &firm("300"), "n2", &mut day).is_buy());
    }

    #[test]
    fn one_large_order_is_an_ordinary_buy_and_ends_the_day() {
        let l = limits(Some("600"));
        let mut day = DayOrders::default();
        assert_eq!(
            decide_in_day(&l, &firm("550"), "n1", &mut day),
            Decision::Buy { value: d("550") }
        );
        assert_eq!(decide_in_day(&l, &firm("100"), "n2", &mut day), already());
    }

    #[test]
    fn a_replayed_news_id_counts_once() {
        let l = limits(Some("500"));
        let mut day = DayOrders::default();
        for _ in 0..3 {
            assert_eq!(decide_in_day(&l, &firm("300"), "n1", &mut day), below());
        }
        assert_eq!(day.total(), d("300"));
    }

    #[test]
    fn only_firm_orders_with_a_size_in_the_unit_add() {
        let l = limits(Some("500"));
        let mut day = DayOrders::default();
        for (i, kind) in [
            OrderKind::Framework,
            OrderKind::Option,
            OrderKind::Intent,
            OrderKind::Negative,
        ]
        .into_iter()
        .enumerate()
        {
            decide_in_day(&l, &order(kind, Some("900")), &format!("n{i}"), &mut day);
        }
        assert_eq!(
            decide_in_day(&l, &order(OrderKind::Firm, None), "unread", &mut day),
            Decision::Undetermined {
                reason: Undetermined::NoValue(NoValue::AmbiguousValue)
            }
        );
        decide_in_day(&l, &Parsed::NotAnOrder, "news", &mut day);
        assert_eq!(day, DayOrders::default());
    }

    #[test]
    fn a_kind_never_bought_keeps_its_own_reason_after_a_buy() {
        let l = limits(Some("500"));
        let mut day = DayOrders {
            counted: Vec::new(),
            bought: true,
        };
        assert_eq!(
            decide_in_day(&l, &order(OrderKind::Intent, Some("900")), "n1", &mut day),
            Decision::NoBuy {
                reason: NoBuy::KindNotBought
            }
        );
    }

    #[test]
    fn without_a_day_limit_every_order_is_decided_alone() {
        let l = limits(None);
        let mut day = DayOrders::default();
        for (i, value) in ["100", "450", "600", "700", "499"].into_iter().enumerate() {
            let parsed = firm(value);
            assert_eq!(
                decide_in_day(&l, &parsed, &format!("n{i}"), &mut day),
                decide(&l, &parsed)
            );
        }
    }

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, day).expect("date")
    }

    const COMPANY: (&str, &str) = ("AAA", "XSTO");

    #[test]
    fn a_new_version_starts_its_own_sum_but_not_a_second_buy() {
        let l = limits(Some("500"));
        let mut ledger = DayLedger::default();
        let mut decide = |version, news: &str, value: &str| {
            ledger
                .decide(COMPANY, date(10), version, &l, &firm(value), news)
                .0
        };
        assert_eq!(decide(1, "n1", "400"), below());
        assert_eq!(decide(2, "n2", "400"), below(), "version 2 starts at zero");
        assert!(decide(1, "n3", "100").is_buy(), "version 1 kept its 400");
        assert_eq!(decide(2, "n4", "400"), already(), "one buy per company");
    }

    #[test]
    fn days_and_companies_are_separate_and_old_days_are_pruned() {
        let l = limits(Some("500"));
        let mut ledger = DayLedger::default();
        ledger.decide(COMPANY, date(10), 1, &l, &firm("400"), "n1");
        let (other_day, orders) = ledger.decide(COMPANY, date(11), 1, &l, &firm("400"), "n2");
        assert_eq!((other_day, orders.total()), (below(), d("400")));
        let (other, _) = ledger.decide(("BBB", "XSTO"), date(10), 1, &l, &firm("400"), "n3");
        assert_eq!(other, below());
        ledger.prune(date(11));
        assert_eq!(ledger.days.len(), 1);
    }

    #[test]
    fn a_restored_ledger_decides_like_the_one_that_was_lost() {
        let l = limits(Some("500"));
        let row = |news: &str, value: Option<&str>, bought| DayRow {
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            day: date(10),
            version_id: Some(1),
            news_id: news.into(),
            counted: value.map(d),
            bought,
        };
        let mut ledger = DayLedger::default();
        for r in [
            row("n1", Some("100"), false),
            row("n2", Some("150"), false),
            row("n2", Some("150"), false),
            row("x", None, false),
        ] {
            ledger.restore(&r);
        }
        let (decision, _) = ledger.decide(COMPANY, date(10), 1, &l, &firm("300"), "n3");
        assert_eq!(decision, Decision::DayTotal { total: d("550") });

        let mut ledger = DayLedger::default();
        ledger.restore(&row("n1", Some("600"), true));
        let (decision, _) = ledger.decide(COMPANY, date(10), 1, &l, &firm("600"), "n2");
        assert_eq!(decision, already(), "the buy is remembered");
    }
}
