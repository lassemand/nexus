//! Read-only queries over the analyst's kernels (the `analyst` database, NEX-309).
//!
//! A kernel is the small WASM program the analyst prepares for one report: `find`
//! reads the report's figures and `decide` turns them into buy, no_buy or
//! abstain. Nothing here selects the WASM bytes, and every query is a plain
//! `SELECT`. Source, tests and the transcript are returned only when asked for,
//! and only while they are kept (the analyst clears them 30 days after a kernel is
//! finished).

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::gunzip::gunzip_limited;

/// The default and the largest number of kernels `list_analyst_kernels` returns.
pub const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 100;

/// The most source or transcript text returned, in bytes.
pub const TEXT_LIMIT: usize = 200 * 1024;

/// The most decisions `get_analyst_kernel_results` returns.
const RESULT_LIMIT: i64 = 500;

/// One kernel in a listing.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct KernelSummary {
    id: i64,
    ticker: String,
    exchange_mic: String,
    fiscal_period: Option<String>,
    expected_date: NaiveDate,
    version: i32,
    status: String,
    created_at: DateTime<Utc>,
    accepted_at: Option<DateTime<Utc>>,
    image: Option<String>,
    run_outcome: Option<String>,
    cpu_seconds: Option<f64>,
    wall_seconds: Option<f64>,
    turns: Option<i32>,
    wasm_bytes: Option<i32>,
    declared_metrics: Value,
    metrics: Value,
    test_run_id: Option<i64>,
    code_available: bool,
}

#[derive(sqlx::FromRow)]
struct KernelSummaryRow {
    id: i64,
    ticker: String,
    exchange_mic: String,
    fiscal_period: Option<String>,
    expected_date: NaiveDate,
    version: i32,
    status: String,
    created_at: DateTime<Utc>,
    accepted_at: Option<DateTime<Utc>>,
    image: Option<String>,
    run_outcome: Option<String>,
    cpu_seconds: Option<f64>,
    wall_seconds: Option<f64>,
    turns: Option<i32>,
    wasm_bytes: Option<i32>,
    declared_metrics: Option<String>,
    metrics: Option<String>,
    test_run_id: Option<i64>,
    code_available: bool,
}

impl From<KernelSummaryRow> for KernelSummary {
    fn from(row: KernelSummaryRow) -> Self {
        KernelSummary {
            id: row.id,
            ticker: row.ticker,
            exchange_mic: row.exchange_mic,
            fiscal_period: row.fiscal_period,
            expected_date: row.expected_date,
            version: row.version,
            status: row.status,
            created_at: row.created_at,
            accepted_at: row.accepted_at,
            image: row.image,
            run_outcome: row.run_outcome,
            cpu_seconds: row.cpu_seconds,
            wall_seconds: row.wall_seconds,
            turns: row.turns,
            wasm_bytes: row.wasm_bytes,
            declared_metrics: parse_json(row.declared_metrics),
            metrics: metric_roles(&parse_json(row.metrics)),
            test_run_id: row.test_run_id,
            code_available: row.code_available,
        }
    }
}

fn parse_json(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Each declared metric reduced to its key, role and `why` (the mechanism: how a
/// deviation from the expectation moves the share price), from `kernel.json`'s
/// `metrics` array.
fn metric_roles(metrics: &Value) -> Value {
    let rows: Vec<Value> = metrics
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|m| {
            json!({
                "key": m.get("key"),
                "role": m.get("role"),
                "why": m.get("why"),
            })
        })
        .collect();
    Value::Array(rows)
}

/// The kernels matching the filters, newest first. Test kernels (those of an
/// emulated test run) are left out unless `include_tests`.
pub async fn list_kernels(
    pool: &PgPool,
    ticker: Option<&str>,
    mic: Option<&str>,
    since: Option<DateTime<Utc>>,
    status: Option<&str>,
    limit: Option<i64>,
    include_tests: bool,
) -> sqlx::Result<Vec<KernelSummary>> {
    let rows: Vec<KernelSummaryRow> = sqlx::query_as(
        r#"
        SELECT k.id, COALESCE(t.ticker, tr.ticker) AS ticker,
               COALESCE(t.exchange_mic, tr.exchange_mic) AS exchange_mic,
               COALESCE(t.fiscal_period, tr.fiscal_period) AS fiscal_period,
               COALESCE(t.expected_date, (tr.published_at AT TIME ZONE 'UTC')::date) AS expected_date,
               k.version, k.status,
               k.created_at, k.accepted_at, pr.image, pr.outcome AS run_outcome, pr.cpu_seconds,
               pr.wall_seconds, pr.turns, pr.wasm_bytes,
               jsonb_path_query_array(k.metadata, '$.kernel.metrics[*].key')::text AS declared_metrics,
               (k.metadata->'kernel'->'metrics')::text AS metrics,
               k.test_run_id,
               (k.code_cleared_at IS NULL) AS code_available
        FROM kernels k
        LEFT JOIN report_targets t ON t.id = k.target_id
        LEFT JOIN test_runs tr ON tr.id = k.test_run_id
        LEFT JOIN prep_runs pr ON pr.kernel_id = k.id
        WHERE ($1::text IS NULL OR COALESCE(t.ticker, tr.ticker) = $1)
          AND ($2::text IS NULL OR COALESCE(t.exchange_mic, tr.exchange_mic) = $2)
          AND ($3::timestamptz IS NULL OR k.created_at >= $3)
          AND ($4::text IS NULL OR k.status = $4)
          AND ($6 OR k.test_run_id IS NULL)
        ORDER BY k.created_at DESC, k.id DESC
        LIMIT $5
        "#,
    )
    .bind(ticker)
    .bind(mic)
    .bind(since)
    .bind(status)
    .bind(limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT))
    .bind(include_tests)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(KernelSummary::from).collect())
}

