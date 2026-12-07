mod analyst;
mod gunzip;
mod kernels;
mod metrics;
mod test_runs;

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use clap::Parser;
use rmcp::{
    handler::server::tool::ToolCallContext, model::*, service::RequestContext, tool,
    Error as McpError, RoleServer, ServerHandler,
};
use serde::{Deserialize, Serialize};
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool,
};

use crate::metrics::{db_error, observe, timed_db, SessionGuard, ToolOutput};

/// The kernel terms every kernel tool's description explains.
macro_rules! glossary {
    () => {
        "A kernel is a small Rust program, compiled to WASM, that the analyst prepares before each report: `find` reads the report's figures (the declared metrics) from the release text and `decide` turns those figures into buy, no_buy or abstain. A preparation run is the Job in which a Claude agent writes, tests and builds one kernel; the analyst accepts or rejects it after checks (load, declared, find, undeclared_key, foreign, decide, consistency). Shadow decisions (no_buy, abstain, skipped_no_kernel) are simulated like buys to show what would have happened; they are not actions taken. P&L is simulated, per share and fee-free, from the first tradable ask to the bid after the holding time."
    };
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
struct TradeResult {
    id: i64,
    ticker: String,
    earnings_date: NaiveDate,
    buy_date: NaiveDate,
    sell_date: Option<NaiveDate>,
    buy_price: f64,
    sell_price: f64,
    pnl: f64,
    pnl_pct: f64,
    created_at: DateTime<Utc>,
}

fn parse_since_arg(since: Option<String>) -> Result<Option<DateTime<Utc>>, McpError> {
    since
        .map(|value| analyst::parse_since(&value))
        .transpose()
        .map_err(|message| McpError::invalid_params(message, None))
}

#[derive(Clone)]
struct InsightServer {
    pool: PgPool,
    analyst: Option<PgPool>,
    _session: Arc<SessionGuard>,
}

#[tool(tool_box)]
impl InsightServer {
    #[tool(description = "Fetch all trade results. Optionally filter by ticker symbol.")]
    async fn fetch_trade_results(
        &self,
        #[tool(param)]
        #[schemars(description = "Optional ticker symbol to filter by, e.g. AAPL")]
        ticker: Option<String>,
    ) -> Result<CallToolResult, McpError> {
        observe("fetch_trade_results", self.fetch_trade_results_body(ticker)).await
    }

    #[tool(
        description = "Summarise trade results: count, total PnL, average PnL%, win rate. Optionally filter by ticker."
    )]
    async fn summarise_trade_results(
        &self,
        #[tool(param)]
        #[schemars(description = "Optional ticker symbol to filter by")]
        ticker: Option<String>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "summarise_trade_results",
            self.summarise_trade_results_body(ticker),
        )
        .await
    }

    #[tool(
        description = "Fetch the analyst's simulated trades on Nordic report releases, newest first, with decision, reason, entry, exit, P&L, status and trace_id (the release's trace in Tempo). Forward-only and simulated: each result exists only because the system decided live, before the market reacted, so there is no look-ahead bias, and results cannot be backfilled. Per-share returns, no fees, no position sizing. For releases published before the open the figures measure the move after the open. Shadow trades (no_buy, abstain, skipped_no_kernel) show what would have happened without acting; they are not actions taken."
    )]
    async fn fetch_analyst_trades(
        &self,
        #[tool(param)]
        #[schemars(description = "Optional ticker to filter by")]
        ticker: Option<String>,
        #[tool(param)]
        #[schemars(description = "Optional decision: buy, no_buy, abstain or skipped_no_kernel")]
        decision: Option<String>,
        #[tool(param)]
        #[schemars(
            description = "Optional lower bound on the release time, RFC 3339 or YYYY-MM-DD"
        )]
        since: Option<String>,
        #[tool(param)]
        #[schemars(description = "Include shadow trades (default true)")]
        include_shadow: Option<bool>,
        #[tool(param)]
        #[schemars(description = "Maximum number of trades (default 200, at most 1000)")]
        limit: Option<i64>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "fetch_analyst_trades",
            self.fetch_analyst_trades_body(ticker, decision, since, include_shadow, limit),
        )
        .await
    }

    #[tool(
        description = "Summarise the analyst's simulated trades: counts by decision and status; for closed trades, per decision and observation horizon, the count, mean and median pnl_pct (bid at the horizon against the entry ask) and the share of positive outcomes; buy against shadow no_buy side by side; median release-to-entry time by release session; and the share of late or missed observations. Trades that are not closed are excluded from the P&L figures and counted. Forward-only and simulated: each result exists only because the system decided live, before the market reacted, so there is no look-ahead bias, and results cannot be backfilled. Per-share returns, no fees, no position sizing. For releases published before the open the figures measure the move after the open. Shadow trades (no_buy, abstain, skipped_no_kernel) show what would have happened without acting; they are not actions taken."
    )]
    async fn summarise_analyst_trades(
        &self,
        #[tool(param)]
        #[schemars(
            description = "Optional lower bound on the release time, RFC 3339 or YYYY-MM-DD"
        )]
        since: Option<String>,
        #[tool(param)]
        #[schemars(description = "Optional ticker to filter by")]
        ticker: Option<String>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "summarise_analyst_trades",
            self.summarise_analyst_trades_body(since, ticker),
        )
        .await
    }
}

