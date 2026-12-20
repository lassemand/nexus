//! Kernel for one company's report. Rules: `infra/agents/analyst.md`.
//!
//! Two halves:
//!
//! * `find` reads the metrics from the release. Write the lookup for this
//!   company's layout, using the cheapest rung of the guide's lookup ladder
//!   that its previous reports prove stable. Verify what the lookup found,
//!   fall back to a broader lookup you also wrote, and leave out a metric you
//!   could not verify.
//! * `decide` applies your written decision rule to those metrics only; it
//!   never sees the text. A metric it needs that is missing means `Abstain`.
//!   It returns one [`Driver`] per metric it used (`Driver::compare` against
//!   the expectation, the same value as `expected.value` in `kernel.json`,
//!   then `with_effect`), and a reason that names a driver's key.

use verdict_sdk::{export_kernel, Decided, Driver, Effect, Metric, Report};

/// Metric keys this kernel returns; the same keys as `metrics` in `kernel.json`.
pub const KEYS: [&str; 2] = ["net_sales", "ebit"];

/// Reads the metrics from the release.
pub fn find(_report: &Report) -> Vec<Metric> {
    Vec::new()
}

/// Decides from the metrics alone, and says which metrics drove it.
pub fn decide(_metrics: &[Metric]) -> Decided {
    Decided::abstain(
        "net_sales: kernel not written",
        vec![Driver::missing(KEYS[0], None, Effect::Veto)],
    )
}

export_kernel!(crate::find, crate::decide);