#[derive(sqlx::FromRow)]
struct KernelDetailRow {
    id: i64,
    version: i32,
    status: String,
    rejection_reason: Option<String>,
    sha256: String,
    created_at: DateTime<Utc>,
    accepted_at: Option<DateTime<Utc>>,
    closed_at: Option<DateTime<Utc>>,
    code_cleared_at: Option<DateTime<Utc>>,
    ticker: String,
    exchange_mic: String,
    fiscal_period: Option<String>,
    expected_date: NaiveDate,
    test_run_id: Option<i64>,
    kernel_json: Option<String>,
    fixtures: Option<String>,
    tests: Option<String>,
    source: Option<String>,
    run_id: Option<i64>,
    attempt: Option<i32>,
    outcome: Option<String>,
    detail: Option<String>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    image: Option<String>,
    claude_code_version: Option<String>,
    model: Option<String>,
    cpu_seconds: Option<f64>,
    memory_peak_bytes: Option<i64>,
    wall_seconds: Option<f64>,
    fetch_seconds: Option<f64>,
    claude_seconds: Option<f64>,
    build_seconds: Option<f64>,
    turns: Option<i32>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    wasm_bytes: Option<i32>,
    source_lines: Option<i32>,
    source_bytes: Option<i32>,
    declared_metrics: Option<i32>,
    fixture_count: Option<i32>,
    decision_cases: Option<i32>,
    checks: Option<String>,
}

#[derive(sqlx::FromRow)]
struct TranscriptRow {
    transcript: Vec<u8>,
    truncated: bool,
}

/// The distinct checks that failed, from the stored validator result.
fn failed_checks(checks: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(failures) = checks.get("failures").and_then(Value::as_array) {
        for failure in failures {
            if let Some(name) = failure.get("check").and_then(Value::as_str) {
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
            }
        }
    }
    names
}

