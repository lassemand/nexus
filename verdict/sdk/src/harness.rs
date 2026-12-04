//! Test and timing harness for kernels. Enable the `harness` feature in the
//! kernel's `[dev-dependencies]`; it is never part of a WASM build.
//!
//! The checks are the ones the analyst runs before it accepts a kernel:
//! [`check_fixtures`] tests `find` on the company's previous reports,
//! [`check_decisions`] tests `decide` on invented metrics, and
//! [`check_foreign`] tests that `find` reads nothing from another company's
//! report.

use std::fmt::Write;
use std::hint::black_box;
use std::str::FromStr;
use std::time::{Duration, Instant};

use crate::{Decide, Decimal, Decision, Find, Lang, Metric, Report};

/// One release and what `find` must read from it.
#[derive(Debug, Clone)]
pub struct Fixture<'a> {
    /// A name shown in diffs, e.g. the fixture's file name.
    pub name: &'a str,
    /// The release text.
    pub text: &'a str,
    /// The release's language.
    pub lang: Lang,
    /// Every metric `find` must return, as `(key, current, prior)`; `None`
    /// means the field must be absent. No other metric may be returned.
    pub expected: Vec<(&'a str, Option<&'a str>, Option<&'a str>)>,
}

/// Invented metrics and the decision the rule gives for them.
#[derive(Debug, Clone)]
pub struct DecisionCase<'a> {
    /// A name shown in diffs.
    pub name: &'a str,
    /// The metrics `decide` gets.
    pub metrics: Vec<Metric>,
    /// The decision it must return.
    pub expected_decision: Decision,
}

fn shown(value: Option<&str>) -> String {
    match value {
        Some(value) => format!("\"{value}\""),
        None => "none".to_owned(),
    }
}

/// Equal as decimals (`1234.50` equals `1234.5`), or as text when either side
/// is not a decimal; both absent is equal.
pub fn same_value(expected: Option<&str>, got: Option<&str>) -> bool {
    match (expected, got) {
        (None, None) => true,
        (Some(a), Some(b)) => match (Decimal::from_str(a.trim()), Decimal::from_str(b.trim())) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        },
        _ => false,
    }
}

/// Runs `find` on every fixture and compares every value as a decimal.
///
/// # Errors
///
/// Returns a readable diff listing each wrong, missing or unexpected metric
/// value, per fixture.
pub fn check_fixtures(find: Find, fixtures: &[Fixture]) -> Result<(), String> {
    let mut diff = String::new();
    for fixture in fixtures {
        let metrics = find(&Report {
            text: fixture.text,
            lang: fixture.lang,
        });
        let mut lines = String::new();
        for (key, current, prior) in &fixture.expected {
            let Some(found) = metrics.iter().find(|metric| metric.key == *key) else {
                let _ = writeln!(lines, "  {key}: missing");
                continue;
            };
            if !same_value(*current, found.current.as_deref()) {
                let _ = writeln!(
                    lines,
                    "  {key} current: expected {}, got {}",
                    shown(*current),
                    shown(found.current.as_deref())
                );
            }
            if !same_value(*prior, found.prior.as_deref()) {
                let _ = writeln!(
                    lines,
                    "  {key} prior: expected {}, got {}",
                    shown(*prior),
                    shown(found.prior.as_deref())
                );
            }
        }
        for metric in &metrics {
            if !fixture
                .expected
                .iter()
                .any(|(key, _, _)| *key == metric.key)
            {
                let _ = writeln!(lines, "  {}: unexpected metric", metric.key);
            }
        }
        if !lines.is_empty() {
            let _ = writeln!(diff, "{}:\n{lines}", fixture.name);
        }
    }
    if diff.is_empty() {
        Ok(())
    } else {
        Err(diff)
    }
}

/// Like [`check_fixtures`] but panics with the diff.
///
/// # Panics
///
/// Panics when any fixture's metrics differ.
pub fn assert_fixtures(find: Find, fixtures: &[Fixture]) {
    if let Err(diff) = check_fixtures(find, fixtures) {
        panic!("fixtures differ:\n{diff}");
    }
}

/// Runs `decide` on every case and compares the decision. The reason is not
/// compared.
///
/// # Errors
///
/// Returns each case whose decision differs, with the reason `decide` gave.
pub fn check_decisions(decide: Decide, cases: &[DecisionCase]) -> Result<(), String> {
    let mut diff = String::new();
    for case in cases {
        let decided = decide(&case.metrics);
        if decided.decision != case.expected_decision {
            let _ = writeln!(
                diff,
                "{}: expected {:?}, got {:?} ({})",
                case.name, case.expected_decision, decided.decision, decided.reason
            );
        }
    }
    if diff.is_empty() {
        Ok(())
    } else {
        Err(diff)
    }
}

/// Like [`check_decisions`] but panics with the diff.
///
/// # Panics
///
/// Panics when any case's decision differs.
pub fn assert_decisions(decide: Decide, cases: &[DecisionCase]) {
    if let Err(diff) = check_decisions(decide, cases) {
        panic!("decision cases differ:\n{diff}");
    }
}

/// Checks that `find` reads no `current` value for any of `keys` from another
/// company's report: a figure "found" there means the lookup is too loose.
///
/// # Errors
///
/// Returns every key with a current value, and the value.
pub fn check_foreign(
    find: Find,
    keys: &[&str],
    foreign_text: &str,
    lang: Lang,
) -> Result<(), String> {
    let metrics = find(&Report {
        text: foreign_text,
        lang,
    });
    let found: Vec<String> = metrics
        .iter()
        .filter(|metric| keys.iter().any(|key| *key == metric.key))
        .filter_map(|metric| {
            metric
                .current
                .as_ref()
                .map(|current| format!("{} = {current}", metric.key))
        })
        .collect();
    if found.is_empty() {
        Ok(())
    } else {
        Err(found.join(", "))
    }
}

