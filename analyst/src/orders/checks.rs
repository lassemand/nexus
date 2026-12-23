//! The fixed checks that decide whether proposed limits become active.
//!
//! [`check`] replays the limits over the company's history with the live
//! [`decide`] and compares the result with the thresholds in
//! [`CheckSettings`]. The numbers are **in-sample**: the limits were chosen on
//! the same history, so they describe it and are no forecast.
//! [`check_ranges`] is the part that also applies to the owner's override.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::day::{decide_in_day, DayOrders};
use super::decide::{Decision, Limits};
use super::history::{Exclusion, History, HistoryRow};
use super::money::Unit;

/// The minute-bar horizons a history row can have, shortest first.
pub const HORIZONS: [(&str, u32); 5] = [
    ("5m", 5),
    ("15m", 15),
    ("30m", 30),
    ("60m", 60),
    ("120m", 120),
];
/// The horizon of a hold that lasts until the close.
pub const CLOSE: &str = "close";

/// The thresholds of the checks (settings `ORDER_*`, see the crate README).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSettings {
    /// Past orders with a readable value needed at all (`ORDER_MIN_PAST_ORDERS`).
    pub min_past_orders: u32,
    /// Past orders the limits would have bought (`ORDER_MIN_BOUGHT`).
    pub min_bought: u32,
    /// Their mean move must be above this, in percent (`ORDER_MIN_MEAN_MOVE_PCT`).
    pub min_mean_move_pct: Decimal,
    /// Their median move must be above this (`ORDER_MIN_MEDIAN_MOVE_PCT`).
    pub min_median_move_pct: Decimal,
    /// The shortest hold (`ORDER_HOLD_MIN_MINUTES`).
    pub hold_min_minutes: u32,
    /// The longest hold; at or above it the hold lasts until the close
    /// (`ORDER_HOLD_MAX_MINUTES`).
    pub hold_max_minutes: u32,
    /// The service's `HOLD`, in minutes.
    pub default_hold_minutes: u32,
    /// Past orders with minute bars needed for a hold other than `HOLD`
    /// (`ORDER_MIN_BAR_ORDERS`).
    pub min_bar_orders: u32,
    /// The oldest a fixed rate may be, in days (`ORDER_FX_MAX_AGE`).
    pub fx_max_age_days: i64,
    /// Bought orders with a minute-bar move needed to judge on those moves
    /// rather than the daily reaction (`ORDER_MIN_POST_ENTRY_MOVES`).
    pub min_post_entry_moves: u32,
}

impl Default for CheckSettings {
    fn default() -> CheckSettings {
        CheckSettings {
            min_past_orders: 5,
            min_bought: 3,
            min_mean_move_pct: Decimal::ZERO,
            min_median_move_pct: Decimal::ZERO,
            hold_min_minutes: 5,
            hold_max_minutes: 480,
            default_hold_minutes: 120,
            min_bar_orders: 5,
            fx_max_age_days: 7,
            min_post_entry_moves: 5,
        }
    }
}

/// How a check run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every check passed: the version becomes active.
    Passed,
    /// A check failed: the version is rejected.
    Failed,
    /// Too few past orders with a readable value: rejected, nothing is bought.
    InsufficientHistory,
    /// The owner's override: only the value ranges were checked, and passed.
    Override,
}

impl Outcome {
    /// The value stored in `order_limit_checks.outcome`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::InsufficientHistory => "insufficient_history",
            Outcome::Override => "override",
        }
    }

    /// True when the version may become active.
    pub fn activates(&self) -> bool {
        matches!(self, Outcome::Passed | Outcome::Override)
    }
}

/// Which moves the mean and median were taken over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum MoveBasis {
    /// Minute-bar moves after entry, at this horizon.
    PostEntry {
        /// `5m` ... `120m` or `close`.
        horizon: String,
    },
    /// The stored daily reaction (`move_pct`).
    Daily,
}

/// One check and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// The check's name.
    pub name: String,
    /// Whether it passed.
    pub passed: bool,
    /// What was found.
    pub found: String,
    /// What was required.
    pub required: String,
}

