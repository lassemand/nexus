mod analyst;
mod gunzip;
mod kernels;
mod metrics;
mod params;
mod profiles;
mod test_runs;

use std::sync::{Arc, OnceLock};

use chrono::{DateTime, NaiveDate, Utc};
use clap::Parser;
use rmcp::{
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::*,
    service::RequestContext,
    tool, tool_router,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData as McpError, RoleServer, ServerHandler,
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

struct InsightServer {
    pool: PgPool,
    analyst: Option<PgPool>,
    /// Set by `initialize`: rmcp also builds a server for each sessionless request.
    session: OnceLock<SessionGuard>,
}

#[tool_router]
impl InsightServer {
    #[tool(description = "Fetch all trade results. Optionally filter by ticker symbol.")]
    async fn fetch_trade_results(
        &self,
        Parameters(params::FetchTradeResultsParams { ticker }): Parameters<
            params::FetchTradeResultsParams,
        >,
    ) -> Result<CallToolResult, McpError> {
        observe("fetch_trade_results", self.fetch_trade_results_body(ticker)).await
    }

    #[tool(
        description = "Summarise trade results: count, total PnL, average PnL%, win rate. Optionally filter by ticker."
    )]
    async fn summarise_trade_results(
        &self,
        Parameters(params::SummariseTradeResultsParams { ticker }): Parameters<
            params::SummariseTradeResultsParams,
        >,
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
        Parameters(params::FetchAnalystTradesParams {
            ticker,
            decision,
            since,
            include_shadow,
            limit,
        }): Parameters<params::FetchAnalystTradesParams>,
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
        Parameters(params::SummariseAnalystTradesParams { since, ticker }): Parameters<
            params::SummariseAnalystTradesParams,
        >,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "summarise_analyst_trades",
            self.summarise_analyst_trades_body(since, ticker),
        )
        .await
    }
}

