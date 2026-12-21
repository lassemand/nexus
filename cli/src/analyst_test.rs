//! `nexus analyst test`: starts, follows and reads analyst test runs.
//!
//! The analyst's admin API listens on `127.0.0.1:8082` inside `deploy/analyst`
//! only. The command reaches it with a `kubectl port-forward` to a random local
//! port (no `curl` is needed in the image), held for the length of the command.

use std::future::Future;
use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::analyst_report as report;

/// Namespace of the analyst deployment.
pub const NAMESPACE: &str = "analyst";
/// The deployment the port-forward targets.
pub const DEPLOYMENT: &str = "deploy/analyst";
/// The admin API's port inside the pod.
pub const ADMIN_PORT: u16 = 8082;
/// How often a followed run is read.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Why a run could not be started.
#[derive(Debug, Error)]
pub enum StartError {
    /// The analyst refused: unregistered company or nothing to replay.
    #[error("{0}")]
    Refused(String),
    /// A run is already active.
    #[error("a test run is already in progress (id {0}); follow it with `nexus analyst test status {0}`")]
    Busy(i64),
    /// The analyst could not be reached or answered badly.
    #[error("{0}")]
    Other(String),
}

/// The analyst's admin API, as the command uses it.
pub trait Api {
    /// Starts a run of the company's latest report; returns its id.
    fn start(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<i64, StartError>>;
    /// One run, or `None` when the id is unknown.
    fn show(&self, id: i64) -> impl Future<Output = Result<Option<Value>>>;
    /// The latest runs, newest first; only those of `model_version` when given.
    fn list(
        &self,
        limit: i64,
        model_version: Option<&str>,
    ) -> impl Future<Output = Result<Vec<Value>>>;
}

/// The admin API over HTTP.
pub struct HttpApi {
    base: String,
    client: reqwest::Client,
}

impl HttpApi {
    /// An API at `base`, e.g. `http://127.0.0.1:41234`.
    pub fn new(base: String) -> HttpApi {
        HttpApi {
            base,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("a client with only a timeout configured can be built"),
        }
    }
}

fn unreachable_error(error: &reqwest::Error) -> String {
    format!("the analyst is unreachable ({error}); is deploy/analyst running?")
}

impl Api for HttpApi {
    async fn start(&self, ticker: &str, mic: &str) -> Result<i64, StartError> {
        let response = self
            .client
            .post(format!("{}/tests", self.base))
            .json(&json!({"ticker": ticker, "exchange_mic": mic}))
            .send()
            .await
            .map_err(|e| StartError::Other(unreachable_error(&e)))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let id = body.get("test_id").and_then(Value::as_i64);
        match (status.as_u16(), id) {
            (201, Some(id)) => Ok(id),
            (409, Some(id)) => Err(StartError::Busy(id)),
            (422, _) => Err(StartError::Refused(
                body.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("the analyst cannot start a test run")
                    .to_owned(),
            )),
            _ => Err(StartError::Other(format!(
                "the analyst answered {status}: {}",
                body.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason given")
            ))),
        }
    }

    async fn show(&self, id: i64) -> Result<Option<Value>> {
        let response = self
            .client
            .get(format!("{}/tests/{id}", self.base))
            .send()
            .await
            .map_err(|e| anyhow!(unreachable_error(&e)))?;
        match response.status().as_u16() {
            200 => Ok(Some(response.json().await.context("unreadable answer")?)),
            404 => Ok(None),
            other => Err(anyhow!("the analyst answered {other} for test run {id}")),
        }
    }

