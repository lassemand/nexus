mod analyst_profile;
mod analyst_report;
mod analyst_test;
mod analyst_token;
mod companies;
mod conductor_token;
mod lookup;
mod orders;
mod saxo_auth;
#[cfg(test)]
mod test_support {
    use std::sync::RwLock;

    /// Held for writing while a test writes an executable script, for reading
    /// around every process spawn, so a child never inherits a file open for writing.
    pub static SPAWN: RwLock<()> = RwLock::new(());
}

use alpha::CalendarProvider;
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use futures::future::join_all;
use model::generated::{ReportNote, TickerRegistration};
use prost::Message;
use rdkafka::{
    producer::{FutureProducer, FutureRecord},
    ClientConfig,
};
use serde::Deserialize;
use std::time::Duration;

/// Nexus CLI — interact with the nexus insider-signal pipeline.
#[derive(Parser)]
#[command(
    name = "nexus",
    about = "Nexus CLI — interact with the nexus insider-signal pipeline"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Register one or more tickers for signal tracking.
    ///
    /// Validates each ticker against Yahoo Finance before publishing a
    /// TickerRegistration protobuf message to the configured Kafka topic.
    /// For Nordic listings it also looks up the MFN company (slug and name)
    /// and, for Swedish ones, the FI insider-register issuer, and asks when a
    /// lookup has several candidates. Registering an already registered
    /// ticker again fills in its mappings; with `--isin` it sets or replaces
    /// the listing's ISIN, and saxo-stream resolves the instrument again
    /// within seconds.
    /// All tickers are attempted even if earlier ones fail; the process
    /// exits with code 1 if any validation or delivery fails.
    Register {
        /// Ticker symbols to register (e.g. AAPL MSFT GOMX.ST).
        ///
        /// Yahoo Finance exchange suffixes (e.g. `.ST` for Stockholm) are
        /// accepted as a lookup hint. The canonical ticker stored is always
        /// the suffix-stripped form (e.g. `GOMX`); exchange MIC and currency
        /// are resolved automatically from Yahoo's response metadata.
        #[arg(required = true)]
        tickers: Vec<String>,

        /// Override the MIC Yahoo implies, e.g. `FNDK` for First North Denmark
        /// or `XSTO` for a Stockholm main-market share. Must be a known MIC in
        /// the same country as Yahoo's exchange.
        #[arg(long)]
        mic: Option<String>,

        /// MFN slug (`https://mfn.se/a/<slug>`); skips the MFN lookup. One ticker only.
        #[arg(long)]
        mfn_slug: Option<String>,

        /// Issuer name in FI's insider register; skips the FI lookup. One ticker only.
        #[arg(long)]
        fi_issuer: Option<String>,

        /// ISIN of this listing (its own share class), e.g. when MFN lists one
        /// per share class and none is sent. Sets or replaces the ISIN of an
        /// already registered listing. One ticker only.
        #[arg(long, value_parser = lookup::parse_isin)]
        isin: Option<String>,

        /// Widget id of the company's Inderes newsroom: the `data-widget-id`
        /// of the `<script class="InderesWidget">` on its media or news page,
        /// of the `PublicationArchive` widget that includes press releases.
        /// nordic-live then polls it for non-regulatory releases MFN leaves
        /// out. One ticker only.
        #[arg(long = "inderes-widget", value_parser = lookup::parse_inderes_widget)]
        inderes_widget: Option<String>,

        /// Kafka broker addresses.
        #[arg(long, env = "KAFKA_BROKERS", default_value = "localhost:9092")]
        brokers: String,

        /// Kafka topic for ticker registrations.
        #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = "company.tickers")]
        topic: String,
    },

    /// Withdraw the registration of one or more tickers.
    ///
    /// Publishes a TickerRegistration with `unregister` set to the same topic.
    /// chronicle and signal then drop the listing from their `companies`
    /// tables and stop fetching it; data already stored for it is kept.
    /// Registering the ticker again brings it back.
    Unregister {
        /// Ticker symbols to unregister, as given to `register` (e.g. TRMD GOMX.ST).
        #[arg(required = true)]
        tickers: Vec<String>,

        /// The MIC the listing was registered on. Skips the Yahoo Finance
        /// lookup, so it also works for delisted tickers.
        #[arg(long)]
        mic: Option<String>,

        /// Kafka broker addresses.
        #[arg(long, env = "KAFKA_BROKERS", default_value = "localhost:9092")]
        brokers: String,

        /// Kafka topic for ticker registrations.
        #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = "company.tickers")]
        topic: String,
    },

    /// Add a note the analyst agent must take into account for a company's report.
    ///
    /// A note made before the report's kernel is prepared is included in the
    /// preparation; a note that arrives after it triggers a new preparation.
    /// The analyst ignores notes for companies that are not registered.
    ///
    /// Example: nexus expect GOMX.ST --period 2026-Q4 "Order intake above SEK 1.2 bn matters"
    Expect {
        /// Ticker symbol, as given to `register` (e.g. GOMX or GOMX.ST).
        ticker: String,

        /// The MIC the listing is on. Skips the Yahoo Finance lookup.
        #[arg(long)]
        mic: Option<String>,

        /// Fiscal period the note is about, e.g. `2026-Q4`, `2026-H1` or `2026`.
        /// Without it the note is about the company's next report.
        #[arg(long, value_parser = parse_period)]
        period: Option<String>,

        /// Author of the note. Defaults to the OS user name.
        #[arg(long)]
        author: Option<String>,

        /// The note, at most 4 KiB. `-` reads it from stdin.
        text: String,

        /// Kafka broker addresses.
        #[arg(long, env = "KAFKA_BROKERS", default_value = "localhost:9092")]
        brokers: String,

        /// Kafka topic for report notes.
        #[arg(long, env = "ANALYST_NOTES_TOPIC", default_value = "analyst.notes")]
        topic: String,
    },

    /// Fetch and store trading holiday data for an exchange.
    ///
    /// Fetches public holiday data from the Nager.Date API
    /// (https://date.nager.at) and maps it to exchange-specific closure
    /// rules, then upserts the results into the trading_holidays table.
    ///
    /// Example: nexus calendar sync --exchange FNSE --year 2028
    #[command(subcommand_required = true)]
    Calendar {
        #[command(subcommand)]
        action: CalendarAction,
    },

    /// Saxo Bank OAuth2 operations.
    ///
    /// Example: nexus saxo auth --client-id <ID> --redirect-uri http://localhost:7878/callback \
    ///   --register-endpoint http://localhost:8080/tokens
    #[command(subcommand_required = true)]
    Saxo {
        #[command(subcommand)]
        action: SaxoAction,
    },

    /// Conductor operator commands.
    ///
    /// Example: nexus conductor claude-token --wait
    #[command(subcommand_required = true)]
    Conductor {
        #[command(subcommand)]
        action: ConductorAction,
    },

    /// Registered companies, read from the `company.tickers` topic.
    ///
    /// Example: nexus companies list --mic <MIC>
    #[command(subcommand_required = true)]
    Companies {
        #[command(subcommand)]
        action: CompaniesAction,
    },

    /// Analyst operator commands.
    ///
    /// Example: nexus analyst test <TICKER>
    #[command(subcommand_required = true)]
    Analyst {
        #[command(subcommand)]
        action: AnalystAction,
    },

    /// Simulated order trading: choose the companies, see and set their order limits.
    ///
    /// The analyst buys a share on **simulated** money when its company
    /// announces an order at or above the company's limit; no real order is
    /// ever placed. Companies take part only once enabled; an agent then
    /// proposes their limits, which become active once they pass fixed checks.
    /// The owner's own limits (`set`) win over the agent's. Runs through the
    /// analyst's loopback-only admin API (a `kubectl port-forward` to
    /// deploy/analyst for the command's duration).
    ///
    /// Example: nexus orders enable <TICKER> <TICKER>
    #[command(subcommand_required = true)]
    Orders {
        #[command(subcommand)]
        action: OrdersAction,

        #[command(flatten)]
        common: AnalystCommon,
    },

    /// Print shell completion scripts.
    ///
    /// Install with:
    ///   source <(nexus completions zsh)
    /// or copy to ~/.zsh/completions/_nexus and restart your shell.
    Completions {
        #[command(subcommand)]
        shell: CompletionsShell,
    },
}

