//! The example company's last four reports in two languages, and a foreign release.

use verdict_bench_memmem::{decide, find};
use verdict_sdk::harness::{assert_abstains, assert_decisions, assert_drivers, check_fixtures};
use verdict_sdk::{Lang, Report};

#[path = "../../bench-common/fixtures.rs"]
mod fixtures;

#[test]
fn fixtures_give_the_expected_metrics() {
    if let Err(diff) = check_fixtures(find, &fixtures::fixtures()) {
        panic!("{diff}");
    }
}

#[test]
fn find_then_decide_gives_the_expected_decisions() {
    for (fixture, decision) in fixtures::cases() {
        let metrics = find(&Report {
            text: fixture.text,
            lang: fixture.lang,
        });
        assert_eq!(decide(&metrics).decision, decision, "{}", fixture.name);
    }
}

#[test]
fn decide_follows_the_rule_on_invented_metrics() {
    assert_decisions(decide, &fixtures::decision_cases());
}

#[test]
fn decide_names_its_drivers() {
    assert_drivers(decide, &fixtures::decision_cases());
}

#[test]
fn a_foreign_release_gives_no_values() {
    assert_abstains(find, &fixtures::KEYS, fixtures::FOREIGN, Lang::En);
    assert_abstains(find, &fixtures::KEYS, fixtures::FOREIGN, Lang::No);
}
