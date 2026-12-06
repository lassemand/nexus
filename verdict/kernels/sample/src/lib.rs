//! Skeleton kernel: the structure of a kernel, with the lookup left out.
//!
//! The SDK and this crate assume no language and read nothing. What to look
//! for, and how to look it up, is the kernel author's decision for one company
//! and report, taken from that company's previous reports. See
//! `infra/agents/analyst.md`.

use verdict_sdk::{export_kernel, Decided, Metric, Report};

/// Looks the metrics up and verifies what it found.
///
/// A real kernel finds each metric, verifies it, falls back to a broader lookup
/// it also wrote when the verification fails, and leaves out a metric it could
/// not verify. This skeleton looks nothing up, so it finds nothing.
pub fn find(_report: &Report) -> Vec<Metric> {
    Vec::new()
}

/// Decides from the metrics alone, never from the text.
///
/// A real kernel applies its written decision rule, abstains when a metric it
/// needs is missing, and returns one driver per metric it used. This skeleton
/// has no rule and no metric, so it abstains with no drivers.
pub fn decide(_metrics: &[Metric]) -> Decided {
    Decided::abstain("no lookup defined", Vec::new())
}

export_kernel!(crate::find, crate::decide);
