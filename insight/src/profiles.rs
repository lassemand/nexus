//! Read-only queries over the analyst's company profiles (NEX-321).
//!
//! A profile is a set of facts about a registered company, each with its
//! source and an `as_of` date, collected by automated research (Claude agents
//! reading public sources) and stored append-only in the `analyst` database:
//! a newer version of a fact supersedes the old one, which is kept, so a read
//! at an earlier instant sees only what was known then. The derived sections
//! (upcoming reports, insider transactions) are read from signal's database.
//!
//! These queries repeat the point-in-time rule of `analyst::profile`
//! (`Store::profile_facts`, `derived`): `insight` cannot depend on the analyst
//! crate (it carries the WASM runtime), so the SQL is duplicated here and the
//! tests below pin the same behaviour. Every query is a plain `SELECT`.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

/// The sections of a profile, by part. The schema is
/// `analyst/profile/schema.json`; the derived sections are read from signal.
pub const STATIC_SECTIONS: [&str; 6] = [
    "identity",
    "classification",
    "business",
    "competitors",
    "dependencies",
    "watched_kpis",
];
/// The dynamic sections.
pub const DYNAMIC_SECTIONS: [&str; 6] = [
    "board",
    "management",
    "shareholders",
    "guidance",
    "announcements_summary",
    "short_positions",
];
/// The derived sections.
pub const DERIVED_SECTIONS: [&str; 2] = ["upcoming_events", "insider_transactions"];

/// A profile whose last successful static run is older than this is stale.
pub const STALE_AFTER_DAYS: i64 = 365;

/// The most rows of each derived section.
const DERIVED_LIMIT: i64 = 200;
const UPCOMING_DAYS: i64 = 400;
const INSIDER_DAYS: i64 = 365;

/// The most rows `list_company_profiles`, `profile_changes` and `find_companies` return.
pub const LIST_LIMIT: usize = 500;

/// Why a tool call cannot be answered.
#[derive(Debug)]
pub enum LookupError {
    /// The company is not registered (or has no profile data).
    Unknown(String),
    /// Several companies share the ticker.
    Ambiguous(String),
    /// A database failed.
    Db(sqlx::Error),
}

impl From<sqlx::Error> for LookupError {
    fn from(error: sqlx::Error) -> Self {
        LookupError::Db(error)
    }
}

