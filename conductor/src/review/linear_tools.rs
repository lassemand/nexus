//! Checks that the Linear tools the reviewer is allowed to use still exist.
//!
//! Linear renames the tools of its hosted MCP server without a commit on our
//! side. The review session refuses every tool its settings do not name, so a
//! rename leaves the reviewer unable to read the issue. Conductor compares the
//! allowed `mcp__linear__*` tools with the server's `tools/list` at startup and
//! every [`CHECK_INTERVAL`], and exports the difference as
//! `conductor_review_mcp_tools_problems{problem}`. The check only reports: it
//! never holds up startup, the reviewer identity or a review.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

/// Linear's hosted MCP server, the one the reviewer's `mcp.json` names.
pub const LINEAR_MCP_URL: &str = "https://mcp.linear.app/mcp";

/// The settings a review session gets, unless `CONDUCTOR_REVIEW_SETTINGS_SRC`
/// names another file.
pub const DEFAULT_SETTINGS: &str = "/usr/local/share/conductor/reviewer-settings.json";

/// How often the tools are checked.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How soon a failed check is tried again; doubled per failure in a row, up to
/// [`CHECK_INTERVAL`].
pub const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// How long one check may take.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Gauge of the allowed tools with a problem, by `problem`.
pub const PROBLEMS_GAUGE: &str = "conductor_review_mcp_tools_problems";

/// Counter of checks that could not be made.
pub const FAILURES_COUNTER: &str = "conductor_review_mcp_tools_check_failures_total";

const RULE_PREFIX: &str = "mcp__linear__";

/// Longest `tools/list` that is followed, in pages.
const MAX_PAGES: usize = 20;

/// What is wrong with an allowed tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// The server no longer offers it.
    Missing,
    /// The server no longer marks it `readOnlyHint: true`.
    NotReadOnly,
}

impl Problem {
    /// Every problem, each exported on every check.
    pub const ALL: [Problem; 2] = [Problem::Missing, Problem::NotReadOnly];

    /// The value of the `problem` label.
    pub fn label(self) -> &'static str {
        match self {
            Problem::Missing => "missing",
            Problem::NotReadOnly => "not_read_only",
        }
    }
}

/// Why a check could not be made.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// The reviewer's settings could not be read.
    #[error("cannot read the reviewer's settings: {0}")]
    Settings(String),
    /// Linear could not be reached or refused the request.
    #[error("Linear's MCP server: {0}")]
    Http(#[from] reqwest::Error),
    /// Linear answered something other than a tool list.
    #[error("Linear's MCP server gave no usable tool list: {0}")]
    Answer(String),
    /// The check took longer than [`CHECK_TIMEOUT`].
    #[error("Linear's MCP server did not answer in time")]
    Timeout,
}

/// Compares the reviewer's allowed Linear tools with the server's.
pub struct LinearToolsCheck {
    http: reqwest::Client,
    url: String,
    api_key: String,
    settings: PathBuf,
    timeout: Duration,
    known: BTreeSet<(String, Problem)>,
}

