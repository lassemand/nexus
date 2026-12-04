//! The test kernel's own contract, through the harness.

use verdict_sdk::harness::{
    assert_abstains, assert_decisions, assert_fixtures, DecisionCase, Fixture,
};
use verdict_sdk::{Decision, Lang, Metric};
use verdict_test_kernel::{decide, find, KEYS};

fn metric(key: &'static str, current: Option<&str>, prior: Option<&str>) -> Metric {
    let mut metric = Metric::new(key);
    metric.current = current.map(str::to_owned);
    metric.prior = prior.map(str::to_owned);
    metric
}

#[test]
fn reads_the_known_lines() {
    assert_fixtures(
        find,
        &[Fixture {
            name: "own",
            text: "Title\n\nalpha: 12.50 (10)\nbeta: -3 (n/a)\ngamma: 1 (2)\nalpha: 99 (1)",
            lang: Lang::En,
            expected: vec![
                ("alpha", Some("12.5"), Some("10")),
                ("beta", Some("-3"), None),
            ],
        }],
    );
}

#[test]
fn reads_nothing_from_another_layout() {
    assert_abstains(find, &KEYS, "Other\n\ngamma: 5 (4)\nalpha 7", Lang::En);
}

#[test]
fn decides_on_alpha() {
    assert_decisions(
        decide,
        &[
            DecisionCase {
                name: "up",
                metrics: vec![metric("alpha", Some("2"), Some("1"))],
                expected_decision: Decision::Buy,
            },
            DecisionCase {
                name: "down",
                metrics: vec![metric("alpha", Some("1"), Some("2"))],
                expected_decision: Decision::NoBuy,
            },
            DecisionCase {
                name: "missing",
                metrics: vec![metric("beta", Some("1"), Some("2"))],
                expected_decision: Decision::Abstain,
            },
        ],
    );
}
