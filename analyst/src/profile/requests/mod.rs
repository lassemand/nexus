//! Data requests: what a profile Job asks for when a source it cannot reach
//! would fill part of the profile.
//!
//! The Job lists the requests in its upload ([`parse`]); the service stores them
//! ([`store`]) and files them in Linear ([`filing`], through [`linear`]),
//! de-duplicated and rate-limited. The Job never holds a Linear key.

pub mod filing;
pub mod linear;
pub mod parse;
pub mod store;

pub use filing::{FilingReport, FilingSettings, FilingWorker};
pub use linear::{LinearApi, LinearClient, LinearError};
pub use parse::{parse_data_requests, DataRequest, Parsed};
pub use store::{RequestIssue, StoredRequest};
