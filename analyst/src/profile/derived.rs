//! The derived sections, read live from signal's database (read-only) with
//! the same point-in-time rule as stored facts.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::PgPool;

/// How far ahead `upcoming_events` looks.
pub const UPCOMING_DAYS: i64 = 400;
/// How far back `insider_transactions` looks.
pub const INSIDER_DAYS: i64 = 365;
/// The most rows of each derived section.
pub const DERIVED_LIMIT: i64 = 200;

/// A scheduled report from signal's calendar rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct UpcomingEvent {
    /// The `special_events` row.
    pub signal_event_id: i64,
    /// `quarterly_report` or `annual_report`.
    pub event_type: String,
    /// `interim` or `annual`, when known.
    pub report_kind: Option<String>,
    /// The fiscal period, when known.
    pub fiscal_period: Option<String>,
    /// The expected day.
    pub expected_date: NaiveDate,
    /// The expected time, Europe/Stockholm, when the calendar gave one.
    pub expected_time: Option<NaiveTime>,
    /// The calendar's own label.
    pub calendar_label: Option<String>,
    /// `mfn` (the company page) or `mfn_release` (a calendar release).
    pub source: Option<String>,
    /// The calendar release, for a `mfn_release` row.
    pub url: Option<String>,
    /// When signal learned the date: the calendar's fetch or publish instant.
    pub known_at: DateTime<Utc>,
}

fn decimal_string<S: serde::Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

/// An insider transaction signal stored.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct InsiderTransaction {
    /// The person.
    pub person: String,
    /// Their role.
    pub role: String,
    /// The trade day.
    pub transaction_date: NaiveDate,
    /// The day it was filed (published).
    pub filing_date: NaiveDate,
    /// Shares, signed by the transaction code's convention.
    pub shares: f64,
    /// Price per share, as a decimal (serialised as a decimal string).
    #[serde(serialize_with = "decimal_string")]
    pub price_per_share: Decimal,
    /// The transaction code.
    pub transaction_code: String,
    /// Written from an amendment.
    pub is_amendment: bool,
}

/// The derived sections of a profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Derived {
    /// Scheduled reports from today (or `as_of`) on, as known then.
    pub upcoming_events: Vec<UpcomingEvent>,
    /// Insider transactions filed in the year before `as_of`.
    pub insider_transactions: Vec<InsiderTransaction>,
}

/// Scheduled reports of a company with an expected day on or after `t`'s UTC
/// day, as signal knew them at `t`: a calendar row counts once its fetch (or
/// publish) instant is at or before `t`, and a row superseded by the other
/// calendar source still counts while the winning row was not yet known at `t`.
/// Signal turns a scheduled row into an `occurred` one in place when the report
/// is released, keeping its expected fields, so an `occurred` row with an
/// expected day counts too while its release (`occurred_at`) is after `t`.
pub async fn upcoming_events(
    signal: &PgPool,
    ticker: &str,
    mic: &str,
    t: DateTime<Utc>,
) -> Result<Vec<UpcomingEvent>, sqlx::Error> {
    let today = t.date_naive();
    sqlx::query_as(
        "SELECT se.id AS signal_event_id, se.event_type, se.report_kind, se.fiscal_period,
                se.expected_date, se.expected_time, se.calendar_label, se.source, se.url,
                COALESCE(se.calendar_fetched_at, se.created_at) AS known_at
         FROM special_events se
         LEFT JOIN special_events w ON w.id = se.superseded_by
         WHERE se.ticker = $1 AND se.exchange_mic = $2
           AND se.event_type IN ('quarterly_report', 'annual_report')
           AND se.expected_date BETWEEN $3 AND $4
           AND COALESCE(se.calendar_fetched_at, se.created_at) <= $5
           AND (
                 (se.status = 'scheduled'
                  AND (w.id IS NULL OR COALESCE(w.calendar_fetched_at, w.created_at) > $5))
              OR (se.status = 'occurred' AND se.occurred_at > $5)
           )
         ORDER BY se.expected_date, se.expected_time NULLS LAST, se.id
         LIMIT $6",
    )
    .bind(ticker)
    .bind(mic)
    .bind(today)
    .bind(today + chrono::Duration::days(UPCOMING_DAYS))
    .bind(t)
    .bind(DERIVED_LIMIT)
    .fetch_all(signal)
    .await
}

/// Insider transactions of a company's ticker filed in the year before `t`.
/// A filing carries only a day, so like a stored fact dated with a day it is
/// known from the end of that day: filed before `t`'s UTC day.
pub async fn insider_transactions(
    signal: &PgPool,
    ticker: &str,
    t: DateTime<Utc>,
) -> Result<Vec<InsiderTransaction>, sqlx::Error> {
    let today = t.date_naive();
    sqlx::query_as(
        "SELECT p.filer_name AS person, f.filer_role AS role, f.transaction_date, f.filing_date,
                f.shares, f.price_per_share::numeric AS price_per_share, f.transaction_code, f.is_amendment
         FROM insider_filings f
         JOIN persons p ON p.id = f.person_id
         WHERE f.ticker = $1 AND f.filing_date < $2 AND f.filing_date >= $3
         ORDER BY f.filing_date DESC, f.transaction_date DESC, f.id DESC
         LIMIT $4",
    )
    .bind(ticker)
    .bind(today)
    .bind(today - chrono::Duration::days(INSIDER_DAYS))
    .bind(DERIVED_LIMIT)
    .fetch_all(signal)
    .await
}