#[derive(Subcommand)]
enum CompaniesAction {
    /// List the active registrations.
    ///
    /// Replays `company.tickers` like chronicle does (the last message per
    /// listing wins) and prints one row per active listing, sorted by MIC and
    /// ticker. Needs only the Kafka brokers. Warnings (a Nordic listing without
    /// an MFN slug, a slug or ISIN on several listings, an undecodable
    /// message) go to stderr; the exit code stays 0.
    List {
        /// Only listings on this MIC.
        #[arg(long)]
        mic: Option<String>,

        /// Also list unregistered listings, with the time they were withdrawn.
        #[arg(long)]
        withdrawn: bool,

        /// Print one JSON document on stdout.
        #[arg(long)]
        json: bool,

        /// Kafka broker addresses.
        #[arg(long, env = "KAFKA_BROKERS", default_value = "localhost:9092")]
        brokers: String,

        /// Kafka topic for ticker registrations.
        #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = "company.tickers")]
        topic: String,
    },
}

#[derive(Subcommand)]
enum AnalystAction {
    /// Replay a registered company's latest report as a test run.
    ///
    /// `nexus analyst test <TICKER>` starts a run, follows it (polling every 5 s;
    /// a run takes 10 to 30 minutes) and prints which values the kernel found
    /// important for the share's reaction and why, then what the share did.
    /// `nexus analyst test status <ID>` follows or shows a run;
    /// `nexus analyst test list` lists recent runs. The analyst's admin API is
    /// loopback-only: the command opens a `kubectl port-forward` to
    /// deploy/analyst (namespace analyst) for its duration. Results emulate the
    /// past and are never live data.
    Test(AnalystTest),

    /// Rotate the Claude token the analyst's Jobs run on and register its estimated expiry.
    ///
    /// Runs `claude setup-token` (complete the browser login), patches Vault
    /// `secret/nexus/analyst-prep` with the token and its expiry, forces both
    /// ExternalSecrets (`analyst-prep-secret`, `analyst-credential-meta`) to sync,
    /// waits for the Secret to hold the token and checks the expiry the analyst
    /// reports (it re-reads it every 10 minutes). Restarts nothing: each Job
    /// reads the Secret when it starts. The token is never printed, logged or
    /// written to disk.
    ClaudeToken {
        /// Kube context to use; no other context is touched.
        #[arg(long, default_value = "orbstack")]
        context: String,

        /// How many days a new token is assumed to last (one day is subtracted).
        #[arg(long, default_value_t = 365)]
        valid_days: i64,

        /// Register this expiry (RFC 3339 date) instead of the estimate.
        #[arg(long)]
        expires_at: Option<String>,

        /// Vault KV path to patch.
        #[arg(long, default_value = "secret/nexus/analyst-prep")]
        vault_path: String,

        /// Run the checks and print the steps; run and write nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Company profiles: show one, queue a manual refresh, follow a run.
    ///
    /// `nexus analyst profile show <TICKER> [--as-of <date>]` prints the profile
    /// in sections with its sources as footnotes (facts come from automated
    /// research); `refresh <TICKER> --static|--dynamic` queues a run through the
    /// loopback-only admin API (a `kubectl port-forward` to deploy/analyst) and
    /// prints its id; `status <ID>` follows it.
    #[command(subcommand_required = true)]
    Profile {
        #[command(subcommand)]
        action: ProfileAction,

        #[command(flatten)]
        common: AnalystCommon,
    },
}

#[derive(Subcommand)]
enum OrdersAction {
    /// Enable simulated order trading for companies and queue their setup runs.
    Enable {
        /// Tickers of registered companies; every one is tried.
        #[arg(required = true)]
        tickers: Vec<String>,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,
    },

    /// Stop new simulated trades for companies; open simulated trades finish.
    Disable {
        /// Tickers of enabled companies; every one is tried.
        #[arg(required = true)]
        tickers: Vec<String>,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,
    },

    /// List the enabled companies with state, limits, hold, age and who set them.
    List {
        /// Also list companies that were enabled once and are disabled now.
        #[arg(long)]
        all: bool,
    },

    /// Show a company's limits, why it is (not) trading, checks, past orders, run and decisions.
    Show {
        /// Ticker of an enabled company.
        ticker: String,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,
    },

    /// Queue a new setup run of a company's limits and follow it (Ctrl-C stops following, not the run).
    Refresh {
        /// Ticker of an enabled company.
        ticker: String,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,

        /// Print the run id and return at once.
        #[arg(long)]
        no_follow: bool,
    },

    /// Set the owner's own limits; they win over the agent's.
    ///
    /// In money (--min-value with --currency; amounts in whole units of the
    /// currency: 50m, 1.2bn, 500k or 50000000), or in capacity (--min-capacity
    /// 300MW or 1.2GW) for a company whose orders state MW rather than a value.
    Set {
        /// Ticker of an enabled company.
        ticker: String,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,

        /// Buy on a firm order of at least this value, e.g. 50m (limits in money).
        #[arg(
            long,
            required_unless_present = "min_capacity",
            conflicts_with = "min_capacity"
        )]
        min_value: Option<String>,

