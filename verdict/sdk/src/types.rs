use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::{Decimal, Lang};

/// The release a kernel analyses.
#[derive(Debug, Clone, Copy)]
pub struct Report<'a> {
    /// The release text: title, blank line, MFN `content.text`.
    pub text: &'a str,
    /// The release's language.
    pub lang: Lang,
}

impl<'a> Report<'a> {
    /// The release text as bytes; byte offsets into it index the text.
    pub fn bytes(&self) -> &'a [u8] {
        self.text.as_bytes()
    }
}

/// One metric a kernel read from the release. Values are exact decimal strings
/// (`Decimal::to_string`), never rounded floats.
///
/// `find` builds metrics with `&'static str` keys (no allocation); `decide`
/// may receive them deserialised from JSON, with owned keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metric {
    /// Stable metric name, e.g. `net_sales`.
    pub key: Cow<'static, str>,
    /// This period's figure.
    #[serde(default)]
    pub current: Option<String>,
    /// The same period last year (the figure in parentheses).
    #[serde(default)]
    pub prior: Option<String>,
    /// What was expected. `find` leaves it empty; `verdict_run` fills it from
    /// the expectation of `decide`'s driver for this key.
    #[serde(default)]
    pub expected: Option<String>,
    /// The unit after the current figure, e.g. `MSEK`, `million`, `%`.
    #[serde(default)]
    pub unit: Option<String>,
}

impl Metric {
    /// A metric with only its key set.
    pub fn new(key: impl Into<Cow<'static, str>>) -> Metric {
        Metric {
            key: key.into(),
            current: None,
            prior: None,
            expected: None,
            unit: None,
        }
    }
}

/// What the kernel decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Open a simulated position.
    Buy,
    /// The release is bad enough not to buy.
    NoBuy,
    /// The kernel cannot decide (missing metrics, unexpected text, mixed result).
    Abstain,
}

/// How the found value of one metric compares with what was expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverVerdict {
    /// Better than expected.
    Beat,
    /// Worse than expected.
    Miss,
    /// Within the rule's band around the expectation.
    Inline,
    /// The value, or the expectation, is not there.
    Missing,
}

/// What one metric did to the decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// It pushed the decision towards `buy`.
    SupportsBuy,
    /// It pushed the decision towards `no_buy`.
    SupportsNoBuy,
    /// It alone ruled a `buy` out, or made the kernel abstain.
    Veto,
    /// It was looked at and changed nothing.
    None,
}

/// One metric `decide` used, and what it did to the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Driver {
    /// The metric's key, as declared in `kernel.json`.
    pub key: Cow<'static, str>,
    /// What was expected, an exact decimal string.
    #[serde(default)]
    pub expected: Option<String>,
    /// What `find` read, an exact decimal string.
    #[serde(default)]
    pub found: Option<String>,
    /// `found` against `expected` as a decimal string: percentage points for a
    /// `%` unit, otherwise the relative difference in percent ([`surprise`]).
    #[serde(default)]
    pub surprise: Option<String>,
    /// Beat, miss, inline or missing.
    pub verdict: DriverVerdict,
    /// What it did to the decision.
    pub effect: Effect,
}

impl Driver {
    /// A driver whose value or expectation is missing; its effect is
    /// [`Effect::Veto`] when the rule abstains or refuses for lack of it.
    pub fn missing(
        key: impl Into<Cow<'static, str>>,
        expected: Option<Decimal>,
        effect: Effect,
    ) -> Driver {
        Driver {
            key: key.into(),
            expected: expected.map(|value| value.to_string()),
            found: None,
            surprise: None,
            verdict: DriverVerdict::Missing,
            effect,
        }
    }

    /// Compares `found` with `expected`: [`DriverVerdict::Inline`] when the
    /// [`surprise`] is within `band` either way, otherwise beat or miss,
    /// where a positive surprise is a beat when `higher_is_better`. Missing
    /// when either value is, or when a relative surprise has a zero
    /// expectation. The effect starts as [`Effect::None`]; set it with
    /// [`Driver::with_effect`].
    pub fn compare(
        key: impl Into<Cow<'static, str>>,
        expected: Option<Decimal>,
        found: Option<Decimal>,
        unit: &str,
        band: Decimal,
        higher_is_better: bool,
    ) -> Driver {
        let key = key.into();
        let (Some(want), Some(got)) = (expected, found) else {
            let mut driver = Driver::missing(key, expected, Effect::None);
            driver.found = found.map(|value| value.to_string());
            return driver;
        };
        let Some(difference) = surprise(want, got, unit) else {
            return Driver {
                key,
                expected: Some(want.to_string()),
                found: Some(got.to_string()),
                surprise: None,
                verdict: DriverVerdict::Missing,
                effect: Effect::None,
            };
        };
        let verdict = if difference.abs() <= band.abs() {
            DriverVerdict::Inline
        } else if (difference > Decimal::ZERO) == higher_is_better {
            DriverVerdict::Beat
        } else {
            DriverVerdict::Miss
        };
        Driver {
            key,
            expected: Some(want.to_string()),
            found: Some(got.to_string()),
            surprise: Some(difference.to_string()),
            verdict,
            effect: Effect::None,
        }
    }