/// Every check of one version, and the in-sample numbers they used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    /// How the run ended.
    pub outcome: Outcome,
    /// Always true: the limits were chosen on this history, so these numbers
    /// describe it and are no forecast.
    pub in_sample: bool,
    /// The history's "as of" instant; none for an override.
    pub as_of: Option<DateTime<Utc>>,
    /// Past order announcements, the excluded ones too.
    pub orders_total: usize,
    /// The unit of the limits checked; `None` in reports stored before
    /// NEX-364.
    #[serde(default)]
    pub unit: Option<Unit>,
    /// Included past orders with a readable size (a value or a capacity).
    pub orders_with_value: usize,
    /// Of those, the ones the limits would have bought.
    pub orders_bought: usize,
    /// Of the bought ones, those bought on the day total (NEX-373).
    #[serde(default)]
    pub day_total_buys: usize,
    /// Included past orders with a readable value and minute-bar moves.
    pub bar_orders: usize,
    /// Which moves the statistics are over.
    pub move_basis: Option<MoveBasis>,
    /// How many moves.
    pub moves: usize,
    /// Their mean, in percent.
    #[serde(with = "super::money::optional_decimal_string")]
    pub mean_move: Option<Decimal>,
    /// Their median.
    #[serde(with = "super::money::optional_decimal_string")]
    pub median_move: Option<Decimal>,
    /// The worst.
    #[serde(with = "super::money::optional_decimal_string")]
    pub worst_move: Option<Decimal>,
    /// The largest past order in the limits' unit.
    #[serde(with = "super::money::optional_decimal_string")]
    pub largest_order: Option<Decimal>,
    /// Past orders whose size is in another unit than the limits' and has no
    /// fixed rate to it (a currency without a rate, or MW against a currency).
    pub unconverted: usize,
    /// Excluded past orders, by reason.
    pub exclusions: BTreeMap<String, usize>,
    /// Every check, in order.
    pub checks: Vec<CheckResult>,
}

impl CheckReport {
    /// The checks that failed.
    pub fn failed(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| !c.passed).collect()
    }
}

fn result(name: &str, passed: bool, found: impl ToString, required: impl ToString) -> CheckResult {
    CheckResult {
        name: name.to_owned(),
        passed,
        found: found.to_string(),
        required: required.to_string(),
    }
}

fn shown(value: Option<Decimal>) -> String {
    value
        .map(|v| v.normalize().to_string())
        .unwrap_or_else(|| "none".to_owned())
}

/// The minute-bar horizon a hold of `hold_minutes` is judged at: the close
/// for a hold of at least `hold_max_minutes`, else the longest horizon not
/// longer than the hold.
pub fn horizon_for(hold_minutes: u32, hold_max_minutes: u32) -> &'static str {
    if hold_minutes >= hold_max_minutes {
        return CLOSE;
    }
    HORIZONS
        .iter()
        .rev()
        .find(|(_, minutes)| *minutes <= hold_minutes)
        .map(|(label, _)| *label)
        .unwrap_or(HORIZONS[0].0)
}

/// The mean, median and worst of `values`; `None` when empty.
pub fn statistics(values: &[Decimal]) -> Option<(Decimal, Decimal, Decimal)> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort();
    let n = Decimal::from(sorted.len());
    let sum = sorted
        .iter()
        .try_fold(Decimal::ZERO, |acc, v| acc.checked_add(*v))?;
    let mean = sum.checked_div(n)?;
    let mid = sorted.len() / 2;
    let median = if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / Decimal::TWO
    };
    Some((mean.round_dp(4), median.round_dp(4), sorted[0]))
}