        /// The ISO currency of the amounts, e.g. SEK (limits in money).
        #[arg(
            long,
            required_unless_present = "min_capacity",
            conflicts_with = "min_capacity"
        )]
        currency: Option<String>,

        /// Buy on a framework agreement of at least this value; without it, never.
        #[arg(long, conflicts_with = "min_capacity")]
        min_framework_value: Option<String>,

        /// Buy on a firm order of at least this capacity, e.g. 300MW or 1.2GW
        /// (limits in MW, for companies whose orders state a capacity, not a value).
        #[arg(long)]
        min_capacity: Option<String>,

        /// Buy on a framework agreement of at least this capacity; without it, never.
        #[arg(long, requires = "min_capacity", conflicts_with_all = ["min_value", "currency"])]
        min_framework_capacity: Option<String>,

        /// How long to hold, in trading minutes: 90m, 2h, 1h30m (default 2h).
        #[arg(long)]
        hold: Option<String>,

        /// Why, stored with the limits.
        #[arg(long)]
        reason: Option<String>,
    },

    /// Remove the owner's limits; the newest agent limits that passed their checks apply again.
    Unset {
        /// Ticker of an enabled company.
        ticker: String,

        /// Exchange MIC, needed for a ticker listed on two exchanges.
        #[arg(long)]
        mic: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProfileAction {
    /// Print a company's profile, now or as known at a past date.
    Show {
        /// Ticker of a registered company.
        ticker: String,

        /// Exchange MIC; without it, resolved like `nexus register` does.
        #[arg(long)]
        mic: Option<String>,

        /// The profile as known then: RFC 3339 or YYYY-MM-DD (UTC midnight).
        #[arg(long)]
        as_of: Option<String>,
    },

    /// Queue a manual profile run and print its id.
    Refresh {
        /// Ticker of a registered company.
        ticker: String,

        /// Exchange MIC; without it, resolved like `nexus register` does.
        #[arg(long)]
        mic: Option<String>,

        /// Rebuild the static sections (business, competitors, KPIs, ...).
        #[arg(long = "static", group = "kind")]
        static_profile: bool,

        /// Refresh the dynamic sections (board, management, guidance, ...).
        #[arg(long, group = "kind")]
        dynamic: bool,
    },

    /// Follow a profile run (polling every 5 s), or show a finished one.
    Status {
        /// The run id `refresh` printed.
        id: i64,

        /// Show the run as it is now instead of following it.
        #[arg(long)]
        no_follow: bool,
    },
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct AnalystTest {
    #[command(subcommand)]
    action: Option<AnalystTestAction>,

    /// Ticker of a registered company.
    #[arg(required = true)]
    ticker: Option<String>,

    /// Exchange MIC; without it, resolved like `nexus register` does.
    #[arg(long)]
    mic: Option<String>,

    /// Print the run id and exit instead of following the run.
    #[arg(long)]
    no_follow: bool,

    #[command(flatten)]
    common: AnalystCommon,
}

#[derive(Args, Clone)]
struct AnalystCommon {
    /// Kube context whose cluster runs the analyst.
    #[arg(long, global = true, default_value = "orbstack")]
    context: String,

    /// Machine-readable output: one JSON document on stdout, progress on stderr.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum AnalystTestAction {
    /// Follow a run, or show a finished one.
    Status {
        /// The run's id.
        id: i64,

        /// Show the run as it is now instead of following it.
        #[arg(long)]
        no_follow: bool,
    },

    /// List recent runs: company, report, decision, pnl_pct and status.
    List {
        /// How many runs (newest first, at most 100).
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
}

#[derive(Subcommand)]
enum ConductorAction {
    /// Rotate conductor's Claude token and register its estimated expiry.
    ///
    /// Runs `claude setup-token` (complete the browser login), patches
    /// Vault `secret/nexus/conductor` with the token and its expiry, forces the
    /// ExternalSecret to sync, restarts deploy/conductor and checks the expiry
    /// conductor reports. Uses your own `claude`, `vault` and `kubectl` logins.
    /// The token is never printed, logged or written to disk. The expiry is an
    /// estimate: setup-token tokens last about a year.
    ClaudeToken {
        /// Kube context to use; no other context is touched.
        #[arg(long, default_value = "orbstack")]
        context: String,

        /// Restart even if sets or reviews are mid-turn (their turns are killed).
        #[arg(long, conflicts_with = "wait")]
        force: bool,

        /// Wait (polling every 30 s) until no set or review is busy.
        #[arg(long)]
        wait: bool,

        /// Longest wait for busy sessions, e.g. 30m.
        #[arg(long, default_value = "30m", value_parser = conductor_token::parse_duration)]
        wait_timeout: std::time::Duration,

        /// How many days a new token is assumed to last (one day is subtracted).
        #[arg(long, default_value_t = 365)]
        valid_days: i64,

        /// Register this expiry (RFC 3339 date) instead of the estimate.
        #[arg(long)]
        expires_at: Option<String>,

        /// Vault KV path to patch.
        #[arg(long, default_value = "secret/nexus/conductor")]
        vault_path: String,

        /// Run the checks, list busy sessions and print the remaining steps.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum SaxoAction {
    /// Perform the Saxo OAuth2 authorization-code flow and register the
    /// resulting tokens with a running saxo_stream instance.
    ///
    /// Flow:
    ///   1. Opens the Saxo /authorize URL in your browser (or prints it for
    ///      copy-paste if auto-open fails).
    ///   2. Listens on --callback-port for the browser redirect.
    ///   3. Exchanges the authorization code for an access + refresh token pair.
    ///   4. POSTs the tokens to --register-endpoint, which unblocks saxo_stream
    ///      startup — no manual copy-paste into Vault or .env needed.
    ///   5. Prints all four token values to stdout as a fallback record.
    ///
    /// In the normal case (step 4 succeeds), the stdout output can be ignored —
    /// saxo_stream will start streaming automatically once the POST is received.
    Auth {
        /// Saxo application OAuth2 client ID (from the Saxo developer portal).
        #[arg(long, env = "SAXO_CLIENT_ID")]
        client_id: String,

        /// Saxo application OAuth2 client secret.
        ///
        /// Prefer SAXO_CLIENT_SECRET env var over a bare flag value —
        /// CLI arguments are visible in `ps aux` and shell history.
        #[arg(long, env = "SAXO_CLIENT_SECRET")]
        client_secret: String,

        /// Saxo authorization server base URL.
        /// Use the SIM host (default) for testing, the Live host for production.
        #[arg(
            long,
            env = "SAXO_AUTH_BASE",
            default_value = "https://sim.logonvalidation.net"
        )]
        auth_base: String,

        /// Redirect URI registered in the Saxo developer portal.
        /// Must match exactly (scheme, host, port, path).
        /// Example: http://localhost:7878/callback
        #[arg(long, env = "SAXO_REDIRECT_URI")]
        redirect_uri: String,

        /// Local port to listen on for the OAuth callback redirect.
        /// Must match the port in --redirect-uri.
        #[arg(
            long,
            env = "SAXO_CALLBACK_PORT",
            default_value_t = saxo_auth::DEFAULT_CALLBACK_PORT
        )]
        callback_port: u16,

        /// saxo_stream /tokens endpoint to POST the token pair to.
        /// Receiving this POST unblocks saxo_stream's startup and starts streaming.
        /// Reach it via kubectl port-forward:
        ///   kubectl port-forward deploy/saxo-stream 8080:8081
        /// then pass: http://localhost:8080/tokens
        #[arg(long, env = "SAXO_REGISTER_ENDPOINT")]
        register_endpoint: String,
    },
}

#[derive(Subcommand)]
enum CalendarAction {
    /// Fetch trading holidays for a country from Nager.Date and upsert into the DB.
    ///
    /// Uses country codes (ISO 3166-1 alpha-2), not exchange MICs.
    /// Multiple exchanges may share the same country calendar (e.g. XNYS
    /// and XNAS both use "US"). Reads DATABASE_URL from the environment.
    ///
    /// Examples:
    ///   nexus calendar sync --country SE --year 2029
    ///   nexus calendar sync --country US --year 2029
    ///   nexus calendar sync --country DK --from-year 2015 --to-year 2027
    Sync {
        /// ISO 3166-1 alpha-2 country code (e.g. SE, US, DK).
        #[arg(long)]
        country: String,

        /// Calendar year to fetch (e.g. 2028).
        #[arg(long, conflicts_with_all = ["from_year", "to_year"], required_unless_present = "from_year")]
        year: Option<i32>,

        /// First year of a range to fetch (inclusive).
        #[arg(long, requires = "to_year")]
        from_year: Option<i32>,

        /// Last year of a range to fetch (inclusive).
        #[arg(long, requires = "from_year")]
        to_year: Option<i32>,
    },
}

#[derive(Subcommand)]
enum CompletionsShell {
    /// Generate zsh completions.
    ///
    /// Install with:
    ///   source <(nexus completions zsh)
    /// or copy to ~/.zsh/completions/_nexus and restart your shell.
    Zsh,
}

const ZSH_COMPLETION_SCRIPT: &str = r#"#compdef nexus

_nexus() {
  local state

  _arguments \
    '(-h --help)'{-h,--help}'[show help]' \
    '1: :->command' \
    '*:: :->args'

  case $state in
    command)
      local commands
      commands=(
        'register:Register tickers for signal tracking'
        'unregister:Withdraw ticker registrations'
        'expect:Add a note for the analyst about a company report'
        'calendar:Fetch and store trading holiday data for an exchange'
        'saxo:Saxo Bank OAuth2 operations'
        'conductor:Conductor operator commands'
        'companies:Registered companies from company.tickers'
        'orders:Simulated order trading: companies and their order limits'
        'completions:Print shell completion scripts'
      )
      _describe 'command' commands
      ;;
    args)
      case $words[1] in
        calendar)
          local actions
          actions=('sync:Fetch trading holidays and upsert into the DB')
          _describe 'action' actions
          ;;
        saxo)
          local actions
          actions=('auth:Perform the Saxo OAuth2 authorization-code flow')
          _describe 'action' actions
          ;;
        conductor)
          local actions
          actions=('claude-token:Rotate conductor Claude token and register its expiry')
          _describe 'action' actions
          ;;
        companies)
          local actions
          actions=('list:List the registered companies')
          _describe 'action' actions
          ;;
        orders)
          local actions
          actions=('enable:Enable simulated order trading for companies' 'disable:Stop new simulated trades for companies' 'list:List the enabled companies and their limits' 'show:Show a company'"'"'s limits, checks, orders and decisions' 'refresh:Queue and follow a new setup run' 'set:Set the owner'"'"'s own limits' 'unset:Remove the owner'"'"'s limits')
          _describe 'action' actions
          ;;
        analyst)
          local actions
          actions=('test:Replay a report as a test run' 'profile:Company profiles' 'claude-token:Rotate the analyst Claude token and register its expiry')
          _describe 'action' actions
          ;;
        completions)
          local shells
          shells=('zsh:Generate zsh completions')
          _describe 'shell' shells
          ;;
      esac
      ;;
  esac
}

