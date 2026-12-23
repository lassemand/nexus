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
const ORDERS: &str =
    include_str!("../../infra/charts/nexus/grafana/templates/dashboard-analyst-orders.yaml");
const RESULTS: &str =
    include_str!("../../infra/charts/nexus/grafana/templates/dashboard-analyst-results.yaml");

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
/// the "Run detail" panels show. Every multi-select is "All".
fn plain(sql: &str, test_id: i64) -> String {
    plain_for(sql, test_id, "'__all__'")
}

/// [`plain`] with `$model_version` set to `model_versions` (SQL literals, or
/// `'__all__'`).
fn plain_for(sql: &str, test_id: i64, model_versions: &str) -> String {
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
        .replace("$decision", "'__all__'")
        .replace("$model_version", model_versions)
        .replace("$ticker", "'__all__'")
        .replace("$exchange_mic", "'__all__'")
        .replace("$include_shadow", "false")
        .replace("${limits_company:sqlstring}", "'AAA:XSTO'")
}

fn queries(dashboard: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for variable in dashboard["templating"]["list"]
        .as_array()
        .expect("variables")
    {
        if variable["type"] != "query" {
            continue;
        }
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

#[test]
fn the_orders_dashboard_keeps_in_sample_and_live_apart_and_counts_every_result() {
    let orders = dashboard(ORDERS);
    assert_eq!(orders["uid"], "nexus-analyst-orders");
    let all = queries(&orders);
    assert!(all.len() >= 14, "{}", all.len());
    for (title, sql) in &all {
        let in_sample = sql.contains("order_limit_checks");
        let live = sql.contains("pnl_pct") || sql.contains("o.bid");
        assert!(
            !(in_sample && live),
            "{title} mixes in-sample checks and live results:\n{sql}"
        );
        if sql.contains("mean_move_pct") && in_sample {
            assert!(
                sql.contains("moves AS in_sample_moves")
                    && sql.contains("too few orders to conclude from"),
                "{title} shows an in-sample mean without its count and the too-few note"
            );
        }
        let aggregates_results = sql.contains("avg(t.pnl_pct)")
            || sql.contains("avg(b.pnl_pct)")
            || sql.contains("count(t.pnl_pct)")
            || sql.contains("avg((o.bid");
        if aggregates_results {
            assert!(
                sql.contains("too few trades to conclude from"),
                "{title} shows a result without the too-few note"
            );
            assert!(
                sql.contains("status = 'closed'"),
                "{title} counts trades that are not closed"
            );
        }
    }
    for panel in orders["panels"].as_array().expect("panels") {
        if panel["type"] == "row" || panel["type"] == "text" {
            continue;
        }
        let empty = panel["fieldConfig"]["defaults"]["noValue"]
            .as_str()
            .unwrap_or("");
        assert!(
            !empty.is_empty(),
            "{} has no empty-state text",
            panel["title"]
        );
    }
    let names: Vec<&str> = orders["templating"]["list"]
        .as_array()
        .expect("variables")
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert_eq!(names, ["company", "decision", "limits_company"]);
}

async fn rows_by_title(
    pool: &PgPool,
) -> std::collections::BTreeMap<String, Vec<sqlx::postgres::PgRow>> {
    let mut rows = std::collections::BTreeMap::new();
    for (title, sql) in queries(&dashboard(ORDERS)) {
        let found = sqlx::query(&plain(&sql, 0))
            .fetch_all(pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
        rows.insert(title, found);
    }
    rows
}

#[sqlx::test]
async fn every_orders_query_runs_on_an_empty_database(pool: PgPool) {
    let rows = rows_by_title(&pool).await;
    let compared = &rows["Bought against not bought"];
    assert_eq!(
        compared.len(),
        5,
        "the four decisions, buys apart by why, even without trades"
    );
    for row in compared {
        assert_eq!(row.get::<i64, _>("trades"), 0);
        assert_eq!(
            row.get::<String, _>("note"),
            "no closed trades in this period"
        );
    }
    assert!(rows["Decisions"].is_empty());
    assert!(rows["Companies"].is_empty());
    assert!(rows["Versions of the chosen company"].is_empty());
}

async fn seed_orders(pool: &PgPool) {
    for (ticker, enabled, declined) in [
        ("AAA", true, false),
        ("BBB", true, false),
        ("CCC", true, false),
        ("DDD", true, true),
        ("OFF", false, false),
    ] {
        sqlx::query(
            "INSERT INTO order_companies (ticker, exchange_mic, enabled, enabled_at, updated_at,
                 disabled_reason, declined_at, declined_reason)
             VALUES ($1, 'XSTO', $2, now() - interval '10 days', now(), CASE WHEN $2 THEN NULL ELSE 'owner' END,
                     CASE WHEN $3 THEN now() END, CASE WHEN $3 THEN 'orders of every size moved both ways' END)",
        )
        .bind(ticker)
        .bind(enabled)
        .bind(declined)
        .execute(pool)
        .await
        .expect("company");
    }
    let version = |ticker: &str, status: &str| {
        let ticker = ticker.to_owned();
        let status = status.to_owned();
        async move {
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO order_limit_versions (ticker, exchange_mic, version, origin, unit,
                     min_firm_value, hold_minutes, rationale, sources, proposed_by, created_at, status,
                     status_changed_at)
                 VALUES ($1, 'XSTO', 1, 'agent', 'SEK', 50000000, 120, 'ten per cent of revenue',
                         '[\"https://example.com/ar\"]', 'order-limits run 1', now() - interval '3 days', $2,
                         now() - interval '3 days')
                 RETURNING id",
            )
            .bind(ticker)
            .bind(status)
            .fetch_one(pool)
            .await
            .expect("version")
        }
    };
    let check = |version_id: i64, outcome: &str, with_value: i32, failed: Vec<String>| {
        let outcome = outcome.to_owned();
        async move {
            sqlx::query(
                "INSERT INTO order_limit_checks (version_id, checked_at, outcome, orders_total,
                     orders_with_value, orders_bought, bar_orders, moves, mean_move_pct, unconverted,
                     checks, failed)
                 VALUES ($1, now() - interval '3 days', $2, $3, $3, 5, 0, 5, 2.6, 0, '[]', $4)",
            )
            .bind(version_id)
            .bind(outcome)
            .bind(with_value)
            .bind(failed)
            .execute(pool)
            .await
            .expect("check");
        }
    };
    let active = version("AAA", "active").await;
    check(active, "passed", 6, Vec::new()).await;
    let few = version("BBB", "rejected").await;
    check(few, "insufficient_history", 2, vec!["past_orders".into()]).await;
    sqlx::query(
        "INSERT INTO order_limit_runs (ticker, exchange_mic, trigger, status, queued_at, started_at,
             run_after, upload_token_hash)
         VALUES ('CCC', 'XSTO', 'enabled', 'queued', now(), now(), now(), NULL)",
    )
    .execute(pool)
    .await
    .expect("run");
    for (i, (decision, value, pnl, status)) in [
        ("buy", Some("60000000"), Some("2.5"), "closed"),
        ("buy", Some("120000000"), Some("-1.0"), "closed"),
        ("buy", Some("55000000"), None, "open"),
        ("no_buy", Some("20000000"), Some("0.5"), "closed"),
        ("undetermined", None, Some("1.0"), "closed"),
    ]
    .into_iter()
    .enumerate()
    {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO order_decisions (news_id, ticker, exchange_mic, title, url, published_at,
                 received_at, decided_at, decision, reason, kind, value_amount, value_unit,
                 limit_value, limit_unit, converted_value, evidence)
             VALUES ($1, 'AAA', 'XSTO', 'AAA wins an order', 'https://mfn.se/a/aaa/' || $1,
                     now() - interval '1 hour', now() - interval '1 hour', now() - interval '1 hour',
                     $2, 'reason', 'firm', $3::numeric, 'SEK', 50000000, 'SEK', $3::numeric,
                     'The order is worth 60 MSEK.')
             RETURNING id",
        )
        .bind(format!("n{i}"))
        .bind(decision)
        .bind(value)
        .fetch_one(pool)
        .await
        .expect("decision");
        let trade: i64 = sqlx::query_scalar(
            "INSERT INTO sim_trades (order_decision_id, ticker, exchange_mic, decision, shadow,
                 published_at, hold_minutes, status, entry_at, entry_ask, exit_bid, pnl_pct)
             VALUES ($1, 'AAA', 'XSTO', $2, $2 <> 'buy', now() - interval '1 hour', 120, $3,
                     now() - interval '59 minutes', 100, 100 + coalesce($4::numeric, 0), $4::numeric)
             RETURNING id",
        )
        .bind(id)
        .bind(decision)
        .bind(status)
        .bind(pnl)
        .fetch_one(pool)
        .await
        .expect("trade");
        sqlx::query(
            "INSERT INTO sim_observations (trade_id, horizon, scheduled_at, bid, status)
             VALUES ($1, '5m', now(), 101, 'ok')",
        )
        .bind(trade)
        .execute(pool)
        .await
        .expect("observation");
    }
}

