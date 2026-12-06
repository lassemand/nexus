//! The example company's last four reports in two languages, and a foreign release.

use verdict_bench_anchored::{decide, find};
use verdict_sdk::harness::{assert_abstains, assert_decisions, assert_drivers, check_fixtures};
use verdict_sdk::{Decision, Lang, Report};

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

#[test]
fn falls_back_to_the_window_when_a_paragraph_prefix_changes() {
    let all = fixtures::fixtures();
    let original = &all[0];
    let changed = original.text.replace(
        "\n\nOperational EBIT in Farming was",
        "\n\nIn short, Operational EBIT in Farming was",
    );
    assert_ne!(changed, original.text);
    let expected = find(&Report {
        text: original.text,
        lang: original.lang,
    });
    let actual = find(&Report {
        text: &changed,
        lang: original.lang,
    });
    assert_eq!(actual, expected);
}

#[test]
fn abstains_when_the_label_is_gone_from_both_lookups() {
    let all = fixtures::fixtures();
    let original = &all[0];
    let renamed = original
        .text
        .replace("Operational EBIT in Farming", "Operating profit in Farming");
    let metrics = find(&Report {
        text: &renamed,
        lang: original.lang,
    });
    assert!(metrics.iter().all(|metric| metric.key != "farming_ebit"));
    let decided = decide(&metrics);
    assert_eq!(decided.decision, Decision::Abstain);
    assert_eq!(decided.reason, "farming_ebit not found");
}
