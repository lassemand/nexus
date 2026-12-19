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
//! * The worked example's guidance reading ([`guidance_wording`]): replace it
//!   with tests of this company's own guidance wording from its previous
//!   reports, when they contain guidance.

use verdict_kernel::{decide, find, EBITDA, GUIDANCE, KEYS, WITHDRAWN};
use verdict_sdk::harness::{
    assert_abstains, assert_decisions, assert_drivers, assert_fixtures, time_per_release,
    DecisionCase, Fixture,
};
use verdict_sdk::{Decision, DriverVerdict, Effect, Lang, Metric, Report};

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

fn withdrawn() -> Metric {
    let mut metric = Metric::new(GUIDANCE);
    metric.unit = Some(WITHDRAWN.to_owned());
    metric
}

/// Invented metrics and the decision the rule gives for them. Replace these
/// with cases for your rule, keeping the three guidance cases when the kernel
/// has a guidance metric: a lowered guidance with a strong quarter is `no_buy`
/// with a `Veto` from the guidance, a withdrawn guidance is a `Veto`, and
/// missing guidance gives the same decision as without the metric, never
/// `abstain` because of it.
fn decision_cases() -> Vec<DecisionCase<'static>> {
    vec![
        DecisionCase {
            name: "a strong quarter with the guidance cut beyond the band",
            metrics: vec![
                metric(GUIDANCE, Some("555"), None),
                metric(EBITDA, Some("14"), Some("8")),
            ],
            expected_decision: Decision::NoBuy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Miss, Effect::Veto),
                (EBITDA, DriverVerdict::Beat, Effect::None),
            ],
        },
        DecisionCase {
            name: "a strong quarter with the guidance withdrawn",
            metrics: vec![withdrawn(), metric(EBITDA, Some("14"), Some("8"))],
            expected_decision: Decision::NoBuy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Missing, Effect::Veto),
                (EBITDA, DriverVerdict::Beat, Effect::None),
            ],
        },
        DecisionCase {
            name: "a strong quarter with the guidance missing",
            metrics: vec![metric(EBITDA, Some("14"), Some("8"))],
            expected_decision: Decision::Buy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Missing, Effect::None),
                (EBITDA, DriverVerdict::Beat, Effect::SupportsBuy),
            ],
        },
        DecisionCase {
            name: "a strong quarter with the guidance cut within the band",
            metrics: vec![
                metric(GUIDANCE, Some("587"), None),
                metric(EBITDA, Some("14"), Some("8")),
            ],
            expected_decision: Decision::Buy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Inline, Effect::None),
                (EBITDA, DriverVerdict::Beat, Effect::SupportsBuy),
            ],
        },
        DecisionCase {
            name: "the guidance raised with the quarter in line",
            metrics: vec![
                metric(GUIDANCE, Some("620"), None),
                metric(EBITDA, Some("10.2"), Some("8")),
            ],
            expected_decision: Decision::Buy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Beat, Effect::SupportsBuy),
                (EBITDA, DriverVerdict::Inline, Effect::None),
            ],
        },
        DecisionCase {
            name: "the guidance unchanged with a weak quarter",
            metrics: vec![
                metric(GUIDANCE, Some("590"), None),
                metric(EBITDA, Some("6"), Some("8")),
            ],
            expected_decision: Decision::NoBuy,
            expected_drivers: vec![
                (GUIDANCE, DriverVerdict::Inline, Effect::None),
                (EBITDA, DriverVerdict::Miss, Effect::SupportsNoBuy),
            ],
        },
        DecisionCase {
            name: "every metric missing",
            metrics: Vec::new(),
            expected_decision: Decision::Abstain,
            expected_drivers: vec![(EBITDA, DriverVerdict::Missing, Effect::Veto)],
        },
        DecisionCase {
            name: "a metric without a figure",
            metrics: vec![metric(EBITDA, None, Some("8"))],
            expected_decision: Decision::Abstain,
            expected_drivers: vec![(EBITDA, DriverVerdict::Missing, Effect::Veto)],
        },
    ]
}

/// Missing guidance gives the decision the rule gives without the metric,
/// and never an abstain of its own.
#[test]
fn missing_guidance_changes_nothing() {
    for ebitda in ["14", "10.2", "6"] {
        let without = decide(&[metric(EBITDA, Some(ebitda), Some("8"))]);
        let unreadable = decide(&[
            metric(GUIDANCE, None, None),
            metric(EBITDA, Some(ebitda), Some("8")),
        ]);
        assert_eq!(without.decision, unreadable.decision, "{ebitda}");
        assert_ne!(unreadable.decision, Decision::Abstain, "{ebitda}");
    }
}

