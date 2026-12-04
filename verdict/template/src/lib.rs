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

use verdict_sdk::{export_kernel, Decided, Metric, Report};

/// Metric keys this kernel returns; the same keys as `metrics` in `kernel.json`.
pub const KEYS: [&str; 2] = ["net_sales", "ebit"];

/// Reads the metrics from the release.
pub fn find(_report: &Report) -> Vec<Metric> {
    Vec::new()
}

/// Decides from the metrics alone.
pub fn decide(_metrics: &[Metric]) -> Decided {
    Decided::abstain("kernel not written")
}

export_kernel!(crate::find, crate::decide);
