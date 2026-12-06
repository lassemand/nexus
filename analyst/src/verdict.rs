use serde::{Deserialize, Serialize};
use verdict_sdk::{Decision, DriverVerdict, Effect};

/// One metric in a kernel's verdict, as the analyst reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelMetric {
    /// The metric's name.
    pub key: String,
    /// This period's figure, as an exact decimal string.
    pub current: Option<String>,
    /// The prior period's figure.
    pub prior: Option<String>,
    /// What was expected, if the kernel knows.
    pub expected: Option<String>,
    /// The unit after the figure.
    pub unit: Option<String>,
}

/// A kernel's answer, parsed from its JSON output. Same shape as
/// `verdict_sdk::Verdict`, with the keys as owned strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelVerdict {
    /// The decision.
    pub decision: Decision,
    /// Why, in one short sentence.
    pub reason: String,
    /// Every metric the kernel found.
    pub metrics: Vec<KernelMetric>,
    /// The metrics that drove the decision; empty for a kernel built before
    /// drivers existed.
    #[serde(default)]
    pub drivers: Vec<KernelDriver>,
}

/// One metric `decide` used and what it did to the decision. Same shape as
/// `verdict_sdk::Driver`, stored in `decisions.drivers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelDriver {
    /// The metric's key.
    pub key: String,
    /// What was expected, a decimal string.
    #[serde(default)]
    pub expected: Option<String>,
    /// What `find` read, a decimal string.
    #[serde(default)]
    pub found: Option<String>,
    /// `found` against `expected`: percentage points for `%`, else relative %.
    #[serde(default)]
    pub surprise: Option<String>,
    /// Beat, miss, inline or missing.
    pub verdict: DriverVerdict,
    /// What it did to the decision.
    pub effect: Effect,
}

/// What `verdict_find` returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelFound {
    /// Every metric `find` read.
    pub metrics: Vec<KernelMetric>,
}

/// What `verdict_decide` returns. Same shape as `verdict_sdk::Decided`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelDecided {
    /// The decision.
    pub decision: Decision,
    /// Why, in one short sentence.
    pub reason: String,
    /// The metrics that drove the decision.
    #[serde(default)]
    pub drivers: Vec<KernelDriver>,
}
