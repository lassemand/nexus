//! SDK that every analyst report kernel is written against.
//!
//! A kernel is a small crate, compiled to `wasm32-unknown-unknown`, that reads
//! one company's report release and returns a [`Verdict`]. It has two halves:
//! `find` ([`Find`]) reads the metrics from the release, and `decide`
//! ([`Decide`]) decides from those metrics alone. The SDK holds only the ABI
//! ([`run_into`], [`find_into`], [`decide_into`], [`export_kernel!`]), the
//! types ([`Lang`], [`Report`], [`Metric`], [`Decision`], [`Decided`], [`Driver`],
//! [`Verdict`]) and, behind the `harness` feature, a test and timing harness. How a report is searched and how figures are read
//! is the kernel's own code; see `infra/agents/analyst.md`.

mod abi;
mod lang;
mod types;

#[cfg(feature = "harness")]
pub mod harness;

pub use abi::{decide_into, find_into, run_into};
pub use lang::Lang;
pub use types::{
    names_key, surprise, Decide, Decided, Decision, Driver, DriverVerdict, Effect, Find, Metric,
    Report, Verdict,
};

pub use rust_decimal::Decimal;
