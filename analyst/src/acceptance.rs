//! Decides whether an uploaded kernel is accepted, by checking the agent's own
//! claims in `kernel.json` against the kernel.
//!
//! * `find` must read, from each of the company's previous reports, exactly
//!   the values the agent declared, compared as decimals; it must report no
//!   key the agent did not declare, and no current value for a declared key in
//!   another company's report.
//! * `decide` must give the declared decision on each invented case.
//! * `verdict_run` must return the same metrics as `verdict_find`, so the
//!   release path runs the code that was checked.
//!
//! The validator never knows a metric name and judges no strategy: it uses no
//! historical outcome. [`validate`] is a pure function over the kernel's calls,
//! `kernel.json` and the uploaded fixtures.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verdict_sdk::{Decision, Lang};

use crate::runtime::LoadedKernel;
use crate::verdict::{KernelDecided, KernelMetric};
use crate::KernelError;

/// The fewest decision cases `kernel.json` must declare.
pub const MIN_DECISION_CASES: usize = 3;

/// A check that can reject a kernel; the label of `analyst_kernel_rejections_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// The module does not load, or a call trapped, timed out or returned bad output.
    Load,
    /// `kernel.json` declares too little.
    Declared,
    /// `find` read a wrong or missing value from an own-company fixture.
    Find,
    /// `find` reported a key `kernel.json` does not declare.
    UndeclaredKey,
    /// `find` read a current value for a declared key from another company's report.
    Foreign,
    /// `decide` gave another decision than declared.
    Decide,
    /// `verdict_run` returned other metrics than `verdict_find`.
    Consistency,
}

impl Check {
    /// Every check, in the order they run.
    pub const ALL: [Check; 7] = [
        Check::Load,
        Check::Declared,
        Check::Find,
        Check::UndeclaredKey,
        Check::Foreign,
        Check::Decide,
        Check::Consistency,
    ];

    /// The label used in metrics and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Check::Load => "load",
            Check::Declared => "declared",
            Check::Find => "find",
            Check::UndeclaredKey => "undeclared_key",
            Check::Foreign => "foreign",
            Check::Decide => "decide",
            Check::Consistency => "consistency",
        }
    }
}

/// One failed check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// Which check failed.
    pub check: Check,
    /// The fixture (`lang:news_id`, `foreign:lang:news_id`) or case (`case N`)
    /// it failed on; empty for `kernel.json` as a whole.
    pub subject: String,
    /// The metric key, when the failure is about one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// What was expected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// What the kernel gave.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub got: Option<String>,
    /// What went wrong, in words.
    pub detail: String,
}

impl Failure {
    fn new(check: Check, subject: impl Into<String>, detail: impl Into<String>) -> Failure {
        Failure {
            check,
            subject: subject.into(),
            key: None,
            expected: None,
            got: None,
            detail: detail.into(),
        }
    }

    fn key(mut self, key: &str) -> Failure {
        self.key = Some(key.to_owned());
        self
    }

    fn values(mut self, expected: Option<&str>, got: Option<&str>) -> Failure {
        self.expected = Some(shown(expected));
        self.got = Some(shown(got));
        self
    }
}

fn shown(value: Option<&str>) -> String {
    value.map_or_else(|| "null".to_owned(), str::to_owned)
}

/// The validator's result: every failed check, and how many each check ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validation {
    /// Every failed check; empty means accepted.
    pub failures: Vec<Failure>,
    /// How many comparisons each check made, by check label.
    pub ran: std::collections::BTreeMap<String, u32>,
}

impl Validation {
    /// True when no check failed.
    pub fn accepted(&self) -> bool {
        self.failures.is_empty()
    }