#[tool_router(router = kernel_tool_router)]
impl InsightServer {
    #[tool(
        description = concat!("List the analyst's kernels, newest first: target (ticker, MIC, fiscal period, expected date), version, status (candidate, accepted, rejected, superseded, spent), created and accepted times, the prep image, the preparation run's outcome, cpu_seconds, wall_seconds, turns, wasm_bytes, the declared metric keys, each metric's role (primary, secondary, context) and why (how a deviation from the expectation moves the share price), test_run_id (set only for a test kernel) and code_available (false once the analyst has cleared the code, 30 days after a kernel is finished). ", glossary!())
    )]
    async fn list_analyst_kernels(
        &self,
        Parameters(params::ListAnalystKernelsParams {
            ticker,
            mic,
            since,
            status,
            limit,
            include_tests,
        }): Parameters<params::ListAnalystKernelsParams>,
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
        Parameters(params::GetAnalystKernelParams {
            kernel_id,
            include_source,
            include_transcript,
            include_tests,
        }): Parameters<params::GetAnalystKernelParams>,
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
        Parameters(params::GetAnalystKernelResultsParams {
            kernel_id,
            include_tests,
        }): Parameters<params::GetAnalystKernelResultsParams>,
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
        Parameters(params::ListAnalystTestsParams {
            ticker,
            since,
            limit,
        }): Parameters<params::ListAnalystTestsParams>,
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
        Parameters(params::GetAnalystTestParams { test_id }): Parameters<
            params::GetAnalystTestParams,
        >,
    ) -> Result<CallToolResult, McpError> {
        observe("get_analyst_test", self.get_analyst_test_body(test_id)).await
    }

    #[tool(
        description = concat!("Get a registered company's profile, as known now or at a past date. The facts come from AUTOMATED RESEARCH: Claude agents read public sources (the company's reports and site, registers, news) and store each fact with its source name and URL, an as_of date (when the fact was published or true; a date-only as_of is the UTC day) and observed_at (when it was stored); they can be wrong or stale, so check the source. Sections: static (rebuilt rarely): identity, classification (GICS sector, industry group, industry, sub-industry, description), business, competitors, dependencies (customers, suppliers), watched_kpis (the KPIs the market watches, with why); dynamic (refreshed more often): board, management, shareholders, guidance, announcements_summary, short_positions; derived from signal's data: upcoming_events (scheduled reports) and insider_transactions (filed in the last year). Point in time: with as_of, each fact is the newest version that was known at that instant (a day-dated fact is known from the end of that day; a timeless fact at any instant), and the derived sections are as signal knew them then, so nothing later leaks in. Without as_of it is the current profile. last_static and last_dynamic are when the last successful run of each kind finished (with as_of, not after it); last_dynamic counts a refresh of one dynamic section (board or management, after an announcement) too. ", glossary!())
    )]
    async fn get_company_profile(
        &self,
        Parameters(params::GetCompanyProfileParams {
            ticker,
            mic,
            as_of,
            sections,
        }): Parameters<params::GetCompanyProfileParams>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "get_company_profile",
            self.get_company_profile_body(ticker, mic, as_of, sections),
        )
        .await
    }

    #[tool(
        description = concat!("List the registered companies with the age of their profiles: last_static and last_dynamic (when the last successful run of each kind finished; a refresh of one dynamic section counts as dynamic) and their ages in days, whether the profile is stale (no successful static run, or the last one older than 365 days), and next_refresh: the run queued or running now and the next scheduled annual report. Refreshes are triggered (registration, an annual report release, a manual request), not timetabled. Facts come from automated research. ", glossary!())
    )]
    async fn list_company_profiles(
        &self,
        Parameters(params::ListCompanyProfilesParams { stale_only }): Parameters<
            params::ListCompanyProfilesParams,
        >,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "list_company_profiles",
            self.list_company_profiles_body(stale_only),
        )
        .await
    }

    #[tool(
        description = concat!("List the changes to a company's profile since a date: each fact stored since then (change = added; superseded when it replaced an earlier version, whose value is given as old; history when a backfill stored an older version that replaced nothing), with the old and the new value side by side, each with source, as_of and observed_at. Facts come from automated research, so a change may be a correction of an earlier mistake rather than something that happened in the world; compare as_of with observed_at. ", glossary!())
    )]
    async fn profile_changes(
        &self,
        Parameters(params::ProfileChangesParams { ticker, mic, since }): Parameters<
            params::ProfileChangesParams,
        >,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "profile_changes",
            self.profile_changes_body(ticker, mic, since),
        )
        .await
    }

    #[tool(
        description = concat!("Find registered companies by their current profile: gics_sector and gics_industry (case-insensitive, whole GICS names such as Industrials and Aerospace & Defense) and competitor_of (a ticker, TICKER:MIC or company name): the companies whose competitors list names that company, with the entry that matched and why. Filters combine with AND; give at least one. Only registered companies are searched. Facts come from automated research, and a company without a profile yet is not found. ", glossary!())
    )]
    async fn find_companies(
        &self,
        Parameters(params::FindCompaniesParams {
            gics_sector,
            gics_industry,
            competitor_of,
        }): Parameters<params::FindCompaniesParams>,
    ) -> Result<CallToolResult, McpError> {
        observe(
            "find_companies",
            self.find_companies_body(gics_sector, gics_industry, competitor_of),
        )
        .await
    }
}

impl InsightServer {
    fn new(pool: PgPool, analyst: Option<PgPool>) -> Self {
        Self {
            pool,
            analyst,
            session: OnceLock::new(),
        }
    }

