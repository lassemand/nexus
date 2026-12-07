//! Asserts the kernel the way the analyst checks it before accepting it.
//!
//! * `find` on the company's previous releases in `tests/fixtures/`: add a
//!   [`Case`] to [`CASES`] per fixture with every metric's current and prior
//!   value, for the last two reports in each language the company publishes in.
//! * `find` on another company's release ([`FOREIGN`]): no current value for
//!   any key in [`KEYS`].
//! * `decide` on invented metrics ([`decision_cases`]): at least one `buy`, one
//!   `no_buy` and one `abstain` for a missing metric, the same cases as
//!   `decision_cases` in `kernel.json`, each with its drivers
//!   (`expected_drivers`) and a reason that names one.

use verdict_kernel::{decide, find, KEYS};
use verdict_sdk::harness::{
    assert_abstains, assert_decisions, assert_drivers, assert_fixtures, time_per_release,
    DecisionCase, Fixture,
};
use verdict_sdk::{Decision, DriverVerdict, Effect, Lang, Metric};

/// One fixture and what `find` must read from it.
struct Case {
    fixture: &'static str,
    lang: Lang,
    metrics: &'static [(&'static str, Option<&'static str>, Option<&'static str>)],
}

/// Every fixture with its expected metrics `(key, current, prior)`.
const CASES: &[Case] = &[];

/// A release from another company; `find` must read nothing from it.
const FOREIGN: &str = "Other Company Oyj: Interim report January–September 2026\n\n\
    Revenue increased to EUR 41.2 million (38.0). Operating profit was EUR 3.1 million (2.4).";

fn metric(key: &'static str, current: Option<&str>, prior: Option<&str>) -> Metric {
    let mut metric = Metric::new(key);
    metric.current = current.map(str::to_owned);
    metric.prior = prior.map(str::to_owned);
    metric
}

/// Invented metrics and the decision the rule gives for them. Replace these
/// with cases for your rule.
fn decision_cases() -> Vec<DecisionCase<'static>> {
    vec![
        DecisionCase {
            name: "every metric missing",
            metrics: Vec::new(),
            expected_decision: Decision::Abstain,
            expected_drivers: vec![("net_sales", DriverVerdict::Missing, Effect::Veto)],
        },
        DecisionCase {
            name: "a metric without a figure",
            metrics: vec![metric("net_sales", None, Some("100"))],
            expected_decision: Decision::Abstain,
            expected_drivers: vec![("net_sales", DriverVerdict::Missing, Effect::Veto)],
        },
    ]
}

fn read_fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("reading {path}: {err}"))
}

fn with_fixtures(check: impl FnOnce(&[Fixture])) {
    let texts: Vec<String> = CASES
        .iter()
        .map(|case| read_fixture(case.fixture))
        .collect();
    let fixtures: Vec<Fixture> = CASES
        .iter()
        .zip(&texts)
        .map(|(case, text)| Fixture {
            name: case.fixture,
            text,
            lang: case.lang,
            expected: case.metrics.to_vec(),
        })
        .collect();
    check(&fixtures);
}

#[test]
fn fixtures_give_expected_metrics() {
    with_fixtures(|fixtures| assert_fixtures(find, fixtures));
}

#[test]
fn foreign_release_gives_no_values() {
    assert_abstains(find, &KEYS, FOREIGN, Lang::En);
}

#[test]
fn decide_follows_the_rule() {
    assert_decisions(decide, &decision_cases());
}

#[test]
fn decide_names_its_drivers() {
    assert_drivers(decide, &decision_cases());
}

#[test]
#[ignore = "run with --ignored --nocapture and record p50/p99 in kernel.json"]
fn timing() {
    with_fixtures(|fixtures| {
        let (p50, p99) = time_per_release(find, decide, fixtures, 1000);
        println!("p50 {p50:?} p99 {p99:?}");
    });
}
