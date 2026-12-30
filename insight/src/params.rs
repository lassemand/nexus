//! The parameters of each MCP tool; the field docs are the descriptions clients see.

use rmcp::schemars::JsonSchema;
use serde::Deserialize;

/// Parameters of `fetch_trade_results`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FetchTradeResultsParams {
    /// Optional ticker symbol to filter by, e.g. AAPL
    pub ticker: Option<String>,
}

/// Parameters of `summarise_trade_results`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SummariseTradeResultsParams {
    /// Optional ticker symbol to filter by
    pub ticker: Option<String>,
}

/// Parameters of `fetch_analyst_trades`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FetchAnalystTradesParams {
    /// Optional ticker to filter by
    pub ticker: Option<String>,
    /// Optional decision: buy, no_buy, abstain or skipped_no_kernel
    pub decision: Option<String>,
    /// Optional lower bound on the release time, RFC 3339 or YYYY-MM-DD
    pub since: Option<String>,
    /// Include shadow trades (default true)
    pub include_shadow: Option<bool>,
    /// Maximum number of trades (default 200, at most 1000)
    pub limit: Option<i64>,
}

/// Parameters of `summarise_analyst_trades`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SummariseAnalystTradesParams {
    /// Optional lower bound on the release time, RFC 3339 or YYYY-MM-DD
    pub since: Option<String>,
    /// Optional ticker to filter by
    pub ticker: Option<String>,
}

/// Parameters of `list_analyst_kernels`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ListAnalystKernelsParams {
    /// Optional ticker to filter by
    pub ticker: Option<String>,
    /// Optional exchange MIC to filter by, e.g. XSTO
    pub mic: Option<String>,
    /// Optional lower bound on the kernel's creation time, RFC 3339 or YYYY-MM-DD
    pub since: Option<String>,
    /// Optional status: candidate, accepted, rejected, superseded or spent
    pub status: Option<String>,
    /// Maximum number of kernels (default 50, at most 100)
    pub limit: Option<i64>,
    /// Include the kernels of emulated test runs (default false: live kernels only)
    pub include_tests: Option<bool>,
}

/// Parameters of `get_analyst_kernel`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetAnalystKernelParams {
    /// The kernel id, from list_analyst_kernels
    pub kernel_id: i64,
    /// Include the Rust source and tests (default false)
    pub include_source: Option<bool>,
    /// Include the Claude transcript of the run (default false)
    pub include_transcript: Option<bool>,
    /// Allow the kernel of an emulated test run (default false: a test kernel is then not found)
    pub include_tests: Option<bool>,
}

/// Parameters of `get_analyst_kernel_results`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetAnalystKernelResultsParams {
    /// The kernel id, from list_analyst_kernels
    pub kernel_id: i64,
    /// Allow the kernel of an emulated test run (default false: a test kernel is then not found)
    pub include_tests: Option<bool>,
}

/// Parameters of `list_analyst_tests`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ListAnalystTestsParams {
    /// Optional ticker to filter by
    pub ticker: Option<String>,
    /// Optional lower bound on the run's start time, RFC 3339 or YYYY-MM-DD
    pub since: Option<String>,
    /// Maximum number of runs (default 50, at most 100)
    pub limit: Option<i64>,
}

/// Parameters of `get_analyst_test`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetAnalystTestParams {
    /// The test run id, from list_analyst_tests
    pub test_id: i64,
}

/// Parameters of `get_company_profile`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetCompanyProfileParams {
    /// The company's ticker
    pub ticker: String,
    /// The exchange MIC, e.g. XSTO; optional when the ticker is registered on one exchange
    pub mic: Option<String>,
    /// Optional point in time, RFC 3339 or YYYY-MM-DD (UTC midnight): the profile as known then
    pub as_of: Option<String>,
    /// Optional list of sections to return, e.g. ["classification", "guidance", "upcoming_events"]; default all
    pub sections: Option<Vec<String>>,
}

/// Parameters of `list_company_profiles`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ListCompanyProfilesParams {
    /// Only companies whose profile is stale (default false)
    pub stale_only: Option<bool>,
}

/// Parameters of `profile_changes`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ProfileChangesParams {
    /// The company's ticker
    pub ticker: String,
    /// The exchange MIC; optional when the ticker is registered on one exchange
    pub mic: Option<String>,
    /// Lower bound on when the fact was stored, RFC 3339 or YYYY-MM-DD
    pub since: String,
}

/// Parameters of `find_companies`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FindCompaniesParams {
    /// GICS sector, e.g. Industrials
    pub gics_sector: Option<String>,
    /// GICS industry, e.g. Machinery
    pub gics_industry: Option<String>,
    /// A company (ticker, TICKER:MIC or name) that the found companies list as a competitor
    pub competitor_of: Option<String>,
}