/// An English outlook sentence in the worked example's wording, and the
/// guidance point `find` reads from it, or `None` when it must leave it out.
const GUIDANCE_WORDING: &[(&str, Option<&str>)] = &[
    (
        "For 2025 we expect revenue in the lower part of our SEK 540–600 million range.",
        Some("555"),
    ),
    (
        "For 2025 we expect revenue of SEK 540–640 million.",
        Some("590"),
    ),
    (
        "For 2025 we expect revenue in the higher end of the SEK 540–600 million range.",
        Some("585"),
    ),
    (
        "For 2025 we expect revenue around the middle of the SEK 540–600 million range.",
        Some("570"),
    ),
    (
        "For 2025 we expect revenue in the lower part of SEK 600–540 million.",
        Some("555"),
    ),
    (
        "For 2025 we expect revenue of approximately SEK 560 million.",
        Some("560"),
    ),
    (
        "For 2025 we expect revenue of at least SEK 560 million.",
        Some("560"),
    ),
    (
        "For 2025 we expect revenue of SEK 540 to 600 million.",
        Some("570"),
    ),
    (
        "For 2025 we expect revenue to be unchanged from our earlier guidance.",
        Some("590"),
    ),
    ("For 2025 we expect revenue to grow.", None),
    (
        "For 2025 we expect revenue to decline while we maintain our cost focus.",
        None,
    ),
    (
        "For 2025 we expect revenue as before; we reiterate our guidance.",
        Some("590"),
    ),
    ("For 2025 we expect revenue of SEK 540–600 thousand.", None),
];

fn release(outlook: &str) -> String {
    format!(
        "Example AB: Interim report January–September 2025\n\n\
         EBITDA was SEK 14.2 million (8.1).\n\nOutlook\n{outlook}\n"
    )
}

#[test]
fn withdrawn_guidance_is_read_and_vetoes() {
    for outlook in [
        "Given the market situation we withdraw our outlook for 2025.",
        "For 2025 we expect revenue to fall, and we no longer expect to reach SEK 540 million.",
    ] {
        let text = release(outlook);
        let metrics = find(&Report {
            text: &text,
            lang: Lang::En,
        });
        let guidance = metrics
            .iter()
            .find(|metric| metric.key == GUIDANCE)
            .expect("a guidance metric");
        assert_eq!(guidance.current, None, "{outlook}");
        assert_eq!(guidance.unit.as_deref(), Some(WITHDRAWN), "{outlook}");
        let decided = decide(&metrics);
        assert_eq!(decided.decision, Decision::NoBuy, "{outlook}");
        assert_eq!(decided.reason, "revenue_guidance withdrawn");
    }
}

#[test]
fn guidance_wording() {
    for (outlook, point) in GUIDANCE_WORDING {
        let text = release(outlook);
        let metrics = find(&Report {
            text: &text,
            lang: Lang::En,
        });
        let found = metrics
            .iter()
            .find(|metric| metric.key == GUIDANCE)
            .and_then(|metric| metric.current.as_deref());
        assert_eq!(found, *point, "{outlook}");
    }
}

/// GOMX (test run 11): its guidance of SEK 540–640 million (590) became "the lower part
/// of our SEK 540–600 million range" (555), a change of −5.93%: a `Veto`, so
/// no buy even with EBITDA well above its expectation.
#[test]
fn a_guidance_cut_vetoes_a_buy() {
    let text =
        release("For 2025 we expect revenue in the lower part of our SEK 540–600 million range.");
    let metrics = find(&Report {
        text: &text,
        lang: Lang::En,
    });
    let decided = decide(&metrics);
    assert_eq!(decided.decision, Decision::NoBuy, "{}", decided.reason);
    let guidance = decided
        .drivers
        .iter()
        .find(|driver| driver.key == GUIDANCE)
        .expect("a guidance driver");
    assert_eq!(guidance.expected.as_deref(), Some("590"));
    assert_eq!(guidance.found.as_deref(), Some("555"));
    assert_eq!(guidance.surprise.as_deref(), Some("-5.93"));
    assert_eq!(guidance.verdict, DriverVerdict::Miss);
    assert_eq!(guidance.effect, Effect::Veto);
    assert!(decided.reason.contains(GUIDANCE), "{}", decided.reason);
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