fn clip(text: &str) -> (String, bool) {
    if text.len() <= TEXT_LIMIT {
        return (text.to_owned(), false);
    }
    let mut end = TEXT_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn text_json(text: &str, what: &str) -> Value {
    let (clipped, truncated) = clip(text);
    let mut value = json!({ "text": clipped });
    if truncated {
        value["note"] = json!(format!(
            "{what} truncated to {} KiB of {} KiB",
            TEXT_LIMIT / 1024,
            text.len() / 1024
        ));
    }
    value
}

/// The value itself when its JSON text fits [`TEXT_LIMIT`], else its text cut at the limit with a note.
fn bounded(value: Value, what: &str) -> Value {
    let text = value.to_string();
    if text.len() <= TEXT_LIMIT {
        value
    } else {
        text_json(&text, what)
    }
}

/// One kernel with its `kernel.json`, checks and run stats; `None` for an unknown id.
///
/// The source, tests and transcript are included only on request, and replaced by a
/// "code cleared" note once the analyst has cleared them.
pub async fn get_kernel(
    pool: &PgPool,
    kernel_id: i64,
    include_source: bool,
    include_transcript: bool,
    include_tests: bool,
) -> sqlx::Result<Option<Value>> {
    let row: Option<KernelDetailRow> = sqlx::query_as(
        r#"
        SELECT k.id, k.version, k.status, k.rejection_reason, k.sha256, k.created_at, k.accepted_at,
               k.closed_at, k.code_cleared_at, COALESCE(t.ticker, tr.ticker) AS ticker,
               COALESCE(t.exchange_mic, tr.exchange_mic) AS exchange_mic,
               COALESCE(t.fiscal_period, tr.fiscal_period) AS fiscal_period,
               COALESCE(t.expected_date, (tr.published_at AT TIME ZONE 'UTC')::date) AS expected_date,
               k.test_run_id,
               (k.metadata->'kernel')::text AS kernel_json,
               (k.metadata->'fixtures')::text AS fixtures,
               (k.metadata->'tests')::text AS tests,
               CASE WHEN $2 THEN k.source END AS source,
               pr.id AS run_id, pr.attempt, pr.outcome, pr.detail, pr.started_at, pr.finished_at,
               pr.image, pr.claude_code_version, pr.model, pr.cpu_seconds, pr.memory_peak_bytes,
               pr.wall_seconds, pr.fetch_seconds, pr.claude_seconds, pr.build_seconds, pr.turns,
               pr.input_tokens, pr.output_tokens, pr.wasm_bytes, pr.source_lines, pr.source_bytes,
               pr.declared_metrics, pr.fixtures AS fixture_count, pr.decision_cases, pr.checks::text AS checks
        FROM kernels k
        LEFT JOIN report_targets t ON t.id = k.target_id
        LEFT JOIN test_runs tr ON tr.id = k.test_run_id
        LEFT JOIN prep_runs pr ON pr.kernel_id = k.id
        WHERE k.id = $1 AND ($3 OR k.test_run_id IS NULL)
        "#,
    )
    .bind(kernel_id)
    .bind(include_source)
    .bind(include_tests)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };

    let checks = parse_json(row.checks);
    let kernel_json = parse_json(row.kernel_json);
    let mut out = json!({
        "kernel": {
            "id": row.id,
            "test_run_id": row.test_run_id,
            "emulated": row.test_run_id.is_some().then_some("kernel of an emulated test run, not a live kernel; see get_analyst_test"),
            "version": row.version,
            "status": row.status,
            "rejection_reason": row.rejection_reason,
            "sha256": row.sha256,
            "created_at": row.created_at,
            "accepted_at": row.accepted_at,
            "closed_at": row.closed_at,
            "code_available": row.code_cleared_at.is_none(),
        },
        "target": {
            "ticker": row.ticker,
            "exchange_mic": row.exchange_mic,
            "fiscal_period": row.fiscal_period,
            "expected_date": row.expected_date,
        },
        "metrics": metric_roles(kernel_json.get("metrics").unwrap_or(&Value::Null)),
        "kernel_json": kernel_json,
        "fixtures": parse_json(row.fixtures),
        "checks": checks,
        "failed_checks": failed_checks(&checks),
        "run": row.run_id.map(|id| json!({
            "id": id,
            "attempt": row.attempt,
            "outcome": row.outcome,
            "detail": row.detail,
            "started_at": row.started_at,
            "finished_at": row.finished_at,
            "image": row.image,
            "claude_code_version": row.claude_code_version,
            "model": row.model,
            "cpu_seconds": row.cpu_seconds,
            "memory_peak_bytes": row.memory_peak_bytes,
            "wall_seconds": row.wall_seconds,
            "fetch_seconds": row.fetch_seconds,
            "claude_seconds": row.claude_seconds,
            "build_seconds": row.build_seconds,
            "turns": row.turns,
            "input_tokens": row.input_tokens,
            "output_tokens": row.output_tokens,
            "wasm_bytes": row.wasm_bytes,
            "source_lines": row.source_lines,
            "source_bytes": row.source_bytes,
            "declared_metrics": row.declared_metrics,
            "fixtures": row.fixture_count,
            "decision_cases": row.decision_cases,
        })),
    });

    if !include_source && !include_transcript {
        return Ok(Some(out));
    }
    if let Some(cleared) = row.code_cleared_at {
        let note = format!("code cleared on {}", cleared.format("%Y-%m-%d"));
        if include_source {
            out["source"] = json!({ "note": note });
            out["tests"] = json!({ "note": note });
        }
        if include_transcript {
            out["transcript"] = json!({ "note": note });
        }
        return Ok(Some(out));
    }
    if include_source {
        out["source"] = match row.source {
            Some(source) => text_json(&source, "source"),
            None => json!({ "note": "no source stored" }),
        };
        out["tests"] = match parse_json(row.tests) {
            Value::Null => json!({ "note": "no tests stored" }),
            tests => bounded(tests, "tests"),
        };
    }
    if include_transcript {
        out["transcript"] = match row.run_id {
            Some(run_id) => transcript(pool, run_id).await?,
            None => json!({ "note": "no run produced this kernel" }),
        };
    }
    Ok(Some(out))
}