impl InsightServer {
    #[tool(
        description = concat!("List the analyst's kernels, newest first: target (ticker, MIC, fiscal period, expected date), version, status (candidate, accepted, rejected, superseded, spent), created and accepted times, the prep image, the preparation run's outcome, cpu_seconds, wall_seconds, turns, wasm_bytes, the declared metric keys, each metric's role (primary, secondary, context) and why (how a deviation from the expectation moves the share price), test_run_id (set only for a test kernel) and code_available (false once the analyst has cleared the code, 30 days after a kernel is finished). ", glossary!())
    )]
    async fn list_analyst_kernels(
        &self,
        #[tool(param)]
        #[schemars(description = "Optional ticker to filter by")]
        ticker: Option<String>,
        #[tool(param)]
        #[schemars(description = "Optional exchange MIC to filter by, e.g. XSTO")]
        mic: Option<String>,
        #[tool(param)]
        #[schemars(
            description = "Optional lower bound on the kernel's creation time, RFC 3339 or YYYY-MM-DD"
        )]
        since: Option<String>,
        #[tool(param)]
        #[schemars(
            description = "Optional status: candidate, accepted, rejected, superseded or spent"
        )]
        status: Option<String>,
        #[tool(param)]
        #[schemars(description = "Maximum number of kernels (default 50, at most 100)")]
        limit: Option<i64>,
        #[tool(param)]
        #[schemars(
            description = "Include the kernels of emulated test runs (default false: live kernels only)"
        )]
        include_tests: Option<bool>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "list_analyst_kernels",
            self.list_analyst_kernels_body(ticker, mic, since, status, limit, include_tests),
        )
        .await
    }

    #[tool(
        description = concat!("Get one kernel: its kernel.json (declared metrics with role and why, lookup, decision rule), the acceptance checks with every failed check (why it was rejected), the preparation run's stats (image, Claude Code version, model, CPU, memory, wall time per phase, turns, tokens, sizes) and the sha256 of its WASM. On request also the Rust source and tests and the run's Claude transcript, each truncated to 200 KiB with a note; once the analyst has cleared the code it says \"code cleared on <date>\" instead. Never returns the WASM bytes. ", glossary!())
    )]
    async fn get_analyst_kernel(
        &self,
        #[tool(param)]
        #[schemars(description = "The kernel id, from list_analyst_kernels")]
        kernel_id: i64,
        #[tool(param)]
        #[schemars(description = "Include the Rust source and tests (default false)")]
        include_source: Option<bool>,
        #[tool(param)]
        #[schemars(description = "Include the Claude transcript of the run (default false)")]
        include_transcript: Option<bool>,
        #[tool(param)]
        #[schemars(
            description = "Allow the kernel of an emulated test run (default false: a test kernel is then not found)"
        )]
        include_tests: Option<bool>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "get_analyst_kernel",
            self.get_analyst_kernel_body(
                kernel_id,
                include_source,
                include_transcript,
                include_tests,
            ),
        )
        .await
    }

    #[tool(
        description = concat!("Get what a kernel did on real releases: each decision (buy, no_buy, abstain, skipped_no_kernel, kernel_error), the reason, the metrics it read from the release (key, current, prior, expected, unit), kernel_micros, the trace id, and the decision's simulated trade (entry, exit, pnl_pct, quote source, status). ", glossary!())
    )]
    async fn get_analyst_kernel_results(
        &self,
        #[tool(param)]
        #[schemars(description = "The kernel id, from list_analyst_kernels")]
        kernel_id: i64,
        #[tool(param)]
        #[schemars(
            description = "Allow the kernel of an emulated test run (default false: a test kernel is then not found)"
        )]
        include_tests: Option<bool>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "get_analyst_kernel_results",
            self.get_analyst_kernel_results_body(kernel_id, include_tests),
        )
        .await
    }

    #[tool(
        description = concat!("List the analyst's TEST RUNS, newest first. A test run replays a registered company's latest released report as if it were about to come out: the kernel is prepared from information before the report (the cutoff), run on the real release text, and the trade is simulated from historical 1-minute bars. The results EMULATE THE PAST: they are not live insight, are kept apart from the live decisions and trades, and the prep agent keeps web access, so an expectation may contain look-ahead (flagged_urls counts the pages visibly dated after the cutoff). Each row: company, report, cutoff, status (queued, preparing, rejected, failed, deciding, simulating, done), decision, whether it is a shadow decision (anything but buy), pnl_pct of the simulated trade, flagged_urls and duration_seconds. Use get_analyst_test for which values mattered and why. ", glossary!())
    )]
    async fn list_analyst_tests(
        &self,
        #[tool(param)]
        #[schemars(description = "Optional ticker to filter by")]
        ticker: Option<String>,
        #[tool(param)]
        #[schemars(
            description = "Optional lower bound on the run's start time, RFC 3339 or YYYY-MM-DD"
        )]
        since: Option<String>,
        #[tool(param)]
        #[schemars(description = "Maximum number of runs (default 50, at most 100)")]
        limit: Option<i64>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "list_analyst_tests",
            self.list_analyst_tests_body(ticker, since, limit),
        )
        .await
    }

    #[tool(
        description = concat!("Get one analyst TEST RUN with the content of the CLI's report: the banner \"TEST RUN: emulated past report, not live results\", the company, report and cutoff, whether web access was allowed (may contain look-ahead) and the flagged URLs, the kernel's decision rule in the agent's words, one row per metric (role, metric, why = how a deviation moves the share price, expected with source and date, found, surprise, effect on the decision; primary first), the decision and reason (a decision other than buy is a shadow decision), the simulated trade (entry and exit are 1-minute bar high/low, not real quotes; pnl_pct per share, no fees) with its observation horizons, and for a rejected run the failed acceptance checks. Emulated results are not live insight: they replay the past, may contain look-ahead through web access, and are never mixed with the live analyst's decisions. ", glossary!())
    )]
    async fn get_analyst_test(
        &self,
        #[tool(param)]
        #[schemars(description = "The test run id, from list_analyst_tests")]
        test_id: i64,
    ) -> Result<CallToolResult, McpError> {
        observe("get_analyst_test", self.get_analyst_test_body(test_id)).await
    }

    rmcp::tool_box!(InsightServer {
        list_analyst_kernels,
        get_analyst_kernel,
        get_analyst_kernel_results,
        list_analyst_tests,
        get_analyst_test
    } kernel_tool_box);
}