/// Asserts [`check_foreign`]: `find` returns no `current` for any declared key
/// on another company's report.
///
/// # Panics
///
/// Panics, with the values found, when it does.
pub fn assert_abstains(find: Find, keys: &[&str], foreign_text: &str, lang: Lang) {
    if let Err(found) = check_foreign(find, keys, foreign_text, lang) {
        panic!("a foreign report must give no current value for a declared key; got {found}");
    }
}

/// The median and 99th percentile of one release through `find` and then
/// `decide`, as `verdict_run` does, over every fixture.
///
/// Each fixture is run `iters` times after one warm-up call, so the statics a
/// lookup builds are not counted. Returns zero durations for no samples.
pub fn time_per_release(
    find: Find,
    decide: Decide,
    fixtures: &[Fixture],
    iters: usize,
) -> (Duration, Duration) {
    let mut samples = Vec::with_capacity(fixtures.len().saturating_mul(iters));
    let once = |report: &Report| {
        let metrics = find(black_box(report));
        black_box(decide(black_box(&metrics)));
    };
    for fixture in fixtures {
        let report = Report {
            text: fixture.text,
            lang: fixture.lang,
        };
        once(&report);
        for _ in 0..iters {
            let start = Instant::now();
            once(&report);
            samples.push(start.elapsed());
        }
    }
    samples.sort_unstable();
    let at = |per_mille: usize| {
        let last = samples.len().saturating_sub(1);
        let index = (last * per_mille).div_ceil(1000);
        samples.get(index).copied().unwrap_or_default()
    };
    (at(500), at(990))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Decided;

    fn find(report: &Report) -> Vec<Metric> {
        let mut metric = Metric::new("net_sales");
        metric.current = Some(report.text.to_owned());
        metric.prior = Some("1.0".to_owned());
        vec![metric]
    }

    fn decide(metrics: &[Metric]) -> Decided {
        match metrics.first().and_then(|m| m.current.as_deref()) {
            Some("up") => Decided {
                decision: Decision::Buy,
                reason: "up".into(),
                expected: Vec::new(),
            },
            Some(_) => Decided {
                decision: Decision::NoBuy,
                reason: "not up".into(),
                expected: Vec::new(),
            },
            None => Decided::abstain("missing"),
        }
    }

    fn fixture<'a>(text: &'a str, current: &'a str) -> Fixture<'a> {
        Fixture {
            name: "f.txt",
            text,
            lang: Lang::En,
            expected: vec![("net_sales", Some(current), Some("1.0"))],
        }
    }

    #[test]
    fn matching_fixture_passes_and_decimals_compare_by_value() {
        assert_eq!(check_fixtures(find, &[fixture("2.5", "2.5")]), Ok(()));
        assert_eq!(check_fixtures(find, &[fixture("2.50", "2.5")]), Ok(()));
    }

    #[test]
    fn wrong_value_gives_a_readable_diff() {
        let diff = check_fixtures(find, &[fixture("2.5", "2.6")]).expect_err("the value differs");
        assert_eq!(
            diff,
            "f.txt:\n  net_sales current: expected \"2.6\", got \"2.5\"\n\n"
        );
    }

    #[test]
    fn missing_and_unexpected_metrics_are_reported() {
        let mut wrong = fixture("2.5", "2.5");
        wrong.expected.push(("ebit", Some("1"), None));
        wrong.expected.retain(|(key, _, _)| *key != "net_sales");
        let diff = check_fixtures(find, &[wrong]).expect_err("everything differs");
        assert!(diff.contains("ebit: missing"), "{diff}");
        assert!(diff.contains("net_sales: unexpected metric"), "{diff}");
    }

    #[test]
    fn decision_cases_compare_the_decision_only() {
        let mut up = Metric::new("net_sales");
        up.current = Some("up".into());
        let cases = [
            DecisionCase {
                name: "up",
                metrics: vec![up.clone()],
                expected_decision: Decision::Buy,
            },
            DecisionCase {
                name: "missing",
                metrics: Vec::new(),
                expected_decision: Decision::Abstain,
            },
        ];
        assert_eq!(check_decisions(decide, &cases), Ok(()));
        let wrong = [DecisionCase {
            name: "wrong",
            metrics: vec![up],
            expected_decision: Decision::NoBuy,
        }];
        assert_eq!(
            check_decisions(decide, &wrong),
            Err("wrong: expected NoBuy, got Buy (up)\n".to_owned())
        );
    }

    #[test]
    fn timing_reports_ordered_percentiles() {
        let fixtures = [fixture("2.5", "2.5")];
        let (p50, p99) = time_per_release(find, decide, &fixtures, 200);
        assert!(p50 <= p99);
        assert_eq!(
            time_per_release(find, decide, &[], 10),
            (Duration::ZERO, Duration::ZERO)
        );
    }

    #[test]
    fn foreign_text_must_give_no_current_for_a_declared_key() {
        fn reads_nothing(_: &Report) -> Vec<Metric> {
            vec![Metric::new("net_sales")]
        }
        assert_abstains(reads_nothing, &["net_sales"], "x", Lang::En);
        assert_eq!(
            check_foreign(find, &["net_sales"], "7", Lang::En),
            Err("net_sales = 7".to_owned())
        );
        assert_eq!(check_foreign(find, &["other"], "7", Lang::En), Ok(()));
        let caught =
            std::panic::catch_unwind(|| assert_abstains(find, &["net_sales"], "x", Lang::En));
        assert!(caught.is_err());
    }
}