async fn transcript(pool: &PgPool, run_id: i64) -> sqlx::Result<Value> {
    let row: Option<TranscriptRow> =
        sqlx::query_as("SELECT transcript, truncated FROM prep_transcripts WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let Some(row) = row else {
        return Ok(json!({ "note": "no transcript stored for this run" }));
    };
    Ok(match gunzip_limited(&row.transcript, TEXT_LIMIT) {
        Ok((bytes, cut)) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let mut value = json!({ "text": text });
            let mut notes = Vec::new();
            if cut {
                notes.push(format!("truncated to {} KiB", TEXT_LIMIT / 1024));
            }
            if row.truncated {
                notes.push("the Job cut the transcript before upload".to_owned());
            }
            if !notes.is_empty() {
                value["note"] = json!(notes.join("; "));
            }
            value
        }
        Err(error) => json!({ "note": format!("transcript unreadable: {error}") }),
    })
}

#[derive(sqlx::FromRow)]
struct ResultRow {
    decision_id: i64,
    news_id: String,
    lang: String,
    fiscal_period: Option<String>,
    published_at: DateTime<Utc>,
    decided_at: DateTime<Utc>,
    decision: String,
    reason: Option<String>,
    metrics: String,
    drivers: String,
    kernel_micros: Option<i64>,
    error: Option<String>,
    trace_id: Option<String>,
    trade_status: Option<String>,
    shadow: Option<bool>,
    hold_minutes: Option<String>,
    entry_at: Option<DateTime<Utc>>,
    entry_ask: Option<String>,
    entry_quote_source: Option<String>,
    exit_at: Option<DateTime<Utc>>,
    exit_bid: Option<String>,
    exit_quote_source: Option<String>,
    pnl_per_share: Option<String>,
    pnl_pct: Option<String>,
    currency: Option<String>,
}