impl InsightServer {
    fn visible_tools(&self) -> Vec<Tool> {
        let mut tools = Self::tool_box().list();
        if self.analyst.is_some() {
            tools.extend(Self::kernel_tool_box().list());
        }
        tools
    }

    fn analyst_pool(&self) -> Result<&PgPool, McpError> {
        self.analyst
            .as_ref()
            .ok_or_else(|| McpError::invalid_params("tool not found", None))
    }

    async fn list_analyst_kernels_body(
        &self,
        ticker: Option<String>,
        mic: Option<String>,
        since: Option<String>,
        status: Option<String>,
        limit: Option<i64>,
        include_tests: Option<bool>,
    ) -> Result<ToolOutput, McpError> {
        let pool = self.analyst_pool()?;
        let since = parse_since_arg(since)?;
        let kernels = timed_db(
            "list_analyst_kernels",
            kernels::list_kernels(
                pool,
                ticker.as_deref(),
                mic.as_deref(),
                since,
                status.as_deref(),
                limit,
                include_tests.unwrap_or(false),
            ),
        )
        .await
        .map_err(db_error)?;
        json_output(&kernels, kernels.len())
    }

    async fn get_analyst_kernel_body(
        &self,
        kernel_id: i64,
        include_source: Option<bool>,
        include_transcript: Option<bool>,
        include_tests: Option<bool>,
    ) -> Result<ToolOutput, McpError> {
        let pool = self.analyst_pool()?;
        let kernel = timed_db(
            "get_analyst_kernel",
            kernels::get_kernel(
                pool,
                kernel_id,
                include_source.unwrap_or(false),
                include_transcript.unwrap_or(false),
                include_tests.unwrap_or(false),
            ),
        )
        .await
        .map_err(db_error)?
        .ok_or_else(|| unknown_kernel(kernel_id))?;
        json_output(&kernel, 1)
    }