_nexus "$@"
"#;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Register {
            tickers,
            mic,
            mfn_slug,
            fi_issuer,
            isin,
            inderes_widget,
            brokers,
            topic,
        } => {
            let overrides = lookup::Overrides {
                mfn_slug,
                fi_issuer,
                isin,
                inderes_widget_id: inderes_widget,
            };
            cmd_register(tickers, mic, overrides, brokers, topic).await
        }

        Commands::Unregister {
            tickers,
            mic,
            brokers,
            topic,
        } => cmd_unregister(tickers, mic, brokers, topic).await,

        Commands::Expect {
            ticker,
            mic,
            period,
            author,
            text,
            brokers,
            topic,
        } => {
            let text = if text == "-" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                    .context("failed to read the note from stdin")?;
                buf
            } else {
                text
            };
            let text = match validate_note_text(&text) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("✗ {e}");
                    std::process::exit(2);
                }
            };
            cmd_expect(ticker, mic, period, author, text, brokers, topic).await
        }

        Commands::Calendar {
            action:
                CalendarAction::Sync {
                    country,
                    year,
                    from_year,
                    to_year,
                },
        } => {
            let (from, to) = match (year, from_year, to_year) {
                (Some(y), _, _) => (y, y),
                (None, Some(f), Some(t)) => (f, t),
                // clap guarantees one of the two forms
                _ => anyhow::bail!("pass --year, or --from-year with --to-year"),
            };
            for y in from..=to {
                cmd_calendar_sync(country.clone(), y).await?;
            }
            Ok(())
        }

        Commands::Saxo {
            action:
                SaxoAction::Auth {
                    client_id,
                    client_secret,
                    auth_base,
                    redirect_uri,
                    callback_port,
                    register_endpoint,
                },
        } => {
            saxo_auth::cmd_saxo_auth(
                &client_id,
                &client_secret,
                &auth_base,
                &redirect_uri,
                callback_port,
                &register_endpoint,
            )
            .await
        }

        Commands::Conductor {
            action:
                ConductorAction::ClaudeToken {
                    context,
                    force,
                    wait,
                    wait_timeout,
                    valid_days,
                    expires_at,
                    vault_path,
                    dry_run,
                },
        } => {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let tools = conductor_token::Tools::resolve(&path)?;
            let opts = conductor_token::Options {
                context,
                vault_path,
                valid_days,
                expires_at,
                force,
                wait,
                wait_timeout,
                dry_run,
                poll_interval: Duration::from_secs(30),
                sync_timeout: Duration::from_secs(120),
                verify_timeout: Duration::from_secs(60),
            };
            tokio::task::spawn_blocking(move || conductor_token::rotate(&tools, &opts)).await?
        }

        Commands::Analyst {
            action:
                AnalystAction::ClaudeToken {
                    context,
                    valid_days,
                    expires_at,
                    vault_path,
                    dry_run,
                },
        } => {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let tools = conductor_token::Tools::resolve(&path)?;
            let opts = analyst_token::Options {
                context,
                vault_path,
                valid_days,
                expires_at,
                dry_run,
                poll_interval: Duration::from_secs(30),
                sync_timeout: Duration::from_secs(120),
                verify_timeout: Duration::from_secs(11 * 60),
            };
            tokio::task::spawn_blocking(move || analyst_token::rotate(&tools, &opts)).await?
        }

        Commands::Analyst {
            action: AnalystAction::Test(test),
        } => cmd_analyst_test(test).await,

        Commands::Analyst {
            action: AnalystAction::Profile { action, common },
        } => cmd_analyst_profile(action, common).await,

        Commands::Companies {
            action:
                CompaniesAction::List {
                    mic,
                    withdrawn,
                    json,
                    brokers,
                    topic,
                },
        } => {
            let result = tokio::task::spawn_blocking(move || {
                companies::list(
                    mic,
                    withdrawn,
                    json,
                    &brokers,
                    &topic,
                    std::time::Duration::from_secs(10),
                )
            })
            .await?;
            if let Err(e) = result {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
            Ok(())
        }

        Commands::Orders { action, common } => cmd_orders(action, common).await,

        Commands::Completions {
            shell: CompletionsShell::Zsh,
        } => cmd_completions_zsh(),
    }
}

#[derive(Deserialize)]
struct YahooChart {
    chart: YahooChartInner,
}

#[derive(Deserialize)]
struct YahooChartInner {
    result: Option<Vec<YahooChartResult>>,
}

#[derive(Deserialize)]
struct YahooChartResult {
    meta: YahooMeta,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct YahooMeta {
    /// e.g. "NMS", "NYQ", "STO"
    exchange_name: Option<String>,
    /// ISO 4217 currency code (e.g. "USD", "SEK")
    currency: Option<String>,
}

/// Resolved ticker metadata from Yahoo Finance.
struct ResolvedTicker {
    /// Canonical ticker without Yahoo exchange suffix (e.g. "GOMX" not "GOMX.ST").
    canonical: String,
    exchange_mic: String,
    currency: String,
}

/// Suffix-stripped, uppercase ticker (`NOVO-B.CO` → `NOVO-B`).
fn canonical_ticker(input: &str) -> String {
    input.split('.').next().unwrap_or(input).to_uppercase()
}

/// Validate a ticker against Yahoo Finance and resolve its exchange MIC and currency.
///
/// Accepts Yahoo-style exchange suffixes (e.g. `GOMX.ST`) as a lookup hint;
/// the canonical ticker returned is always suffix-stripped (e.g. `GOMX`).
///
/// Fails loudly if:
/// - Yahoo returns no result for the ticker.
/// - Yahoo's exchange code is not in the mapping table (never silently defaults).
async fn validate_and_resolve(
    client: &reqwest::Client,
    input: &str,
    mic_override: Option<&str>,
) -> Result<Option<ResolvedTicker>> {
    use model::asset::mic;

    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{input}");
    let resp = client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("Yahoo Finance request failed")?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let body: YahooChart = resp
        .json()
        .await
        .context("failed to parse Yahoo Finance response")?;

    let result = match body.chart.result.and_then(|mut r| r.pop()) {
        Some(r) => r,
        None => return Ok(None),
    };

    let yahoo_exchange = result
        .meta
        .exchange_name
        .as_deref()
        .unwrap_or("")
        .to_string();

    let exchange_mic = match mic::mic_for_yahoo_exchange(&yahoo_exchange) {
        Some(m) => m.to_string(),
        None => {
            anyhow::bail!(
                "Yahoo exchange code '{yahoo_exchange}' for '{input}' is not in the MIC \
                 mapping table — add it to a model::nordic venue (Nordic) or model::asset::mic::YAHOO_EXCHANGE_TO_MIC \
                 before registering this ticker"
            );
        }
    };

    let exchange_mic = mic::apply_override(&exchange_mic, mic_override)
        .map_err(|e| anyhow::anyhow!("{input}: {e}"))?;

    let currency = match result.meta.currency.filter(|c| !c.is_empty()) {
        Some(c) => c,
        None => mic::currency(&exchange_mic)
            .with_context(|| {
                format!("Yahoo gave no currency for '{input}' and MIC {exchange_mic} has no known currency")
            })?
            .to_string(),
    };

    // Strip Yahoo exchange suffix (e.g. ".ST") to get the canonical ticker.
    let canonical = canonical_ticker(input);

    Ok(Some(ResolvedTicker {
        canonical,
        exchange_mic,
        currency,
    }))
}

/// Validate each ticker against Yahoo Finance (resolving exchange + currency
/// automatically), then publish `TickerRegistration` protobuf messages to Kafka.
async fn cmd_register(
    tickers: Vec<String>,
    mic_override: Option<String>,
    overrides: lookup::Overrides,
    brokers: String,
    topic: String,
) -> Result<()> {
    check_single_ticker_overrides(tickers.len(), &overrides)?;
    let http = reqwest::Client::new();

    // Resolve all tickers concurrently.
    let resolution_futures: Vec<_> = tickers
        .iter()
        .map(|raw| {
            let input = raw.clone();
            let http = http.clone();
            let mic_override = mic_override.clone();
            async move {
                match validate_and_resolve(&http, &input, mic_override.as_deref()).await {
                    Ok(Some(resolved)) => Ok::<_, anyhow::Error>(Some(resolved)),
                    Ok(None) => {
                        eprintln!("✗ {input} — not found on Yahoo Finance");
                        Ok(None)
                    }
                    Err(e) => {
                        eprintln!("✗ {input} — {e}");
                        Ok(None)
                    }
                }
            }
        })
        .collect();

    let mut validated: Vec<ResolvedTicker> = Vec::new();
    let mut had_invalid = false;
    for res in join_all(resolution_futures).await {
        match res? {
            Some(r) => validated.push(r),
            None => had_invalid = true,
        }
    }

    if validated.is_empty() {
        std::process::exit(1);
    }

    // One ticker at a time, so a question is never interleaved with another's.
    let lookups = lookup::Lookup::new(http);
    let mut chooser = lookup::TerminalChooser;
    let mut messages = Vec::with_capacity(validated.len());
    for resolved in validated {
        let m = lookups
            .mappings(
                &resolved.canonical,
                &resolved.exchange_mic,
                &overrides,
                &mut chooser,
            )
            .await;
        if let Some(warning) = lookup::isin_warning(&resolved.canonical, &resolved.exchange_mic, &m)
        {
            eprintln!("  ! {warning}");
        }
        messages.push(TickerRegistration {
            ticker: resolved.canonical,
            exchange_mic: resolved.exchange_mic,
            currency: resolved.currency,
            unregister: false,
            name: m.name.unwrap_or_default(),
            mfn_slug: m.mfn_slug.unwrap_or_default(),
            fi_issuer: m.fi_issuer.unwrap_or_default(),
            isin: m.isin.unwrap_or_default(),
            inderes_widget_id: m.inderes_widget_id.unwrap_or_default(),
        });
    }
    let delivered = publish(&brokers, &topic, messages).await?;

    if had_invalid || !delivered {
        std::process::exit(1);
    }

    Ok(())
}

/// `--mfn-slug`, `--fi-issuer`, `--isin` and `--inderes-widget` name one
/// listing's own mapping.
fn check_single_ticker_overrides(tickers: usize, overrides: &lookup::Overrides) -> Result<()> {
    let any = overrides.mfn_slug.is_some()
        || overrides.fi_issuer.is_some()
        || overrides.isin.is_some()
        || overrides.inderes_widget_id.is_some();
    if tickers > 1 && any {
        anyhow::bail!(
            "--mfn-slug, --fi-issuer, --isin and --inderes-widget apply to one ticker at a time"
        );
    }
    Ok(())
}

/// Ticker and MIC to unregister: with `mic`, taken as given (no lookup, so a
/// delisted ticker works too); without it, resolved like `register` does.
async fn resolve_for_unregister(
    http: &reqwest::Client,
    input: &str,
    mic: Option<&str>,
) -> Result<(String, String)> {
    use model::asset::mic as mics;

    if let Some(m) = mic {
        let m = m.to_uppercase();
        if mics::currency(&m).is_none() {
            anyhow::bail!("unknown MIC '{m}'");
        }
        return Ok((canonical_ticker(input), m));
    }
    match validate_and_resolve(http, input, None).await? {
        Some(r) => Ok((r.canonical, r.exchange_mic)),
        None => anyhow::bail!("not found on Yahoo Finance — pass --mic to unregister it anyway"),
    }
}

/// `nexus analyst test`: opens the port-forward, runs the subcommand against the
/// admin API and exits non-zero when the run was rejected or failed.
async fn cmd_analyst_test(test: AnalystTest) -> Result<()> {
    use analyst_test::{Forward, HttpApi, Outcome, Output, POLL_INTERVAL};

    let target = match (&test.action, &test.ticker) {
        (None, Some(ticker)) => {
            let http = reqwest::Client::new();
            match resolve_for_unregister(&http, ticker, test.mic.as_deref()).await {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    eprintln!("✗ {ticker} — {e}");
                    std::process::exit(1);
                }
            }
        }
        _ => None,
    };
    let forward = match Forward::open(&test.common.context).await {
        Ok(forward) => forward,
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    };
    let api = HttpApi::new(forward.base.clone());
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let json = test.common.json;
    let mut out = Output {
        json,
        progress: if json { &mut stderr } else { &mut stdout },
        result: &mut std::io::stdout(),
    };
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let outcome = match (test.action, target) {
        (Some(AnalystTestAction::Status { id, no_follow }), _) => {
            analyst_test::status(&api, id, !no_follow, POLL_INTERVAL, &mut out, stop).await
        }
        (Some(AnalystTestAction::List { limit }), _) => {
            analyst_test::list(&api, limit, &mut out).await
        }
        (None, Some((ticker, mic))) => {
            analyst_test::start(
                &api,
                &ticker,
                &mic,
                !test.no_follow,
                POLL_INTERVAL,
                &mut out,
                stop,
            )
            .await
        }
        (None, None) => anyhow::bail!("pass a ticker, or `status <id>` or `list`"),
    };
    drop(forward);
    match outcome {
        Ok(Outcome::Ok) => Ok(()),
        Ok(Outcome::RunFailed) => std::process::exit(1),
        Ok(Outcome::Interrupted) => std::process::exit(130),
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    }
}