#[sqlx::test]
async fn the_orders_dashboard_shows_seeded_companies_decisions_and_results(pool: PgPool) {
    seed_orders(&pool).await;
    let rows = rows_by_title(&pool).await;

    let companies = &rows["Companies"];
    let by_company = |name: &str| {
        companies
            .iter()
            .find(|r| r.get::<String, _>("company") == name)
            .unwrap_or_else(|| panic!("{name} is listed"))
    };
    let aaa = by_company("AAA:XSTO");
    assert_eq!(aaa.get::<String, _>("state"), "active");
    assert_eq!(aaa.get::<String, _>("firm_limit"), "50000000.0000");
    assert_eq!(aaa.get::<String, _>("framework_limit"), "never");
    assert_eq!(aaa.get::<String, _>("day_limit"), "never");
    assert_eq!(aaa.get::<String, _>("set_by"), "agent (order-limits run 1)");
    assert_eq!(aaa.get::<Option<i32>, _>("past_orders_used"), Some(6));
    assert_eq!(aaa.get::<Option<i32>, _>("in_sample_moves"), Some(5));
    assert_eq!(
        aaa.get::<Option<String>, _>("in_sample_note").as_deref(),
        Some("in-sample; too few orders to conclude from (5)")
    );
    assert_eq!(aaa.get::<Option<String>, _>("why_not_trading"), None);
    assert_eq!(
        by_company("BBB:XSTO").get::<String, _>("why_not_trading"),
        "too few past orders (2 with a value)"
    );
    assert_eq!(
        by_company("CCC:XSTO")
            .get::<String, _>("why_not_trading")
            .split(" (")
            .next(),
        Some("waiting for setup run 1")
    );
    assert_eq!(
        by_company("DDD:XSTO").get::<String, _>("why_not_trading"),
        "no limits proposed: orders of every size moved both ways"
    );
    assert_eq!(by_company("OFF:XSTO").get::<String, _>("state"), "disabled");

    let decisions = &rows["Decisions"];
    assert_eq!(decisions.len(), 5);
    let unread = decisions
        .iter()
        .find(|r| r.get::<String, _>("decision") == "undetermined")
        .expect("undetermined");
    assert_eq!(unread.get::<String, _>("value"), "not read");
    assert!(unread
        .get::<String, _>("url")
        .starts_with("https://mfn.se/a/aaa/"));
    let open = decisions
        .iter()
        .find(|r| r.get::<String, _>("result") == "open")
        .expect("an open trade shows its status");
    assert_eq!(open.get::<String, _>("decision"), "buy");

    let compared = &rows["Bought against not bought"];
    let buy = &compared[0];
    assert_eq!(buy.get::<String, _>("decision"), "buy");
    assert_eq!(
        buy.get::<i64, _>("trades"),
        2,
        "the open trade is not counted"
    );
    assert_eq!(
        buy.get::<String, _>("note"),
        "too few trades to conclude from (2)"
    );
    assert_eq!(
        buy.get::<Option<rust_decimal::Decimal>, _>("hit_rate_pct"),
        Some(rust_decimal::Decimal::from(50)),
        "one of the two closed buys gained"
    );

    let without = &rows["Trades without a result"];
    assert_eq!(without.len(), 1);
    assert_eq!(without[0].get::<String, _>("status"), "open");

    let moves = &rows["Mean move at each observation time"];
    assert!(moves.iter().any(|r| r.get::<String, _>("horizon") == "5m"));

    let versions = &rows["Versions of the chosen company"];
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].get::<String, _>("check_outcome"), "passed");
    assert_eq!(
        versions[0].get::<Option<i32>, _>("in_sample_orders"),
        Some(6)
    );
    assert_eq!(
        versions[0].get::<Option<i32>, _>("in_sample_moves"),
        Some(5)
    );
    assert_eq!(
        versions[0]
            .get::<Option<String>, _>("in_sample_note")
            .as_deref(),
        Some("in-sample; too few orders to conclude from (5)")
    );
}

