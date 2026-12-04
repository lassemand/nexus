use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::Lang;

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
    /// what `decide` compared against.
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

/// The value `decide` compared one metric against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expected {
    /// The metric's key.
    pub key: Cow<'static, str>,
    /// The expected value, an exact decimal string.
    pub value: String,
}

/// What `decide` returns: the decision, why, and what it compared against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decided {
    /// The decision.
    pub decision: Decision,
    /// Why, in one short sentence.
    pub reason: String,
    /// The expected value per key the rule compared against; `verdict_run`
    /// copies each into the matching metric's `expected`.
    #[serde(default)]
    pub expected: Vec<Expected>,
}

impl Decided {
    /// An [`Decision::Abstain`] with no expectations.
    pub fn abstain(reason: impl Into<String>) -> Decided {
        Decided {
            decision: Decision::Abstain,
            reason: reason.into(),
            expected: Vec::new(),
        }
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
}

impl Verdict {
    /// An [`Decision::Abstain`] verdict with no metrics.
    pub fn abstain(reason: impl Into<String>) -> Verdict {
        Verdict {
            decision: Decision::Abstain,
            reason: reason.into(),
            metrics: Vec::new(),
        }
    }

    /// The verdict of `find`'s metrics and `decide`'s answer: each metric gets
    /// the expected value `decide` reported for its key.
    pub fn of(mut metrics: Vec<Metric>, decided: Decided) -> Verdict {
        for expected in decided.expected {
            if let Some(metric) = metrics.iter_mut().find(|m| m.key == expected.key) {
                metric.expected = Some(expected.value);
            }
        }
        Verdict {
            decision: decided.decision,
            reason: decided.reason,
            metrics,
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

    #[test]
    fn a_verdict_takes_the_expected_values_of_decide() {
        let mut sales = Metric::new("sales");
        sales.current = Some("5".into());
        let verdict = Verdict::of(
            vec![sales, Metric::new("ebit")],
            Decided {
                decision: Decision::Buy,
                reason: "up".into(),
                expected: vec![
                    Expected {
                        key: "sales".into(),
                        value: "4".into(),
                    },
                    Expected {
                        key: "unknown".into(),
                        value: "1".into(),
                    },
                ],
            },
        );
        assert_eq!(verdict.metrics[0].expected.as_deref(), Some("4"));
        assert_eq!(verdict.metrics[1].expected, None);
        assert_eq!(verdict.decision, Decision::Buy);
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