/// `nexus analyst profile`: opens the port-forward and runs the subcommand.
async fn cmd_analyst_profile(action: ProfileAction, common: AnalystCommon) -> Result<()> {
    use analyst_profile::{HttpApi, Outcome, POLL_INTERVAL};

    let target = match &action {
        ProfileAction::Show { ticker, mic, .. } | ProfileAction::Refresh { ticker, mic, .. } => {
            let http = reqwest::Client::new();
            match resolve_for_unregister(&http, ticker, mic.as_deref()).await {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    eprintln!("✗ {ticker} — {e}");
                    std::process::exit(1);
                }
            }
        }
        ProfileAction::Status { .. } => None,
    };
    let forward = match analyst_test::Forward::open(&common.context).await {
        Ok(forward) => forward,
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    };
    let api = HttpApi::new(forward.base.clone());
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let json = common.json;
    let outcome = match (action, target) {
        (ProfileAction::Show { as_of, .. }, Some((ticker, mic))) => {
            analyst_profile::show(&api, &ticker, &mic, as_of.as_deref(), json, &mut stdout).await
        }
        (
            ProfileAction::Refresh {
                static_profile,
                dynamic,
                ..
            },
            Some((ticker, mic)),
        ) => {
            if static_profile == dynamic {
                eprintln!("✗ pass exactly one of --static or --dynamic");
                std::process::exit(2);
            }
            let kind = if static_profile { "static" } else { "dynamic" };
            analyst_profile::refresh(&api, &ticker, &mic, kind, json, &mut stdout).await
        }
        (ProfileAction::Status { id, no_follow }, _) => {
            let stop = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            let progress: &mut dyn std::io::Write = if json { &mut stderr } else { &mut stdout };
            let mut result = std::io::stdout();
            analyst_profile::status(
                &api,
                id,
                !no_follow,
                POLL_INTERVAL,
                json,
                progress,
                &mut result,
                stop,
            )
            .await
        }
        _ => anyhow::bail!("a ticker is required"),
    };
    drop(forward);
    match outcome {
        Ok(Outcome::Ok) => Ok(()),
        Ok(Outcome::RunFailed) => std::process::exit(1),
        Ok(Outcome::Interrupted) => std::process::exit(130),
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    }
}

/// `nexus orders`: opens the port-forward and runs the subcommand against the
/// analyst's admin API. An unreachable analyst is one error line and exit 1.
async fn cmd_orders(action: OrdersAction, common: AnalystCommon) -> Result<()> {
    use orders::{HttpApi, Outcome, POLL_INTERVAL};

    let forward = match analyst_test::Forward::open(&common.context).await {
        Ok(forward) => forward,
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    };
    let api = HttpApi::new(forward.base.clone());
    let json = common.json;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let outcome = async {
        match action {
            OrdersAction::Enable { tickers, mic } => {
                orders::set_enabled(&api, &tickers, mic.as_deref(), true, json, &mut stdout).await
            }
            OrdersAction::Disable { tickers, mic } => {
                orders::set_enabled(&api, &tickers, mic.as_deref(), false, json, &mut stdout).await
            }
            OrdersAction::List { all } => orders::list(&api, all, json, &mut stdout).await,
            OrdersAction::Show { ticker, mic } => {
                let (ticker, mic) = orders::resolve(&api, &ticker, mic.as_deref()).await?;
                orders::show(&api, &ticker, &mic, json, &mut stdout).await
            }
            OrdersAction::Refresh {
                ticker,
                mic,
                no_follow,
            } => {
                let (ticker, mic) = orders::resolve(&api, &ticker, mic.as_deref()).await?;
                let stop = async {
                    let _ = tokio::signal::ctrl_c().await;
                };
                let progress: &mut dyn std::io::Write =
                    if json { &mut stderr } else { &mut stdout };
                let mut result = std::io::stdout();
                orders::refresh(
                    &api,
                    &ticker,
                    &mic,
                    !no_follow,
                    POLL_INTERVAL,
                    json,
                    progress,
                    &mut result,
                    stop,
                )
                .await
            }
            OrdersAction::Set {
                ticker,
                mic,
                min_value,
                currency,
                min_framework_value,
                min_capacity,
                min_framework_capacity,
                hold,
                reason,
            } => {
                let (ticker, mic) = orders::resolve(&api, &ticker, mic.as_deref()).await?;
                let args = orders::SetArgs {
                    min_value,
                    min_framework_value,
                    currency,
                    min_capacity,
                    min_framework_capacity,
                    hold,
                    reason,
                };
                orders::set(&api, &ticker, &mic, &args, json, &mut stdout).await
            }
            OrdersAction::Unset { ticker, mic } => {
                let (ticker, mic) = orders::resolve(&api, &ticker, mic.as_deref()).await?;
                orders::unset(&api, &ticker, &mic, json, &mut stdout).await
            }
        }
    }
    .await;
    drop(forward);
    match outcome {
        Ok(Outcome::Ok) => Ok(()),
        Ok(Outcome::Failed) => std::process::exit(1),
        Ok(Outcome::Interrupted) => std::process::exit(130),
        Err(e) => {
            eprintln!("✗ {e}");
            std::process::exit(1);
        }
    }
}