impl LinearToolsCheck {
    /// A check of the tools `settings` allows against the server at `url`,
    /// asked with `api_key`.
    pub fn new(url: impl Into<String>, api_key: impl Into<String>, settings: PathBuf) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.into(),
            api_key: api_key.into(),
            settings,
            timeout: CHECK_TIMEOUT,
            known: BTreeSet::new(),
        }
    }

    /// The check of the running pod, or `None` when no Linear key is set. The
    /// key is the one the entrypoint gives the reviewer:
    /// `REVIEW_LINEAR_READ_API_KEY`, else `LINEAR_API_KEY`.
    pub fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let key = var("REVIEW_LINEAR_READ_API_KEY").or_else(|| var("LINEAR_API_KEY"))?;
        let settings =
            var("CONDUCTOR_REVIEW_SETTINGS_SRC").unwrap_or_else(|| DEFAULT_SETTINGS.into());
        Some(Self::new(LINEAR_MCP_URL, key, settings.into()))
    }

    /// Checks now and then every [`CHECK_INTERVAL`], forever; sooner after a
    /// failed check ([`RETRY_AFTER`]).
    pub async fn run(mut self) {
        let mut failures = 0;
        loop {
            failures = if self.check_once().await {
                0
            } else {
                failures + 1
            };
            tokio::time::sleep(next_check(failures)).await;
        }
    }

    /// One check, and whether it could be made. A failed one is counted and
    /// leaves the gauge as it was.
    pub async fn check_once(&mut self) -> bool {
        let found = tokio::time::timeout(self.timeout, self.problems())
            .await
            .unwrap_or(Err(CheckError::Timeout));
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                metrics::counter!(FAILURES_COUNTER).increment(1);
                tracing::info!(error = %e, "cannot check the reviewer's Linear tools");
                return false;
            }
        };
        for problem in Problem::ALL {
            let count = found.iter().filter(|(_, p)| *p == problem).count();
            metrics::gauge!(PROBLEMS_GAUGE, "problem" => problem.label()).set(count as f64);
        }
        for (tool, problem) in found.difference(&self.known) {
            tracing::warn!(
                %tool,
                problem = problem.label(),
                "the reviewer is allowed a Linear tool that is gone or no longer read-only; \
                 update reviewer-settings.json and reviewer.md"
            );
        }
        self.known = found;
        true
    }

    async fn problems(&self) -> Result<BTreeSet<(String, Problem)>, CheckError> {
        let allowed = allowed_tools(&self.settings).await?;
        let offered = self.offered_tools().await?;
        Ok(allowed
            .into_iter()
            .filter_map(|tool| match offered.get(&tool) {
                None => Some((tool, Problem::Missing)),
                Some(false) => Some((tool, Problem::NotReadOnly)),
                Some(true) => None,
            })
            .collect())
    }

    /// Every tool the server offers, and whether it is marked read-only.
    async fn offered_tools(&self) -> Result<BTreeMap<String, bool>, CheckError> {
        let mut tools = BTreeMap::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let body = self
                .http
                .post(&self.url)
                .bearer_auth(&self.api_key)
                .header("Accept", "application/json, text/event-stream")
                .json(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params
                }))
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let result = rpc_result(&body)?;
            let page = result["tools"]
                .as_array()
                .ok_or_else(|| CheckError::Answer("no `tools` in the result".into()))?;
            for tool in page {
                if let Some(name) = tool["name"].as_str() {
                    let read_only = tool["annotations"]["readOnlyHint"] == Value::Bool(true);
                    tools.insert(name.to_string(), read_only);
                }
            }
            cursor = result["nextCursor"].as_str().map(str::to_string);
            if cursor.is_none() {
                if tools.is_empty() {
                    return Err(CheckError::Answer("the tool list is empty".into()));
                }
                return Ok(tools);
            }
        }
        Err(CheckError::Answer(format!(
            "the tool list has more than {MAX_PAGES} pages"
        )))
    }
}

/// The wait before the next check, after `failures` failed checks in a row.
fn next_check(failures: u32) -> Duration {
    match failures {
        0 => CHECK_INTERVAL,
        n => RETRY_AFTER
            .saturating_mul(2u32.saturating_pow(n - 1))
            .min(CHECK_INTERVAL),
    }
}

/// The names of the Linear tools the settings file allows.
async fn allowed_tools(settings: &Path) -> Result<Vec<String>, CheckError> {
    let fail = |e: String| CheckError::Settings(format!("{}: {e}", settings.display()));
    let text = tokio::fs::read_to_string(settings)
        .await
        .map_err(|e| fail(e.to_string()))?;
    let json: Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    Ok(json["permissions"]["allow"]
        .as_array()
        .ok_or_else(|| fail("no permissions.allow list".into()))?
        .iter()
        .filter_map(|rule| rule.as_str()?.strip_prefix(RULE_PREFIX))
        .map(str::to_string)
        .collect())
}