/// The checks that apply to every version, the owner's override too: the
/// value ranges and the fixed rates (none when the unit is not a currency).
/// `today` dates the rates.
pub fn range_checks(
    limits: &Limits,
    settings: &CheckSettings,
    today: NaiveDate,
) -> Vec<CheckResult> {
    let mut checks = Vec::new();
    checks.push(result(
        "min_firm_value_positive",
        limits.min_firm_value > Decimal::ZERO,
        limits.min_firm_value.normalize(),
        "above 0",
    ));
    if let Some(framework) = limits.min_framework_value {
        checks.push(result(
            "min_framework_value_positive",
            framework > Decimal::ZERO,
            framework.normalize(),
            "above 0",
        ));
    }
    if let Some(day) = limits.min_day_value {
        checks.push(result(
            "min_day_value_at_least_firm",
            day >= limits.min_firm_value,
            day.normalize(),
            format!(
                "at least min_firm_value {}",
                limits.min_firm_value.normalize()
            ),
        ));
    }
    checks.push(result(
        "hold_minutes_range",
        (settings.hold_min_minutes..=settings.hold_max_minutes).contains(&limits.hold_minutes),
        limits.hold_minutes,
        format!(
            "{} to {}",
            settings.hold_min_minutes, settings.hold_max_minutes
        ),
    ));
    let Some(currency) = limits.currency() else {
        checks.push(result(
            "fx_rates",
            limits.fx_rates.is_empty(),
            format!("{} rates", limits.fx_rates.len()),
            "none: fixed rates convert between currencies only",
        ));
        return checks;
    };
    let stale: Vec<String> = limits
        .fx_rates
        .iter()
        .filter(|rate| {
            let age = (today - rate.as_of).num_days();
            rate.rate <= Decimal::ZERO || age < 0 || age > settings.fx_max_age_days
        })
        .map(|rate| format!("{} {} ({})", rate.from, rate.rate.normalize(), rate.as_of))
        .collect();
    let currencies_unique = {
        let mut seen: Vec<_> = limits.fx_rates.iter().map(|r| r.from).collect();
        seen.sort();
        seen.dedup();
        seen.len() == limits.fx_rates.len() && !limits.fx_rates.iter().any(|r| r.from == currency)
    };
    checks.push(result(
        "fx_rates",
        stale.is_empty() && currencies_unique,
        if stale.is_empty() && currencies_unique {
            format!("{} rates", limits.fx_rates.len())
        } else if !currencies_unique {
            "a currency twice, or the limits' own".to_owned()
        } else {
            stale.join(", ")
        },
        format!(
            "positive, one per currency, dated at most {} days before {today}",
            settings.fx_max_age_days
        ),
    ));
    checks
}

/// Only the value ranges: the owner's override.
pub fn check_ranges(limits: &Limits, settings: &CheckSettings, today: NaiveDate) -> CheckReport {
    let checks = range_checks(limits, settings, today);
    let outcome = if checks.iter().all(|c| c.passed) {
        Outcome::Override
    } else {
        Outcome::Failed
    };
    CheckReport {
        outcome,
        in_sample: true,
        as_of: None,
        unit: Some(limits.unit),
        orders_total: 0,
        orders_with_value: 0,
        orders_bought: 0,
        day_total_buys: 0,
        bar_orders: 0,
        move_basis: None,
        moves: 0,
        mean_move: None,
        median_move: None,
        worst_move: None,
        largest_order: None,
        unconverted: 0,
        exclusions: BTreeMap::new(),
        checks,
    }
}

/// The past orders `limits` would have bought, newest first, each with
/// whether it was bought on the day total.
///
/// Without `min_day_value` these are the included orders at or above the
/// limit. With it, the days with several announcements count too: each day's
/// orders are replayed in the order they were published with the live
/// [`decide_in_day`], so a day has at most one buy, at the announcement that
/// was large enough or that brought the sum to the day limit.
pub fn replay<'h>(limits: &Limits, history: &'h History) -> Vec<(&'h HistoryRow, bool)> {
    let mut days: BTreeMap<Option<NaiveDate>, DayOrders> = BTreeMap::new();
    let mut rows = used(limits, history);
    rows.reverse();
    let mut bought: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            let day = days.entry(row.reaction_date).or_default();
            match decide_in_day(limits, &row.parsed, &row.news_id, day) {
                Decision::Buy { .. } => Some((row, false)),
                Decision::DayTotal { .. } => Some((row, true)),
                Decision::NoBuy { .. } | Decision::Undetermined { .. } => None,
            }
        })
        .collect();
    bought.reverse();
    bought
}