    /// The distinct checks that failed, in order.
    pub fn failed_checks(&self) -> Vec<Check> {
        self.failures
            .iter()
            .map(|failure| failure.check)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// A rejection for a module that could not be loaded.
    pub fn load_failed(detail: impl Into<String>) -> Validation {
        Validation {
            failures: vec![Failure::new(Check::Load, "", detail)],
            ran: std::collections::BTreeMap::new(),
        }
    }

    /// One line per failure, for `rejection_reason` and `finish_run`.
    pub fn summary(&self) -> String {
        let mut text = String::new();
        for failure in &self.failures {
            let _ = write!(text, "{}", failure.check.as_str());
            if !failure.subject.is_empty() {
                let _ = write!(text, " [{}]", failure.subject);
            }
            if let Some(key) = &failure.key {
                let _ = write!(text, " {key}");
            }
            let _ = write!(text, ": {}", failure.detail);
            if let (Some(expected), Some(got)) = (&failure.expected, &failure.got) {
                let _ = write!(text, " (expected {expected}, got {got})");
            }
            text.push('\n');
        }
        text.trim_end().to_owned()
    }

    fn fail(&mut self, failure: Failure) {
        self.failures.push(failure);
    }

    fn count(&mut self, check: Check) {
        *self.ran.entry(check.as_str().to_owned()).or_default() += 1;
    }
}

/// A fixture as uploaded: one release text, in the form the release path sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedFixture {
    /// MFN's news id.
    pub news_id: String,
    /// The release's language tag.
    pub lang: String,
    /// Another company's report.
    pub foreign: bool,
    /// The title, a blank line, then `content.text`.
    pub text: String,
}

impl UploadedFixture {
    fn subject(&self) -> String {
        if self.foreign {
            format!("foreign:{}:{}", self.lang, self.news_id)
        } else {
            format!("{}:{}", self.lang, self.news_id)
        }
    }
}

/// The calls the validator makes on a kernel. [`LoadedKernel`] is the real
/// one; tests use fakes.
pub trait KernelCalls {
    /// `verdict_find` on a release text.
    fn find(&self, text: &str, lang: Lang) -> Result<Vec<KernelMetric>, KernelError>;
    /// `verdict_decide` on a JSON metrics array.
    fn decide(&self, metrics_json: &[u8]) -> Result<KernelDecided, KernelError>;
    /// `verdict_run` on a release text; only its metrics are compared.
    fn run(&self, text: &str, lang: Lang) -> Result<Vec<KernelMetric>, KernelError>;
}

impl KernelCalls for LoadedKernel {
    fn find(&self, text: &str, lang: Lang) -> Result<Vec<KernelMetric>, KernelError> {
        LoadedKernel::find(self, text.as_bytes(), lang).map(|(metrics, _)| metrics)
    }

    fn decide(&self, metrics_json: &[u8]) -> Result<KernelDecided, KernelError> {
        LoadedKernel::decide(self, metrics_json).map(|(decided, _)| decided)
    }

    fn run(&self, text: &str, lang: Lang) -> Result<Vec<KernelMetric>, KernelError> {
        LoadedKernel::run(self, text.as_bytes(), lang)
            .into_result()
            .map(|(verdict, _)| verdict.metrics)
    }
}