#[sqlx::test]
async fn the_orders_dashboard_shows_capacity_limits_in_mw(pool: PgPool) {
    sqlx::query(
        "INSERT INTO order_companies (ticker, exchange_mic, enabled, enabled_at, updated_at)
         VALUES ('VVV', 'XCSE', TRUE, now() - interval '10 days', now())",
    )
    .execute(&pool)
    .await
    .expect("company");
    sqlx::query(
        "INSERT INTO order_limit_versions (ticker, exchange_mic, version, origin, unit,
             min_firm_value, hold_minutes, rationale, created_at, status, status_changed_at)
         VALUES ('VVV', 'XCSE', 1, 'override', 'MW', 250, 120, 'orders state MW',
                 now() - interval '1 day', 'active', now() - interval '1 day')",
    )
    .execute(&pool)
    .await
    .expect("capacity version");
    sqlx::query(
        "INSERT INTO order_decisions (news_id, ticker, exchange_mic, title, published_at,
             received_at, decided_at, decision, reason, kind, value_amount, value_unit,
             limit_value, limit_unit, converted_value, evidence)
         VALUES ('mw1', 'VVV', 'XCSE', 'VVV wins 293 MW order', now() - interval '1 hour',
                 now() - interval '1 hour', now() - interval '1 hour', 'buy', 'at_or_above_limit',
                 'firm', 293, 'MW', 250, 'MW', 293, 'VVV wins 293 MW order')",
    )
    .execute(&pool)
    .await
    .expect("decision");
    let rows = rows_by_title(&pool).await;
    let company = rows["Companies"]
        .iter()
        .find(|r| r.get::<String, _>("company") == "VVV:XCSE")
        .expect("VVV is listed");
    assert_eq!(company.get::<String, _>("unit"), "MW");
    assert_eq!(company.get::<String, _>("firm_limit"), "250.0000");
    assert_eq!(company.get::<String, _>("framework_limit"), "never");
    let decision = rows["Decisions"]
        .iter()
        .find(|r| r.get::<String, _>("title") == "VVV wins 293 MW order")
        .expect("the decision");
    assert_eq!(decision.get::<String, _>("value"), "293.0000 MW");
    assert_eq!(
        decision.get::<Option<String>, _>("limit").as_deref(),
        Some("250.0000 MW")
    );
}