    async fn get_analyst_kernel_results_body(
        &self,
        kernel_id: i64,
        include_tests: Option<bool>,
    ) -> Result<ToolOutput, McpError> {
        let pool = self.analyst_pool()?;
        let results = timed_db(
            "get_analyst_kernel_results",
            kernels::kernel_results(pool, kernel_id, include_tests.unwrap_or(false)),
        )
        .await
        .map_err(db_error)?
        .ok_or_else(|| unknown_kernel(kernel_id))?;
        let rows = results["decisions"].as_array().map_or(0, Vec::len);
        json_output(&results, rows)
    }
}

impl InsightServer {
    async fn list_analyst_tests_body(
        &self,
        ticker: Option<String>,
        since: Option<String>,
        limit: Option<i64>,
    ) -> Result<ToolOutput, McpError> {
        let pool = self.analyst_pool()?;
        let since = parse_since_arg(since)?;
        let tests = timed_db(
            "list_analyst_tests",
            test_runs::list_tests(pool, ticker.as_deref(), since, limit),
        )
        .await
        .map_err(db_error)?;
        json_output(&tests, tests.len())
    }

    async fn get_analyst_test_body(&self, test_id: i64) -> Result<ToolOutput, McpError> {
        let pool = self.analyst_pool()?;
        let test = timed_db("get_analyst_test", test_runs::get_test(pool, test_id))
            .await
            .map_err(db_error)?
            .ok_or_else(|| {
                McpError::invalid_params(format!("no test run with id {test_id}"), None)
            })?;
        json_output(&test, 1)
    }
}

fn unknown_kernel(kernel_id: i64) -> McpError {
    McpError::invalid_params(format!("no kernel with id {kernel_id}"), None)
}

fn json_output<T: Serialize>(value: &T, rows: usize) -> Result<ToolOutput, McpError> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(ToolOutput {
        result: CallToolResult::success(vec![Content::text(json)]),
        rows,
    })
}

impl InsightServer {
    async fn fetch_analyst_trades_body(
        &self,
        ticker: Option<String>,
        decision: Option<String>,
        since: Option<String>,
        include_shadow: Option<bool>,
        limit: Option<i64>,
    ) -> Result<ToolOutput, McpError> {
        let since = parse_since_arg(since)?;
        let trades = timed_db(
            "fetch_analyst_trades",
            analyst::fetch_trades(
                &self.pool,
                ticker.as_deref(),
                decision.as_deref(),
                since,
                include_shadow.unwrap_or(true),
                limit,
            ),
        )
        .await
        .map_err(db_error)?;
        let json = serde_json::to_string_pretty(&trades)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(ToolOutput {
            result: CallToolResult::success(vec![Content::text(json)]),
            rows: trades.len(),
        })
    }

    async fn summarise_analyst_trades_body(
        &self,
        since: Option<String>,
        ticker: Option<String>,
    ) -> Result<ToolOutput, McpError> {
        let since = parse_since_arg(since)?;
        let summary = timed_db(
            "summarise_analyst_trades",
            analyst::summarise(&self.pool, since, ticker.as_deref()),
        )
        .await
        .map_err(db_error)?;
        let json = serde_json::to_string_pretty(&summary)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(ToolOutput {
            result: CallToolResult::success(vec![Content::text(json)]),
            rows: summary["counts"].as_array().map_or(0, Vec::len),
        })
    }