/// The company's exchange: `mic` as given, else the one registered MIC of
/// `ticker` in signal's `companies`.
pub async fn resolve_mic(
    signal: &PgPool,
    ticker: &str,
    mic: Option<&str>,
) -> Result<(String, String), LookupError> {
    let ticker = ticker.trim().to_uppercase();
    if let Some(mic) = mic.map(str::trim).filter(|m| !m.is_empty()) {
        let mic = mic.to_uppercase();
        let found: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM companies WHERE ticker = $1 AND exchange_mic = $2")
                .bind(&ticker)
                .bind(&mic)
                .fetch_optional(signal)
                .await?;
        return match found {
            Some(_) => Ok((ticker, mic)),
            None => Err(LookupError::Unknown(format!(
                "{ticker}:{mic} is not a registered company"
            ))),
        };
    }
    let mics: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT exchange_mic FROM companies WHERE ticker = $1 ORDER BY exchange_mic",
    )
    .bind(&ticker)
    .fetch_all(signal)
    .await?;
    match mics.as_slice() {
        [] => Err(LookupError::Unknown(format!(
            "{ticker} is not a registered company"
        ))),
        [(mic,)] => Ok((ticker, mic.clone())),
        many => Err(LookupError::Ambiguous(format!(
            "{ticker} is registered on several exchanges ({}); pass mic",
            many.iter()
                .map(|(m,)| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[derive(sqlx::FromRow)]
struct FactRow {
    id: i64,
    section: String,
    key: String,
    value: String,
    source_name: String,
    source_url: Option<String>,
    as_of: Option<DateTime<Utc>>,
    as_of_precision: Option<String>,
    observed_at: DateTime<Utc>,
    superseded_at: Option<DateTime<Utc>>,
}

fn fact_json(row: &FactRow) -> Value {
    json!({
        "key": row.key,
        "value": serde_json::from_str::<Value>(&row.value).unwrap_or(Value::Null),
        "source": {"name": row.source_name, "url": row.source_url},
        "as_of": row.as_of,
        "as_of_precision": row.as_of_precision,
        "observed_at": row.observed_at,
        "superseded_at": row.superseded_at,
    })
}

const FACT_COLUMNS: &str = "id, section, key, value::text AS value, source_name, source_url, \
     as_of, as_of_precision, observed_at, superseded_at";

/// The version of each `section/key` known at `t` (the current version
/// without `t`): among the versions that are timeless without `as_of` or whose
/// `known_from` is at or before `t`, the one ranking highest (`known_from`,
/// else `observed_at`; then `observed_at`, then `id`).
async fn facts(
    analyst: &PgPool,
    ticker: &str,
    mic: &str,
    t: Option<DateTime<Utc>>,
) -> sqlx::Result<Vec<FactRow>> {
    let sql = match t {
        None => format!(
            "SELECT {FACT_COLUMNS} FROM profile_facts
             WHERE ticker = $1 AND exchange_mic = $2 AND superseded_at IS NULL
             ORDER BY section, key"
        ),
        Some(_) => format!(
            "SELECT DISTINCT ON (section, key) {FACT_COLUMNS} FROM profile_facts
             WHERE ticker = $1 AND exchange_mic = $2 AND (known_from IS NULL OR known_from <= $3)
             ORDER BY section, key, COALESCE(known_from, observed_at) DESC, observed_at DESC, id DESC"
        ),
    };
    sqlx::query_as(&sql)
        .bind(ticker)
        .bind(mic)
        .bind(t)
        .fetch_all(analyst)
        .await
}

/// When each kind of run last succeeded: `(last_static, last_dynamic)`, not
/// after `until` when given (a point-in-time read has no later run dates).
/// `last_dynamic` counts a section refresh too: it refreshes dynamic sections.
pub async fn last_runs(
    analyst: &PgPool,
    ticker: &str,
    mic: &str,
    until: Option<DateTime<Utc>>,
) -> sqlx::Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
    let (static_at, dynamic_at): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT max(finished_at) FILTER (WHERE kind = 'static'),
                max(finished_at) FILTER (WHERE kind IN ('dynamic', 'section'))
         FROM profile_runs
         WHERE ticker = $1 AND exchange_mic = $2 AND status = 'succeeded'
           AND ($3::timestamptz IS NULL OR finished_at <= $3)",
    )
    .bind(ticker)
    .bind(mic)
    .bind(until)
    .fetch_one(analyst)
    .await?;
    Ok((static_at, dynamic_at))
}

/// The derived sections as signal knew them at `t`.
pub async fn derived(
    signal: &PgPool,
    ticker: &str,
    mic: &str,
    t: DateTime<Utc>,
) -> sqlx::Result<Value> {
    let today = t.date_naive();
    #[allow(clippy::type_complexity)]
    let upcoming: Vec<(
        i64,
        String,
        Option<String>,
        Option<String>,
        NaiveDate,
        Option<chrono::NaiveTime>,
        Option<String>,
        Option<String>,
        DateTime<Utc>,
    )> = sqlx::query_as(
        "SELECT se.id, se.event_type, se.report_kind, se.fiscal_period, se.expected_date,
                    se.expected_time, se.calendar_label, se.url,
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
    .bind(today + Duration::days(UPCOMING_DAYS))
    .bind(t)
    .bind(DERIVED_LIMIT)
    .fetch_all(signal)
    .await?;
    #[allow(clippy::type_complexity)]
    let insiders: Vec<(
        String,
        String,
        NaiveDate,
        NaiveDate,
        f64,
        String,
        String,
        bool,
    )> = sqlx::query_as(
        "SELECT p.filer_name, f.filer_role, f.transaction_date, f.filing_date, f.shares,
                    f.price_per_share::numeric::text, f.transaction_code, f.is_amendment
             FROM insider_filings f
             JOIN persons p ON p.id = f.person_id
             WHERE f.ticker = $1 AND f.filing_date < $2 AND f.filing_date >= $3
             ORDER BY f.filing_date DESC, f.transaction_date DESC, f.id DESC
             LIMIT $4",
    )
    .bind(ticker)
    .bind(today)
    .bind(today - Duration::days(INSIDER_DAYS))
    .bind(DERIVED_LIMIT)
    .fetch_all(signal)
    .await?;
    Ok(json!({
        "upcoming_events": upcoming.into_iter().map(|e| json!({
            "signal_event_id": e.0, "event_type": e.1, "report_kind": e.2, "fiscal_period": e.3,
            "expected_date": e.4, "expected_time": e.5, "calendar_label": e.6, "url": e.7,
            "known_at": e.8,
        })).collect::<Vec<_>>(),
        "insider_transactions": insiders.into_iter().map(|i| json!({
            "person": i.0, "role": i.1, "transaction_date": i.2, "filing_date": i.3,
            "shares": i.4, "price_per_share": i.5, "transaction_code": i.6, "is_amendment": i.7,
        })).collect::<Vec<_>>(),
    }))
}

/// A company's profile, current or as known at `as_of`, grouped by section.
/// `sections` limits the answer to the named sections (stored or derived);
/// `None` returns all of them.
pub async fn get_profile(
    analyst: &PgPool,
    signal: &PgPool,
    ticker: &str,
    mic: &str,
    as_of: Option<DateTime<Utc>>,
    sections: Option<&[String]>,
    now: DateTime<Utc>,
) -> sqlx::Result<Value> {
    let wanted = |section: &str| sections.is_none_or(|list| list.iter().any(|s| s == section));
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in facts(analyst, ticker, mic, as_of).await? {
        if wanted(&row.section) {
            grouped
                .entry(row.section.clone())
                .or_default()
                .push(fact_json(&row));
        }
    }
    let (last_static, last_dynamic) = last_runs(analyst, ticker, mic, as_of).await?;
    let t = as_of.unwrap_or(now);
    let derived = if DERIVED_SECTIONS.iter().any(|s| wanted(s)) {
        let mut d = derived(signal, ticker, mic, t).await?;
        for section in DERIVED_SECTIONS {
            if !wanted(section) {
                d.as_object_mut().map(|o| o.remove(section));
            }
        }
        d
    } else {
        json!({})
    };
    let mut sections_json = serde_json::Map::new();
    for (section, facts) in grouped {
        sections_json.insert(section, Value::Array(facts));
    }
    if let Value::Object(d) = derived {
        for (section, rows) in d {
            sections_json.insert(section, rows);
        }
    }
    Ok(json!({
        "ticker": ticker,
        "exchange_mic": mic,
        "as_of": as_of,
        "known_at": t,
        "last_static": last_static,
        "last_dynamic": last_dynamic,
        "sections": sections_json,
    }))
}

/// Checks the requested section names; the error lists the valid ones.
pub fn check_sections(requested: &[String]) -> Result<(), String> {
    let all: Vec<&str> = STATIC_SECTIONS
        .iter()
        .chain(DYNAMIC_SECTIONS.iter())
        .chain(DERIVED_SECTIONS.iter())
        .copied()
        .collect();
    let unknown: Vec<&String> = requested
        .iter()
        .filter(|s| !all.contains(&s.as_str()))
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "unknown section(s) {}; the sections are {}",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            all.join(", ")
        ))
    }
}

#[derive(sqlx::FromRow)]
struct AgeRow {
    ticker: String,
    exchange_mic: String,
    last_static: Option<DateTime<Utc>>,
    last_dynamic: Option<DateTime<Utc>>,
    active_run: Option<i64>,
    active_kind: Option<String>,
    active_status: Option<String>,
}

/// The profile ages the analyst database knows, by company.
async fn ages(analyst: &PgPool) -> sqlx::Result<Vec<AgeRow>> {
    sqlx::query_as(
        "SELECT r.ticker, r.exchange_mic,
                max(r.finished_at) FILTER (WHERE r.kind = 'static' AND r.status = 'succeeded') AS last_static,
                max(r.finished_at) FILTER (WHERE r.kind IN ('dynamic', 'section') AND r.status = 'succeeded') AS last_dynamic,
                (array_agg(r.id ORDER BY r.id DESC) FILTER (WHERE r.status IN ('queued', 'running')))[1] AS active_run,
                (array_agg(r.kind ORDER BY r.id DESC) FILTER (WHERE r.status IN ('queued', 'running')))[1] AS active_kind,
                (array_agg(r.status ORDER BY r.id DESC) FILTER (WHERE r.status IN ('queued', 'running')))[1] AS active_status
         FROM profile_runs r
         GROUP BY r.ticker, r.exchange_mic",
    )
    .fetch_all(analyst)
    .await
}

/// The next scheduled annual report of each company (a static refresh follows
/// it), by `ticker:MIC`.
async fn next_annual_reports(
    signal: &PgPool,
    today: NaiveDate,
) -> sqlx::Result<HashMap<String, NaiveDate>> {
    let rows: Vec<(String, String, NaiveDate)> = sqlx::query_as(
        "SELECT ticker, exchange_mic, min(expected_date)
         FROM special_events
         WHERE event_type = 'annual_report' AND status = 'scheduled' AND superseded_by IS NULL
           AND expected_date >= $1
         GROUP BY ticker, exchange_mic",
    )
    .bind(today)
    .fetch_all(signal)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(t, m, d)| (format!("{t}:{m}"), d))
        .collect())
}