/// Two test runs of two model versions and one from before versions were
/// recorded (NEX-365).
async fn seed_versioned_test_runs(pool: &PgPool) {
    let first = seed_test_run(pool).await;
    sqlx::query("UPDATE test_runs SET agent_version = 'v1', input_version = 1, created_at = now() - interval '3 hours' WHERE id = $1")
        .bind(first)
        .execute(pool)
        .await
        .expect("version of the first run");
    let second = seed_test_run(pool).await;
    sqlx::query("UPDATE test_runs SET agent_version = 'v2', input_version = 1, created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(second)
        .execute(pool)
        .await
        .expect("version of the second run");
    sqlx::query("UPDATE test_trades SET pnl_pct = -1.0 WHERE test_run_id = $1")
        .bind(second)
        .execute(pool)
        .await
        .expect("a losing trade");
    seed_test_run(pool).await;
    let failed = seed_test_run(pool).await;
    sqlx::query("UPDATE test_runs SET input_version = 1, created_at = now() - interval '4 hours' WHERE id = $1")
        .bind(failed)
        .execute(pool)
        .await
        .expect("a run whose Job uploaded no kernel");
}

#[sqlx::test]
async fn the_tests_dashboard_splits_and_filters_by_model_version(pool: PgPool) {
    seed_versioned_test_runs(&pool).await;
    let dash = dashboard(TESTS);
    let all = queries(&dash);
    let (_, variable) = all
        .iter()
        .find(|(title, _)| title == "variable \"model_version\"")
        .expect("a model_version variable");
    let versions: Vec<String> = sqlx::query_scalar(&plain(variable, 0))
        .fetch_all(&pool)
        .await
        .expect("versions");
    assert_eq!(
        versions,
        ["unknown", "v2", "v1", "no upload"],
        "newest first; a current run without an uploaded kernel is not unknown"
    );

    let (_, split) = all
        .iter()
        .find(|(title, _)| title == "Results by model version")
        .expect("the split panel");
    let rows = sqlx::query(&plain(split, 0))
        .fetch_all(&pool)
        .await
        .expect("split");
    let by_version: Vec<(String, i64, i64, Option<rust_decimal::Decimal>)> = rows
        .iter()
        .map(|r| {
            (
                r.get("model_version"),
                r.get("runs"),
                r.get("trades"),
                r.get("mean_pct"),
            )
        })
        .collect();
    assert_eq!(
        by_version,
        [
            ("unknown".to_owned(), 1, 1, Some("2.000".parse().unwrap())),
            ("v2".to_owned(), 1, 1, Some("-1.000".parse().unwrap())),
            ("v1".to_owned(), 1, 1, Some("2.000".parse().unwrap())),
            ("no upload".to_owned(), 1, 1, Some("2.000".parse().unwrap())),
        ]
    );

    for (title, sql) in &all {
        sqlx::query(&plain_for(sql, 0, "'v1'"))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
        if title.starts_with("variable") {
            continue;
        }
        let filtered = sqlx::query(&plain_for(sql, 0, "'v1'"))
            .fetch_all(&pool)
            .await
            .expect("filtered");
        let unfiltered = sqlx::query(&plain(sql, 0))
            .fetch_all(&pool)
            .await
            .expect("unfiltered");
        if sql.contains("$model_version") {
            assert!(
                filtered.len() <= unfiltered.len(),
                "{title} shows more rows for one version than for all"
            );
        }
    }
    let (_, runs) = all
        .iter()
        .find(|(title, _)| title == "Test runs")
        .expect("the runs table");
    let one: Vec<String> = sqlx::query(&plain_for(runs, 0, "'v1'"))
        .fetch_all(&pool)
        .await
        .expect("runs")
        .iter()
        .map(|r| r.get("model_version"))
        .collect();
    assert_eq!(one, ["v1"]);
    let (_, test_ids) = all
        .iter()
        .find(|(title, _)| title == "variable \"test_id\"")
        .expect("the test_id variable");
    let ids: Vec<String> = sqlx::query_scalar(&plain_for(test_ids, 0, "'v2', 'unknown'"))
        .fetch_all(&pool)
        .await
        .expect("ids");
    assert_eq!(
        ids.len(),
        2,
        "the run detail lists only the selected versions"
    );
}

#[test]
fn every_panel_of_the_two_result_dashboards_follows_the_model_version() {
    for (name, template) in [("Analyst results", RESULTS), ("Analyst tests", TESTS)] {
        let dash = dashboard(template);
        let variables: Vec<&str> = dash["templating"]["list"]
            .as_array()
            .expect("variables")
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert!(variables.contains(&"model_version"), "{name}");
        for (title, sql) in queries(&dash) {
            if title.starts_with("variable") {
                continue;
            }
            let detail = sql.contains("${test_id:sqlstring}");
            assert!(
                detail || sql.contains("IN ($model_version)"),
                "{name}: {title} does not filter on the model version:\n{sql}"
            );
        }
    }
}

#[sqlx::test(migrations = "../signal/migrations")]
async fn the_results_dashboard_splits_and_filters_by_model_version(pool: PgPool) {
    for (news_id, agent, input, decided) in [
        ("old", None, None, 4),
        ("v1-a", Some("v1"), Some(1), 3),
        ("none", Some(""), Some(0), 2),
        ("v2-a", Some("v2"), Some(1), 1),
        ("v2-b", Some("v2"), Some(2), 1),
    ] {
        sqlx::query(
            "INSERT INTO analyst_decisions (news_id, ticker, exchange_mic, lang, published_at, received_at, \
                                            decided_at, decision, reason, agent_version, input_version) \
             VALUES ($1, 'AAA', 'XSTO', 'en', now() - make_interval(hours => $2), now() - make_interval(hours => $2), \
                     now() - make_interval(hours => $2), CASE WHEN $1 = 'none' THEN 'skipped_no_kernel' ELSE 'buy' END, 'r', $3, $4)",
        )
        .bind(news_id)
        .bind(decided)
        .bind(agent)
        .bind(input)
        .execute(&pool)
        .await
        .expect("decision");
    }
    for (id, news_id, decision, pnl) in [
        (1_i64, "old", "buy", "1.0"),
        (2, "v1-a", "buy", "2.0"),
        (3, "v2-a", "buy", "-1.0"),
        (4, "v2-b", "buy", "3.0"),
        (5, "none", "skipped_no_kernel", "0.5"),
        (6, "no-decision-yet", "buy", "4.0"),
    ] {
        sqlx::query(
            "INSERT INTO simulated_trades (trade_id, news_id, ticker, exchange_mic, decision, shadow, published_at, \
                                           hold_minutes, entry_at, entry_ask, exit_at, exit_bid, pnl_pct, status, version) \
             VALUES ($1, $2, 'AAA', 'XSTO', $3, $3 <> 'buy', now() - interval '1 hour', 30, now() - interval '50 minutes', \
                     100, now() - interval '20 minutes', 101, $4::numeric, 'closed', 3)",
        )
        .bind(id)
        .bind(news_id)
        .bind(decision)
        .bind(pnl)
        .execute(&pool)
        .await
        .expect("trade");
    }
    let dash = dashboard(RESULTS);
    let all = queries(&dash);
    for (title, sql) in &all {
        sqlx::query(&plain(sql, 0))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{title}: {e}\n{sql}"));
    }
    let find = |name: &str| {
        all.iter()
            .find(|(title, _)| title == name)
            .map(|(_, sql)| sql.clone())
            .unwrap_or_else(|| panic!("no panel {name}"))
    };
    let versions: Vec<String> = sqlx::query_scalar(&plain(&find("variable \"model_version\""), 0))
        .fetch_all(&pool)
        .await
        .expect("versions");
    assert_eq!(
        versions,
        ["v2", "no kernel", "v1", "unknown"],
        "newest first"
    );

    let split = sqlx::query(&plain(&find("Results by model version"), 0))
        .fetch_all(&pool)
        .await
        .expect("split");
    let mut by_version: Vec<(
        String,
        i64,
        Option<rust_decimal::Decimal>,
        Option<rust_decimal::Decimal>,
    )> = split
        .iter()
        .map(|r| {
            (
                r.get("model_version"),
                r.get("trades"),
                r.get("hit_rate"),
                r.get("mean_pnl_pct"),
            )
        })
        .collect();
    by_version.sort();
    assert_eq!(
        by_version,
        [
            (
                "unknown".to_owned(),
                2,
                Some("100.0".parse().unwrap()),
                Some("2.5000".parse().unwrap())
            ),
            (
                "v1".to_owned(),
                1,
                Some("100.0".parse().unwrap()),
                Some("2.0000".parse().unwrap())
            ),
            (
                "v2".to_owned(),
                2,
                Some("50.0".parse().unwrap()),
                Some("1.0000".parse().unwrap())
            ),
        ],
        "old rows and a trade whose decision is not stored are unknown"
    );

    let trades = |versions: &'static str| {
        let sql = plain_for(&find("Trades (closed, bought)"), 0, versions);
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&sql)
                .fetch_one(&pool)
                .await
                .expect("trades")
        }
    };
    assert_eq!(
        trades("'__all__'").await,
        5,
        "All includes the unknown rows"
    );
    assert_eq!(trades("'v2'").await, 2);
    assert_eq!(trades("'v1', 'unknown'").await, 3);
    let reports: i64 = sqlx::query(&plain_for(
        &find("Reports per week by outcome"),
        0,
        "'no kernel'",
    ))
    .fetch_all(&pool)
    .await
    .expect("coverage")
    .iter()
    .map(|r| r.get::<i64, _>("reports"))
    .sum();
    assert_eq!(
        reports, 1,
        "the coverage follows the selection, shadow decisions too"
    );
}

