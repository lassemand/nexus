//! Nordic report ingestion: past reports from MFN's company news feed and
//! upcoming ones from the MFN calendar, published as special events (NEX-171).
//! signal stores them; chronicle keeps only its read position.
use model::asset::mic;

/// Every exchange the Nordic jobs cover: the shared `model` list (First North
/// and main market in Stockholm, Copenhagen and Helsinki). One list for
/// `nordic-reports`; `nordic-calendar` and `nordic-live` take every company
/// that has an `mfn_slug`, whatever its MIC.
pub const NORDIC_MICS: &[&str] = mic::NORDIC;

pub mod announcement;
pub mod calendar;
pub mod calendar_release;
pub mod classification;
pub use model::nordic::classify;
pub mod db;
pub mod esma_release;
pub mod events;
pub mod feed;
pub mod inderes;
pub mod ingest;
pub mod insiders;
pub use model::nordic::lang;
pub mod live;
pub mod live_catchup;
pub mod live_emit;
pub mod live_inderes;
pub mod live_insiders;
#[cfg(test)]
mod live_insiders_tests;
pub mod live_slack;
#[cfg(test)]
mod live_trace_tests;
pub mod mar_release;
pub mod slack;