/// The past orders the checks of `limits` use, newest first.
fn used<'h>(limits: &Limits, history: &'h History) -> Vec<&'h HistoryRow> {
    if limits.min_day_value.is_some() {
        history.included_with_days().collect()
    } else {
        history.included().collect()
    }
}

/// Replays `limits` over `history` and runs every check.
pub fn check(limits: &Limits, history: &History, settings: &CheckSettings) -> CheckReport {
    let today = history.as_of.date_naive();
    let unit = limits.unit;
    let used = used(limits, history);
    let mut exclusions = history.exclusions.clone();
    let days_used = used.iter().filter(|row| row.only_several).count();
    if days_used > 0 {
        let several = Exclusion::SeveralAnnouncements.as_str();
        if let Some(count) = exclusions.get_mut(several) {
            *count = count.saturating_sub(days_used);
        }
        exclusions.retain(|_, count| *count > 0);
    }
    let with_value: Vec<_> = used.into_iter().filter(|row| row.value.is_some()).collect();
    let mut unconverted = 0;
    let mut largest: Option<Decimal> = None;
    for row in &with_value {
        match row.value.and_then(|v| limits.convert(v)) {
            Some(value) => largest = Some(largest.map_or(value, |l| l.max(value))),
            None => unconverted += 1,
        }
    }
    let replayed = replay(limits, history);
    let day_total_buys = replayed.iter().filter(|(_, on_total)| *on_total).count();
    let bought: Vec<_> = replayed.into_iter().map(|(row, _)| row).collect();
    let bar_orders = with_value
        .iter()
        .filter(|row| !row.moves.is_empty())
        .count();
    let horizon = horizon_for(limits.hold_minutes, settings.hold_max_minutes);
    let post: Vec<Decimal> = bought
        .iter()
        .filter_map(|row| row.move_at(horizon))
        .collect();
    let (basis, values) = if post.len() >= settings.min_post_entry_moves as usize {
        (
            MoveBasis::PostEntry {
                horizon: horizon.to_owned(),
            },
            post,
        )
    } else {
        (
            MoveBasis::Daily,
            bought.iter().filter_map(|row| row.move_pct).collect(),
        )
    };
    let stats = statistics(&values);
    let (mean, median, worst) = match stats {
        Some((mean, median, worst)) => (Some(mean), Some(median), Some(worst)),
        None => (None, None, None),
    };

    let mut checks = vec![
        result(
            "past_orders",
            with_value.len() >= settings.min_past_orders as usize,
            with_value.len(),
            format!("at least {}", settings.min_past_orders),
        ),
        result(
            "orders_bought",
            bought.len() >= settings.min_bought as usize,
            bought.len(),
            format!("at least {}", settings.min_bought),
        ),
        result(
            "mean_move",
            mean.is_some_and(|m| m > settings.min_mean_move_pct),
            shown(mean),
            format!("above {}", settings.min_mean_move_pct.normalize()),
        ),
        result(
            "median_move",
            median.is_some_and(|m| m > settings.min_median_move_pct),
            shown(median),
            format!("above {}", settings.min_median_move_pct.normalize()),
        ),
        result(
            "min_firm_value_at_most_largest_order",
            largest.is_some_and(|l| limits.min_firm_value <= l),
            format!(
                "{} against {}",
                limits.min_firm_value.normalize(),
                shown(largest)
            ),
            "no more than the largest past order",
        ),
    ];
    checks.extend(range_checks(limits, settings, today));
    if limits.hold_minutes != settings.default_hold_minutes {
        checks.push(result(
            "hold_minutes_with_bars",
            bar_orders >= settings.min_bar_orders as usize,
            format!("{bar_orders} past orders with minute bars"),
            format!(
                "at least {} for a hold other than {} minutes",
                settings.min_bar_orders, settings.default_hold_minutes
            ),
        ));
    }
    let outcome = if checks.iter().all(|c| c.passed) {
        Outcome::Passed
    } else if !checks[0].passed {
        Outcome::InsufficientHistory
    } else {
        Outcome::Failed
    };
    CheckReport {
        outcome,
        in_sample: true,
        as_of: Some(history.as_of),
        unit: Some(unit),
        orders_total: history.rows.len(),
        orders_with_value: with_value.len(),
        orders_bought: bought.len(),
        day_total_buys,
        bar_orders,
        move_basis: Some(basis),
        moves: values.len(),
        mean_move: mean,
        median_move: median,
        worst_move: worst,
        largest_order: largest,
        unconverted,
        exclusions,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::str::FromStr;

    use super::super::decide::FxRate;
    use super::super::history::tests::{at, date, order, order_in_mw};
    use super::super::history::{assemble, PastAnnouncement, PostMove, PostMoves};
    use super::super::money::{Currency, Quantity};
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    fn limits() -> Limits {
        Limits::new(
            Unit::Currency(Currency::SEK),
            d("20000000"),
            None,
            120,
            Vec::new(),
        )
    }

    fn set_firm(limits: &mut Limits, value: Decimal) {
        limits.min_firm_value = value;
    }

    /// Six orders on separate days: 10, 20, 30, 40, 50 and 60 MSEK, moving
    /// -1, 2, 3, 4, -2 and 6 percent.
    fn past() -> Vec<PastAnnouncement> {
        [
            (2, 10, "-1"),
            (3, 20, "2"),
            (4, 30, "3"),
            (5, 40, "4"),
            (6, 50, "-2"),
            (9, 60, "6"),
        ]
        .iter()
        .map(|(day, msek, pct)| order(&format!("n{day}"), *day, *msek, pct))
        .collect()
    }

    fn history_with(
        announcements: &[PastAnnouncement],
        moves: &HashMap<String, PostMoves>,
    ) -> History {
        let as_of = at(20, 0);
        assemble(as_of, Currency::SEK, announcements, &[], moves, |day| {
            day < as_of.date_naive()
        })
    }

    fn history() -> History {
        history_with(&past(), &HashMap::new())
    }

    fn named<'a>(report: &'a CheckReport, name: &str) -> &'a CheckResult {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}: {:?}", report.checks))
    }

    #[test]
    fn passing_limits_activate_with_in_sample_numbers() {
        let report = check(&limits(), &history(), &CheckSettings::default());
        assert_eq!(report.outcome, Outcome::Passed, "{:?}", report.failed());
        assert!(report.in_sample);
        assert_eq!(report.orders_with_value, 6);
        assert_eq!(report.orders_bought, 5);
        assert_eq!(report.move_basis, Some(MoveBasis::Daily));
        assert_eq!(report.mean_move, Some(d("2.6")));
        assert_eq!(report.median_move, Some(d("3")));
        assert_eq!(report.worst_move, Some(d("-2")));
        assert_eq!(report.largest_order, Some(d("60000000")));
    }

    #[test]
    fn past_orders_passes_and_fails() {
        let report = check(
            &limits(),
            &history_with(&past()[..4], &HashMap::new()),
            &CheckSettings::default(),
        );
        assert_eq!(report.outcome, Outcome::InsufficientHistory);
        assert!(!named(&report, "past_orders").passed);
        let settings = CheckSettings {
            min_past_orders: 4,
            min_bought: 3,
            ..CheckSettings::default()
        };
        let report = check(
            &limits(),
            &history_with(&past()[..4], &HashMap::new()),
            &settings,
        );
        assert!(named(&report, "past_orders").passed);
    }

    #[test]
    fn orders_bought_passes_and_fails() {
        let mut high = limits();
        set_firm(&mut high, d("55000000"));
        let report = check(&high, &history(), &CheckSettings::default());
        assert!(!named(&report, "orders_bought").passed);
        assert_eq!(report.outcome, Outcome::Failed);
        assert!(
            named(
                &check(&limits(), &history(), &CheckSettings::default()),
                "orders_bought"
            )
            .passed
        );
    }

    #[test]
    fn mean_and_median_pass_and_fail() {
        let settings = CheckSettings {
            min_mean_move_pct: d("2.6"),
            min_median_move_pct: d("3"),
            ..CheckSettings::default()
        };
        let report = check(&limits(), &history(), &settings);
        assert!(!named(&report, "mean_move").passed, "2.6 is not above 2.6");
        assert!(!named(&report, "median_move").passed, "3 is not above 3");
        let report = check(&limits(), &history(), &CheckSettings::default());
        assert!(named(&report, "mean_move").passed);
        assert!(named(&report, "median_move").passed);
    }

    #[test]
    fn min_firm_value_passes_and_fails() {
        let mut too_high = limits();
        set_firm(&mut too_high, d("60000000.01"));
        assert!(
            !named(
                &check(&too_high, &history(), &CheckSettings::default()),
                "min_firm_value_at_most_largest_order"
            )
            .passed
        );
        let mut zero = limits();
        set_firm(&mut zero, Decimal::ZERO);
        assert!(
            !named(
                &check(&zero, &history(), &CheckSettings::default()),
                "min_firm_value_positive"
            )
            .passed
        );
        let report = check(&limits(), &history(), &CheckSettings::default());
        assert!(named(&report, "min_firm_value_at_most_largest_order").passed);
        assert!(named(&report, "min_firm_value_positive").passed);
    }

    #[test]
    fn hold_minutes_range_passes_and_fails() {
        for (hold, passes) in [(4, false), (5, true), (480, true), (481, false)] {
            let mut l = limits();
            l.hold_minutes = hold;
            let report = check(&l, &history(), &CheckSettings::default());
            assert_eq!(
                named(&report, "hold_minutes_range").passed,
                passes,
                "{hold}"
            );
        }
    }

    fn bars_for(ids: &[&str]) -> HashMap<String, PostMoves> {
        ids.iter()
            .map(|id| {
                (
                    (*id).to_owned(),
                    PostMoves {
                        outcome: "closed".into(),
                        entry_at: Some(at(2, 9)),
                        moves: vec![PostMove {
                            horizon: "60m".into(),
                            at: at(2, 10),
                            pct: Decimal::ONE,
                        }],
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_hold_other_than_hold_needs_minute_bars() {
        let mut l = limits();
        l.hold_minutes = 60;
        let few = check(
            &l,
            &history_with(&past(), &bars_for(&["n2", "n3", "n4", "n5"])),
            &CheckSettings::default(),
        );
        assert!(!named(&few, "hold_minutes_with_bars").passed);
        let enough = check(
            &l,
            &history_with(&past(), &bars_for(&["n2", "n3", "n4", "n5", "n6"])),
            &CheckSettings::default(),
        );
        assert!(named(&enough, "hold_minutes_with_bars").passed);
        assert!(!check(&limits(), &history(), &CheckSettings::default())
            .checks
            .iter()
            .any(|c| c.name == "hold_minutes_with_bars"));
    }

    #[test]
    fn post_entry_moves_are_used_when_there_are_enough() {
        let mut l = limits();
        l.hold_minutes = 60;
        let report = check(
            &l,
            &history_with(&past(), &bars_for(&["n3", "n4", "n5", "n6", "n9"])),
            &CheckSettings::default(),
        );
        assert_eq!(
            report.move_basis,
            Some(MoveBasis::PostEntry {
                horizon: "60m".into()
            })
        );
        assert_eq!(report.mean_move, Some(Decimal::ONE));
    }

    #[test]
    fn fx_rates_pass_and_fail() {
        let rate = |rate: &str, day: u32| FxRate {
            from: Currency::EUR,
            rate: d(rate),
            as_of: date(day),
            source: "test".into(),
        };
        for (fx, passes) in [
            (rate("11.4", 13), true),
            (rate("11.4", 12), false),
            (rate("0", 19), false),
            (rate("11.4", 21), false),
        ] {
            let mut l = limits();
            l.fx_rates = vec![fx];
            let report = check(&l, &history(), &CheckSettings::default());
            assert_eq!(
                named(&report, "fx_rates").passed,
                passes,
                "{:?}",
                report.checks
            );
        }
    }

    #[test]
    fn an_override_checks_only_the_ranges() {
        let report = check_ranges(&limits(), &CheckSettings::default(), date(20));
        assert_eq!(report.outcome, Outcome::Override);
        assert!(report.checks.iter().all(|c| c.name != "past_orders"));
        let mut bad = limits();
        bad.hold_minutes = 1;
        assert_eq!(
            check_ranges(&bad, &CheckSettings::default(), date(20)).outcome,
            Outcome::Failed
        );
    }

    #[test]
    fn horizons_follow_the_hold() {
        assert_eq!(horizon_for(5, 480), "5m");
        assert_eq!(horizon_for(90, 480), "60m");
        assert_eq!(horizon_for(300, 480), "120m");
        assert_eq!(horizon_for(480, 480), "close");
    }

    /// Six turbine orders: 68, 120, 250, 293, 400 and 600 MW, moving -1, 1,
    /// 3, 4, 2 and 5 percent, and one money-only order.
    fn history_in_mw() -> History {
        let mut past: Vec<PastAnnouncement> = [
            (2, 68, "-1"),
            (3, 120, "1"),
            (4, 250, "3"),
            (5, 293, "4"),
            (6, 400, "2"),
            (9, 600, "5"),
        ]
        .iter()
        .map(|(day, mw, pct)| order_in_mw(&format!("m{day}"), *day, *mw, pct))
        .collect();
        past.push(order("money", 10, 90, "9"));
        history_with(&past, &HashMap::new())
    }

    #[test]
    fn limits_in_mw_are_checked_on_the_orders_in_mw() {
        let limits = Limits::new(Unit::Mw, d("250"), None, 120, Vec::new());
        let report = check(&limits, &history_in_mw(), &CheckSettings::default());
        assert_eq!(report.unit, Some(Unit::Mw));
        assert_eq!(report.orders_with_value, 7);
        assert_eq!(report.orders_bought, 4);
        assert_eq!(report.largest_order, Some(d("600")));
        assert_eq!(report.unconverted, 1, "the order in SEK has no rate to MW");
        assert_eq!(report.outcome, Outcome::Passed, "{:?}", report.failed());
        assert!(named(&report, "min_firm_value_positive").passed);
        assert!(named(&report, "min_firm_value_at_most_largest_order").passed);
        assert!(named(&report, "fx_rates").passed);
        let row = history_in_mw()
            .rows
            .into_iter()
            .find(|r| r.news_id == "m5")
            .expect("row");
        assert_eq!(
            row.value,
            Some(Quantity {
                amount: d("293"),
                unit: Unit::Mw
            })
        );
    }

    #[test]
    fn capacity_limit_checks_fail() {
        let too_high = Limits::new(Unit::Mw, d("600.5"), None, 120, Vec::new());
        let report = check(&too_high, &history_in_mw(), &CheckSettings::default());
        assert!(!named(&report, "min_firm_value_at_most_largest_order").passed);
        let zero = Limits::new(
            Unit::Mw,
            Decimal::ZERO,
            Some(Decimal::ZERO),
            120,
            Vec::new(),
        );
        let report = check_ranges(&zero, &CheckSettings::default(), date(20));
        assert_eq!(report.outcome, Outcome::Failed);
        assert!(!named(&report, "min_firm_value_positive").passed);
        assert!(!named(&report, "min_framework_value_positive").passed);
        let mut with_rate = Limits::new(Unit::Mw, d("250"), None, 120, Vec::new());
        with_rate.fx_rates = vec![FxRate {
            from: Currency::EUR,
            rate: d("11.5"),
            as_of: date(20),
            source: "x".into(),
        }];
        let report = check_ranges(&with_rate, &CheckSettings::default(), date(20));
        assert!(
            !named(&report, "fx_rates").passed,
            "limits in MW take no rates"
        );
    }

    /// The orders of `past`, and two days with several announcements: on 10
    /// March 8, 9 and 7 MSEK (the sum reaches 24 at the third), moving 5
    /// percent, and on 11 March 3 and 4 MSEK, moving -9.
    fn past_with_busy_days() -> Vec<PastAnnouncement> {
        let mut all = past();
        for (id, day, minute, msek, pct) in [
            ("d1", 10, 0, 8, "5"),
            ("d2", 10, 5, 9, "5"),
            ("d3", 10, 10, 7, "5"),
            ("e1", 11, 0, 3, "-9"),
            ("e2", 11, 5, 4, "-9"),
        ] {
            let mut a = order(id, day, msek, pct);
            a.published_at += chrono::Duration::minutes(minute);
            all.push(a);
        }
        all
    }

    fn with_day(msek: u32) -> Limits {
        limits().with_min_day_value(Some(Decimal::from(msek) * Decimal::from(1_000_000)))
    }

    #[test]
    fn a_busy_day_is_bought_once_at_the_announcement_that_crosses() {
        let history = history_with(&past_with_busy_days(), &HashMap::new());
        let bought = replay(&with_day(24), &history);
        let on_total: Vec<&str> = bought
            .iter()
            .filter(|(_, on_total)| *on_total)
            .map(|(row, _)| row.news_id.as_str())
            .collect();
        assert_eq!(on_total, ["d3"]);
        let report = check(&with_day(24), &history, &CheckSettings::default());
        assert_eq!((report.orders_bought, report.day_total_buys), (6, 1));
        assert_eq!(report.moves, 6);
        assert_eq!(
            report.mean_move,
            Some(d("3")),
            "13 % over five orders and 5 % for the day"
        );
        assert_eq!(report.orders_with_value, 11);
        assert!(!report.exclusions.contains_key("several_announcements"));
        assert_eq!(report.outcome, Outcome::Passed, "{:?}", report.failed());
    }

    #[test]
    fn a_busy_day_uses_the_minute_moves_of_the_crossing_announcement() {
        let post = |pct: &str| PostMoves {
            outcome: "closed".into(),
            entry_at: Some(at(2, 8)),
            moves: vec![PostMove {
                horizon: "120m".into(),
                at: at(2, 10),
                pct: d(pct),
            }],
        };
        let mut moves: HashMap<String, PostMoves> = ["n3", "n4", "n5", "n6", "n9"]
            .iter()
            .map(|id| ((*id).to_owned(), post("1")))
            .collect();
        moves.insert("d1".into(), post("50"));
        moves.insert("d3".into(), post("7"));
        let history = history_with(&past_with_busy_days(), &moves);
        let report = check(&with_day(24), &history, &CheckSettings::default());
        assert_eq!(report.mean_move, Some(d("2")), "five times 1 and one 7");
    }

    #[test]
    fn without_a_day_limit_busy_days_stay_out_as_before() {
        let busy = check(
            &limits(),
            &history_with(&past_with_busy_days(), &HashMap::new()),
            &CheckSettings::default(),
        );
        let quiet = check(&limits(), &history(), &CheckSettings::default());
        assert_eq!(busy.exclusions.get("several_announcements"), Some(&5));
        assert_eq!(busy.day_total_buys, 0);
        assert_eq!(
            CheckReport {
                orders_total: quiet.orders_total,
                exclusions: quiet.exclusions.clone(),
                ..busy
            },
            quiet
        );
    }

    #[test]
    fn a_busy_day_whose_reaction_cannot_be_used_stays_out() {
        let mut past = past_with_busy_days();
        for a in past.iter_mut().filter(|a| a.news_id.starts_with('d')) {
            a.needs_review = Some(true);
        }
        let report = check(
            &with_day(24),
            &history_with(&past, &HashMap::new()),
            &CheckSettings::default(),
        );
        assert_eq!(report.day_total_buys, 0);
        assert_eq!(report.exclusions.get("several_announcements"), Some(&3));
    }

    #[test]
    fn the_day_limit_is_at_least_the_firm_limit() {
        let report = check_ranges(&with_day(19), &CheckSettings::default(), date(20));
        assert!(!named(&report, "min_day_value_at_least_firm").passed);
        assert_eq!(report.outcome, Outcome::Failed);
        let report = check_ranges(&with_day(20), &CheckSettings::default(), date(20));
        assert_eq!(report.outcome, Outcome::Override);
        let report = check_ranges(&limits(), &CheckSettings::default(), date(20));
        assert!(report
            .checks
            .iter()
            .all(|c| c.name != "min_day_value_at_least_firm"));
    }
}