#[sqlx::test]
async fn the_orders_dashboard_shows_day_total_buys_apart(pool: PgPool) {
    seed_orders(&pool).await;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO order_decisions (news_id, ticker, exchange_mic, title, published_at,
             received_at, decided_at, decision, reason, kind, value_amount, value_unit,
             limit_value, limit_unit, converted_value, day_total, reaction_date, evidence)
         VALUES ('day', 'AAA', 'XSTO', 'AAA wins a third order', now() - interval '1 hour',
                 now() - interval '1 hour', now() - interval '1 hour', 'buy', 'day_total', 'firm',
                 20000000, 'SEK', 50000000, 'SEK', 20000000, 60000000, current_date,
                 'day total 60000000 SEK: a 20000000 + b 20000000 + day 20000000. ')
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("decision");
    sqlx::query(
        "INSERT INTO sim_trades (order_decision_id, ticker, exchange_mic, decision, shadow,
             published_at, hold_minutes, status, entry_at, entry_ask, exit_bid, pnl_pct)
         VALUES ($1, 'AAA', 'XSTO', 'buy', false, now() - interval '1 hour', 120, 'closed',
                 now() - interval '59 minutes', 100, 103, 3)",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("trade");
    let rows = rows_by_title(&pool).await;
    let compared = |name: &str| {
        rows["Bought against not bought"]
            .iter()
            .find(|r| r.get::<String, _>("decision") == name)
            .unwrap_or_else(|| panic!("no row {name}"))
            .get::<i64, _>("trades")
    };
    assert_eq!(compared("buy (day total)"), 1);
    assert_eq!(compared("buy"), 2, "the single-order buys alone");
    let counts = &rows["Orders and buys"][0];
    assert_eq!(counts.get::<i64, _>("day_total_buys"), 1);
    assert_eq!(counts.get::<i64, _>("buys"), 4);
    let times = rows["By how many times the limit the order was"]
        .iter()
        .find(|r| r.get::<String, _>("times_the_limit") == "1x to 2x")
        .expect("the bucket");
    assert!(
        times.get::<i64, _>("trades") >= 1,
        "60 against 50, not 20 against 50"
    );
    let below = rows["By how many times the limit the order was"]
        .iter()
        .find(|r| r.get::<String, _>("times_the_limit") == "under 0.5x")
        .expect("the bucket");
    assert_eq!(
        below.get::<i64, _>("trades"),
        1,
        "only the seeded small order"
    );
}
