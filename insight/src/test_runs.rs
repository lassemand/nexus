//! Read-only queries over the analyst's test runs (the `analyst` database, NEX-316).
//!
//! A test run replays a company's latest released report as if it were about to
//! come out: the kernel is prepared from information before the report, run on
//! the real release, and the trade is simulated from historical 1-minute bars.
//! The results emulate the past, so they are never mixed with the live analyst's
//! decisions and trades. Every query is a plain `SELECT`.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

/// The banner every test run carries.
pub const BANNER: &str = "TEST RUN: emulated past report, not live results";

/// The default and the largest number of runs `list_analyst_tests` returns.
pub const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 100;

fn parse(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// The test runs matching the filters, newest first.
pub async fn list_tests(
    pool: &PgPool,
    ticker: Option<&str>,
    since: Option<DateTime<Utc>>,
    limit: Option<i64>,
) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<ListRow> = sqlx::query_as(
        r#"
        SELECT r.id, r.ticker, r.exchange_mic, r.status, r.title, r.report_kind, r.fiscal_period,
               r.published_at, r.cutoff, r.created_at, r.finished_at,
               d.decision, t.status AS trade_status, t.pnl_pct::text AS pnl_pct,
               jsonb_array_length(r.lookahead_flags)::bigint AS flagged_urls,
               EXTRACT(EPOCH FROM (r.finished_at - r.created_at))::float8 AS duration_seconds,
               r.error
        FROM test_runs r
        LEFT JOIN test_decisions d ON d.test_run_id = r.id
        LEFT JOIN test_trades t ON t.test_run_id = r.id
        WHERE ($1::text IS NULL OR r.ticker = $1)
          AND ($2::timestamptz IS NULL OR r.created_at >= $2)
        ORDER BY r.created_at DESC, r.id DESC
        LIMIT $3
        "#,
    )
    .bind(ticker)
    .bind(since)
    .bind(limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "banner": BANNER,
                "test_id": r.id,
                "ticker": r.ticker,
                "exchange_mic": r.exchange_mic,
                "status": r.status,
                "report": {
                    "title": r.title,
                    "kind": r.report_kind,
                    "fiscal_period": r.fiscal_period,
                    "published_at": r.published_at,
                },
                "cutoff": r.cutoff,
                "decision": r.decision,
                "shadow": r.decision.as_deref().map(|d| d != "buy"),
                "trade_status": r.trade_status,
                "pnl_pct": r.pnl_pct,
                "flagged_urls": r.flagged_urls,
                "duration_seconds": r.duration_seconds,
                "created_at": r.created_at,
                "finished_at": r.finished_at,
                "error": r.error,
            })
        })
        .collect())
}