    async fn list(&self, limit: i64, model_version: Option<&str>) -> Result<Vec<Value>> {
        let mut query = vec![("limit", limit.to_string())];
        if let Some(version) = model_version {
            query.push(("model_version", version.to_owned()));
        }
        let response = self
            .client
            .get(format!("{}/tests", self.base))
            .query(&query)
            .send()
            .await
            .map_err(|e| anyhow!(unreachable_error(&e)))?;
        if !response.status().is_success() {
            return Err(anyhow!("the analyst answered {}", response.status()));
        }
        let body: Value = response.json().await.context("unreadable answer")?;
        Ok(body
            .get("tests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }
}

/// A running `kubectl port-forward` to the admin port; killed when dropped.
pub struct Forward {
    child: Child,
    /// The local address to talk to.
    pub base: String,
}

/// The local port in a `Forwarding from 127.0.0.1:PORT -> 8082` line.
pub fn parse_forwarded_port(line: &str) -> Option<u16> {
    let rest = line.strip_prefix("Forwarding from ")?;
    let address = rest.split(" -> ").next()?;
    address.rsplit(':').next()?.parse().ok()
}

impl Forward {
    /// Starts the port-forward in kube context `context` and waits for it.
    ///
    /// # Errors
    ///
    /// One line when `kubectl` is missing, exits, or does not forward within 20 s.
    pub async fn open(context: &str) -> Result<Forward> {
        let mut child = Command::new("kubectl")
            .args([
                "--context",
                context,
                "-n",
                NAMESPACE,
                "port-forward",
                "--address",
                "127.0.0.1",
                DEPLOYMENT,
                &format!(":{ADMIN_PORT}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot run `kubectl`: is it installed and on PATH?")?;
        let stdout = child.stdout.take().context("no stdout from kubectl")?;
        let stderr = child.stderr.take().context("no stderr from kubectl")?;
        let mut lines = BufReader::new(stdout).lines();
        let port = tokio::time::timeout(Duration::from_secs(20), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(port) = parse_forwarded_port(&line) {
                    return Some(port);
                }
            }
            None
        })
        .await;
        let Ok(Some(port)) = port else {
            let mut message = String::new();
            let mut errors = BufReader::new(stderr).lines();
            if let Ok(Ok(Some(line))) =
                tokio::time::timeout(Duration::from_millis(500), errors.next_line()).await
            {
                message = line;
            }
            return Err(anyhow!(
                "the analyst is unreachable: kubectl could not port-forward {DEPLOYMENT} in context {context}{}",
                if message.is_empty() { String::new() } else { format!(" ({message})") }
            ));
        };
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        tokio::spawn(async move {
            let mut errors = BufReader::new(stderr).lines();
            while let Ok(Some(_)) = errors.next_line().await {}
        });
        Ok(Forward {
            child,
            base: format!("http://127.0.0.1:{port}"),
        })
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// How a followed run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Followed {
    /// The run reached a terminal status; its last state, and whether the
    /// progress output already listed a rejection's failed checks.
    Finished {
        /// The run's last state.
        run: Value,
        /// The failures were printed as progress.
        failures_shown: bool,
    },
    /// The user stopped following; the run goes on.
    Interrupted,
}

fn time_of(run: &Value, key: &str) -> Option<String> {
    run.get("times")
        .and_then(|t| t.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The steps a snapshot shows, in order: a key, when it happened and what to say.
fn steps(run: &Value) -> Vec<(&'static str, String, String)> {
    let status = run.get("status").and_then(Value::as_str).unwrap_or("");
    let mut steps = Vec::new();
    let mut push = |key, at: Option<String>, text: String| {
        if let Some(at) = at {
            steps.push((key, at, text));
        }
    };
    push("queued", time_of(run, "created_at"), "queued".into());
    push(
        "preparing",
        time_of(run, "preparing_at"),
        "preparing the kernel from information before the cutoff".into(),
    );
    if status == "rejected" {
        let failures = report::failure_lines(run);
        let mut text = format!("kernel rejected, {} failed check(s)", failures.len());
        for line in failures {
            text.push_str(&format!("\n           {line}"));
        }
        push("rejected", time_of(run, "finished_at"), text);
    }
    push(
        "accepted",
        time_of(run, "deciding_at"),
        "kernel accepted".into(),
    );
    push(
        "deciding",
        time_of(run, "deciding_at"),
        "deciding on the real release".into(),
    );
    push(
        "simulating",
        time_of(run, "simulating_at"),
        "simulating the trade from 1-minute bars".into(),
    );
    match status {
        "done" => push("done", time_of(run, "finished_at"), "done".into()),
        "failed" => push(
            "failed",
            time_of(run, "finished_at"),
            format!(
                "failed: {}",
                run.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason recorded")
            ),
        ),
        _ => {}
    }
    steps
}

/// Prints the steps of `run` that `seen` does not hold yet, to `out`.
pub fn print_new_steps(run: &Value, seen: &mut Vec<&'static str>, out: &mut dyn Write) {
    let mic = run
        .get("company")
        .and_then(|c| c.get("exchange_mic"))
        .and_then(Value::as_str)
        .unwrap_or("");
    for (key, at, text) in steps(run) {
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let _ = writeln!(out, "  {}  {text}", report::local_clock(mic, &at));
    }
}

/// Reads run `id` every `interval`, printing each step as it completes, until
/// it is terminal or `stop` completes.
///
/// # Errors
///
/// A read failure, or an id the analyst does not know.
pub async fn follow<A: Api>(
    api: &A,
    id: i64,
    interval: Duration,
    out: &mut dyn Write,
    stop: impl Future<Output = ()>,
) -> Result<Followed> {
    tokio::pin!(stop);
    let mut seen = Vec::new();
    loop {
        let run = api
            .show(id)
            .await
            .map_err(|e| {
                anyhow!("{e}. Test run {id} goes on; resume with: nexus analyst test status {id}")
            })?
            .ok_or_else(|| anyhow!("no test run {id}"))?;
        print_new_steps(&run, &mut seen, out);
        let status = run.get("status").and_then(Value::as_str).unwrap_or("");
        if report::is_terminal(status) {
            return Ok(Followed::Finished {
                failures_shown: seen.contains(&"rejected"),
                run,
            });
        }
        tokio::select! {
            () = &mut stop => return Ok(Followed::Interrupted),
            () = tokio::time::sleep(interval) => {}
        }
    }
}

/// What the commands print and how.
pub struct Output<'a> {
    /// Machine-readable output on stdout; progress goes to stderr.
    pub json: bool,
    /// The progress sink.
    pub progress: &'a mut dyn Write,
    /// The result sink.
    pub result: &'a mut dyn Write,
}

/// How a command ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A run finished `done`, or the command only showed something.
    Ok,
    /// The run was rejected or failed.
    RunFailed,
    /// Following was stopped.
    Interrupted,
}

fn resume_hint(id: i64) -> String {
    format!("stopped following; test run {id} goes on. Resume with: nexus analyst test status {id}")
}

/// Follows `id` and prints its report (or JSON) when it ends.
async fn follow_and_report<A: Api>(
    api: &A,
    id: i64,
    interval: Duration,
    out: &mut Output<'_>,
    stop: impl Future<Output = ()>,
) -> Result<Outcome> {
    match follow(api, id, interval, out.progress, stop).await? {
        Followed::Interrupted => {
            let _ = writeln!(out.progress, "{}", resume_hint(id));
            Ok(Outcome::Interrupted)
        }
        Followed::Finished {
            run,
            failures_shown,
        } => {
            print_run(&run, failures_shown, out)?;
            Ok(outcome_of(&run))
        }
    }
}

fn outcome_of(run: &Value) -> Outcome {
    match run.get("status").and_then(Value::as_str) {
        Some("rejected" | "failed") => Outcome::RunFailed,
        _ => Outcome::Ok,
    }
}

fn print_run(run: &Value, failures_shown: bool, out: &mut Output<'_>) -> Result<()> {
    if out.json {
        writeln!(out.result, "{}", serde_json::to_string_pretty(run)?)?;
    } else {
        writeln!(out.result)?;
        write!(
            out.result,
            "{}",
            report::render_report(run, !failures_shown)
        )?;
    }
    Ok(())
}

/// `nexus analyst test <TICKER>`: starts a run and, unless `follow_run` is
/// false, follows it to the end.
///
/// # Errors
///
/// One line: the analyst refused, a run is in progress, or it is unreachable.
pub async fn start<A: Api>(
    api: &A,
    ticker: &str,
    mic: &str,
    follow_run: bool,
    interval: Duration,
    out: &mut Output<'_>,
    stop: impl Future<Output = ()>,
) -> Result<Outcome> {
    let id = api.start(ticker, mic).await?;
    let run = api
        .show(id)
        .await?
        .unwrap_or_else(|| json!({"test_id": id}));
    if !out.json {
        write!(out.progress, "{}", report::render_target(&run))?;
        writeln!(
            out.progress,
            "\nFollowing (every {}s); Ctrl-C stops following, not the run.",
            interval.as_secs()
        )?;
    }
    if !follow_run {
        if out.json {
            writeln!(out.result, "{}", json!({"test_id": id}))?;
        } else {
            writeln!(
                out.result,
                "started test run {id}; follow it with: nexus analyst test status {id}"
            )?;
        }
        return Ok(Outcome::Ok);
    }
    follow_and_report(api, id, interval, out, stop).await
}

/// `nexus analyst test status <id>`: shows a finished run, follows an active one.
///
/// # Errors
///
/// An unknown id, or an unreachable analyst.
pub async fn status<A: Api>(
    api: &A,
    id: i64,
    follow_run: bool,
    interval: Duration,
    out: &mut Output<'_>,
    stop: impl Future<Output = ()>,
) -> Result<Outcome> {
    let run = api
        .show(id)
        .await?
        .ok_or_else(|| anyhow!("no test run {id}"))?;
    let terminal = run
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(report::is_terminal);
    if terminal || !follow_run {
        print_run(&run, false, out)?;
        return Ok(outcome_of(&run));
    }
    if !out.json {
        write!(out.progress, "{}", report::render_target(&run))?;
    }
    follow_and_report(api, id, interval, out, stop).await
}

/// `nexus analyst test list [--model-version <v>]`.
///
/// # Errors
///
/// An unreachable analyst.
pub async fn list<A: Api>(
    api: &A,
    limit: i64,
    model_version: Option<&str>,
    out: &mut Output<'_>,
) -> Result<Outcome> {
    let runs = api.list(limit, model_version).await?;
    if out.json {
        writeln!(
            out.result,
            "{}",
            serde_json::to_string_pretty(&json!({"tests": runs}))?
        )?;
    } else {
        write!(out.result, "{}", report::render_list(&runs))?;
    }
    Ok(Outcome::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn run(status: &str, times: Value) -> Value {
        json!({
            "test_id": 7, "status": status,
            "company": {"ticker": "ABC", "exchange_mic": "XSTO"},
            "report": {"kind": "interim", "fiscal_period": "2026-Q3", "news_id": "n", "published_at": "2026-10-20T05:30:00Z"},
            "cutoff": "2026-10-19T17:30:00Z",
            "web_allowed": true, "web_urls": [], "lookahead_flags": [],
            "times": times,
            "decision": null, "trade": null, "kernel": null, "error": null
        })
    }

    struct Fake {
        start: RefCell<Option<Result<i64, StartError>>>,
        shows: RefCell<VecDeque<Value>>,
        polls: RefCell<u32>,
    }

    impl Fake {
        fn new(shows: Vec<Value>) -> Fake {
            Fake {
                start: RefCell::new(Some(Ok(7))),
                shows: RefCell::new(shows.into()),
                polls: RefCell::new(0),
            }
        }
    }

    impl Api for Fake {
        async fn start(&self, _: &str, _: &str) -> Result<i64, StartError> {
            self.start.borrow_mut().take().expect("started once")
        }
        async fn show(&self, _: i64) -> Result<Option<Value>> {
            *self.polls.borrow_mut() += 1;
            let mut shows = self.shows.borrow_mut();
            Ok(if shows.len() > 1 {
                shows.pop_front()
            } else {
                shows.front().cloned()
            })
        }
        async fn list(&self, _: i64, _: Option<&str>) -> Result<Vec<Value>> {
            Ok(vec![run("done", json!({}))])
        }
    }

    fn done_run() -> Value {
        let mut done = run(
            "done",
            json!({"created_at": "2026-12-07T10:00:00Z", "preparing_at": "2026-12-07T10:00:05Z",
                   "deciding_at": "2026-12-07T10:20:00Z", "simulating_at": "2026-12-07T10:20:01Z",
                   "finished_at": "2026-12-07T10:20:02Z"}),
        );
        done["decision"] = json!({"decision": "buy", "reason": "r", "metrics": [], "drivers": []});
        done
    }

    fn sinks() -> (Vec<u8>, Vec<u8>) {
        (Vec::new(), Vec::new())
    }

    #[tokio::test]
    async fn the_loop_prints_each_step_once_until_done() {
        let api = Fake::new(vec![
            run("queued", json!({"created_at": "2026-12-07T10:00:00Z"})),
            run(
                "preparing",
                json!({"created_at": "2026-12-07T10:00:00Z", "preparing_at": "2026-12-07T10:00:05Z"}),
            ),
            run(
                "preparing",
                json!({"created_at": "2026-12-07T10:00:00Z", "preparing_at": "2026-12-07T10:00:05Z"}),
            ),
            done_run(),
        ]);
        let mut progress = Vec::new();
        let followed = follow(
            &api,
            7,
            Duration::from_millis(1),
            &mut progress,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert!(matches!(followed, Followed::Finished { .. }));
        assert_eq!(*api.polls.borrow(), 4);
        let text = String::from_utf8(progress).unwrap();
        for step in [
            "queued",
            "preparing the kernel",
            "kernel accepted",
            "deciding",
            "simulating",
            "done",
        ] {
            assert_eq!(text.matches(step).count(), 1, "{step} in:\n{text}");
        }
        assert!(text.contains("11:00:00  queued"), "{text}");
        assert!(text.find("queued").unwrap() < text.find("done").unwrap());
    }

    #[tokio::test]
    async fn a_rejection_prints_every_failed_check_as_progress() {
        let mut rejected = run(
            "rejected",
            json!({"created_at": "2026-12-07T10:00:00Z", "preparing_at": "2026-12-07T10:00:05Z",
                   "finished_at": "2026-12-07T10:20:00Z"}),
        );
        rejected["kernel"] = json!({"failures": [
            {"check": "roles", "detail": "no primary metric"},
            {"check": "mechanism", "key": "m", "detail": "why too short"}
        ]});
        let api = Fake::new(vec![rejected]);
        let mut progress = Vec::new();
        let followed = follow(
            &api,
            7,
            Duration::from_millis(1),
            &mut progress,
            std::future::pending(),
        )
        .await
        .unwrap();
        let Followed::Finished {
            failures_shown,
            run,
        } = followed
        else {
            panic!("expected a finished run")
        };
        assert!(failures_shown);
        assert_eq!(outcome_of(&run), Outcome::RunFailed);
        let text = String::from_utf8(progress).unwrap();
        assert!(text.contains("kernel rejected, 2 failed check(s)"));
        assert!(text.contains("✗ roles: no primary metric"));
        assert!(text.contains("✗ mechanism [m]: why too short"));
    }

    struct Broken;

    impl Api for Broken {
        async fn start(&self, _: &str, _: &str) -> Result<i64, StartError> {
            Ok(7)
        }
        async fn show(&self, _: i64) -> Result<Option<Value>> {
            Err(anyhow!("the analyst is unreachable (connection lost)"))
        }
        async fn list(&self, _: i64, _: Option<&str>) -> Result<Vec<Value>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn a_lost_connection_says_how_to_resume() {
        let mut progress = Vec::new();
        let error = follow(
            &Broken,
            7,
            Duration::from_millis(1),
            &mut progress,
            std::future::pending(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("unreachable") && error.contains("nexus analyst test status 7"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn stopping_follows_prints_how_to_resume_and_leaves_the_run() {
        let api = Fake::new(vec![run(
            "preparing",
            json!({"created_at": "2026-12-07T10:00:00Z"}),
        )]);
        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: false,
            progress: &mut progress,
            result: &mut result,
        };
        let outcome = status(
            &api,
            7,
            true,
            Duration::from_secs(3600),
            &mut out,
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Interrupted);
        assert!(String::from_utf8(progress)
            .unwrap()
            .contains("Resume with: nexus analyst test status 7"));
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn start_prints_the_target_then_follows_and_reports() {
        let api = Fake::new(vec![done_run()]);
        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: false,
            progress: &mut progress,
            result: &mut result,
        };
        let outcome = start(
            &api,
            "ABC",
            "XSTO",
            true,
            Duration::from_millis(1),
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Ok);
        let progress = String::from_utf8(progress).unwrap();
        assert!(progress.contains("Test run 7 of ABC:XSTO"));
        assert!(progress.contains("cutoff"));
        assert!(String::from_utf8(result).unwrap().contains(report::BANNER));
    }

    #[tokio::test]
    async fn json_output_is_the_run_alone_on_stdout() {
        let api = Fake::new(vec![done_run()]);
        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: true,
            progress: &mut progress,
            result: &mut result,
        };
        start(
            &api,
            "ABC",
            "XSTO",
            true,
            Duration::from_millis(1),
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_slice(&result).expect("stdout is one JSON document");
        assert_eq!(parsed["test_id"], 7);
        assert_eq!(parsed["status"], "done");
        assert!(!String::from_utf8(progress)
            .unwrap()
            .contains(report::BANNER));
    }

    #[tokio::test]
    async fn json_list_and_no_follow_start() {
        let api = Fake::new(vec![done_run()]);
        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: true,
            progress: &mut progress,
            result: &mut result,
        };
        list(&api, 5, None, &mut out).await.unwrap();
        let parsed: Value = serde_json::from_slice(&result).unwrap();
        assert_eq!(parsed["tests"].as_array().unwrap().len(), 1);

        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: true,
            progress: &mut progress,
            result: &mut result,
        };
        start(
            &api,
            "ABC",
            "XSTO",
            false,
            Duration::from_millis(1),
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&result).unwrap(),
            json!({"test_id": 7})
        );
    }

    #[tokio::test]
    async fn a_finished_run_is_shown_without_polling() {
        let api = Fake::new(vec![done_run()]);
        let (mut progress, mut result) = sinks();
        let mut out = Output {
            json: false,
            progress: &mut progress,
            result: &mut result,
        };
        status(
            &api,
            7,
            true,
            Duration::from_millis(1),
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(*api.polls.borrow(), 1);
        assert!(String::from_utf8(result).unwrap().contains("DECISION  buy"));
    }

    #[tokio::test]
    async fn start_errors_are_one_clear_line_each() {
        for (error, expected) in [
            (
                StartError::Busy(9),
                "a test run is already in progress (id 9); follow it with `nexus analyst test status 9`",
            ),
            (StartError::Refused("ABC:XSTO is not a registered company".into()), "ABC:XSTO is not a registered company"),
        ] {
            let api = Fake::new(vec![]);
            *api.start.borrow_mut() = Some(Err(error));
            let (mut progress, mut result) = sinks();
            let mut out = Output { json: false, progress: &mut progress, result: &mut result };
            let err = start(&api, "ABC", "XSTO", true, Duration::from_millis(1), &mut out, std::future::pending())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn the_http_api_maps_the_analysts_answers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/tests"))
            .respond_with(
                ResponseTemplate::new(409).set_body_json(json!({"error": "running", "test_id": 4})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/tests/99"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"error": "no such test run"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/tests"))
            .and(query_param("model_version", "2026-12-20.a1b2c3d/i1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tests": []})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/tests"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"tests": [{"test_id": 1}]})),
            )
            .mount(&server)
            .await;
        let api = HttpApi::new(server.uri());
        assert!(matches!(
            api.start("ABC", "XSTO").await,
            Err(StartError::Busy(4))
        ));
        assert!(api.show(99).await.unwrap().is_none());
        assert_eq!(api.list(5, None).await.unwrap().len(), 1);
        assert!(api
            .list(5, Some("2026-12-20.a1b2c3d/i1"))
            .await
            .unwrap()
            .is_empty());

        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/tests"))
            .respond_with(ResponseTemplate::new(422).set_body_json(json!({"error": "cannot start a test run", "reason": "ABC:XSTO has no released quarterly or annual report"})))
            .mount(&server)
            .await;
        let refused = api.start("ABC", "XSTO").await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "ABC:XSTO has no released quarterly or annual report"
        );
    }

    #[tokio::test]
    async fn an_unreachable_analyst_is_one_line() {
        let api = HttpApi::new("http://127.0.0.1:1".into());
        let error = api.start("ABC", "XSTO").await.unwrap_err().to_string();
        assert!(error.starts_with("the analyst is unreachable"), "{error}");
        assert!(!error.contains('\n'));
    }

    #[test]
    fn the_forwarded_port_is_read_from_kubectl() {
        assert_eq!(
            parse_forwarded_port("Forwarding from 127.0.0.1:41234 -> 8082"),
            Some(41234)
        );
        assert_eq!(
            parse_forwarded_port("Forwarding from [::1]:41234 -> 8082"),
            Some(41234)
        );
        assert_eq!(parse_forwarded_port("Handling connection for 41234"), None);
    }
}