    async fn fetch_trade_results_body(
        &self,
        ticker: Option<String>,
    ) -> Result<ToolOutput, McpError> {
        let results: Vec<TradeResult> =
            timed_db("fetch_trade_results", async {
                match ticker {
                    Some(ref t) => sqlx::query_as(
                        "SELECT * FROM trade_results WHERE ticker = $1 ORDER BY earnings_date DESC",
                    )
                    .bind(t)
                    .fetch_all(&self.pool)
                    .await,

                    None => {
                        sqlx::query_as("SELECT * FROM trade_results ORDER BY earnings_date DESC")
                            .fetch_all(&self.pool)
                            .await
                    }
                }
            })
            .await
            .map_err(db_error)?;

        let json = serde_json::to_string_pretty(&results)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(ToolOutput {
            result: CallToolResult::success(vec![Content::text(json)]),
            rows: results.len(),
        })
    }

    async fn summarise_trade_results_body(
        &self,
        ticker: Option<String>,
    ) -> Result<ToolOutput, McpError> {
        let where_clause = if ticker.is_some() {
            "WHERE ticker = $1"
        } else {
            ""
        };

        // PnL is grouped by currency to prevent silent cross-currency aggregation.
        // Summing USD and SEK PnL produces a meaningless number — we surface
        // per-currency breakdowns instead. See NEX-84.
        let query = format!(
            r#"
            SELECT
                currency,
                COUNT(*)            AS total_trades,
                SUM(pnl)            AS total_pnl,
                AVG(pnl_pct)        AS avg_pnl_pct,
                COUNT(*) FILTER (WHERE pnl > 0) AS winning_trades
            FROM trade_results
            {where_clause}
            GROUP BY currency
            ORDER BY currency
            "#
        );

        #[derive(Serialize, sqlx::FromRow)]
        struct CurrencySummary {
            currency: String,
            total_trades: i64,
            total_pnl: Option<f64>,
            avg_pnl_pct: Option<f64>,
            winning_trades: i64,
        }

        let rows: Vec<CurrencySummary> = timed_db("summarise_trade_results", async {
            if let Some(ref t) = ticker {
                sqlx::query_as(&query).bind(t).fetch_all(&self.pool).await
            } else {
                sqlx::query_as(&query).fetch_all(&self.pool).await
            }
        })
        .await
        .map_err(db_error)?;

        let by_currency: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let win_rate = if row.total_trades > 0 {
                    row.winning_trades as f64 / row.total_trades as f64 * 100.0
                } else {
                    0.0
                };
                serde_json::json!({
                    "currency": row.currency,
                    "total_trades": row.total_trades,
                    "winning_trades": row.winning_trades,
                    "win_rate_pct": win_rate,
                    "total_pnl": row.total_pnl.unwrap_or(0.0),
                    "avg_pnl_pct": row.avg_pnl_pct.unwrap_or(0.0),
                })
            })
            .collect();

        let summary = serde_json::json!({ "by_currency": by_currency });

        let json = serde_json::to_string_pretty(&summary)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(ToolOutput {
            result: CallToolResult::success(vec![Content::text(json)]),
            rows: rows.len(),
        })
    }
}

impl ServerHandler for InsightServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: ProtocolVersion::V_2024_11_05,
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: "nexus-insight".into(),
                version: "0.1.0".into(),
            },
            instructions: Some(
                "Provides access to backtested trade results from the Nexus Alpha pipeline.".into(),
            ),
        }
    }

    async fn list_tools(
        &self,
        _: PaginatedRequestParam,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            next_cursor: None,
            tools: self.visible_tools(),
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let kernel_tool = Self::kernel_tool_box()
            .map
            .contains_key(request.name.as_ref());
        let context = ToolCallContext::new(self, request, context);
        if kernel_tool {
            if self.analyst.is_none() {
                return Err(McpError::invalid_params("tool not found", None));
            }
            Self::kernel_tool_box().call(context).await
        } else {
            Self::tool_box().call(context).await
        }
    }
}

#[derive(Parser)]
#[command(about = "MCP server exposing Nexus Alpha trade results")]
struct Args {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    /// Read-only connection to the analyst database; without it the kernel tools are not offered.
    #[arg(long, env = "ANALYST_DATABASE_URL")]
    analyst_database_url: Option<String>,

    #[arg(long, env = "PORT", default_value = "8080")]
    port: u16,

    #[arg(long, env = "METRICS_PORT", default_value = "9464")]
    metrics_port: u16,
}