/// The registered companies with the age of their profiles. `stale_only`
/// keeps those with no successful static run or one older than
/// [`STALE_AFTER_DAYS`].
///
/// Refreshes are triggered, not timetabled: a static run follows registration,
/// an annual report release or a manual request. `next_refresh` says what is
/// queued or running now and when the next annual report is expected.
pub async fn list_profiles(
    analyst: &PgPool,
    signal: &PgPool,
    stale_only: bool,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<Value>> {
    let registered: Vec<(String, String)> =
        sqlx::query_as("SELECT ticker, exchange_mic FROM companies ORDER BY exchange_mic, ticker")
            .fetch_all(signal)
            .await?;
    let by_company: HashMap<String, AgeRow> = ages(analyst)
        .await?
        .into_iter()
        .map(|row| (format!("{}:{}", row.ticker, row.exchange_mic), row))
        .collect();
    let annual = next_annual_reports(signal, now.date_naive()).await?;
    let mut out = Vec::new();
    for (ticker, mic) in registered {
        let key = format!("{ticker}:{mic}");
        let age = by_company.get(&key);
        let last_static = age.and_then(|a| a.last_static);
        let last_dynamic = age.and_then(|a| a.last_dynamic);
        let stale = last_static.is_none_or(|at| now - at > Duration::days(STALE_AFTER_DAYS));
        if stale_only && !stale {
            continue;
        }
        out.push(json!({
            "ticker": ticker,
            "exchange_mic": mic,
            "last_static": last_static,
            "last_static_age_days": last_static.map(|at| (now - at).num_days()),
            "last_dynamic": last_dynamic,
            "last_dynamic_age_days": last_dynamic.map(|at| (now - at).num_days()),
            "stale": stale,
            "next_refresh": {
                "active_run": age.and_then(|a| a.active_run).map(|id| json!({
                    "run_id": id,
                    "kind": age.and_then(|a| a.active_kind.clone()),
                    "status": age.and_then(|a| a.active_status.clone()),
                })),
                "next_annual_report": annual.get(&key),
            },
        }));
        if out.len() >= LIST_LIMIT {
            break;
        }
    }
    Ok(out)
}

/// The facts of a company stored after `since`, each with the version it
/// replaced beside it. A fact is `superseded` (it replaced the version whose
/// `superseded_at` is its own `observed_at`), `added` (nothing before it), or
/// `history` (an older version stored already superseded by a backfill: it
/// replaced nothing, and the current value did not change).
pub async fn profile_changes(
    analyst: &PgPool,
    ticker: &str,
    mic: &str,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<Value>> {
    let added: Vec<FactRow> = sqlx::query_as(&format!(
        "SELECT {FACT_COLUMNS} FROM profile_facts
         WHERE ticker = $1 AND exchange_mic = $2 AND observed_at > $3
         ORDER BY observed_at, id LIMIT {LIST_LIMIT}"
    ))
    .bind(ticker)
    .bind(mic)
    .bind(since)
    .fetch_all(analyst)
    .await?;
    let mut out = Vec::with_capacity(added.len());
    for new in added {
        let history = new.superseded_at == Some(new.observed_at);
        let old: Option<FactRow> = if history {
            None
        } else {
            sqlx::query_as(&format!(
                "SELECT {FACT_COLUMNS} FROM profile_facts
                 WHERE ticker = $1 AND exchange_mic = $2 AND section = $3 AND key = $4
                   AND id <> $5 AND superseded_at = $6 AND observed_at < $6
                 ORDER BY id DESC LIMIT 1"
            ))
            .bind(ticker)
            .bind(mic)
            .bind(&new.section)
            .bind(&new.key)
            .bind(new.id)
            .bind(new.observed_at)
            .fetch_optional(analyst)
            .await?
        };
        out.push(json!({
            "change": if history { "history" } else if old.is_some() { "superseded" } else { "added" },
            "at": new.observed_at,
            "section": new.section,
            "key": new.key,
            "old": old.as_ref().map(fact_json),
            "new": fact_json(&new),
        }));
    }
    Ok(out)
}

/// The registered companies (signal's `companies`; a company with stored facts
/// that is no longer registered is left out) whose current profile matches every
/// given filter:
/// `gics_sector` and `gics_industry` (case-insensitive, whole value) against
/// `classification/gics`, and `competitor_of` (a ticker, or `TICKER:MIC`, or a
/// company name) against the entries of `competitors/competitors`.
pub async fn find_companies(
    analyst: &PgPool,
    signal: &PgPool,
    gics_sector: Option<&str>,
    gics_industry: Option<&str>,
    competitor_of: Option<&str>,
) -> sqlx::Result<Vec<Value>> {
    let (competitor, competitor_mic) = match competitor_of.map(str::trim) {
        Some(value) if value.contains(':') => {
            let (t, m) = value.split_once(':').unwrap_or((value, ""));
            (Some(t.to_owned()), Some(m.to_owned()))
        }
        Some(value) if !value.is_empty() => (Some(value.to_owned()), None),
        _ => (None, None),
    };
    let registered: std::collections::HashSet<(String, String)> =
        sqlx::query_as::<_, (String, String)>("SELECT ticker, exchange_mic FROM companies")
            .fetch_all(signal)
            .await?
            .into_iter()
            .collect();
    let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT co.ticker, co.exchange_mic, g.value::text, c.matched::text
         FROM (SELECT ticker, exchange_mic FROM profile_facts GROUP BY ticker, exchange_mic) co
         LEFT JOIN profile_facts g ON g.ticker = co.ticker AND g.exchange_mic = co.exchange_mic
              AND g.section = 'classification' AND g.key = 'gics' AND g.superseded_at IS NULL
         LEFT JOIN LATERAL (
              SELECT e AS matched
              FROM profile_facts cf, jsonb_array_elements(
                     CASE WHEN jsonb_typeof(cf.value) = 'array' THEN cf.value ELSE '[]'::jsonb END) e
              WHERE cf.ticker = co.ticker AND cf.exchange_mic = co.exchange_mic
                AND cf.section = 'competitors' AND cf.key = 'competitors' AND cf.superseded_at IS NULL
                AND $3::text IS NOT NULL
                AND (upper(e->>'ticker') = upper($3)
                     AND ($4::text IS NULL OR upper(e->>'exchange_mic') = upper($4))
                     OR ($4::text IS NULL AND upper(e->>'name') = upper($3)))
              LIMIT 1) c ON true
         WHERE ($1::text IS NULL OR upper(g.value->>'sector') = upper($1))
           AND ($2::text IS NULL OR upper(g.value->>'industry') = upper($2))
           AND ($3::text IS NULL OR c.matched IS NOT NULL)
         ORDER BY co.exchange_mic, co.ticker",
    )
    .bind(gics_sector)
    .bind(gics_industry)
    .bind(competitor)
    .bind(competitor_mic)
    .fetch_all(analyst)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(ticker, mic, _, _)| registered.contains(&(ticker.clone(), mic.clone())))
        .take(LIST_LIMIT)
        .map(|(ticker, mic, gics, matched)| {
            json!({
                "ticker": ticker,
                "exchange_mic": mic,
                "gics": gics.and_then(|g| serde_json::from_str::<Value>(&g).ok()),
                "lists_as_competitor": matched.and_then(|m| serde_json::from_str::<Value>(&m).ok()),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate::Migrator;
    use sqlx::PgPool;

    async fn both(pool: &PgPool) {
        let analyst = sqlx::migrate!("../analyst/migrations");
        analyst.run(pool).await.expect("analyst migrations");
        let mut signal = sqlx::migrate!("../signal/migrations");
        signal.set_ignore_missing(true);
        let signal: Migrator = signal;
        signal.run(pool).await.expect("signal migrations");
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn company(pool: &PgPool, ticker: &str, mic: &str) {
        sqlx::query(
            "INSERT INTO companies (ticker, exchange_mic, currency) VALUES ($1, $2, 'SEK')",
        )
        .bind(ticker)
        .bind(mic)
        .execute(pool)
        .await
        .expect("company");
    }

    async fn run(
        pool: &PgPool,
        ticker: &str,
        mic: &str,
        kind: &str,
        status: &str,
        finished: Option<&str>,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, started_at, finished_at)
             VALUES ($1, $2, $3, 'manual', $4, $5::timestamptz, $6::timestamptz) RETURNING id",
        )
        .bind(ticker)
        .bind(mic)
        .bind(kind)
        .bind(status)
        .bind(finished.unwrap_or("2026-01-01T00:00:00Z"))
        .bind(finished)
        .fetch_one(pool)
        .await
        .expect("run")
    }

    #[allow(clippy::too_many_arguments)]
    async fn fact(
        pool: &PgPool,
        run: i64,
        ticker: &str,
        section: &str,
        key: &str,
        value: &str,
        as_of: Option<&str>,
        observed: &str,
    ) -> i64 {
        sqlx::query(
            "UPDATE profile_facts SET superseded_at = $2::timestamptz
             WHERE ticker = $1 AND exchange_mic = 'XSTO' AND section = $3 AND key = $4 AND superseded_at IS NULL",
        )
        .bind(ticker)
        .bind(observed)
        .bind(section)
        .bind(key)
        .execute(pool)
        .await
        .expect("supersede");
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO profile_facts (ticker, exchange_mic, section, key, value, source_name, source_url,
                 as_of, as_of_precision, known_from, timeless, observed_at, run_id)
             VALUES ($1, 'XSTO', $2, $3, $4::jsonb, 'Annual report', 'https://src.example/a',
                 $5::timestamptz, CASE WHEN $5 IS NULL THEN NULL ELSE 'instant' END, $5::timestamptz,
                 $5 IS NULL, $6::timestamptz, $7)
             RETURNING id",
        )
        .bind(ticker)
        .bind(section)
        .bind(key)
        .bind(value)
        .bind(as_of)
        .bind(observed)
        .bind(run)
        .fetch_one(pool)
        .await
        .expect("fact");
        id
    }

    #[sqlx::test(migrations = false)]
    async fn as_of_excludes_facts_known_later(pool: PgPool) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["Old Chair"]"#,
            Some("2026-01-10T00:00:00Z"),
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["New Chair"]"#,
            Some("2026-06-01T00:00:00Z"),
            "2026-06-02T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "classification",
            "description",
            r#""A company""#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        let now = at("2026-12-01T00:00:00Z");

        let current = get_profile(&pool, &pool, "AAA", "XSTO", None, None, now)
            .await
            .unwrap();
        assert_eq!(current["sections"]["board"][0]["value"][0], "New Chair");
        assert_eq!(
            current["sections"]["board"][0]["source"]["name"],
            "Annual report"
        );
        assert_eq!(
            current["sections"]["board"][0]["source"]["url"],
            "https://src.example/a"
        );
        assert_eq!(current["last_dynamic"], "2026-03-01T00:00:00Z");
        assert!(current["last_static"].is_null());
        assert!(current["sections"]["upcoming_events"].is_array());

        let earlier = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            Some(at("2026-03-01T00:00:00Z")),
            None,
            now,
        )
        .await
        .unwrap();
        assert_eq!(earlier["sections"]["board"][0]["value"][0], "Old Chair");
        assert_eq!(earlier["sections"]["board"].as_array().unwrap().len(), 1);
        assert!(
            earlier["sections"]["classification"].is_array(),
            "a timeless fact is known at any instant"
        );

        let before_all = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            Some(at("2026-01-01T00:00:00Z")),
            None,
            now,
        )
        .await
        .unwrap();
        assert!(before_all["sections"]["board"].is_null());
        assert!(before_all["sections"]["classification"].is_array());
    }

    #[sqlx::test(migrations = false)]
    async fn sections_limit_the_answer_and_derived_sections_come_from_signal(pool: PgPool) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "business",
            "description",
            r#""Makes things""#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "classification",
            "description",
            r#""Industrial""#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
                 report_kind, expected_date, calendar_label, calendar_fetched_at)
             VALUES ('AAA', 'XSTO', 'quarterly_report', '2026-12-20'::timestamptz, 'scheduled', 'mfn',
                 'interim', '2026-12-20', 'Q4', '2026-11-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .expect("event");
        let now = at("2026-12-01T00:00:00Z");

        let only = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            None,
            Some(&["business".to_owned()]),
            now,
        )
        .await
        .unwrap();
        let sections = only["sections"].as_object().unwrap();
        assert_eq!(sections.keys().collect::<Vec<_>>(), ["business"]);

        let derived = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            None,
            Some(&["upcoming_events".to_owned()]),
            now,
        )
        .await
        .unwrap();
        assert_eq!(
            derived["sections"]["upcoming_events"][0]["fiscal_period"],
            Value::Null
        );
        assert_eq!(
            derived["sections"]["upcoming_events"][0]["expected_date"],
            "2026-12-20"
        );

        let before_known = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            Some(at("2026-10-01T00:00:00Z")),
            Some(&["upcoming_events".to_owned()]),
            now,
        )
        .await
        .unwrap();
        assert!(before_known["sections"]["upcoming_events"]
            .as_array()
            .unwrap()
            .is_empty());

        assert!(check_sections(&["business".into(), "upcoming_events".into()]).is_ok());
        assert!(check_sections(&["nonsense".into()])
            .unwrap_err()
            .contains("nonsense"));
    }

    #[sqlx::test(migrations = false)]
    async fn the_mic_is_resolved_from_the_registered_companies(pool: PgPool) {
        both(&pool).await;
        company(&pool, "AAA", "XSTO").await;
        company(&pool, "BBB", "XSTO").await;
        company(&pool, "BBB", "XCSE").await;
        assert_eq!(
            resolve_mic(&pool, "aaa", None).await.unwrap(),
            ("AAA".into(), "XSTO".into())
        );
        assert_eq!(
            resolve_mic(&pool, "BBB", Some("xcse")).await.unwrap().1,
            "XCSE"
        );
        assert!(
            matches!(resolve_mic(&pool, "BBB", None).await, Err(LookupError::Ambiguous(m)) if m.contains("XCSE, XSTO"))
        );
        assert!(matches!(
            resolve_mic(&pool, "ZZZ", None).await,
            Err(LookupError::Unknown(_))
        ));
        assert!(matches!(
            resolve_mic(&pool, "AAA", Some("XCSE")).await,
            Err(LookupError::Unknown(_))
        ));
    }

    #[sqlx::test(migrations = false)]
    async fn a_section_refresh_counts_as_a_dynamic_refresh(pool: PgPool) {
        both(&pool).await;
        company(&pool, "AAA", "XSTO").await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-11-01T00:00:00Z"),
        )
        .await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-11-20T00:00:00Z"),
        )
        .await;
        sqlx::query(
            "INSERT INTO profile_runs (ticker, exchange_mic, kind, section, trigger, status, started_at, finished_at)
             VALUES ('AAA', 'XSTO', 'section', 'board', 'event', 'succeeded', '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'),
                    ('AAA', 'XSTO', 'section', 'board', 'event', 'failed', '2026-11-28T00:00:00Z', '2026-11-28T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .expect("section runs");
        let (static_at, dynamic_at) = last_runs(&pool, "AAA", "XSTO", None).await.unwrap();
        assert_eq!(static_at, Some(at("2026-11-01T00:00:00Z")));
        assert_eq!(
            dynamic_at,
            Some(at("2026-11-25T00:00:00Z")),
            "the section refresh is newer than the dynamic one; a failed run counts for nothing"
        );
        let (_, before) = last_runs(&pool, "AAA", "XSTO", Some(at("2026-11-22T00:00:00Z")))
            .await
            .unwrap();
        assert_eq!(
            before,
            Some(at("2026-11-20T00:00:00Z")),
            "not after the as_of"
        );
        let listed = list_profiles(&pool, &pool, false, at("2026-12-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(listed[0]["last_dynamic_age_days"], 6);
    }

    #[sqlx::test(migrations = false)]
    async fn profile_ages_and_staleness_are_listed(pool: PgPool) {
        both(&pool).await;
        company(&pool, "AAA", "XSTO").await;
        company(&pool, "OLD", "XSTO").await;
        company(&pool, "NEW", "XSTO").await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-11-01T00:00:00Z"),
        )
        .await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-11-20T00:00:00Z"),
        )
        .await;
        run(
            &pool,
            "OLD",
            "XSTO",
            "static",
            "succeeded",
            Some("2025-01-01T00:00:00Z"),
        )
        .await;
        run(&pool, "NEW", "XSTO", "static", "queued", None).await;
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
                 report_kind, expected_date, calendar_fetched_at)
             VALUES ('AAA', 'XSTO', 'annual_report', '2027-02-10'::timestamptz, 'scheduled', 'mfn', 'annual', '2027-02-10', now())",
        )
        .execute(&pool)
        .await
        .expect("annual");
        let now = at("2026-12-01T00:00:00Z");

        let all = list_profiles(&pool, &pool, false, now).await.unwrap();
        assert_eq!(all.len(), 3);
        let aaa = all.iter().find(|c| c["ticker"] == "AAA").unwrap();
        assert_eq!(aaa["last_static_age_days"], 30);
        assert_eq!(aaa["last_dynamic_age_days"], 11);
        assert_eq!(aaa["stale"], false);
        assert_eq!(aaa["next_refresh"]["next_annual_report"], "2027-02-10");
        let new = all.iter().find(|c| c["ticker"] == "NEW").unwrap();
        assert_eq!(new["stale"], true);
        assert_eq!(new["next_refresh"]["active_run"]["status"], "queued");

        let stale = list_profiles(&pool, &pool, true, now).await.unwrap();
        let tickers: Vec<_> = stale
            .iter()
            .map(|c| c["ticker"].as_str().unwrap())
            .collect();
        assert_eq!(tickers, ["NEW", "OLD"]);
    }

    #[sqlx::test(migrations = false)]
    async fn changes_show_old_and_new_side_by_side(pool: PgPool) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["Old Chair"]"#,
            Some("2026-01-10T00:00:00Z"),
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["New Chair"]"#,
            Some("2026-06-01T00:00:00Z"),
            "2026-06-02T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "guidance",
            "in_force",
            r#"[]"#,
            Some("2026-06-03T00:00:00Z"),
            "2026-06-04T00:00:00Z",
        )
        .await;

        let all = profile_changes(&pool, "AAA", "XSTO", at("2026-01-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0]["change"], "added");
        assert!(all[0]["old"].is_null());
        assert_eq!(all[1]["change"], "superseded");
        assert_eq!(all[1]["old"]["value"][0], "Old Chair");
        assert_eq!(all[1]["new"]["value"][0], "New Chair");

        let recent = profile_changes(&pool, "AAA", "XSTO", at("2026-06-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0]["old"]["value"][0], "Old Chair");
        assert!(
            profile_changes(&pool, "AAA", "XSTO", at("2026-07-01T00:00:00Z"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            profile_changes(&pool, "BBB", "XSTO", at("2026-01-01T00:00:00Z"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test(migrations = false)]
    async fn a_backfilled_history_row_is_history_and_later_changes_pair_with_the_right_old(
        pool: PgPool,
    ) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        let a = fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["A"]"#,
            Some("2026-05-01T00:00:00Z"),
            "2026-05-02T00:00:00Z",
        )
        .await;
        let b: i64 = sqlx::query_scalar(
            "INSERT INTO profile_facts (ticker, exchange_mic, section, key, value, source_name, as_of,
                 as_of_precision, known_from, timeless, observed_at, run_id, superseded_at)
             VALUES ('AAA', 'XSTO', 'board', 'members', '[\"B\"]', 'Old report', '2026-01-01T00:00:00Z',
                 'instant', '2026-01-01T00:00:00Z', false, '2026-07-01T00:00:00Z', $1, '2026-07-01T00:00:00Z')
             RETURNING id",
        )
        .bind(r)
        .fetch_one(&pool)
        .await
        .unwrap();
        let c = fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["C"]"#,
            Some("2026-09-01T00:00:00Z"),
            "2026-09-02T00:00:00Z",
        )
        .await;
        assert!(a < b && b < c);

        let changes = profile_changes(&pool, "AAA", "XSTO", at("2026-06-01T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0]["change"], "history");
        assert!(changes[0]["old"].is_null());
        assert_eq!(changes[0]["new"]["value"][0], "B");
        assert_eq!(changes[1]["change"], "superseded");
        assert_eq!(
            changes[1]["old"]["value"][0], "A",
            "C replaced A, not the history row B"
        );
        assert_eq!(changes[1]["new"]["value"][0], "C");
    }

    #[sqlx::test(migrations = false)]
    async fn one_upload_with_a_newer_and_an_older_version_pairs_only_with_the_replaced_row(
        pool: PgPool,
    ) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "dynamic",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["A"]"#,
            Some("2026-05-01T00:00:00Z"),
            "2026-05-02T00:00:00Z",
        )
        .await;
        let history = |value: &'static str, key: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO profile_facts (ticker, exchange_mic, section, key, value, source_name, as_of,
                         as_of_precision, known_from, timeless, observed_at, run_id, superseded_at)
                     VALUES ('AAA', 'XSTO', 'board', $2, $1::jsonb, 'Old report', '2026-01-01T00:00:00Z',
                         'instant', '2026-01-01T00:00:00Z', false, '2026-09-02T00:00:00Z', $3, '2026-09-02T00:00:00Z')",
                )
                .bind(value)
                .bind(key)
                .bind(r)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        history(r#"["H"]"#, "members").await;
        fact(
            &pool,
            r,
            "AAA",
            "board",
            "members",
            r#"["N"]"#,
            Some("2026-09-01T00:00:00Z"),
            "2026-09-02T00:00:00Z",
        )
        .await;

        let changes = profile_changes(&pool, "AAA", "XSTO", at("2026-06-01T00:00:00Z"))
            .await
            .unwrap();
        let newer = changes
            .iter()
            .find(|c| c["new"]["value"][0] == "N")
            .unwrap();
        assert_eq!(newer["change"], "superseded");
        assert_eq!(
            newer["old"]["value"][0], "A",
            "the history row stored first is not the replaced one"
        );
        let older = changes
            .iter()
            .find(|c| c["new"]["value"][0] == "H")
            .unwrap();
        assert_eq!(older["change"], "history");
    }

    #[sqlx::test(migrations = false)]
    async fn run_dates_of_a_point_in_time_read_stop_at_as_of(pool: PgPool) {
        both(&pool).await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-02-01T00:00:00Z"),
        )
        .await;
        run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-11-01T00:00:00Z"),
        )
        .await;
        let now = at("2026-12-01T00:00:00Z");
        let current = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            None,
            Some(&["business".to_owned()]),
            now,
        )
        .await
        .unwrap();
        assert_eq!(current["last_static"], "2026-11-01T00:00:00Z");
        let earlier = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            Some(at("2026-03-01T00:00:00Z")),
            Some(&["business".to_owned()]),
            now,
        )
        .await
        .unwrap();
        assert_eq!(earlier["last_static"], "2026-02-01T00:00:00Z");
        let before = get_profile(
            &pool,
            &pool,
            "AAA",
            "XSTO",
            Some(at("2026-01-01T00:00:00Z")),
            Some(&["business".to_owned()]),
            now,
        )
        .await
        .unwrap();
        assert!(before["last_static"].is_null());
    }

    #[sqlx::test(migrations = false)]
    async fn companies_are_found_by_sector_industry_and_competitor(pool: PgPool) {
        both(&pool).await;
        let r = run(
            &pool,
            "AAA",
            "XSTO",
            "static",
            "succeeded",
            Some("2026-03-01T00:00:00Z"),
        )
        .await;
        let gics = |sector: &str, industry: &str| {
            format!(
                r#"{{"sector":"{sector}","industry_group":"g","industry":"{industry}","sub_industry":"s"}}"#
            )
        };
        fact(
            &pool,
            r,
            "AAA",
            "classification",
            "gics",
            &gics("Industrials", "Machinery"),
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "BBB",
            "classification",
            "gics",
            &gics("Industrials", "Aerospace"),
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "CCC",
            "classification",
            "gics",
            &gics("Health Care", "Biotechnology"),
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "AAA",
            "competitors",
            "competitors",
            r#"[{"name":"Bee Co","ticker":"BBB","exchange_mic":"XSTO","why":"same customers"}]"#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "CCC",
            "competitors",
            "competitors",
            r#"[{"name":"Bee Co","why":"also sells"}]"#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;

        for ticker in ["AAA", "BBB", "CCC", "DDD"] {
            company(&pool, ticker, "XSTO").await;
        }
        fact(
            &pool,
            r,
            "DDD",
            "competitors",
            "competitors",
            r#"[{"name":"Bee Co","ticker":"BBB","exchange_mic":"XSTO","why":"no gics yet"}]"#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        fact(
            &pool,
            r,
            "GONE",
            "competitors",
            "competitors",
            r#"[{"name":"Bee Co","ticker":"BBB","why":"unregistered"}]"#,
            None,
            "2026-01-11T00:00:00Z",
        )
        .await;
        let sector = find_companies(&pool, &pool, Some("industrials"), None, None)
            .await
            .unwrap();
        assert_eq!(
            sector
                .iter()
                .map(|c| c["ticker"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["AAA", "BBB"]
        );
        let industry = find_companies(&pool, &pool, Some("Industrials"), Some("Aerospace"), None)
            .await
            .unwrap();
        assert_eq!(industry.len(), 1);
        assert_eq!(industry[0]["ticker"], "BBB");
        assert_eq!(industry[0]["gics"]["industry"], "Aerospace");

        let lists_bbb = find_companies(&pool, &pool, None, None, Some("BBB"))
            .await
            .unwrap();
        assert_eq!(
            lists_bbb
                .iter()
                .map(|c| c["ticker"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["AAA", "DDD"],
            "a company without a gics fact is found, an unregistered one is not"
        );
        assert_eq!(lists_bbb[0]["lists_as_competitor"]["why"], "same customers");
        assert!(lists_bbb[1]["gics"].is_null());
        let with_mic = find_companies(&pool, &pool, None, None, Some("BBB:XCSE"))
            .await
            .unwrap();
        assert!(with_mic.is_empty());
        let by_name = find_companies(&pool, &pool, None, None, Some("bee co"))
            .await
            .unwrap();
        assert_eq!(
            by_name
                .iter()
                .map(|c| c["ticker"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["AAA", "CCC", "DDD"]
        );
        let both_filters = find_companies(&pool, &pool, Some("Industrials"), None, Some("BBB"))
            .await
            .unwrap();
        assert_eq!(both_filters.len(), 1);
        assert!(find_companies(&pool, &pool, Some("Utilities"), None, None)
            .await
            .unwrap()
            .is_empty());
    }
}