/// Publish an unregistration for each ticker, so every reader of the topic
/// drops the listing. Data already stored for it is kept.
async fn cmd_unregister(
    tickers: Vec<String>,
    mic: Option<String>,
    brokers: String,
    topic: String,
) -> Result<()> {
    let http = reqwest::Client::new();
    let resolutions = join_all(
        tickers
            .iter()
            .map(|input| resolve_for_unregister(&http, input, mic.as_deref())),
    )
    .await;

    let mut messages = Vec::new();
    let mut had_invalid = false;
    for (input, res) in tickers.iter().zip(resolutions) {
        match res {
            Ok((ticker, exchange_mic)) => messages.push(TickerRegistration {
                ticker,
                exchange_mic,
                unregister: true,
                ..Default::default()
            }),
            Err(e) => {
                eprintln!("✗ {input} — {e}");
                had_invalid = true;
            }
        }
    }
    if messages.is_empty() {
        std::process::exit(1);
    }

    let delivered = publish(&brokers, &topic, messages).await?;
    if had_invalid || !delivered {
        std::process::exit(1);
    }
    Ok(())
}

/// Maximum size of a note's text in bytes, after trimming.
const MAX_NOTE_BYTES: usize = 4096;

/// Validates a fiscal period: `2026`, `2026-Q1`..`2026-Q4` or `2026-H1`/`2026-H2`.
fn parse_period(input: &str) -> Result<String, String> {
    let (year, rest) = input.split_at_checked(4).unwrap_or((input, ""));
    let valid = year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && matches!(rest, "" | "-Q1" | "-Q2" | "-Q3" | "-Q4" | "-H1" | "-H2");
    if valid {
        Ok(input.to_string())
    } else {
        Err(format!(
            "invalid period '{input}': expected e.g. 2026, 2026-Q4 or 2026-H1"
        ))
    }
}

/// Trims a note's text and rejects it when blank or longer than 4 KiB.
fn validate_note_text(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("the note is blank".to_string());
    }
    if text.len() > MAX_NOTE_BYTES {
        return Err(format!(
            "the note is {} bytes; the limit is {MAX_NOTE_BYTES}",
            text.len()
        ));
    }
    Ok(text.to_string())
}