/// A lazy pool on the analyst database whose sessions are read-only (`default_transaction_read_only`).
fn analyst_pool(url: &str) -> anyhow::Result<PgPool> {
    let options = url
        .parse::<PgConnectOptions>()?
        .options([("default_transaction_read_only", "on")]);
    Ok(PgPoolOptions::new()
        .max_connections(3)
        .connect_lazy_with(options))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/.env")).ok();
    tracing_subscriber::fmt::init();

    let args = Args::parse();

    telemetry::serve_with_buckets(
        "insight",
        args.metrics_port,
        &[
            ("insight_tool_duration_seconds", metrics::DURATION_BUCKETS),
            (
                "insight_db_query_duration_seconds",
                metrics::DURATION_BUCKETS,
            ),
            ("insight_tool_result_rows", metrics::ROW_BUCKETS),
        ],
    )
    .await?;

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&args.database_url)
        .await?;

    let analyst = args
        .analyst_database_url
        .as_deref()
        .map(analyst_pool)
        .transpose()?;
    tracing::info!(kernel_tools = analyst.is_some(), "analyst database");

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], args.port));
    tracing::info!(%addr, "insight MCP server listening");

    rmcp::transport::SseServer::serve(addr)
        .await?
        .with_service(move || InsightServer {
            pool: pool.clone(),
            analyst: analyst.clone(),
            _session: SessionGuard::open(),
        })
        .cancelled()
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KERNEL_TOOLS: [&str; 5] = [
        "list_analyst_kernels",
        "get_analyst_kernel",
        "get_analyst_kernel_results",
        "list_analyst_tests",
        "get_analyst_test",
    ];

    fn server(analyst: bool) -> InsightServer {
        let lazy = |url: &str| {
            PgPoolOptions::new().connect_lazy_with(url.parse::<PgConnectOptions>().expect("url"))
        };
        InsightServer {
            pool: lazy("postgres://u:p@localhost/signal"),
            analyst: analyst.then(|| lazy("postgres://u:p@localhost/analyst")),
            _session: SessionGuard::open(),
        }
    }

    fn names(server: &InsightServer) -> Vec<String> {
        server
            .visible_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect()
    }

    #[tokio::test]
    async fn without_an_analyst_database_the_kernel_tools_are_absent() {
        let names = names(&server(false));
        assert!(names.contains(&"fetch_analyst_trades".to_owned()));
        for tool in KERNEL_TOOLS {
            assert!(
                !names.contains(&tool.to_owned()),
                "{tool} must not be listed"
            );
        }
    }

    #[tokio::test]
    async fn with_an_analyst_database_the_kernel_tools_are_listed() {
        let names = names(&server(true));
        for tool in KERNEL_TOOLS {
            assert!(names.contains(&tool.to_owned()), "{tool} must be listed");
        }
        assert!(names.contains(&"fetch_analyst_trades".to_owned()));
    }

    #[tokio::test]
    async fn a_kernel_tool_called_without_the_database_is_not_found() {
        let server = server(false);
        let error = server
            .get_analyst_kernel_body(1, None, None, None)
            .await
            .err()
            .expect("an error");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(error.message, "tool not found");
    }

    #[tokio::test]
    async fn kernel_tool_descriptions_explain_the_terms() {
        for tool in kernel_tools() {
            let description = tool.description.to_string();
            assert!(
                description.contains("A kernel is a small Rust program"),
                "{}",
                tool.name
            );
            assert!(description.contains("fee-free"), "{}", tool.name);
        }
    }

    #[tokio::test]
    async fn test_tool_descriptions_say_the_results_are_emulated() {
        for tool in kernel_tools() {
            if tool.name.contains("analyst_test") {
                let description = tool.description.to_string();
                assert!(
                    description.contains("EMULATE THE PAST")
                        || description.contains("Emulated results"),
                    "{}",
                    tool.name
                );
                assert!(description.contains("not live insight"), "{}", tool.name);
                assert!(description.contains("look-ahead"), "{}", tool.name);
            }
        }
    }

    fn kernel_tools() -> Vec<Tool> {
        InsightServer::kernel_tool_box().list()
    }

    #[test]
    fn the_analyst_pool_is_lazy_and_rejects_a_bad_url() {
        assert!(analyst_pool("not a url").is_err());
    }
}