    /// The same driver with `effect`.
    pub fn with_effect(mut self, effect: Effect) -> Driver {
        self.effect = effect;
        self
    }
}

/// `found` against `expected`, rounded to two decimals: percentage points
/// (`found - expected`) when `unit` is `%`, otherwise the relative difference
/// in percent (`(found - expected) / |expected| * 100`). `None` for a relative
/// difference from a zero expectation.
pub fn surprise(expected: Decimal, found: Decimal, unit: &str) -> Option<Decimal> {
    let difference = found.checked_sub(expected)?;
    let value = if unit.trim() == "%" {
        difference
    } else if expected.is_zero() {
        return None;
    } else {
        difference
            .checked_mul(Decimal::ONE_HUNDRED)?
            .checked_div(expected.abs())?
    };
    Some(
        value
            .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
            .normalize(),
    )
}

/// True when `reason` names `key` as a whole word: the characters next to a
/// match are not letters, digits or `_`, so `ebit` is not named by
/// `group_ebit fell`. The harness and the analyst's acceptance check both use
/// it.
pub fn names_key(reason: &str, key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    reason.match_indices(key).any(|(at, _)| {
        let before = reason.get(..at).and_then(|text| text.chars().next_back());
        let after = reason
            .get(at + key.len()..)
            .and_then(|text| text.chars().next());
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// What `decide` returns: the decision, why, and the metrics that drove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decided {
    /// The decision.
    pub decision: Decision,
    /// Why, in one short sentence that names the key of at least one driver.
    pub reason: String,
    /// One per metric the rule used, with what was expected, what was found
    /// and what it did to the decision; `verdict_run` copies each `expected`
    /// into the matching metric.
    #[serde(default)]
    pub drivers: Vec<Driver>,
}

impl Decided {
    /// A decision with its drivers.
    pub fn new(decision: Decision, reason: impl Into<String>, drivers: Vec<Driver>) -> Decided {
        Decided {
            decision,
            reason: reason.into(),
            drivers,
        }
    }

    /// An [`Decision::Abstain`] with the drivers that made the rule abstain.
    pub fn abstain(reason: impl Into<String>, drivers: Vec<Driver>) -> Decided {
        Decided::new(Decision::Abstain, reason, drivers)
    }
}

/// A kernel's answer for one release: what `verdict_run` returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    /// The decision.
    pub decision: Decision,
    /// Why, in one short sentence.
    pub reason: String,
    /// Every metric the kernel found.
    pub metrics: Vec<Metric>,
    /// The metrics that drove the decision.
    pub drivers: Vec<Driver>,
}

impl Verdict {
    /// An [`Decision::Abstain`] verdict with no metrics and no drivers.
    pub fn abstain(reason: impl Into<String>) -> Verdict {
        Verdict {
            decision: Decision::Abstain,
            reason: reason.into(),
            metrics: Vec::new(),
            drivers: Vec::new(),
        }
    }

    /// The verdict of `find`'s metrics and `decide`'s answer: each metric gets
    /// the expected value of the driver with its key.
    pub fn of(mut metrics: Vec<Metric>, decided: Decided) -> Verdict {
        for driver in &decided.drivers {
            let Some(expected) = &driver.expected else {
                continue;
            };
            if let Some(metric) = metrics.iter_mut().find(|m| m.key == driver.key) {
                metric.expected = Some(expected.clone());
            }
        }
        Verdict {
            decision: decided.decision,
            reason: decided.reason,
            metrics,
            drivers: decided.drivers,
        }
    }
}

/// The half of a kernel that reads the release: metrics only, no decision.
pub type Find = fn(&Report) -> Vec<Metric>;

/// The half of a kernel that decides from the metrics alone; it never sees the
/// release text.
pub type Decide = fn(&[Metric]) -> Decided;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_is_snake_case() {
        let json = serde_json::to_string(&[Decision::Buy, Decision::NoBuy, Decision::Abstain])
            .expect("serializing an enum cannot fail");
        assert_eq!(json, r#"["buy","no_buy","abstain"]"#);
    }

    #[test]
    fn report_bytes() {
        let report = Report {
            text: "abc",
            lang: Lang::En,
        };
        assert_eq!(report.bytes(), b"abc");
    }

    fn dec(text: &str) -> Decimal {
        text.parse().expect("a decimal")
    }

    #[test]
    fn a_verdict_takes_the_expected_values_of_the_drivers() {
        let mut sales = Metric::new("sales");
        sales.current = Some("5".into());
        let verdict = Verdict::of(
            vec![sales, Metric::new("ebit")],
            Decided::new(
                Decision::Buy,
                "sales beat",
                vec![
                    Driver::compare(
                        "sales",
                        Some(dec("4")),
                        Some(dec("5")),
                        "MSEK",
                        dec("2"),
                        true,
                    )
                    .with_effect(Effect::SupportsBuy),
                    Driver::missing("unknown", Some(dec("1")), Effect::None),
                ],
            ),
        );
        assert_eq!(verdict.metrics[0].expected.as_deref(), Some("4"));
        assert_eq!(verdict.metrics[1].expected, None);
        assert_eq!(verdict.decision, Decision::Buy);
        assert_eq!(verdict.drivers.len(), 2);
        assert_eq!(verdict.drivers[0].surprise.as_deref(), Some("25"));
        assert_eq!(verdict.drivers[0].verdict, DriverVerdict::Beat);
    }

    #[test]
    fn surprise_is_points_for_percent_and_relative_otherwise() {
        assert_eq!(surprise(dec("12.5"), dec("14.0"), "%"), Some(dec("1.5")));
        assert_eq!(surprise(dec("200"), dec("190"), "MSEK"), Some(dec("-5")));
        assert_eq!(surprise(dec("-10"), dec("-5"), "MSEK"), Some(dec("50")));
        assert_eq!(surprise(dec("3"), dec("4"), "MSEK"), Some(dec("33.33")));
        assert_eq!(surprise(dec("0"), dec("4"), "MSEK"), None);
        assert_eq!(surprise(dec("0"), dec("4"), " % "), Some(dec("4")));
    }

    #[test]
    fn compare_gives_beat_miss_inline_and_missing() {
        let band = dec("2");
        let at = |found: &str, higher: bool| {
            Driver::compare(
                "k",
                Some(dec("100")),
                Some(dec(found)),
                "MEUR",
                band,
                higher,
            )
            .verdict
        };
        assert_eq!(at("105", true), DriverVerdict::Beat);
        assert_eq!(at("95", true), DriverVerdict::Miss);
        assert_eq!(at("95", false), DriverVerdict::Beat);
        assert_eq!(at("102", true), DriverVerdict::Inline);
        assert_eq!(at("98", true), DriverVerdict::Inline);
        let missing = Driver::compare("k", Some(dec("100")), None, "MEUR", band, true);
        assert_eq!(missing.verdict, DriverVerdict::Missing);
        assert_eq!(missing.expected.as_deref(), Some("100"));
        assert_eq!(missing.surprise, None);
        let zero = Driver::compare("k", Some(dec("0")), Some(dec("1")), "MEUR", band, true);
        assert_eq!(zero.verdict, DriverVerdict::Missing);
        assert_eq!(zero.found.as_deref(), Some("1"));
    }

    #[test]
    fn a_key_is_named_only_as_a_whole_word() {
        assert!(names_key("ebit fell", "ebit"));
        assert!(names_key("group_ebit fell, ebit too", "ebit"));
        assert!(names_key("missed on ebit.", "ebit"));
        assert!(names_key("(eps) beat", "eps"));
        assert!(!names_key("group_ebit fell", "ebit"));
        assert!(!names_key("steps rose", "eps"));
        assert!(!names_key("ebit2 fell", "ebit"));
        assert!(!names_key("anything", ""));
    }

    #[test]
    fn drivers_serialise_in_snake_case() {
        let driver = Driver::compare(
            "margin",
            Some(dec("10")),
            Some(dec("8.5")),
            "%",
            dec("0.5"),
            true,
        )
        .with_effect(Effect::SupportsNoBuy);
        assert_eq!(
            serde_json::to_string(&driver).expect("json"),
            r#"{"key":"margin","expected":"10","found":"8.5","surprise":"-1.5","verdict":"miss","effect":"supports_no_buy"}"#
        );
        let veto = Driver::missing("cash", None, Effect::Veto);
        assert_eq!(
            serde_json::to_string(&veto).expect("json"),
            r#"{"key":"cash","expected":null,"found":null,"surprise":null,"verdict":"missing","effect":"veto"}"#
        );
    }

    #[test]
    fn metrics_read_from_json_with_missing_fields() {
        let metrics: Vec<Metric> =
            serde_json::from_str(r#"[{"key":"a","current":"1.5"},{"key":"b","prior":null}]"#)
                .expect("valid");
        assert_eq!(metrics[0].key, "a");
        assert_eq!(metrics[0].current.as_deref(), Some("1.5"));
        assert_eq!(metrics[1].current, None);
    }
}