    fn visible_tools(&self) -> Vec<Tool> {
        let mut tools = Self::tool_router().list_all();
        if self.analyst.is_some() {
            tools.extend(Self::kernel_tool_router().list_all());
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

impl InsightServer {
    async fn get_company_profile_body(
        &self,
        ticker: String,
        mic: Option<String>,
        as_of: Option<String>,
        sections: Option<Vec<String>>,
    ) -> Result<ToolOutput, McpError> {
        let analyst = self.analyst_pool()?;
        let as_of = parse_since_arg(as_of)?;
        if let Some(requested) = &sections {
            profiles::check_sections(requested)
                .map_err(|message| McpError::invalid_params(message, None))?;
        }
        let (ticker, mic) = timed_db(
            "get_company_profile",
            profiles::resolve_mic(&self.pool, &ticker, mic.as_deref()),
        )
        .await
        .map_err(lookup_error)?;
        let profile = timed_db(
            "get_company_profile",
            profiles::get_profile(
                analyst,
                &self.pool,
                &ticker,
                &mic,
                as_of,
                sections.as_deref(),
                Utc::now(),
            ),
        )
        .await
        .map_err(db_error)?;
        json_output(&profile, 1)
    }

    async fn list_company_profiles_body(
        &self,
        stale_only: Option<bool>,
    ) -> Result<ToolOutput, McpError> {
        let analyst = self.analyst_pool()?;
        let companies = timed_db(
            "list_company_profiles",
            profiles::list_profiles(analyst, &self.pool, stale_only.unwrap_or(false), Utc::now()),
        )
        .await
        .map_err(db_error)?;
        json_output(&companies, companies.len())
    }

    async fn profile_changes_body(
        &self,
        ticker: String,
        mic: Option<String>,
        since: String,
    ) -> Result<ToolOutput, McpError> {
        let analyst = self.analyst_pool()?;
        let since = analyst::parse_since(&since)
            .map_err(|message| McpError::invalid_params(message, None))?;
        let (ticker, mic) = timed_db(
            "profile_changes",
            profiles::resolve_mic(&self.pool, &ticker, mic.as_deref()),
        )
        .await
        .map_err(lookup_error)?;
        let changes = timed_db(
            "profile_changes",
            profiles::profile_changes(analyst, &ticker, &mic, since),
        )
        .await
        .map_err(db_error)?;
        json_output(&changes, changes.len())
    }

    async fn find_companies_body(
        &self,
        gics_sector: Option<String>,
        gics_industry: Option<String>,
        competitor_of: Option<String>,
    ) -> Result<ToolOutput, McpError> {
        let analyst = self.analyst_pool()?;
        if [&gics_sector, &gics_industry, &competitor_of]
            .iter()
            .all(|f| f.as_deref().is_none_or(|v| v.trim().is_empty()))
        {
            return Err(McpError::invalid_params(
                "give at least one of gics_sector, gics_industry, competitor_of",
                None,
            ));
        }
        let companies = timed_db(
            "find_companies",
            profiles::find_companies(
                analyst,
                &self.pool,
                gics_sector.as_deref().filter(|v| !v.trim().is_empty()),
                gics_industry.as_deref().filter(|v| !v.trim().is_empty()),
                competitor_of.as_deref().filter(|v| !v.trim().is_empty()),
            ),
        )
        .await
        .map_err(db_error)?;
        json_output(&companies, companies.len())
    }
}

fn lookup_error(error: profiles::LookupError) -> McpError {
    match error {
        profiles::LookupError::Unknown(message) | profiles::LookupError::Ambiguous(message) => {
            McpError::invalid_params(message, None)
        }
        profiles::LookupError::Db(error) => db_error(error),
    }
}

fn unknown_kernel(kernel_id: i64) -> McpError {
    McpError::invalid_params(format!("no kernel with id {kernel_id}"), None)
}

fn json_output<T: Serialize>(value: &T, rows: usize) -> Result<ToolOutput, McpError> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(ToolOutput {
        result: CallToolResult::success(vec![ContentBlock::text(json)]),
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
            result: CallToolResult::success(vec![ContentBlock::text(json)]),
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
            result: CallToolResult::success(vec![ContentBlock::text(json)]),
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
            result: CallToolResult::success(vec![ContentBlock::text(json)]),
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
            result: CallToolResult::success(vec![ContentBlock::text(json)]),
            rows: rows.len(),
        })
    }
}

impl ServerHandler for InsightServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("nexus-insight", "0.1.0"))
            .with_instructions(
                "Provides access to backtested trade results from the Nexus Alpha pipeline.",
            )
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let result = self.negotiate_initialize(&request)?;
        self.session.get_or_init(SessionGuard::open);
        Ok(result)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.visible_tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let kernel_tools = Self::kernel_tool_router();
        let router: ToolRouter<Self> = if kernel_tools.has_route(&request.name) {
            self.analyst_pool()?;
            kernel_tools
        } else {
            Self::tool_router()
        };
        router
            .call(ToolCallContext::new(self, request, context))
            .await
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

    /// Hosts (`host` or `host:port`, comma-separated) a request's `Host` and `Origin` may name; any
    /// other is refused (DNS rebinding protection).
    #[arg(
        long,
        env = "MCP_ALLOWED_HOSTS",
        default_value = "localhost,127.0.0.1,insight.insight.svc.cluster.local"
    )]
    mcp_allowed_hosts: String,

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