#[derive(Debug, Default, Deserialize)]
struct DeclaredMetric {
    key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ExpectedValue {
    key: Option<String>,
    #[serde(default)]
    current: Value,
    #[serde(default)]
    prior: Value,
}

#[derive(Debug, Default, Deserialize)]
struct DeclaredFixture {
    #[serde(default)]
    news_id: Value,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    foreign: bool,
    #[serde(default)]
    expected: Vec<ExpectedValue>,
}

#[derive(Debug, Deserialize)]
struct DecisionCase {
    #[serde(default)]
    metrics: Value,
    expected_decision: Option<Decision>,
}

#[derive(Debug, Default, Deserialize)]
struct Declared {
    #[serde(default)]
    metrics: Vec<DeclaredMetric>,
    #[serde(default)]
    fixtures: Vec<DeclaredFixture>,
    #[serde(default)]
    decision_cases: Vec<Value>,
}

/// An expected `current` or `prior`: a decimal string, or `null` for absent.
/// A JSON number is refused: without `arbitrary_precision` it has already
/// gone through `f64`.
fn expected_value(value: &Value) -> Result<Option<String>, ()> {
    match value {
        Value::String(text) => Ok(Some(text.clone())),
        Value::Null => Ok(None),
        _ => Err(()),
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Equal as decimals (`1234.50` equals `1234.5`, parsed with `rust_decimal`,
/// never `f64`), or as text when either side is not a decimal.
pub fn same_decimal(expected: Option<&str>, got: Option<&str>) -> bool {
    match (expected, got) {
        (None, None) => true,
        (Some(a), Some(b)) => match (Decimal::from_str(a.trim()), Decimal::from_str(b.trim())) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        },
        _ => false,
    }
}

fn call_failed(subject: &str, call: &str, error: &KernelError) -> Failure {
    Failure::new(Check::Load, subject, format!("{call} failed: {error}"))
}

fn same_metrics(a: &[KernelMetric], b: &[KernelMetric]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.key == b.key && a.current == b.current && a.prior == b.prior && a.unit == b.unit
        })
}

fn brief(metrics: &[KernelMetric]) -> String {
    metrics
        .iter()
        .map(|m| {
            format!(
                "{}={}/{}",
                m.key,
                shown(m.current.as_deref()),
                shown(m.prior.as_deref())
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Checks a loaded kernel against `kernel.json` and the uploaded fixtures, and
/// lists every failure. Nothing here knows a metric name.
pub fn validate(
    kernel: &dyn KernelCalls,
    kernel_json: &Value,
    fixtures: &[UploadedFixture],
) -> Validation {
    let mut result = Validation::default();
    let declared: Declared = match serde_json::from_value(kernel_json.clone()) {
        Ok(declared) => declared,
        Err(error) => {
            result.fail(Failure::new(
                Check::Declared,
                "",
                format!("kernel.json does not follow the schema: {error}"),
            ));
            Declared::default()
        }
    };
    let keys: BTreeSet<String> = declared
        .metrics
        .iter()
        .filter_map(|metric| metric.key.clone())
        .collect();

    check_declared(&declared, &keys, &mut result);
    check_find(kernel, &declared, &keys, fixtures, &mut result);
    check_foreign(kernel, &keys, fixtures, &mut result);
    check_decide(kernel, &declared, &mut result);
    check_consistency(kernel, fixtures, &mut result);
    result
}

fn check_declared(declared: &Declared, keys: &BTreeSet<String>, result: &mut Validation) {
    result.count(Check::Declared);
    if keys.is_empty() {
        result.fail(Failure::new(
            Check::Declared,
            "",
            "kernel.json declares no metric",
        ));
    }
    let own_with_values = declared
        .fixtures
        .iter()
        .filter(|fixture| !fixture.foreign && !fixture.expected.is_empty())
        .count();
    if own_with_values == 0 {
        result.fail(Failure::new(
            Check::Declared,
            "",
            "kernel.json declares no own-company fixture with an expected value",
        ));
    }
    let cases: Vec<Option<Decision>> = declared
        .decision_cases
        .iter()
        .map(|case| {
            serde_json::from_value::<DecisionCase>(case.clone())
                .ok()
                .and_then(|case| case.expected_decision)
        })
        .collect();
    if cases.len() < MIN_DECISION_CASES {
        result.fail(Failure::new(
            Check::Declared,
            "",
            format!(
                "kernel.json declares {} decision cases, at least {MIN_DECISION_CASES} are required",
                cases.len()
            ),
        ));
    }
    for (decision, name) in [
        (Decision::Buy, "buy"),
        (Decision::NoBuy, "no_buy"),
        (Decision::Abstain, "abstain"),
    ] {
        if !cases.contains(&Some(decision)) {
            result.fail(Failure::new(
                Check::Declared,
                "",
                format!("no decision case expects {name}"),
            ));
        }
    }
}

fn find_on(
    kernel: &dyn KernelCalls,
    fixture: &UploadedFixture,
    result: &mut Validation,
) -> Option<Vec<KernelMetric>> {
    match kernel.find(&fixture.text, Lang::from_tag(&fixture.lang)) {
        Ok(metrics) => Some(metrics),
        Err(error) => {
            result.fail(call_failed(&fixture.subject(), "verdict_find", &error));
            None
        }
    }
}

fn check_undeclared(
    subject: &str,
    metrics: &[KernelMetric],
    keys: &BTreeSet<String>,
    result: &mut Validation,
) {
    result.count(Check::UndeclaredKey);
    let mut reported = BTreeSet::new();
    for metric in metrics {
        if !keys.contains(&metric.key) && reported.insert(metric.key.clone()) {
            result.fail(
                Failure::new(
                    Check::UndeclaredKey,
                    subject,
                    "find reported a key kernel.json does not declare",
                )
                .key(&metric.key)
                .values(None, metric.current.as_deref()),
            );
        }
    }
}

fn check_find(
    kernel: &dyn KernelCalls,
    declared: &Declared,
    keys: &BTreeSet<String>,
    fixtures: &[UploadedFixture],
    result: &mut Validation,
) {
    for fixture in declared.fixtures.iter().filter(|fixture| !fixture.foreign) {
        let news_id = text_of(&fixture.news_id).unwrap_or_default();
        let lang = fixture.lang.clone().unwrap_or_default();
        let subject = format!("{lang}:{news_id}");
        let Some(uploaded) = fixtures
            .iter()
            .find(|f| !f.foreign && f.news_id == news_id && f.lang == lang)
        else {
            result.fail(Failure::new(
                Check::Declared,
                &subject,
                "kernel.json declares a fixture that was not uploaded",
            ));
            continue;
        };
        let Some(metrics) = find_on(kernel, uploaded, result) else {
            continue;
        };
        check_undeclared(&subject, &metrics, keys, result);
        for expected in &fixture.expected {
            let Some(key) = expected.key.as_deref() else {
                result.fail(Failure::new(
                    Check::Declared,
                    &subject,
                    "an expected value has no key",
                ));
                continue;
            };
            let (Ok(want_current), Ok(want_prior)) = (
                expected_value(&expected.current),
                expected_value(&expected.prior),
            ) else {
                result.fail(
                    Failure::new(
                        Check::Declared,
                        &subject,
                        "expected current and prior must be decimal strings or null",
                    )
                    .key(key),
                );
                continue;
            };
            result.count(Check::Find);
            let Some(found) = metrics.iter().find(|metric| metric.key == key) else {
                result.fail(
                    Failure::new(Check::Find, &subject, "find did not report the metric")
                        .key(key)
                        .values(want_current.as_deref(), None),
                );
                continue;
            };
            for (field, want, got) in [
                ("current", &want_current, &found.current),
                ("prior", &want_prior, &found.prior),
            ] {
                if !same_decimal(want.as_deref(), got.as_deref()) {
                    result.fail(
                        Failure::new(Check::Find, &subject, format!("wrong {field} value"))
                            .key(key)
                            .values(want.as_deref(), got.as_deref()),
                    );
                }
            }
        }
    }
}

fn check_foreign(
    kernel: &dyn KernelCalls,
    keys: &BTreeSet<String>,
    fixtures: &[UploadedFixture],
    result: &mut Validation,
) {
    for fixture in fixtures.iter().filter(|fixture| fixture.foreign) {
        let subject = fixture.subject();
        let Some(metrics) = find_on(kernel, fixture, result) else {
            continue;
        };
        check_undeclared(&subject, &metrics, keys, result);
        result.count(Check::Foreign);
        for metric in metrics.iter().filter(|metric| keys.contains(&metric.key)) {
            if let Some(current) = &metric.current {
                result.fail(
                    Failure::new(
                        Check::Foreign,
                        &subject,
                        "find read a current value from another company's report",
                    )
                    .key(&metric.key)
                    .values(None, Some(current)),
                );
            }
        }
    }
}

fn check_decide(kernel: &dyn KernelCalls, declared: &Declared, result: &mut Validation) {
    for (index, case) in declared.decision_cases.iter().enumerate() {
        let subject = format!("case {}", index + 1);
        let case = match serde_json::from_value::<DecisionCase>(case.clone()) {
            Ok(case) => case,
            Err(error) => {
                result.fail(Failure::new(
                    Check::Declared,
                    &subject,
                    format!("the decision case does not follow the schema: {error}"),
                ));
                continue;
            }
        };
        let Some(expected) = case.expected_decision else {
            result.fail(Failure::new(
                Check::Declared,
                &subject,
                "the decision case has no expected_decision",
            ));
            continue;
        };
        let metrics = match &case.metrics {
            Value::Array(_) => case.metrics.clone(),
            Value::Null => Value::Array(Vec::new()),
            _ => {
                result.fail(Failure::new(
                    Check::Declared,
                    &subject,
                    "the decision case's metrics are not an array",
                ));
                continue;
            }
        };
        let Ok(json) = serde_json::to_vec(&metrics) else {
            continue;
        };
        result.count(Check::Decide);
        match kernel.decide(&json) {
            Ok(decided) if decided.decision == expected => {}
            Ok(decided) => result.fail(
                Failure::new(
                    Check::Decide,
                    &subject,
                    format!(
                        "decide gave another decision than declared ({})",
                        decided.reason
                    ),
                )
                .values(
                    Some(decision_name(expected)),
                    Some(decision_name(decided.decision)),
                ),
            ),
            Err(error) => result.fail(call_failed(&subject, "verdict_decide", &error)),
        }
    }
}

fn decision_name(decision: Decision) -> &'static str {
    match decision {
        Decision::Buy => "buy",
        Decision::NoBuy => "no_buy",
        Decision::Abstain => "abstain",
    }
}

fn check_consistency(
    kernel: &dyn KernelCalls,
    fixtures: &[UploadedFixture],
    result: &mut Validation,
) {
    for fixture in fixtures.iter().filter(|fixture| !fixture.foreign) {
        let subject = fixture.subject();
        let lang = Lang::from_tag(&fixture.lang);
        let found = match kernel.find(&fixture.text, lang) {
            Ok(found) => found,
            Err(_) => continue,
        };
        result.count(Check::Consistency);
        match kernel.run(&fixture.text, lang) {
            Ok(ran) if same_metrics(&found, &ran) => {}
            Ok(ran) => result.fail(
                Failure::new(
                    Check::Consistency,
                    &subject,
                    "verdict_run returned other metrics than verdict_find",
                )
                .values(Some(&brief(&found)), Some(&brief(&ran))),
            ),
            Err(error) => result.fail(call_failed(&subject, "verdict_run", &error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;

    fn metric(key: &str, current: Option<&str>, prior: Option<&str>) -> KernelMetric {
        KernelMetric {
            key: key.to_owned(),
            current: current.map(str::to_owned),
            prior: prior.map(str::to_owned),
            expected: None,
            unit: None,
        }
    }

    #[derive(Default)]
    struct Fake {
        found: HashMap<String, Result<Vec<KernelMetric>, KernelError>>,
        ran: HashMap<String, Vec<KernelMetric>>,
        decisions: Vec<(String, Decision)>,
        decide_error: Option<KernelError>,
    }

    impl KernelCalls for Fake {
        fn find(&self, text: &str, _lang: Lang) -> Result<Vec<KernelMetric>, KernelError> {
            self.found
                .get(text)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        fn decide(&self, metrics_json: &[u8]) -> Result<KernelDecided, KernelError> {
            if let Some(error) = &self.decide_error {
                return Err(error.clone());
            }
            let text = String::from_utf8_lossy(metrics_json);
            let decision = self
                .decisions
                .iter()
                .find(|(needle, _)| text.contains(needle.as_str()))
                .map_or(Decision::Abstain, |(_, decision)| *decision);
            Ok(KernelDecided {
                decision,
                reason: "fake".into(),
                expected: Vec::new(),
            })
        }

        fn run(&self, text: &str, lang: Lang) -> Result<Vec<KernelMetric>, KernelError> {
            match self.ran.get(text) {
                Some(metrics) => Ok(metrics.clone()),
                None => self.find(text, lang),
            }
        }
    }

    fn own(news_id: &str, text: &str) -> UploadedFixture {
        UploadedFixture {
            news_id: news_id.into(),
            lang: "en".into(),
            foreign: false,
            text: text.into(),
        }
    }

    fn foreign(text: &str) -> UploadedFixture {
        UploadedFixture {
            news_id: "other-1".into(),
            lang: "en".into(),
            foreign: true,
            text: text.into(),
        }
    }

    fn kernel_json(expected: Value) -> Value {
        json!({
            "metrics": [{"key": "sales"}, {"key": "ebit"}],
            "fixtures": [
                {"news_id": "n1", "lang": "en", "foreign": false, "expected": expected},
                {"news_id": "other-1", "lang": "en", "foreign": true, "expected": []}
            ],
            "decision_cases": [
                {"metrics": [{"key": "sales", "current": "UP"}], "expected_decision": "buy", "why": "up"},
                {"metrics": [{"key": "sales", "current": "DOWN"}], "expected_decision": "no_buy", "why": "down"},
                {"metrics": [], "expected_decision": "abstain", "why": "missing"}
            ]
        })
    }

    fn good() -> Fake {
        let mut fake = Fake::default();
        fake.found.insert(
            "R1".into(),
            Ok(vec![
                metric("sales", Some("1234.50"), Some("1100")),
                metric("ebit", Some("-3.1"), None),
            ]),
        );
        fake.decisions = vec![
            ("UP".into(), Decision::Buy),
            ("DOWN".into(), Decision::NoBuy),
        ];
        fake
    }

    fn expected_both() -> Value {
        json!([
            {"key": "sales", "current": "1234.5", "prior": "1100.0"},
            {"key": "ebit", "current": "-3.10", "prior": null}
        ])
    }

    fn uploads() -> Vec<UploadedFixture> {
        vec![own("n1", "R1"), foreign("FOREIGN")]
    }

    fn checks(validation: &Validation) -> Vec<Check> {
        validation.failures.iter().map(|f| f.check).collect()
    }

    #[test]
    fn an_exact_match_is_accepted() {
        let validation = validate(&good(), &kernel_json(expected_both()), &uploads());
        assert!(validation.accepted(), "{}", validation.summary());
        assert_eq!(validation.ran["find"], 2);
        assert_eq!(validation.ran["decide"], 3);
        assert_eq!(validation.ran["consistency"], 1);
    }

    #[test]
    fn values_compare_as_decimals() {
        assert!(same_decimal(Some("1234.50"), Some("1234.5")));
        assert!(same_decimal(Some("-0"), Some("0.00")));
        assert!(same_decimal(None, None));
        assert!(!same_decimal(Some("1234.5"), Some("1234.51")));
        assert!(!same_decimal(Some("1"), None));
        assert!(same_decimal(Some("n/a"), Some("n/a")));
    }

    #[test]
    fn an_expected_json_number_is_refused_because_it_went_through_f64() {
        let numbers = json!([
            {"key": "sales", "current": 12345678901234567.89, "prior": "1100"},
            {"key": "ebit", "current": "-3.1", "prior": null}
        ]);
        let validation = validate(&good(), &kernel_json(numbers), &uploads());
        assert_eq!(checks(&validation), [Check::Declared]);
        assert_eq!(validation.failures[0].key.as_deref(), Some("sales"));
        assert_eq!(
            validation.failures[0].detail,
            "expected current and prior must be decimal strings or null"
        );
    }

    #[test]
    fn a_wrong_value_is_a_find_failure() {
        let expected = json!([{"key": "sales", "current": "1234.6", "prior": "1100"}]);
        let validation = validate(&good(), &kernel_json(expected), &uploads());
        assert_eq!(checks(&validation), [Check::Find]);
        let failure = &validation.failures[0];
        assert_eq!(failure.subject, "en:n1");
        assert_eq!(failure.key.as_deref(), Some("sales"));
        assert_eq!(failure.expected.as_deref(), Some("1234.6"));
        assert_eq!(failure.got.as_deref(), Some("1234.50"));
        assert!(validation
            .summary()
            .contains("find [en:n1] sales: wrong current value (expected 1234.6, got 1234.50)"));
    }

    #[test]
    fn a_missing_metric_is_a_find_failure() {
        let mut fake = good();
        fake.found.insert(
            "R1".into(),
            Ok(vec![metric("sales", Some("1234.5"), Some("1100"))]),
        );
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Find]);
        assert_eq!(validation.failures[0].key.as_deref(), Some("ebit"));
        assert_eq!(
            validation.failures[0].detail,
            "find did not report the metric"
        );
    }

    #[test]
    fn an_expected_null_means_the_field_must_be_absent() {
        let mut fake = good();
        fake.found.insert(
            "R1".into(),
            Ok(vec![
                metric("sales", Some("1234.5"), Some("1100")),
                metric("ebit", Some("-3.1"), Some("2")),
            ]),
        );
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Find]);
        let failure = &validation.failures[0];
        assert_eq!(failure.detail, "wrong prior value");
        assert_eq!(failure.expected.as_deref(), Some("null"));
        assert_eq!(failure.got.as_deref(), Some("2"));
    }

    #[test]
    fn an_undeclared_key_is_rejected() {
        let mut fake = good();
        fake.found.insert(
            "R1".into(),
            Ok(vec![
                metric("sales", Some("1234.5"), Some("1100")),
                metric("ebit", Some("-3.1"), None),
                metric("invented", Some("9"), None),
            ]),
        );
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::UndeclaredKey]);
        assert_eq!(validation.failures[0].key.as_deref(), Some("invented"));
    }

    #[test]
    fn a_value_found_in_a_foreign_report_is_rejected() {
        let mut fake = good();
        fake.found.insert(
            "FOREIGN".into(),
            Ok(vec![
                metric("sales", Some("41.2"), None),
                metric("ebit", None, Some("1")),
            ]),
        );
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Foreign]);
        assert_eq!(validation.failures[0].subject, "foreign:en:other-1");
        assert_eq!(validation.failures[0].key.as_deref(), Some("sales"));
        assert_eq!(validation.failures[0].got.as_deref(), Some("41.2"));
    }

    #[test]
    fn a_wrong_decision_case_is_rejected() {
        let mut fake = good();
        fake.decisions = vec![("UP".into(), Decision::Buy), ("DOWN".into(), Decision::Buy)];
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Decide]);
        let failure = &validation.failures[0];
        assert_eq!(failure.subject, "case 2");
        assert_eq!(failure.expected.as_deref(), Some("no_buy"));
        assert_eq!(failure.got.as_deref(), Some("buy"));
    }

    #[test]
    fn too_few_decision_cases_are_rejected() {
        let mut json = kernel_json(expected_both());
        json["decision_cases"] = json!([
            {"metrics": [{"key": "sales", "current": "UP"}], "expected_decision": "buy"},
            {"metrics": [{"key": "sales", "current": "UP"}], "expected_decision": "buy"}
        ]);
        let validation = validate(&good(), &json, &uploads());
        assert_eq!(
            checks(&validation),
            [Check::Declared, Check::Declared, Check::Declared]
        );
        let summary = validation.summary();
        assert!(
            summary.contains("2 decision cases, at least 3"),
            "{summary}"
        );
        assert!(
            summary.contains("no decision case expects no_buy"),
            "{summary}"
        );
        assert!(
            summary.contains("no decision case expects abstain"),
            "{summary}"
        );
    }

    #[test]
    fn a_run_that_differs_from_find_is_rejected() {
        let mut fake = good();
        fake.ran
            .insert("R1".into(), vec![metric("sales", Some("1"), None)]);
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Consistency]);
    }

    #[test]
    fn a_trap_or_a_timeout_rejects_the_kernel_as_load() {
        let mut fake = good();
        fake.found
            .insert("R1".into(), Err(KernelError::Trap("unreachable".into())));
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Load]);
        assert!(validation.failures[0]
            .detail
            .contains("verdict_find failed: kernel trapped"));

        let mut fake = good();
        fake.decide_error = Some(KernelError::Timeout);
        let validation = validate(&fake, &kernel_json(expected_both()), &uploads());
        assert_eq!(checks(&validation), [Check::Load, Check::Load, Check::Load]);
        assert!(validation.failures[0]
            .detail
            .contains("exceeded its deadline"));
    }

    #[test]
    fn no_declared_metrics_and_no_fixture_values_are_rejected() {
        let json = json!({"metrics": [], "fixtures": [], "decision_cases": []});
        let validation = validate(&good(), &json, &[own("n1", "R1")]);
        let summary = validation.summary();
        assert!(summary.contains("declares no metric"), "{summary}");
        assert!(summary.contains("no own-company fixture"), "{summary}");
        assert!(validation.failed_checks().contains(&Check::Declared));
        assert!(!validation.accepted());
    }

    #[test]
    fn a_declared_fixture_that_was_not_uploaded_is_rejected() {
        let validation = validate(
            &good(),
            &kernel_json(expected_both()),
            &[foreign("FOREIGN")],
        );
        assert_eq!(checks(&validation), [Check::Declared]);
        assert_eq!(validation.failures[0].subject, "en:n1");
    }

    #[test]
    fn a_kernel_json_that_is_not_an_object_is_rejected() {
        let validation = validate(&good(), &json!("nonsense"), &uploads());
        assert!(validation
            .summary()
            .starts_with("declared: kernel.json does not follow the schema"));
    }

    #[test]
    fn the_failures_serialise_as_json() {
        let validation = Validation::load_failed("bad exports");
        assert_eq!(
            serde_json::to_value(&validation.failures).expect("json"),
            json!([{"check": "load", "subject": "", "detail": "bad exports"}])
        );
    }
}