/// The `result` of a JSON-RPC answer, sent as plain JSON or as an event stream.
fn rpc_result(body: &str) -> Result<Value, CheckError> {
    let mut messages: Vec<String> = Vec::new();
    if body.trim_start().starts_with('{') {
        messages.push(body.to_string());
    } else {
        let mut data: Vec<&str> = Vec::new();
        for line in body.lines().chain([""]) {
            if let Some(part) = line.strip_prefix("data:") {
                data.push(part.strip_prefix(' ').unwrap_or(part));
            } else if line.is_empty() && !data.is_empty() {
                messages.push(data.join("\n"));
                data.clear();
            }
        }
    }
    for message in messages {
        let json: Value =
            serde_json::from_str(&message).map_err(|e| CheckError::Answer(e.to_string()))?;
        if let Some(result) = json.get("result") {
            return Ok(result.clone());
        }
        if let Some(error) = json.get("error") {
            return Err(CheckError::Answer(format!(
                "error {}: {}",
                error["code"],
                error["message"].as_str().unwrap_or("no message")
            )));
        }
    }
    Err(CheckError::Answer("no result in the answer".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use metrics::{
        Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
    };
    use wiremock::matchers::{body_partial_json, header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Default)]
    struct Recorded {
        gauges: Mutex<HashMap<String, Arc<AtomicU64>>>,
        counters: Mutex<HashMap<String, Arc<AtomicU64>>>,
    }

    impl Recorded {
        fn gauge(&self, problem: Problem) -> Option<f64> {
            let key = format!("{PROBLEMS_GAUGE}/{}", problem.label());
            let gauges = self.gauges.lock().unwrap();
            gauges
                .get(&key)
                .map(|v| f64::from_bits(v.load(Ordering::SeqCst)))
        }

        fn failures(&self) -> u64 {
            let counters = self.counters.lock().unwrap();
            counters
                .get(FAILURES_COUNTER)
                .map_or(0, |v| v.load(Ordering::SeqCst))
        }
    }

    fn series(key: &Key) -> String {
        std::iter::once(key.name())
            .chain(key.labels().map(|l| l.value()))
            .collect::<Vec<_>>()
            .join("/")
    }

    impl Recorder for Recorded {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            let mut counters = self.counters.lock().unwrap();
            Counter::from_arc(counters.entry(series(key)).or_default().clone())
        }
        fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
            let mut gauges = self.gauges.lock().unwrap();
            Gauge::from_arc(gauges.entry(series(key)).or_default().clone())
        }
        fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
            Histogram::noop()
        }
    }

    struct Rig {
        server: MockServer,
        check: LinearToolsCheck,
        _dir: tempfile::TempDir,
    }

    impl Rig {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let settings = dir.path().join("settings.json");
            let rules = json!({"permissions": {
                "allow": ["Read", "mcp__github__get_me", "mcp__linear__ReadIt", "mcp__linear__FindIt"],
                "deny": ["mcp__linear__WriteIt"]
            }});
            std::fs::write(&settings, rules.to_string()).unwrap();
            let server = MockServer::start().await;
            let check = LinearToolsCheck::new(server.uri(), "lin-secret", settings);
            Self {
                server,
                check,
                _dir: dir,
            }
        }

        async fn answer(&self, response: ResponseTemplate) {
            self.server.reset().await;
            Mock::given(method("POST"))
                .and(header("Authorization", "Bearer lin-secret"))
                .and(body_partial_json(json!({"method": "tools/list"})))
                .respond_with(response)
                .mount(&self.server)
                .await;
        }

        async fn offer(&self, tools: Value) {
            let message = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": tools}});
            let body = format!("event: message\ndata: {message}\n\n");
            self.answer(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .await;
        }
    }

    fn tool(name: &str, read_only: bool) -> Value {
        json!({"name": name, "annotations": {"readOnlyHint": read_only}})
    }

    fn warnings(lines: &[&str]) -> usize {
        lines.iter().filter(|l| l.contains(" WARN ")).count()
    }

    #[tokio::test]
    async fn every_allowed_tool_offered_read_only_is_no_problem() {
        let recorded = Recorded::default();
        let _guard = metrics::set_default_local_recorder(&recorded);
        let mut rig = Rig::new().await;
        rig.offer(json!([
            tool("ReadIt", true),
            tool("FindIt", true),
            tool("WriteIt", false)
        ]))
        .await;
        assert!(rig.check.check_once().await);
        assert_eq!(recorded.gauge(Problem::Missing), Some(0.0));
        assert_eq!(recorded.gauge(Problem::NotReadOnly), Some(0.0));
        assert_eq!(recorded.failures(), 0);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_missing_tool_is_counted_and_warned_about_once() {
        let recorded = Recorded::default();
        let _guard = metrics::set_default_local_recorder(&recorded);
        let mut rig = Rig::new().await;
        rig.offer(json!([tool("ReadIt", true)])).await;
        rig.check.check_once().await;
        rig.check.check_once().await;
        assert_eq!(recorded.gauge(Problem::Missing), Some(1.0));
        assert_eq!(recorded.gauge(Problem::NotReadOnly), Some(0.0));
        assert!(logs_contain("tool=FindIt"));
        logs_assert(|lines| match warnings(lines) {
            1 => Ok(()),
            n => Err(format!("{n} warnings")),
        });

        rig.offer(json!([tool("ReadIt", true), tool("FindIt", true)]))
            .await;
        rig.check.check_once().await;
        assert_eq!(recorded.gauge(Problem::Missing), Some(0.0));
        rig.offer(json!([tool("ReadIt", true)])).await;
        rig.check.check_once().await;
        logs_assert(|lines| match warnings(lines) {
            2 => Ok(()),
            n => Err(format!("{n} warnings after it went missing again")),
        });
    }

    #[tokio::test]
    async fn a_tool_without_the_read_only_hint_is_counted() {
        let recorded = Recorded::default();
        let _guard = metrics::set_default_local_recorder(&recorded);
        for changed in [tool("FindIt", false), json!({"name": "FindIt"})] {
            let mut rig = Rig::new().await;
            rig.offer(json!([tool("ReadIt", true), changed])).await;
            rig.check.check_once().await;
            assert_eq!(recorded.gauge(Problem::NotReadOnly), Some(1.0));
            assert_eq!(recorded.gauge(Problem::Missing), Some(0.0));
        }
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_failed_check_counts_and_leaves_the_gauge() {
        let recorded = Recorded::default();
        let _guard = metrics::set_default_local_recorder(&recorded);
        let mut rig = Rig::new().await;
        rig.offer(json!([tool("ReadIt", true)])).await;
        rig.check.check_once().await;
        rig.check.timeout = Duration::from_millis(200);

        let error = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "no"}});
        let failures = [
            ResponseTemplate::new(503),
            ResponseTemplate::new(200).set_body_string("<html>"),
            ResponseTemplate::new(200).set_body_json(error),
            ResponseTemplate::new(200).set_body_json(json!({"result": {"tools": []}})),
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": {"tools": [tool("ReadIt", true)]}}))
                .set_delay(Duration::from_secs(5)),
        ];
        for (n, failure) in failures.into_iter().enumerate() {
            rig.answer(failure).await;
            assert!(!rig.check.check_once().await);
            assert_eq!(recorded.failures(), n as u64 + 1);
            assert_eq!(recorded.gauge(Problem::Missing), Some(1.0));
        }
        logs_assert(|lines| match warnings(lines) {
            1 => Ok(()),
            n => Err(format!("{n} warnings")),
        });
        assert!(!logs_contain("lin-secret"));
    }

    #[test]
    fn a_failed_check_is_tried_again_sooner_and_backs_off() {
        let minutes = |failures| next_check(failures).as_secs() / 60;
        assert_eq!([0, 1, 2, 3, 4, 5].map(minutes), [60, 5, 10, 20, 40, 60]);
        assert_eq!(minutes(u32::MAX), 60);
    }

    #[tokio::test]
    async fn every_page_of_the_list_is_read() {
        let recorded = Recorded::default();
        let _guard = metrics::set_default_local_recorder(&recorded);
        let mut rig = Rig::new().await;
        rig.answer(ResponseTemplate::new(200).set_body_json(json!({"result": {
            "tools": [tool("ReadIt", true)], "nextCursor": "two"
        }})))
        .await;
        Mock::given(body_partial_json(json!({"params": {"cursor": "two"}})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"result": {"tools": [tool("FindIt", true)]}})),
            )
            .with_priority(1)
            .mount(&rig.server)
            .await;
        rig.check.check_once().await;
        assert_eq!(recorded.gauge(Problem::Missing), Some(0.0));
    }
}
