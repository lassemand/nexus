//! A deterministic reader of order announcements in Swedish, Danish, Finnish
//! and English: is it an order, what kind, and what value.
//!
//! [`parse_order`] is a pure function (no I/O, no clock, no database). The
//! same function reads past announcements when a company's limits are
//! prepared and live ones when deciding, so the two cannot differ. Amounts
//! are [`rust_decimal::Decimal`], never floating point. A value that is not
//! certain is not returned: a value read a thousand times too large would
//! cause a false buy. The rules and the accuracy on real releases are in the
//! crate README, "Order announcements".

pub mod admin;
mod capacity;
pub mod checks;
pub mod consumer;
mod da;
pub mod day;
pub mod decide;
mod en;
mod fi;
pub mod history;
pub mod job;
mod lexicon;
pub mod limits;
pub mod live;
mod money;
mod parse;
pub mod runs;
pub mod setup;
mod sv;
mod text;
pub mod upload;
pub mod watch;

pub use capacity::Capacity;
pub use money::{Currency, Money, Quantity, Unit};
pub use parse::{
    parse_order, NoValue, Order, OrderInput, OrderKind, Parsed, MAX_TEXT_BYTES, MAX_TITLE_BYTES,
};