/// The decisions a kernel made with the metrics it read, the drivers behind each
/// decision (which metric beat or missed its expectation and what that did) and
/// each simulated trade; `None` for an unknown kernel id, or a test kernel when
/// not `include_tests`. A test kernel has no live decisions: its emulated result
/// is `get_analyst_test`.
pub async fn kernel_results(
    pool: &PgPool,
    kernel_id: i64,
    include_tests: bool,
) -> sqlx::Result<Option<Value>> {
    let exists: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT id, test_run_id FROM kernels WHERE id = $1 AND ($2 OR test_run_id IS NULL)",
    )
    .bind(kernel_id)
    .bind(include_tests)
    .fetch_optional(pool)
    .await?;
    let Some((_, test_run_id)) = exists else {
        return Ok(None);
    };
    if let Some(test_run_id) = test_run_id {
        return Ok(Some(json!({
            "kernel_id": kernel_id,
            "test_run_id": test_run_id,
            "decisions": [],
            "note": "this kernel belongs to an emulated test run and made no live decisions; its emulated result is get_analyst_test",
        })));
    }
    let rows: Vec<ResultRow> = sqlx::query_as(
        r#"
        SELECT d.id AS decision_id, d.news_id, d.lang, d.fiscal_period, d.published_at, d.decided_at,
               d.decision, d.reason, d.metrics::text AS metrics, d.drivers::text AS drivers, d.kernel_micros, d.error, d.trace_id,
               st.status AS trade_status, st.shadow, st.hold_minutes::text AS hold_minutes, st.entry_at,
               st.entry_ask::text AS entry_ask, st.entry_quote_source, st.exit_at,
               st.exit_bid::text AS exit_bid, st.exit_quote_source,
               st.pnl_per_share::text AS pnl_per_share, st.pnl_pct::text AS pnl_pct, st.currency
        FROM decisions d
        LEFT JOIN sim_trades st ON st.decision_id = d.id
        WHERE d.kernel_id = $1
        ORDER BY d.published_at DESC, d.id DESC
        LIMIT $2
        "#,
    )
    .bind(kernel_id)
    .bind(RESULT_LIMIT)
    .fetch_all(pool)
    .await?;
    let decisions: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let trade = r.trade_status.as_ref().map(|status| {
                json!({
                    "status": status,
                    "shadow": r.shadow,
                    "hold_minutes": r.hold_minutes,
                    "entry_at": r.entry_at,
                    "entry_ask": r.entry_ask,
                    "entry_quote_source": r.entry_quote_source,
                    "exit_at": r.exit_at,
                    "exit_bid": r.exit_bid,
                    "exit_quote_source": r.exit_quote_source,
                    "pnl_per_share": r.pnl_per_share,
                    "pnl_pct": r.pnl_pct,
                    "currency": r.currency,
                })
            });
            json!({
                "decision_id": r.decision_id,
                "news_id": r.news_id,
                "lang": r.lang,
                "fiscal_period": r.fiscal_period,
                "published_at": r.published_at,
                "decided_at": r.decided_at,
                "decision": r.decision,
                "reason": r.reason,
                "metrics": serde_json::from_str::<Value>(&r.metrics).unwrap_or(Value::Null),
                "drivers": serde_json::from_str::<Value>(&r.drivers).unwrap_or(Value::Null),
                "kernel_micros": r.kernel_micros,
                "error": r.error,
                "trace_id": r.trace_id,
                "trade": trade,
            })
        })
        .collect();
    Ok(Some(
        json!({ "kernel_id": kernel_id, "decisions": decisions }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPool;

    const HELLO_GZ: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9,
        0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00, 0x85, 0x11, 0x4a, 0x0d, 0x0b, 0x00, 0x00,
        0x00,
    ];

    async fn target(pool: &PgPool, ticker: &str, mic: &str, event: i64) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO report_targets (ticker, exchange_mic, report_kind, fiscal_period, expected_date,
                expected_time_known, expected_at, signal_event_id, prep_due_at, created_at, updated_at)
             VALUES ($1, $2, 'interim', 'Q1 2026', '2026-05-01', true, '2026-05-01T06:00:00Z', $3,
                '2026-04-30T18:00:00Z', now(), now()) RETURNING id",
        )
        .bind(ticker)
        .bind(mic)
        .bind(event)
        .fetch_one(pool)
        .await
        .expect("target")
    }

    async fn kernel(pool: &PgPool, target: i64, version: i32, status: &str, created: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO kernels (target_id, version, source, wasm, sha256, metadata, status, created_at, accepted_at)
             VALUES ($1, $2, 'fn find() {}', '\\x0061736d', 'abc123',
                '{\"kernel\":{\"metrics\":[{\"key\":\"net_sales\"},{\"key\":\"ebit\"}]},\"tests\":\"#[test] fn t() {}\",\"fixtures\":[{\"news_id\":\"n1\"}]}',
                $3, $4::timestamptz, CASE WHEN $3 = 'accepted' THEN $4::timestamptz END)
             RETURNING id",
        )
        .bind(target)
        .bind(version)
        .bind(status)
        .bind(created)
        .fetch_one(pool)
        .await
        .expect("kernel")
    }

    async fn run(pool: &PgPool, target: i64, kernel: i64, outcome: &str, checks: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO prep_runs (target_id, started_at, finished_at, outcome, attempt, prepared_for_at,
                image, cpu_seconds, wall_seconds, turns, wasm_bytes, kernel_id, checks)
             VALUES ($1, now(), now(), $3, 1, now(), 'registry/prep:1.0', 12.5, 300.0, 40, 2048, $2, $4::jsonb)
             RETURNING id",
        )
        .bind(target)
        .bind(kernel)
        .bind(outcome)
        .bind(checks)
        .fetch_one(pool)
        .await
        .expect("run")
    }

    async fn decision(pool: &PgPool, kernel: i64, target: i64, news: &str, decision: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO decisions (target_id, kernel_id, news_id, ticker, exchange_mic, lang, fiscal_period,
                published_at, received_at, decided_at, decision, reason, metrics, kernel_micros, trace_id)
             VALUES ($2, $1, $3, 'AAA', 'XSTO', 'en', 'Q1 2026', '2026-05-01T06:00:00Z', '2026-05-01T06:00:01Z',
                '2026-05-01T06:00:01Z', $4, 'sales up', '[{\"key\":\"net_sales\",\"current\":\"10.5\"}]', 420,
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')
             RETURNING id",
        )
        .bind(kernel)
        .bind(target)
        .bind(news)
        .bind(decision)
        .fetch_one(pool)
        .await
        .expect("decision")
    }

    async fn trade(pool: &PgPool, decision: i64, pnl: &str) {
        sqlx::query(
            "INSERT INTO sim_trades (decision_id, ticker, exchange_mic, decision, shadow, published_at,
                hold_minutes, status, entry_ask, exit_bid, pnl_per_share, pnl_pct, currency,
                entry_quote_source, exit_quote_source)
             VALUES ($1, 'AAA', 'XSTO', 'buy', false, '2026-05-01T06:00:00Z', 30, 'closed', 100.0, 101.5, 1.5,
                $2::numeric, 'SEK', 'stream', 'stream')",
        )
        .bind(decision)
        .bind(pnl)
        .execute(pool)
        .await
        .expect("trade");
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn listing_filters_orders_and_limits(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let b = target(&pool, "BBB", "XHEL", 2).await;
        let k1 = kernel(&pool, a, 1, "rejected", "2026-04-30T10:00:00Z").await;
        let k2 = kernel(&pool, a, 2, "accepted", "2026-04-30T12:00:00Z").await;
        kernel(&pool, b, 1, "accepted", "2026-04-30T11:00:00Z").await;
        run(&pool, a, k2, "succeeded", "{}").await;

        let all = list_kernels(&pool, None, None, None, None, None, false)
            .await
            .expect("list");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, k2, "newest first");
        assert_eq!(all[0].image.as_deref(), Some("registry/prep:1.0"));
        assert_eq!(all[0].run_outcome.as_deref(), Some("succeeded"));
        assert_eq!(all[0].declared_metrics, json!(["net_sales", "ebit"]));
        assert!(all[0].code_available);

        let rejected = list_kernels(
            &pool,
            Some("AAA"),
            None,
            None,
            Some("rejected"),
            None,
            false,
        )
        .await
        .expect("list");
        assert_eq!(rejected.iter().map(|k| k.id).collect::<Vec<_>>(), [k1]);
        let helsinki = list_kernels(&pool, None, Some("XHEL"), None, None, None, false)
            .await
            .expect("list");
        assert_eq!(helsinki.len(), 1);
        let since = crate::analyst::parse_since("2026-04-30T11:30:00Z").expect("since");
        let recent = list_kernels(&pool, None, None, Some(since), None, None, false)
            .await
            .expect("list");
        assert_eq!(recent.len(), 1);
        let one = list_kernels(&pool, None, None, None, None, Some(1), false)
            .await
            .expect("list");
        assert_eq!(one.len(), 1);
        let clamped = list_kernels(&pool, None, None, None, None, Some(10_000), false)
            .await
            .expect("list");
        assert_eq!(clamped.len(), 3);
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_rejected_kernel_shows_its_failed_checks(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "rejected", "2026-04-30T10:00:00Z").await;
        run(
            &pool,
            a,
            k,
            "rejected",
            r#"{"failures":[{"check":"find","subject":"en:n1","key":"ebit","expected":"4.0","got":"5.0","detail":"x"},
                {"check":"find","subject":"en:n2"},{"check":"decide","subject":"case 1"}],"ran":{"find":2}}"#,
        )
        .await;
        let detail = get_kernel(&pool, k, false, false, false)
            .await
            .expect("get")
            .expect("found");
        assert_eq!(detail["failed_checks"], json!(["find", "decide"]));
        assert_eq!(
            detail["checks"]["failures"].as_array().map(Vec::len),
            Some(3)
        );
        assert_eq!(detail["run"]["outcome"], "rejected");
        assert_eq!(detail["kernel"]["sha256"], "abc123");
        assert_eq!(detail["kernel_json"]["metrics"][0]["key"], "net_sales");
        assert!(detail.get("source").is_none());
        assert!(detail.get("transcript").is_none());
        assert!(!detail.to_string().contains("fn find"));
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn source_tests_and_transcript_are_returned_on_request(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "accepted", "2026-04-30T10:00:00Z").await;
        let r = run(&pool, a, k, "succeeded", "{}").await;
        sqlx::query("INSERT INTO prep_transcripts (run_id, transcript, truncated, created_at) VALUES ($1, $2, true, now())")
            .bind(r)
            .bind(HELLO_GZ)
            .execute(&pool)
            .await
            .expect("transcript");
        let detail = get_kernel(&pool, k, true, true, false)
            .await
            .expect("get")
            .expect("found");
        assert_eq!(detail["source"]["text"], "fn find() {}");
        assert_eq!(detail["tests"], "#[test] fn t() {}");
        assert_eq!(detail["transcript"]["text"], "hello world");
        assert!(detail["transcript"]["note"]
            .as_str()
            .is_some_and(|n| n.contains("cut the transcript")));
        assert!(!detail.to_string().contains("0061736d"));
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_cleared_kernel_says_when_its_code_was_cleared(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "rejected", "2026-03-01T10:00:00Z").await;
        sqlx::query(
            "UPDATE kernels SET source = NULL, wasm = NULL, code_cleared_at = '2026-04-02T00:00:00Z',
                metadata = metadata - 'tests' WHERE id = $1",
        )
        .bind(k)
        .execute(&pool)
        .await
        .expect("clear");
        let detail = get_kernel(&pool, k, true, true, false)
            .await
            .expect("get")
            .expect("found");
        assert_eq!(detail["kernel"]["code_available"], false);
        assert_eq!(detail["source"]["note"], "code cleared on 2026-04-02");
        assert_eq!(detail["transcript"]["note"], "code cleared on 2026-04-02");
        assert_eq!(detail["kernel_json"]["metrics"][1]["key"], "ebit");
        let listed = list_kernels(&pool, None, None, None, None, None, false)
            .await
            .expect("list");
        assert!(!listed[0].code_available);
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn results_list_decisions_with_their_trades(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "accepted", "2026-04-30T10:00:00Z").await;
        let d = decision(&pool, k, a, "news-1", "buy").await;
        trade(&pool, d, "1.5000").await;
        decision(&pool, k, a, "news-2", "abstain").await;

        let results = kernel_results(&pool, k, false)
            .await
            .expect("results")
            .expect("found");
        let decisions = results["decisions"].as_array().expect("array");
        assert_eq!(decisions.len(), 2);
        let buy = decisions
            .iter()
            .find(|d| d["decision"] == "buy")
            .expect("buy");
        assert_eq!(buy["metrics"][0]["current"], "10.5");
        assert_eq!(buy["kernel_micros"], 420);
        assert_eq!(buy["trace_id"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(buy["trade"]["pnl_pct"], "1.5000");
        assert_eq!(buy["trade"]["entry_ask"], "100.000000");
        assert_eq!(buy["trade"]["entry_quote_source"], "stream");
        let abstain = decisions
            .iter()
            .find(|d| d["decision"] == "abstain")
            .expect("abstain");
        assert!(abstain["trade"].is_null());
    }

    /// An order announcement's trade (NEX-351) has no report decision, so it
    /// never shows among a kernel's results.
    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn order_trades_never_show_among_kernel_results(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "accepted", "2026-04-30T10:00:00Z").await;
        let d = decision(&pool, k, a, "news-1", "buy").await;
        trade(&pool, d, "1.5000").await;
        let order: i64 = sqlx::query_scalar(
            "INSERT INTO order_decisions (news_id, ticker, exchange_mic, published_at, received_at,
                decided_at, decision, reason)
             VALUES ('order-1', 'AAA', 'XSTO', '2026-05-01T06:00:00Z', '2026-05-01T06:00:01Z',
                '2026-05-01T06:00:01Z', 'buy', 'at_or_above_limit')
             RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .expect("order decision");
        sqlx::query(
            "INSERT INTO sim_trades (order_decision_id, ticker, exchange_mic, decision, shadow,
                published_at, hold_minutes, status, pnl_pct)
             VALUES ($1, 'AAA', 'XSTO', 'buy', false, '2026-05-01T06:00:00Z', 60, 'closed', 9.0)",
        )
        .bind(order)
        .execute(&pool)
        .await
        .expect("order trade");
        let results = kernel_results(&pool, k, false)
            .await
            .expect("results")
            .expect("found");
        let decisions = results["decisions"].as_array().expect("array");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["trade"]["pnl_pct"], "1.5000");
        assert!(!results.to_string().contains("order-1"));
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_kernel_without_decisions_has_an_empty_list(pool: PgPool) {
        let a = target(&pool, "AAA", "XSTO", 1).await;
        let k = kernel(&pool, a, 1, "accepted", "2026-04-30T10:00:00Z").await;
        let results = kernel_results(&pool, k, false)
            .await
            .expect("results")
            .expect("found");
        assert_eq!(results["decisions"], json!([]));
    }

    async fn test_kernel(pool: &PgPool) -> (i64, i64) {
        let test_run: i64 = sqlx::query_scalar(
            "INSERT INTO test_runs (ticker, exchange_mic, status, news_id, lang, report_kind, fiscal_period,
                                    published_at, cutoff, created_at)
             VALUES ('TTT', 'XSTO', 'done', 'n-t', 'en', 'interim', '2026-Q2', now(), now(), now())
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("test run");
        let kernel: i64 = sqlx::query_scalar(
            "INSERT INTO kernels (test_run_id, version, source, wasm, sha256, metadata, status, created_at)
             VALUES ($1, 1, 'fn find() {}', '\\x0061736d', 'def456',
                '{\"kernel\":{\"metrics\":[{\"key\":\"orders\",\"role\":\"primary\",\"why\":\"orders lead revenue\"}]}}',
                'spent', now())
             RETURNING id",
        )
        .bind(test_run)
        .fetch_one(pool)
        .await
        .expect("test kernel");
        (test_run, kernel)
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn live_views_exclude_test_kernels_unless_asked(pool: PgPool) {
        let t = target(&pool, "AAA", "XSTO", 1).await;
        let live = kernel(&pool, t, 1, "accepted", "2026-04-01T10:00:00Z").await;
        let (test_run, test) = test_kernel(&pool).await;

        let listed = list_kernels(&pool, None, None, None, None, None, false)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, live);
        assert!(listed[0].test_run_id.is_none());

        let all = list_kernels(&pool, None, None, None, None, None, true)
            .await
            .expect("list");
        assert_eq!(all.len(), 2);
        let emulated = all.iter().find(|k| k.id == test).expect("test kernel");
        assert_eq!(emulated.test_run_id, Some(test_run));
        assert_eq!(emulated.ticker, "TTT");
        assert_eq!(emulated.metrics[0]["role"], "primary");
        assert_eq!(emulated.metrics[0]["why"], "orders lead revenue");

        assert!(get_kernel(&pool, test, false, false, false)
            .await
            .expect("get")
            .is_none());
        let detail = get_kernel(&pool, test, false, false, true)
            .await
            .expect("get")
            .expect("test kernel when asked");
        assert_eq!(detail["kernel"]["test_run_id"], test_run);
        assert!(detail["kernel"]["emulated"].is_string());
        assert_eq!(detail["metrics"][0]["why"], "orders lead revenue");

        assert!(kernel_results(&pool, test, false)
            .await
            .expect("results")
            .is_none());
        let results = kernel_results(&pool, test, true)
            .await
            .expect("results")
            .expect("test kernel when asked");
        assert_eq!(results["test_run_id"], test_run);
        assert!(results["decisions"].as_array().expect("array").is_empty());
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_live_kernel_shows_roles_why_and_decision_drivers(pool: PgPool) {
        let t = target(&pool, "AAA", "XSTO", 1).await;
        let k: i64 = sqlx::query_scalar(
            "INSERT INTO kernels (target_id, version, source, wasm, sha256, metadata, status, created_at)
             VALUES ($1, 1, 'fn find() {}', '\\x0061736d', 'abc123',
                '{\"kernel\":{\"decision_rule\":\"rule\",\"metrics\":[{\"key\":\"net_sales\",\"role\":\"primary\",\"why\":\"sales drive the price\"}]}}',
                'accepted', now())
             RETURNING id",
        )
        .bind(t)
        .fetch_one(&pool)
        .await
        .expect("kernel");
        let d = decision(&pool, k, t, "n1", "buy").await;
        sqlx::query("UPDATE decisions SET drivers = $2::jsonb WHERE id = $1")
            .bind(d)
            .bind(r#"[{"key":"net_sales","expected":"10","found":"10.5","surprise":"5","verdict":"beat","effect":"supports_buy"}]"#)
            .execute(&pool)
            .await
            .expect("drivers");

        let listed = list_kernels(&pool, None, None, None, None, None, false)
            .await
            .expect("list");
        assert_eq!(listed[0].metrics[0]["role"], "primary");
        assert_eq!(listed[0].metrics[0]["why"], "sales drive the price");
        let detail = get_kernel(&pool, k, false, false, false)
            .await
            .expect("get")
            .expect("kernel");
        assert_eq!(detail["metrics"][0]["key"], "net_sales");
        let results = kernel_results(&pool, k, false)
            .await
            .expect("results")
            .expect("kernel");
        assert_eq!(
            results["decisions"][0]["drivers"][0]["effect"],
            "supports_buy"
        );
        assert_eq!(results["decisions"][0]["drivers"][0]["verdict"], "beat");
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn an_unknown_kernel_id_is_none(pool: PgPool) {
        assert!(get_kernel(&pool, 999, true, true, false)
            .await
            .expect("get")
            .is_none());
        assert!(kernel_results(&pool, 999, false)
            .await
            .expect("results")
            .is_none());
    }

    #[test]
    fn large_tests_are_cut_and_small_ones_are_kept_whole() {
        let small = json!({ "unit": "fn t() {}" });
        assert_eq!(bounded(small.clone(), "tests"), small);
        let large = json!({ "unit": "x".repeat(TEXT_LIMIT * 2) });
        let cut = bounded(large, "tests");
        assert!(cut["text"].as_str().is_some_and(|t| t.len() <= TEXT_LIMIT));
        assert!(cut["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("tests truncated")));
    }

    #[test]
    fn long_text_is_clipped_on_a_character_boundary() {
        let text = "é".repeat(TEXT_LIMIT);
        let (clipped, cut) = clip(&text);
        assert!(cut);
        assert!(clipped.len() <= TEXT_LIMIT);
        assert!(text_json(&text, "source")["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("source truncated")));
    }
}
