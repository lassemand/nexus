//! The SQL of the analyst's Grafana dashboards, run against a migrated database.
//!
//! Grafana's macros and variables are replaced by plain values (`tests/dashboards.rs`
//! only needs the SQL to parse, resolve every column and run). The "Analyst prep"
//! dashboard must read live data only: every reference to `prep_runs` or `kernels`
//! carries a `test_run_id IS NULL` filter.

use serde_json::Value;
use sqlx::{PgPool, Row};

const PREP: &str =
    include_str!("../../infra/charts/nexus/grafana/templates/dashboard-analyst-prep.yaml");
const TESTS: &str =
    include_str!("../../infra/charts/nexus/grafana/templates/dashboard-analyst-tests.yaml");

fn dashboard(template: &str) -> Value {
    let (_, body) = template
        .split_once(".json: |\n")
        .expect("a dashboard ConfigMap holds one JSON file");
    let json: String = body
        .lines()
        .map(|line| line.strip_prefix("    ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("{{ \"{{\" }}", "{{")
        .replace("{{ \"}}\" }}", "}}");
    serde_json::from_str(&json).expect("the dashboard is valid JSON once helm unescapes it")
}

fn replace_macro(sql: &str, name: &str, with: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while let Some(at) = rest.find(name) {
        out.push_str(&rest[..at]);
        let args = &rest[at + name.len()..];
        let mut depth = 1;
        let mut end = 0;
        for (i, c) in args.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push_str(&with(&args[..end]));
        rest = &args[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A query with Grafana's macros and variables replaced; `test_id` is the run
/// the "Run detail" panels show.
fn plain(sql: &str, test_id: i64) -> String {
    let sql = replace_macro(sql, "$__timeFilter(", |_| "true".to_owned());
    let sql = replace_macro(&sql, "$__timeGroupAlias(", |args| {
        let (column, interval) = args.split_once(',').expect("column and interval");
        let unit = if interval.contains("1h") {
            "hour"
        } else {
            "day"
        };
        format!("date_trunc('{unit}', {column}) AS \"time\"")
    });
    sql.replace("${test_id:sqlstring}", &format!("'{test_id}'"))
        .replace("$image", "'(none)'")
        .replace("$company", "'__all__'")
}

fn queries(dashboard: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for variable in dashboard["templating"]["list"]
        .as_array()
        .expect("variables")
    {
        if let Some(sql) = variable["query"].as_str() {
            found.push((format!("variable {}", variable["name"]), sql.to_owned()));
        }
    }
    for panel in dashboard["panels"].as_array().expect("panels") {
        for target in panel["targets"].as_array().map_or(&[][..], Vec::as_slice) {
            if let Some(sql) = target["rawSql"].as_str() {
                found.push((
                    panel["title"].as_str().unwrap_or("?").to_owned(),
                    sql.to_owned(),
                ));
            }
        }
    }
    found
}

fn references(sql: &str) -> usize {
    [
        "FROM prep_runs",
        "JOIN prep_runs",
        "FROM kernels",
        "JOIN kernels",
    ]
    .iter()
    .map(|needle| sql.matches(needle).count())
    .sum()
}

#[test]
fn the_prep_dashboard_reads_live_data_only() {
    let prep = dashboard(PREP);
    let all = queries(&prep);
    assert!(
        all.len() >= 30,
        "the dashboard's queries were found: {}",
        all.len()
    );
    for (title, sql) in &all {
        let refs = references(sql);
        let filters = sql.matches("test_run_id IS NULL").count();
        assert!(
            filters >= refs,
            "{title}: {refs} reads of prep_runs or kernels but {filters} `test_run_id IS NULL` filters:\n{sql}"
        );
    }
}

#[sqlx::test]
async fn every_prep_query_runs_on_a_migrated_database(pool: PgPool) {
    for (title, sql) in queries(&dashboard(PREP)) {
        sqlx::query(&plain(&sql, 0))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
    }
}

#[sqlx::test]
async fn every_tests_query_runs_on_a_migrated_database(pool: PgPool) {
    for (title, sql) in queries(&dashboard(TESTS)) {
        sqlx::query(&plain(&sql, 0))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
    }
}

async fn seed_test_run(pool: &PgPool) -> i64 {
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO test_runs (ticker, exchange_mic, status, news_id, lang, report_kind, fiscal_period, title, \
                                published_at, cutoff, created_at, finished_at, lookahead_flags) \
         VALUES ('TTT', 'XSTO', 'done', 'n1', 'en', 'interim', '2026-Q3', 'Interim report', now(), now() - interval '12 hours', \
                 now() - interval '1 hour', now(), '[{\"url\":\"https://x.example\",\"reason\":\"dated later\"}]') RETURNING id",
    )
    .fetch_one(pool)
    .await
    .expect("test run");
    let kernel: i64 = sqlx::query_scalar(
        "INSERT INTO kernels (test_run_id, version, source, wasm, sha256, metadata, status, created_at) \
         VALUES ($1, 1, 'src', '\\x00'::bytea, 'abc', $2::jsonb, 'spent', now()) RETURNING id",
    )
    .bind(run)
    .bind(
        r#"{"kernel":{"decision_rule":"rule","metrics":[
            {"key":"orders","role":"primary","why":"orders lead revenue","expected":{"value":"3.0","unit":"%","source":"outlook","source_date":"2026-07-17"}},
            {"key":"sales","role":"context","why":""}]}}"#,
    )
    .fetch_one(pool)
    .await
    .expect("kernel");
    sqlx::query(
        "INSERT INTO test_decisions (test_run_id, kernel_id, decision, reason, metrics, drivers, decided_at) \
         VALUES ($1, $2, 'buy', 'beat', $3::jsonb, $4::jsonb, now())",
    )
    .bind(run)
    .bind(kernel)
    .bind(r#"[{"key":"orders","current":"5.1","unit":"%"}]"#)
    .bind(r#"[{"key":"orders","expected":"3.0","found":"5.1","surprise":"2.1","verdict":"beat","effect":"supports_buy"}]"#)
    .execute(pool)
    .await
    .expect("decision");
    let trade: i64 = sqlx::query_scalar(
        "INSERT INTO test_trades (test_run_id, decision, status, price_kind, entry_at, entry_price, exit_at, exit_price, pnl_pct, created_at) \
         VALUES ($1, 'buy', 'closed', 'trade', now(), 100, now(), 102, 2.0, now()) RETURNING id",
    )
    .bind(run)
    .fetch_one(pool)
    .await
    .expect("trade");
    sqlx::query(
        "INSERT INTO test_observations (trade_id, horizon, planned_at, observed_at, price, pnl_pct, status) \
         VALUES ($1, '5m', now(), now(), 101, 1.0, 'observed')",
    )
    .bind(trade)
    .execute(pool)
    .await
    .expect("observation");
    sqlx::query(
        "INSERT INTO prep_runs (test_run_id, attempt, outcome, kernel_id, checks, started_at, prepared_for_at) \
         VALUES ($1, 1, 'rejected', $2, $3::jsonb, now(), now())",
    )
    .bind(run)
    .bind(kernel)
    .bind(r#"{"failures":[{"check":"mechanism","key":"sales","detail":"why too short"}]}"#)
    .execute(pool)
    .await
    .expect("prep run");
    run
}

#[sqlx::test]
async fn the_tests_dashboard_shows_a_seeded_run(pool: PgPool) {
    let run = seed_test_run(&pool).await;
    let dash = dashboard(TESTS);
    let mut rows_by_title = std::collections::BTreeMap::new();
    for (title, sql) in queries(&dash) {
        let rows = sqlx::query(&plain(&sql, run))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
        rows_by_title.insert(title, rows);
    }
    for title in [
        "Test runs",
        "Decision rule (the agent's words)",
        "What mattered and why",
        "Decision and reason",
        "What the share did: trade",
        "Observation horizons",
        "Look-ahead audit: flagged URLs",
        "Acceptance failures of this run",
        "Decisions by type",
        "Mean and median pnl_pct by decision",
        "Metrics most often the primary driver",
        "Acceptance rejections by check",
    ] {
        assert!(
            !rows_by_title[title].is_empty(),
            "{title} has a row for the seeded run"
        );
    }
    let matters = &rows_by_title["What mattered and why"];
    assert_eq!(matters.len(), 2);
    assert_eq!(matters[0].get::<String, _>("role"), "primary");
    assert_eq!(matters[0].get::<String, _>("metric"), "orders");
    assert_eq!(
        matters[0].get::<String, _>("expected"),
        "3.0 % (outlook, 2026-07-17)"
    );
    assert_eq!(matters[0].get::<String, _>("found"), "5.1");
    assert_eq!(matters[0].get::<String, _>("surprise_unit"), "pp");
    assert_eq!(matters[0].get::<String, _>("effect"), "supports_buy");
    assert_eq!(matters[1].get::<String, _>("effect"), "not used");
    let runs = &rows_by_title["Test runs"];
    assert_eq!(runs[0].get::<i64, _>("test_id"), run);
    assert_eq!(runs[0].get::<String, _>("decision"), "buy");
}

#[sqlx::test]
async fn test_rows_never_reach_the_live_prep_dashboard(pool: PgPool) {
    seed_test_run(&pool).await;
    for (title, sql) in queries(&dashboard(PREP)) {
        let rows = sqlx::query(&plain(&sql, 0))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}"));
        let live_count_panel = rows.len() == 1 && rows[0].columns().len() == 1;
        if !live_count_panel {
            assert!(
                rows.is_empty(),
                "{title} shows a test row: {} rows",
                rows.len()
            );
        }
    }
}

/// An order announcement's trade (NEX-351) never reaches the report
/// dashboard: every panel joins `sim_trades` on its report `decision_id`.
#[sqlx::test]
async fn order_trades_never_reach_the_report_dashboard(pool: PgPool) {
    let order: i64 = sqlx::query_scalar(
        "INSERT INTO order_decisions (news_id, ticker, exchange_mic, published_at, received_at,
            decided_at, decision, reason)
         VALUES ('order-1', 'AAA', 'XSTO', now(), now(), now(), 'buy', 'at_or_above_limit')
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("order decision");
    sqlx::query(
        "INSERT INTO sim_trades (order_decision_id, ticker, exchange_mic, decision, shadow,
            published_at, hold_minutes, status, entry_ask, exit_bid, pnl_per_share, pnl_pct)
         VALUES ($1, 'AAA', 'XSTO', 'buy', false, now(), 60, 'closed', 100, 110, 10, 10)",
    )
    .bind(order)
    .execute(&pool)
    .await
    .expect("order trade");
    for (title, sql) in queries(&dashboard(PREP)) {
        let rows = sqlx::query(&plain(&sql, 0))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}"));
        let count_panel = rows.len() == 1 && rows[0].columns().len() == 1;
        if count_panel {
            if let Ok(Some(count)) = rows[0].try_get::<Option<i64>, _>(0) {
                assert_eq!(count, 0, "{title} counts an order trade");
            }
        } else {
            assert!(
                rows.is_empty(),
                "{title} shows an order trade: {} rows",
                rows.len()
            );
        }
    }
}