/// Splits `MCP_ALLOWED_HOSTS`. An empty list is an error, because rmcp reads it as "allow any host".
fn parse_allowed_hosts(value: &str) -> anyhow::Result<Vec<String>> {
    let hosts: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect();
    anyhow::ensure!(!hosts.is_empty(), "MCP_ALLOWED_HOSTS names no host");
    Ok(hosts)
}

/// The browser origins that may call the server: the allowed hosts over HTTP or HTTPS, on the
/// host's port if it names one, else on any port.
fn allowed_origins(hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .flat_map(|host| {
            let has_port = host
                .rsplit_once(':')
                .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
            let port = if has_port { "" } else { ":*" };
            ["http", "https"].map(|scheme| format!("{scheme}://{host}{port}"))
        })
        .collect()
}

/// The HTTP app: Streamable HTTP at `/mcp`, with `Host` and `Origin` validation against `hosts`.
///
/// Sessions are stateful, and rmcp closes one that is idle for its `SessionConfig::keep_alive`
/// (5 minutes); an open stream or an unanswered request keeps it alive.
fn mcp_app(pool: PgPool, analyst: Option<PgPool>, hosts: Vec<String>) -> axum::Router {
    let config = StreamableHttpServerConfig::default()
        .with_allowed_origins(allowed_origins(&hosts))
        .with_allowed_hosts(hosts);
    let service = StreamableHttpService::new(
        move || Ok(InsightServer::new(pool.clone(), analyst.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    axum::Router::new().route_service("/mcp", service)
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

    let hosts = parse_allowed_hosts(&args.mcp_allowed_hosts)?;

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
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, ?hosts, "insight MCP server listening on /mcp");

    axum::serve(listener, mcp_app(pool, analyst, hosts)).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KERNEL_TOOLS: [&str; 9] = [
        "get_company_profile",
        "list_company_profiles",
        "profile_changes",
        "find_companies",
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
        InsightServer::new(
            lazy("postgres://u:p@localhost/signal"),
            analyst.then(|| lazy("postgres://u:p@localhost/analyst")),
        )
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
            let description = tool.description.clone().expect("a description");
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
                let description = tool.description.clone().expect("a description");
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
        InsightServer::kernel_tool_router().list_all()
    }

    #[test]
    fn the_analyst_pool_is_lazy_and_rejects_a_bad_url() {
        assert!(analyst_pool("not a url").is_err());
    }

    const TEST_HOSTS: &str = "localhost,127.0.0.1";

    struct Client {
        http: reqwest::Client,
        url: String,
        session: Option<String>,
    }

    impl Client {
        async fn start(pool: PgPool, analyst: Option<PgPool>) -> Self {
            let hosts = parse_allowed_hosts(TEST_HOSTS).expect("hosts");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a free port");
            let addr = listener.local_addr().expect("an address");
            tokio::spawn(async move {
                axum::serve(listener, mcp_app(pool, analyst, hosts))
                    .await
                    .expect("the server runs");
            });
            Self {
                http: reqwest::Client::new(),
                url: format!("http://{addr}/mcp"),
                session: None,
            }
        }

        fn post(&self, body: &serde_json::Value) -> reqwest::RequestBuilder {
            let request = self
                .http
                .post(&self.url)
                .header("Accept", "application/json, text/event-stream")
                .json(body);
            match &self.session {
                Some(session) => request.header("Mcp-Session-Id", session),
                None => request,
            }
        }

        async fn initialize(&mut self) -> serde_json::Value {
            let response = self
                .post(&initialize_request())
                .send()
                .await
                .expect("a response");
            assert_eq!(response.status(), 200);
            self.session = Some(
                response.headers()["mcp-session-id"]
                    .to_str()
                    .expect("a session id")
                    .to_owned(),
            );
            let result = rpc_message(&response.text().await.expect("a body"));
            let initialized =
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let accepted = self.post(&initialized).send().await.expect("a response");
            assert_eq!(accepted.status(), 202);
            result
        }

        async fn request(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
            let body =
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
            let response = self.post(&body).send().await.expect("a response");
            assert_eq!(response.status(), 200);
            rpc_message(&response.text().await.expect("a body"))
        }
    }

    fn initialize_request() -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        })
    }

    fn rpc_message(sse: &str) -> serde_json::Value {
        sse.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .find_map(|data| serde_json::from_str(data.trim()).ok())
            .unwrap_or_else(|| panic!("no JSON-RPC message in {sse:?}"))
    }

    #[sqlx::test(migrations = "../signal/migrations")]
    async fn streamable_http_lists_every_tool_and_calls_one(pool: PgPool) {
        sqlx::query(
            "INSERT INTO trade_results (ticker, earnings_date, buy_date, sell_date, buy_price, sell_price, pnl, pnl_pct, currency) \
             VALUES ('AAPL', '2026-01-29', '2026-01-28', '2026-01-30', 100, 110, 10, 10, 'USD'), \
                    ('MSFT', '2026-01-28', '2026-01-27', '2026-01-29', 100, 90, -10, -10, 'USD')",
        )
        .execute(&pool)
        .await
        .expect("rows are inserted");
        let mut client = Client::start(pool.clone(), Some(pool)).await;

        let initialized = client.initialize().await;
        assert_eq!(initialized["result"]["serverInfo"]["name"], "nexus-insight");
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");

        let listed = client.request("tools/list", serde_json::json!({})).await;
        let mut names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name"))
            .collect();
        names.sort_unstable();
        let mut expected = vec![
            "fetch_trade_results",
            "summarise_trade_results",
            "fetch_analyst_trades",
            "summarise_analyst_trades",
        ];
        expected.extend(KERNEL_TOOLS);
        expected.sort_unstable();
        assert_eq!(names, expected);

        let called = client
            .request(
                "tools/call",
                serde_json::json!({"name": "fetch_trade_results", "arguments": {"ticker": "AAPL"}}),
            )
            .await;
        let text = called["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {called}"));
        let rows: serde_json::Value = serde_json::from_str(text).expect("JSON");
        assert_eq!(rows.as_array().map(Vec::len), Some(1));
        assert_eq!(rows[0]["ticker"], "AAPL");
        assert_eq!(rows[0]["pnl"], 10.0);
    }

    #[tokio::test]
    async fn a_host_or_origin_outside_the_allowed_hosts_is_refused() {
        let client = Client::start(server(false).pool, None).await;
        let status = |header: &'static str, value: &'static str| {
            let request = client.post(&initialize_request()).header(header, value);
            async move { request.send().await.expect("a response").status() }
        };
        assert_eq!(status("Host", "evil.example").await, 403);
        assert_eq!(status("Host", "evil.example:8080").await, 403);
        assert_eq!(status("Origin", "http://evil.example").await, 403);
        assert_eq!(status("Origin", "null").await, 403);
        assert_eq!(status("Host", "localhost:8080").await, 200);
        assert_eq!(status("Origin", "http://localhost:3000").await, 200);
    }

    #[tokio::test]
    async fn sessions_are_counted_from_initialize_until_they_end() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _recorder = ::metrics::set_default_local_recorder(&recorder);
        let mut client = Client::start(server(false).pool, None).await;

        client.initialize().await;
        client.request("tools/list", serde_json::json!({})).await;
        let text = handle.render();
        assert!(text.contains("insight_sse_sessions 1"), "{text}");
        assert!(text.contains("insight_sse_connections_total 1"), "{text}");

        let session = client.session.take().expect("a session");
        let ended = client
            .http
            .delete(&client.url)
            .header("Mcp-Session-Id", session)
            .send()
            .await
            .expect("a response");
        assert!(ended.status().is_success(), "{}", ended.status());
        for _ in 0..200 {
            if handle.render().contains("insight_sse_sessions 0") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the session is still counted: {}", handle.render());
    }

    #[test]
    fn idle_sessions_time_out() {
        let keep_alive = LocalSessionManager::default().session_config.keep_alive;
        assert_eq!(keep_alive, Some(std::time::Duration::from_secs(300)));
    }

    #[test]
    fn allowed_hosts_are_split_and_never_empty() {
        assert_eq!(
            parse_allowed_hosts(" localhost, 10.0.0.1:8080 ,").expect("hosts"),
            ["localhost", "10.0.0.1:8080"]
        );
        assert!(parse_allowed_hosts(" , ").is_err());
    }

    #[test]
    fn allowed_origins_follow_the_hosts_ports() {
        let hosts = ["localhost".to_owned(), "10.0.0.1:8080".to_owned()];
        assert_eq!(
            allowed_origins(&hosts),
            [
                "http://localhost:*",
                "https://localhost:*",
                "http://10.0.0.1:8080",
                "https://10.0.0.1:8080"
            ]
        );
    }
}