#[derive(sqlx::FromRow)]
struct ListRow {
    id: i64,
    ticker: String,
    exchange_mic: String,
    status: String,
    title: Option<String>,
    report_kind: String,
    fiscal_period: Option<String>,
    published_at: DateTime<Utc>,
    cutoff: DateTime<Utc>,
    created_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    decision: Option<String>,
    trade_status: Option<String>,
    pnl_pct: Option<String>,
    flagged_urls: Option<i64>,
    duration_seconds: Option<f64>,
    error: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DetailRow {
    id: i64,
    ticker: String,
    exchange_mic: String,
    status: String,
    news_id: String,
    lang: String,
    report_kind: String,
    fiscal_period: Option<String>,
    title: Option<String>,
    published_at: DateTime<Utc>,
    cutoff: DateTime<Utc>,
    web_allowed: bool,
    web_urls: Option<String>,
    lookahead_flags: Option<String>,
    error: Option<String>,
    created_at: DateTime<Utc>,
    preparing_at: Option<DateTime<Utc>>,
    deciding_at: Option<DateTime<Utc>>,
    simulating_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    kernel_id: Option<i64>,
    kernel_json: Option<String>,
    rejection_reason: Option<String>,
    checks: Option<String>,
    decision: Option<String>,
    reason: Option<String>,
    metrics: Option<String>,
    drivers: Option<String>,
    kernel_micros: Option<i64>,
    decision_error: Option<String>,
    decided_at: Option<DateTime<Utc>>,
    trade_id: Option<i64>,
    trade_status: Option<String>,
    price_kind: Option<String>,
    entry_planned_at: Option<DateTime<Utc>>,
    entry_at: Option<DateTime<Utc>>,
    entry_price: Option<String>,
    exit_planned_at: Option<DateTime<Utc>>,
    exit_at: Option<DateTime<Utc>>,
    exit_price: Option<String>,
    pnl_per_share: Option<String>,
    pnl_pct: Option<String>,
    trade_detail: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ObservationRow {
    horizon: String,
    planned_at: Option<DateTime<Utc>>,
    observed_at: Option<DateTime<Utc>>,
    price: Option<String>,
    pnl_pct: Option<String>,
    status: String,
}

fn text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn role_rank(role: &str) -> u8 {
    match role {
        "primary" => 0,
        "secondary" => 1,
        "context" => 2,
        _ => 3,
    }
}

/// One row per metric the kernel declared or the decision used, primary first:
/// role, why, the expectation with its source and date, what was found, the
/// surprise and the effect on the decision.
pub fn metric_rows(kernel: &Value, metrics: &Value, drivers: &Value) -> Vec<Value> {
    let declared = items(kernel, "metrics");
    let found_metrics = metrics.as_array().map_or(&[][..], Vec::as_slice);
    let drivers = drivers.as_array().map_or(&[][..], Vec::as_slice);
    let find = |list: &[Value], key: &str| {
        list.iter()
            .find(|v| text(v, "key").as_deref() == Some(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut keys: Vec<String> = declared.iter().filter_map(|m| text(m, "key")).collect();
    for driver in drivers {
        if let Some(key) = text(driver, "key") {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    let mut rows: Vec<Value> = keys
        .into_iter()
        .map(|key| {
            let declared = find(declared, &key);
            let driver = find(drivers, &key);
            let metric = find(found_metrics, &key);
            let expectation = declared.get("expected").cloned().unwrap_or(Value::Null);
            let unit = text(&expectation, "unit").or_else(|| text(&metric, "unit"));
            json!({
                "role": text(&declared, "role"),
                "metric": key,
                "why": text(&declared, "why"),
                "expected": {
                    "value": text(&driver, "expected").or_else(|| text(&expectation, "value")),
                    "unit": unit,
                    "source": text(&expectation, "source"),
                    "source_date": text(&expectation, "source_date"),
                },
                "found": text(&driver, "found").or_else(|| text(&metric, "current")),
                "surprise": text(&driver, "surprise"),
                "surprise_unit": if text(&metric, "unit").or(unit).as_deref().map(str::trim) == Some("%") {
                    "percentage points"
                } else {
                    "relative percent"
                },
                "verdict": text(&driver, "verdict"),
                "effect": text(&driver, "effect"),
            })
        })
        .collect();
    rows.sort_by_key(|row| role_rank(row["role"].as_str().unwrap_or("")));
    rows
}

/// One test run with what the CLI's report shows: the banner, the report and
/// cutoff, the decision rule, the metrics with role, why, expected, found,
/// surprise and effect, the decision, the simulated trade with its observations
/// and the flagged URLs. `None` for an unknown id.
pub async fn get_test(pool: &PgPool, test_id: i64) -> sqlx::Result<Option<Value>> {
    let row: Option<DetailRow> = sqlx::query_as(
        r#"
        SELECT r.id, r.ticker, r.exchange_mic, r.status, r.news_id, r.lang, r.report_kind,
               r.fiscal_period, r.title, r.published_at, r.cutoff, r.web_allowed,
               r.web_urls::text AS web_urls, r.lookahead_flags::text AS lookahead_flags, r.error,
               r.created_at, r.preparing_at, r.deciding_at, r.simulating_at, r.finished_at,
               k.id AS kernel_id, (k.metadata->'kernel')::text AS kernel_json, k.rejection_reason,
               p.checks::text AS checks,
               d.decision, d.reason, d.metrics::text AS metrics, d.drivers::text AS drivers,
               d.kernel_micros, d.error AS decision_error, d.decided_at,
               t.id AS trade_id, t.status AS trade_status, t.price_kind, t.entry_planned_at,
               t.entry_at, t.entry_price::text AS entry_price, t.exit_planned_at, t.exit_at,
               t.exit_price::text AS exit_price, t.pnl_per_share::text AS pnl_per_share,
               t.pnl_pct::text AS pnl_pct, t.detail AS trade_detail
        FROM test_runs r
        LEFT JOIN kernels k ON k.test_run_id = r.id
        LEFT JOIN prep_runs p ON p.test_run_id = r.id
        LEFT JOIN test_decisions d ON d.test_run_id = r.id
        LEFT JOIN test_trades t ON t.test_run_id = r.id
        WHERE r.id = $1
        "#,
    )
    .bind(test_id)
    .fetch_optional(pool)
    .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    let observations: Vec<ObservationRow> = match r.trade_id {
        Some(trade_id) => {
            sqlx::query_as(
                "SELECT horizon, planned_at, observed_at, price::text AS price, \
                        pnl_pct::text AS pnl_pct, status \
                 FROM test_observations WHERE trade_id = $1 ORDER BY planned_at, id",
            )
            .bind(trade_id)
            .fetch_all(pool)
            .await?
        }
        None => Vec::new(),
    };

    let kernel = parse(r.kernel_json);
    let metrics = parse(r.metrics);
    let drivers = parse(r.drivers);
    let flagged = parse(r.lookahead_flags);
    let web_urls = parse(r.web_urls);
    let checks = parse(r.checks);
    let shadow = r.decision.as_deref().map(|d| d != "buy");
    let trade = r.trade_status.as_ref().map(|status| {
        json!({
            "status": status,
            "price_kind": r.price_kind,
            "price_note": "1-minute bar high (entry) and low (exit), not real quotes",
            "entry_planned_at": r.entry_planned_at,
            "entry_at": r.entry_at,
            "entry_price": r.entry_price,
            "exit_planned_at": r.exit_planned_at,
            "exit_at": r.exit_at,
            "exit_price": r.exit_price,
            "pnl_per_share": r.pnl_per_share,
            "pnl_pct": r.pnl_pct,
            "detail": r.trade_detail,
            "shadow": shadow,
            "observations": observations.iter().map(|o| json!({
                "horizon": o.horizon,
                "planned_at": o.planned_at,
                "observed_at": o.observed_at,
                "price": o.price,
                "pnl_pct": o.pnl_pct,
                "status": o.status,
            })).collect::<Vec<_>>(),
        })
    });
    let flagged_count = flagged.as_array().map_or(0, Vec::len);
    Ok(Some(json!({
        "banner": BANNER,
        "emulated": true,
        "test_id": r.id,
        "status": r.status,
        "company": {"ticker": r.ticker, "exchange_mic": r.exchange_mic},
        "report": {
            "title": r.title,
            "kind": r.report_kind,
            "fiscal_period": r.fiscal_period,
            "news_id": r.news_id,
            "lang": r.lang,
            "published_at": r.published_at,
        },
        "cutoff": r.cutoff,
        "web": {
            "allowed": r.web_allowed,
            "note": r.web_allowed.then_some("web allowed: may contain look-ahead"),
            "calls": web_urls.as_array().map_or(0, Vec::len),
            "flagged_url_count": flagged_count,
            "flagged_urls": flagged,
        },
        "error": r.error,
        "times": {
            "created_at": r.created_at,
            "preparing_at": r.preparing_at,
            "deciding_at": r.deciding_at,
            "simulating_at": r.simulating_at,
            "finished_at": r.finished_at,
        },
        "kernel": r.kernel_id.map(|id| json!({
            "id": id,
            "rejection_reason": r.rejection_reason,
            "failed_checks": checks.get("failures").cloned().unwrap_or_else(|| json!([])),
        })),
        "decision_rule": kernel.get("decision_rule").cloned().unwrap_or(Value::Null),
        "metrics": metric_rows(&kernel, &metrics, &drivers),
        "decision": r.decision.as_ref().map(|decision| json!({
            "decision": decision,
            "shadow": shadow,
            "reason": r.reason,
            "error": r.decision_error,
            "kernel_micros": r.kernel_micros,
            "decided_at": r.decided_at,
        })),
        "trade": trade,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPool;

    async fn run(pool: &PgPool, ticker: &str, status: &str, created: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO test_runs (ticker, exchange_mic, status, news_id, lang, report_kind, fiscal_period,
                                    title, published_at, cutoff, created_at, finished_at, lookahead_flags)
             VALUES ($1, 'XSTO', $2, 'n-' || $1, 'en', 'interim', '2026-Q3', 'Interim report Q3',
                     $3::timestamptz, $3::timestamptz - interval '12 hours', $3::timestamptz,
                     $3::timestamptz + interval '20 minutes',
                     '[{\"url\":\"https://x.example/a\",\"reason\":\"dated 2026-10-21\"}]')
             RETURNING id",
        )
        .bind(ticker)
        .bind(status)
        .bind(created)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    const KERNEL_JSON: &str = r#"{"kernel":{"decision_rule":"Buy when orders beat the outlook.",
        "metrics":[
          {"key":"net_sales","role":"context","why":""},
          {"key":"orders","role":"primary","why":"orders lead revenue",
           "expected":{"value":"3.0","unit":"%","source":"Q2 outlook","source_date":"2026-07-17"}}]}}"#;

    async fn kernel(pool: &PgPool, test_run: i64, status: &str, reason: Option<&str>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO kernels (test_run_id, version, source, wasm, sha256, metadata, status, rejection_reason, created_at)
             VALUES ($1, 1, 'fn find() {}', '\\x0061736d', 'abc', $2::jsonb, $3, $4, now())
             RETURNING id",
        )
        .bind(test_run)
        .bind(KERNEL_JSON)
        .bind(status)
        .bind(reason)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn decide(pool: &PgPool, test_run: i64, kernel: i64, decision: &str) {
        sqlx::query(
            "INSERT INTO test_decisions (test_run_id, kernel_id, decision, reason, metrics, drivers, kernel_micros, decided_at)
             VALUES ($1, $2, $3, 'orders beat', $4::jsonb, $5::jsonb, 120, now())",
        )
        .bind(test_run)
        .bind(kernel)
        .bind(decision)
        .bind(r#"[{"key":"orders","current":"5.1","unit":"%"}]"#)
        .bind(r#"[{"key":"orders","expected":"3.0","found":"5.1","surprise":"2.1","verdict":"beat","effect":"supports_buy"}]"#)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn trade(pool: &PgPool, test_run: i64, decision: &str, status: &str, pnl: Option<&str>) {
        let trade: i64 = sqlx::query_scalar(
            "INSERT INTO test_trades (test_run_id, decision, status, price_kind, entry_at, entry_price,
                                      exit_at, exit_price, pnl_pct, created_at)
             VALUES ($1, $2, $3, 'trade', CASE WHEN $4::numeric IS NULL THEN NULL ELSE now() END, 100,
                     CASE WHEN $4::numeric IS NULL THEN NULL ELSE now() END, 102, $4::numeric, now())
             RETURNING id",
        )
        .bind(test_run)
        .bind(decision)
        .bind(status)
        .bind(pnl)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO test_observations (trade_id, horizon, planned_at, observed_at, price, pnl_pct, status)
             VALUES ($1, '5m', now(), now(), 101, 1.0, 'observed')",
        )
        .bind(trade)
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn listing_filters_by_ticker_and_time_and_limits(pool: PgPool) {
        let a = run(&pool, "AAA", "done", "2026-10-01T10:00:00Z").await;
        let k = kernel(&pool, a, "spent", None).await;
        decide(&pool, a, k, "buy").await;
        trade(&pool, a, "buy", "closed", Some("2.0")).await;
        run(&pool, "BBB", "preparing", "2026-10-02T10:00:00Z").await;
        run(&pool, "AAA", "rejected", "2026-10-03T10:00:00Z").await;

        let all = list_tests(&pool, None, None, None).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0]["status"], "rejected", "newest first");
        assert_eq!(all[0]["banner"], BANNER);
        assert_eq!(all[0]["flagged_urls"], 1);
        assert_eq!(all[0]["duration_seconds"], 1200.0);

        let done = list_tests(&pool, Some("AAA"), None, None).await.unwrap();
        assert_eq!(done.len(), 2);
        let first = done.iter().find(|r| r["test_id"] == a).unwrap();
        assert_eq!(first["decision"], "buy");
        assert_eq!(first["shadow"], false);
        assert_eq!(first["pnl_pct"], "2.0000");

        let since = "2026-10-02T00:00:00Z".parse().unwrap();
        assert_eq!(
            list_tests(&pool, None, Some(since), None)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            list_tests(&pool, None, None, Some(1)).await.unwrap().len(),
            1
        );
        assert_eq!(
            list_tests(&pool, None, None, Some(10_000))
                .await
                .unwrap()
                .len(),
            3
        );
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_done_run_shows_rule_metrics_decision_trade_and_flags(pool: PgPool) {
        let id = run(&pool, "AAA", "done", "2026-10-01T10:00:00Z").await;
        let k = kernel(&pool, id, "spent", None).await;
        decide(&pool, id, k, "buy").await;
        trade(&pool, id, "buy", "closed", Some("2.0")).await;

        let test = get_test(&pool, id).await.unwrap().unwrap();
        assert_eq!(test["banner"], BANNER);
        assert_eq!(test["decision_rule"], "Buy when orders beat the outlook.");
        assert_eq!(test["report"]["title"], "Interim report Q3");
        assert_eq!(test["web"]["flagged_url_count"], 1);
        assert_eq!(test["web"]["note"], "web allowed: may contain look-ahead");
        let metrics = test["metrics"].as_array().unwrap();
        assert_eq!(metrics[0]["metric"], "orders", "primary first");
        assert_eq!(metrics[0]["role"], "primary");
        assert_eq!(metrics[0]["why"], "orders lead revenue");
        assert_eq!(metrics[0]["expected"]["source"], "Q2 outlook");
        assert_eq!(metrics[0]["expected"]["source_date"], "2026-07-17");
        assert_eq!(metrics[0]["found"], "5.1");
        assert_eq!(metrics[0]["surprise"], "2.1");
        assert_eq!(metrics[0]["surprise_unit"], "percentage points");
        assert_eq!(metrics[0]["effect"], "supports_buy");
        assert_eq!(metrics[1]["metric"], "net_sales");
        assert!(metrics[1]["found"].is_null());
        assert_eq!(test["decision"]["decision"], "buy");
        assert_eq!(test["decision"]["shadow"], false);
        assert_eq!(test["trade"]["status"], "closed");
        assert_eq!(test["trade"]["pnl_pct"], "2.0000");
        assert_eq!(test["trade"]["observations"][0]["horizon"], "5m");
        assert!(test["trade"]["price_note"]
            .as_str()
            .unwrap()
            .contains("not real quotes"));
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_rejected_run_shows_its_failed_checks_and_no_decision(pool: PgPool) {
        let id = run(&pool, "AAA", "rejected", "2026-10-01T10:00:00Z").await;
        let k = kernel(&pool, id, "rejected", Some("2 checks failed")).await;
        sqlx::query(
            "INSERT INTO prep_runs (test_run_id, attempt, outcome, kernel_id, checks, started_at, prepared_for_at)
             VALUES ($1, 1, 'rejected', $2, $3::jsonb, now(), now())",
        )
        .bind(id)
        .bind(k)
        .bind(r#"{"failures":[{"check":"roles","detail":"no primary metric"},{"check":"mechanism","key":"m"}]}"#)
        .execute(&pool)
        .await
        .expect("prep run");

        let test = get_test(&pool, id).await.unwrap().unwrap();
        assert_eq!(test["status"], "rejected");
        assert_eq!(test["kernel"]["rejection_reason"], "2 checks failed");
        let failures = test["kernel"]["failed_checks"].as_array().unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0]["check"], "roles");
        assert!(test["decision"].is_null() && test["trade"].is_null());
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn a_run_with_no_history_says_so_and_has_no_prices(pool: PgPool) {
        let id = run(&pool, "AAA", "done", "2026-10-01T10:00:00Z").await;
        let k = kernel(&pool, id, "spent", None).await;
        decide(&pool, id, k, "no_buy").await;
        trade(&pool, id, "no_buy", "no_history", None).await;

        let test = get_test(&pool, id).await.unwrap().unwrap();
        assert_eq!(test["trade"]["status"], "no_history");
        assert!(test["trade"]["pnl_pct"].is_null());
        assert_eq!(test["decision"]["shadow"], true);
        assert_eq!(test["trade"]["shadow"], true);
    }

    #[sqlx::test(migrations = "../analyst/migrations")]
    async fn an_unknown_test_id_is_none(pool: PgPool) {
        assert!(get_test(&pool, 404).await.unwrap().is_none());
    }

    #[test]
    fn metric_rows_join_declared_found_and_driver() {
        let kernel = json!({"metrics": [{"key": "a", "role": "secondary"}, {"key": "b", "role": "primary", "why": "w"}]});
        let rows = metric_rows(
            &kernel,
            &json!([]),
            &json!([{"key": "c", "verdict": "missing", "effect": "veto"}]),
        );
        let keys: Vec<_> = rows.iter().map(|r| r["metric"].as_str().unwrap()).collect();
        assert_eq!(keys, ["b", "a", "c"]);
        assert_eq!(rows[2]["effect"], "veto");
        assert!(rows[2]["role"].is_null());
    }
}