/// The OS user name from the environment, or `unknown`.
fn os_user() -> String {
    ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Builds the `ReportNote` and its Kafka key `TICKER:MIC`.
fn build_note(
    ticker: String,
    exchange_mic: String,
    period: Option<String>,
    author: Option<String>,
    text: String,
    now_unix_secs: i64,
) -> (String, ReportNote) {
    let key = format!("{ticker}:{exchange_mic}");
    let note = ReportNote {
        ticker,
        exchange_mic,
        fiscal_period: period.unwrap_or_default(),
        text,
        author: author
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(os_user),
        created_at_unix_secs: now_unix_secs,
        note_id: uuid::Uuid::new_v4().to_string(),
    };
    (key, note)
}

/// Resolves the listing like `register`, publishes one `ReportNote` and waits
/// for the broker's acknowledgement; exits with code 1 on any failure.
async fn cmd_expect(
    ticker: String,
    mic: Option<String>,
    period: Option<String>,
    author: Option<String>,
    text: String,
    brokers: String,
    topic: String,
) -> Result<()> {
    let http = reqwest::Client::new();
    let (ticker, exchange_mic) = match resolve_for_unregister(&http, &ticker, mic.as_deref()).await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("✗ {ticker} — {e}");
            std::process::exit(1);
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs() as i64;
    let (key, note) = build_note(ticker, exchange_mic, period, author, text, now);

    let producer: FutureProducer = ClientConfig::new()
        .set("bootstrap.servers", &brokers)
        .set("message.timeout.ms", "5000")
        .create()
        .context("failed to create Kafka producer")?;
    let payload = note.encode_to_vec();
    let record = FutureRecord::to(&topic)
        .key(key.as_str())
        .payload(payload.as_slice());
    match producer.send(record, Duration::from_secs(5)).await {
        Ok(_) => {
            println!(
                "✓ Queued note {} for {key}; the analyst ignores notes for companies that aren't registered.",
                note.note_id
            );
            Ok(())
        }
        Err((e, _)) => {
            eprintln!("✗ {key} — delivery failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Publishes each message to `topic`, keyed by its ticker, and prints the
/// outcome per ticker. Returns whether every message was delivered.
async fn publish(brokers: &str, topic: &str, messages: Vec<TickerRegistration>) -> Result<bool> {
    let producer: FutureProducer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set("message.timeout.ms", "5000")
        .create()
        .context("failed to create Kafka producer")?;

    let results = join_all(messages.into_iter().map(|msg| {
        let producer = producer.clone();
        async move {
            let payload = msg.encode_to_vec();
            let record = FutureRecord::to(topic)
                .key(msg.ticker.as_str())
                .payload(payload.as_slice());
            match producer.send(record, Duration::from_secs(5)).await {
                Ok(_) if msg.unregister => {
                    println!("✓ {} — unregistered ({})", msg.ticker, msg.exchange_mic);
                    true
                }
                Ok(_) => {
                    println!(
                        "✓ {} — registered ({} / {}){}",
                        msg.ticker,
                        msg.exchange_mic,
                        msg.currency,
                        mapping_summary(&msg)
                    );
                    true
                }
                Err((e, _)) => {
                    eprintln!("✗ {} — delivery failed: {e}", msg.ticker);
                    false
                }
            }
        }
    }))
    .await;
    Ok(results.into_iter().all(|ok| ok))
}

/// `, MFN torm (Torm), FI …` for the mappings a registration carries.
fn mapping_summary(msg: &TickerRegistration) -> String {
    let mut parts = Vec::new();
    if !msg.mfn_slug.is_empty() {
        parts.push(if msg.name.is_empty() {
            format!("MFN {}", msg.mfn_slug)
        } else {
            format!("MFN {} ({})", msg.mfn_slug, msg.name)
        });
    }
    if !msg.isin.is_empty() {
        parts.push(format!("ISIN {}", msg.isin));
    }
    if !msg.fi_issuer.is_empty() {
        parts.push(format!("FI issuer {}", msg.fi_issuer));
    }
    if !msg.inderes_widget_id.is_empty() {
        parts.push(format!("Inderes widget {}", msg.inderes_widget_id));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(", {}", parts.join(", "))
    }
}

/// Print the zsh completion script to stdout.
fn cmd_completions_zsh() -> Result<()> {
    print!("{ZSH_COMPLETION_SCRIPT}");
    Ok(())
}

/// Fetch trading holidays via alpha::CalendarProvider and upsert into the DB.
///
/// `country` is an ISO 3166-1 alpha-2 code (e.g. `"SE"`, `"US"`).
/// DATABASE_URL is read from the environment — set automatically in the
/// cluster via the signal-secret ExternalSecret.
async fn cmd_calendar_sync(country: String, year: i32) -> Result<()> {
    let database_url =
        std::env::var("DATABASE_URL").context("DATABASE_URL environment variable not set")?;

    let provider = CalendarProvider::new();
    let entries = provider
        .holidays_for_country(&country, year)
        .await
        .context("failed to fetch holidays from Nager.Date")?;

    if entries.is_empty() {
        println!("No weekday entries to upsert for {country} {year}.");
        return Ok(());
    }

    let pool = sqlx::PgPool::connect(&database_url)
        .await
        .context("failed to connect to database")?;

    let mut upserted = 0usize;
    for entry in &entries {
        sqlx::query(
            "INSERT INTO trading_holidays (country, date, status, note)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (country, date) DO NOTHING",
        )
        .bind(&country)
        .bind(entry.date)
        .bind(entry.status)
        .bind(&entry.note)
        .execute(&pool)
        .await
        .with_context(|| format!("failed to upsert {}", entry.date))?;

        println!("  {}  {:<8}  {}", entry.date, entry.status, entry.note);
        upserted += 1;
    }

    println!("\n✓ {upserted} entries upserted for {country} {year}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::asset::mic;
    use model::generated::TickerRegistration;
    use prost::Message;

    #[tokio::test]
    async fn analyst_test_takes_the_mic_as_given_without_a_lookup() {
        let http = reqwest::Client::new();
        let (ticker, mic) = resolve_for_unregister(&http, "abc.st", Some("xsto"))
            .await
            .unwrap();
        assert_eq!((ticker.as_str(), mic.as_str()), ("ABC", "XSTO"));
        let error = resolve_for_unregister(&http, "ABC", Some("ZZZZ"))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "unknown MIC 'ZZZZ'");
    }

    #[test]
    fn register_takes_a_valid_isin_for_one_ticker_only() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("nexus").chain(args.iter().copied()))
        };
        let Commands::Register {
            tickers, mic, isin, ..
        } = parse(&[
            "register",
            "ATCO-B",
            "--mic",
            "XSTO",
            "--isin",
            "se0000115446",
        ])
        .unwrap()
        .command
        else {
            panic!("not a register")
        };
        assert_eq!(tickers, ["ATCO-B"]);
        assert_eq!(mic.as_deref(), Some("XSTO"));
        assert_eq!(isin.as_deref(), Some("SE0000115446"), "normalised");

        let invalid = parse(&["register", "ATCO-B", "--isin", "SE0000115447"]);
        assert!(invalid.is_err(), "a wrong check digit is refused");

        let isin = lookup::Overrides {
            isin: Some("SE0000115446".into()),
            ..lookup::Overrides::default()
        };
        assert!(check_single_ticker_overrides(1, &isin).is_ok());
        let error = check_single_ticker_overrides(2, &isin).unwrap_err();
        assert!(error.to_string().contains("--isin"), "{error}");
        assert!(check_single_ticker_overrides(2, &lookup::Overrides::default()).is_ok());
    }

    #[test]
    fn orders_parses_every_subcommand_with_context_and_json() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("nexus").chain(args.iter().copied()))
        };
        let Commands::Orders {
            action: OrdersAction::Enable { tickers, mic },
            common,
        } = parse(&[
            "orders",
            "enable",
            "<A>",
            "<B>",
            "--mic",
            "XSTO",
            "--json",
            "--context",
            "x",
        ])
        .unwrap()
        .command
        else {
            panic!("not orders enable")
        };
        assert_eq!(tickers, ["<A>", "<B>"]);
        assert_eq!(mic.as_deref(), Some("XSTO"));
        assert!(common.json && common.context == "x");

        let Commands::Orders {
            action:
                OrdersAction::Set {
                    min_value,
                    currency,
                    min_framework_value,
                    hold,
                    ..
                },
            common,
        } = parse(&[
            "orders",
            "set",
            "<A>",
            "--min-value",
            "50m",
            "--currency",
            "SEK",
            "--min-framework-value",
            "1.2bn",
            "--hold",
            "90m",
        ])
        .unwrap()
        .command
        else {
            panic!("not orders set")
        };
        assert_eq!(
            (min_value.as_deref(), currency.as_deref()),
            (Some("50m"), Some("SEK"))
        );
        assert_eq!(min_framework_value.as_deref(), Some("1.2bn"));
        assert_eq!(hold.as_deref(), Some("90m"));
        assert_eq!(common.context, "orbstack");

        assert!(matches!(
            parse(&["orders", "refresh", "<A>", "--no-follow"])
                .unwrap()
                .command,
            Commands::Orders {
                action: OrdersAction::Refresh {
                    no_follow: true,
                    ..
                },
                ..
            }
        ));
        for ok in [
            &["orders", "disable", "<A>"][..],
            &["orders", "list", "--all"],
            &["orders", "show", "<A>", "--json"],
            &["orders", "unset", "<A>", "--mic", "XSTO"],
            &["orders", "set", "<A>", "--min-capacity", "300MW"],
            &[
                "orders",
                "set",
                "<A>",
                "--min-capacity",
                "300MW",
                "--min-framework-capacity",
                "1GW",
                "--hold",
                "2h",
            ],
        ] {
            assert!(parse(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            &["orders"][..],
            &["orders", "enable"],
            &["orders", "set", "<A>", "--min-value", "50m"],
            &[
                "orders",
                "set",
                "<A>",
                "--min-capacity",
                "300MW",
                "--currency",
                "DKK",
            ],
            &[
                "orders",
                "set",
                "<A>",
                "--min-capacity",
                "300MW",
                "--min-value",
                "50m",
            ],
            &[
                "orders",
                "set",
                "<A>",
                "--min-value",
                "50m",
                "--currency",
                "DKK",
                "--min-framework-capacity",
                "1GW",
            ],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_completions_name_every_orders_subcommand() {
        for action in [
            "enable:", "disable:", "list:", "show:", "refresh:", "set:", "unset:",
        ] {
            let line = ZSH_COMPLETION_SCRIPT
                .lines()
                .find(|l| l.contains("'enable:Enable simulated order trading"))
                .expect("the orders actions line");
            assert!(line.contains(&format!("'{action}")), "{action}");
        }
        assert!(ZSH_COMPLETION_SCRIPT.contains("'orders:Simulated order trading"));
    }

    #[test]
    fn analyst_test_parses_a_ticker_and_the_subcommands() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("nexus").chain(args.iter().copied()))
        };
        let Commands::Analyst {
            action: AnalystAction::Test(t),
        } = parse(&["analyst", "test", "ABC", "--mic", "XSTO", "--json"])
            .unwrap()
            .command
        else {
            panic!("not an analyst test")
        };
        assert_eq!(t.ticker.as_deref(), Some("ABC"));
        assert_eq!(t.mic.as_deref(), Some("XSTO"));
        assert!(t.common.json && t.action.is_none());
        assert_eq!(t.common.context, "orbstack");

        let Commands::Analyst {
            action: AnalystAction::Test(t),
        } = parse(&["analyst", "test", "status", "7", "--json", "--context", "x"])
            .unwrap()
            .command
        else {
            panic!("not an analyst test")
        };
        assert!(matches!(
            t.action,
            Some(AnalystTestAction::Status { id: 7, .. })
        ));
        assert!(t.common.json && t.common.context == "x");

        let Commands::Analyst {
            action: AnalystAction::Test(t),
        } = parse(&["analyst", "test", "list", "--limit", "5"])
            .unwrap()
            .command
        else {
            panic!("not an analyst test")
        };
        assert!(matches!(
            t.action,
            Some(AnalystTestAction::List { limit: 5 })
        ));
        assert!(parse(&["analyst", "test"]).is_err());
    }

    #[test]
    fn period_accepts_year_quarter_and_half() {
        for ok in ["2026", "2026-Q4", "2026-Q1", "2026-H1", "2026-H2"] {
            assert_eq!(parse_period(ok).as_deref(), Ok(ok));
        }
        for bad in [
            "",
            "26",
            "2026-Q5",
            "2026-Q0",
            "2026-H3",
            "2026Q4",
            "2026-q4",
            "20267",
            "2026-",
            "abcd",
            "２０２６",
        ] {
            assert!(parse_period(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn note_text_is_trimmed_and_limited() {
        assert_eq!(validate_note_text("  hi \n").as_deref(), Ok("hi"));
        assert!(validate_note_text("  \n ").is_err());
        assert!(validate_note_text(&"a".repeat(4096)).is_ok());
        assert!(validate_note_text(&"a".repeat(4097)).is_err());
        assert!(validate_note_text(&format!("  {}  ", "a".repeat(4096))).is_ok());
    }

    #[test]
    fn expect_parses_defaults_and_stdin_marker() {
        let cli = Cli::try_parse_from(["nexus", "expect", "GOMX.ST", "-"]).expect("parses");
        match cli.command {
            Commands::Expect {
                ticker,
                mic,
                period,
                author,
                text,
                topic,
                ..
            } => {
                assert_eq!(ticker, "GOMX.ST");
                assert!(mic.is_none() && period.is_none() && author.is_none());
                assert_eq!(text, "-");
                assert_eq!(topic, "analyst.notes");
            }
            _ => panic!("expected the expect command"),
        }
        assert!(
            Cli::try_parse_from(["nexus", "expect", "GOMX", "x", "--period", "2026-Q9"]).is_err()
        );
        assert!(Cli::try_parse_from(["nexus", "expect", "GOMX"]).is_err());
    }

    #[test]
    fn note_defaults_author_and_round_trips_every_field() {
        let (key, note) = build_note(
            "GOMX".into(),
            "FNSE".into(),
            Some("2026-Q4".into()),
            Some("mogens".into()),
            "order intake".into(),
            1_700_000_000,
        );
        assert_eq!(key, "GOMX:FNSE");
        assert_eq!(
            uuid::Uuid::parse_str(&note.note_id)
                .expect("uuid")
                .get_version_num(),
            4
        );
        let decoded = ReportNote::decode(note.encode_to_vec().as_slice()).expect("decodes");
        assert_eq!(decoded, note);
        assert_eq!(decoded.author, "mogens");
        assert_eq!(decoded.fiscal_period, "2026-Q4");
        assert_eq!(decoded.created_at_unix_secs, 1_700_000_000);

        let (_, defaulted) = build_note("A".into(), "XSTO".into(), None, None, "t".into(), 1);
        assert_eq!(defaulted.fiscal_period, "");
        assert!(!defaulted.author.is_empty());
    }

    #[test]
    fn ticker_registration_round_trip() {
        let original = TickerRegistration {
            ticker: "aapl".to_string(),
            exchange_mic: "XNAS".to_string(),
            currency: "USD".to_string(),
            ..Default::default()
        };
        let encoded = original.encode_to_vec();
        let decoded = TickerRegistration::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.ticker.to_uppercase(), "AAPL");
    }

    #[tokio::test]
    async fn unregister_with_mic_skips_the_lookup() {
        let http = reqwest::Client::new();
        let resolved = super::resolve_for_unregister(&http, "trmd", Some("xnas"))
            .await
            .unwrap();
        assert_eq!(resolved, ("TRMD".to_string(), "XNAS".to_string()));
        let suffixed = super::resolve_for_unregister(&http, "GOMX.ST", Some("FNSE"))
            .await
            .unwrap();
        assert_eq!(suffixed.0, "GOMX");
        assert!(super::resolve_for_unregister(&http, "TRMD", Some("XXXX"))
            .await
            .is_err());
    }

    #[test]
    fn novo_b_resolves_to_xcse_dkk_and_fndk_with_override() {
        assert_eq!(super::canonical_ticker("NOVO-B.CO"), "NOVO-B");
        let yahoo = mic::mic_for_yahoo_exchange("CPH").unwrap();
        let plain = mic::apply_override(yahoo, None).unwrap();
        assert_eq!(plain, "XCSE");
        assert_eq!(mic::currency(&plain), Some("DKK"));
        let fndk = mic::apply_override(yahoo, Some("FNDK")).unwrap();
        assert_eq!(fndk, "FNDK");
        assert_eq!(mic::currency(&fndk), Some("DKK"));
    }

    #[test]
    fn registration_summary_shows_mfn_slug_name_and_isin() {
        let msg = TickerRegistration {
            ticker: "METSO".into(),
            exchange_mic: "XHEL".into(),
            currency: "EUR".into(),
            mfn_slug: "metso-2".into(),
            name: "Metso".into(),
            isin: "FI0009014575".into(),
            ..Default::default()
        };
        let s = super::mapping_summary(&msg);
        assert!(s.contains("MFN metso-2 (Metso)"), "{s}");
        assert!(s.contains("ISIN FI0009014575"), "{s}");
        assert!(!s.contains("FI issuer"), "{s}");
        assert!(!s.contains("Inderes"), "{s}");
    }

    #[test]
    fn register_takes_an_inderes_widget_and_shows_it() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("nexus").chain(args.iter().copied())).unwrap()
        };
        let Commands::Register { inderes_widget, .. } =
            parse(&["register", "ACME", "--inderes-widget", "acme-0a1b2c3d"]).command
        else {
            panic!("not register");
        };
        assert_eq!(inderes_widget.as_deref(), Some("acme-0a1b2c3d"));
        assert!(
            Cli::try_parse_from(["nexus", "register", "ACME", "--inderes-widget", "a b"]).is_err()
        );
        let both = lookup::Overrides {
            inderes_widget_id: Some("acme-0a1b2c3d".into()),
            ..Default::default()
        };
        assert!(check_single_ticker_overrides(2, &both).is_err());
        let msg = TickerRegistration {
            ticker: "ACME".into(),
            inderes_widget_id: "acme-0a1b2c3d".into(),
            ..Default::default()
        };
        assert!(super::mapping_summary(&msg).contains("Inderes widget acme-0a1b2c3d"));
    }

    #[test]
    fn metso_he_resolves_to_xhel_eur_and_fnfi_override_is_accepted() {
        assert_eq!(super::canonical_ticker("METSO.HE"), "METSO");
        let yahoo = mic::mic_for_yahoo_exchange("HEL").unwrap();
        let plain = mic::apply_override(yahoo, None).unwrap();
        assert_eq!(plain, "XHEL");
        assert_eq!(mic::currency(&plain), Some("EUR"));
        let fnfi = mic::apply_override(yahoo, Some("FNFI")).unwrap();
        assert_eq!(fnfi, "FNFI");
        assert_eq!(mic::currency(&fnfi), Some("EUR"));
    }

    #[test]
    fn xcse_override_on_a_helsinki_symbol_is_an_error() {
        let yahoo = mic::mic_for_yahoo_exchange("HEL").unwrap();
        assert!(mic::apply_override(yahoo, Some("XCSE")).is_err());
        assert!(mic::apply_override(yahoo, Some("FNDK")).is_err());
    }

    #[test]
    fn fndk_override_on_a_stockholm_symbol_is_an_error() {
        let yahoo = mic::mic_for_yahoo_exchange("STO").unwrap();
        assert!(mic::apply_override(yahoo, Some("FNDK")).is_err());
    }

    #[test]
    fn aapl_yahoo_code_resolves_to_xnas_usd() {
        let exchange_mic = mic::mic_for_yahoo_exchange("NMS").unwrap();
        assert_eq!(exchange_mic, mic::XNAS);
        assert_eq!(mic::currency(exchange_mic), Some("USD"));
    }

    #[test]
    fn gomx_st_yahoo_code_resolves_to_fnse_sek() {
        // Yahoo returns "STO" for Stockholm exchange (GOMX.ST)
        let exchange_mic = mic::mic_for_yahoo_exchange("STO").unwrap();
        assert_eq!(exchange_mic, mic::FNSE);
        assert_eq!(mic::currency(exchange_mic), Some("SEK"));
    }

    #[test]
    fn cph_yahoo_code_resolves_to_xcse_dkk() {
        let exchange_mic = mic::mic_for_yahoo_exchange("CPH").unwrap();
        assert_eq!(exchange_mic, mic::XCSE);
        assert_eq!(mic::currency(exchange_mic), Some("DKK"));
    }

    #[test]
    fn nyse_yahoo_code_resolves_to_xnys() {
        let exchange_mic = mic::mic_for_yahoo_exchange("NYQ").unwrap();
        assert_eq!(exchange_mic, mic::XNYS);
        assert_eq!(mic::currency(exchange_mic), Some("USD"));
    }

    #[test]
    fn unknown_yahoo_exchange_code_returns_none() {
        // An unmapped code must return None — never silently default.
        assert!(
            mic::mic_for_yahoo_exchange("UNKNOWN_EXCHANGE").is_none(),
            "unmapped Yahoo exchange code must return None, not a silent default"
        );
        assert!(mic::mic_for_yahoo_exchange("").is_none());
        assert!(mic::mic_for_yahoo_exchange("XYZ").is_none());
    }

    #[test]
    fn suffix_stripping_canonical_ticker() {
        // Verify the suffix stripping logic used in validate_and_resolve.
        let cases = [
            ("GOMX.ST", "GOMX"),
            ("AAPL", "AAPL"),
            ("BRK.B", "BRK"), // Note: single . strip
        ];
        for (input, expected) in cases {
            let canonical = input.split('.').next().unwrap_or(input).to_uppercase();
            assert_eq!(canonical, expected, "failed for input={input}");
        }
    }
}
