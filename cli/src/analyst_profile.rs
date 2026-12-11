//! `nexus analyst profile`: shows a company's profile and queues and follows
//! manual profile runs, through the analyst's loopback-only admin API (reached
//! with the port-forward of [`crate::analyst_test::Forward`]).

use std::future::Future;
use std::io::Write;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::analyst_report::local_time;

/// How often a followed run is read.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The statuses after which a profile run no longer changes.
pub fn is_terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "timed_out" | "cancelled")
}

/// What a manual refresh request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Queued {
    /// A run was queued; the second field is when the Claude pause ends, while one runs.
    New(i64, Option<String>),
    /// A run of that kind was already queued or running; the second field is as for `New`.
    AlreadyActive(i64, Option<String>),
}

/// The profile routes of the admin API.
pub trait Api {
    /// The profile, current or as known at `as_of` (RFC 3339 or a date).
    fn profile(
        &self,
        ticker: &str,
        mic: &str,
        as_of: Option<&str>,
    ) -> impl Future<Output = Result<Value>>;
    /// Queues a manual run of `kind` (`static` or `dynamic`).
    fn refresh(&self, ticker: &str, mic: &str, kind: &str) -> impl Future<Output = Result<Queued>>;
    /// A run's status, or `None` for an unknown id.
    fn run(&self, id: i64) -> impl Future<Output = Result<Option<Value>>>;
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

fn unreachable_error(error: &reqwest::Error) -> anyhow::Error {
    anyhow!("the analyst is unreachable ({error}); is deploy/analyst running?")
}

fn error_line(body: &Value, status: reqwest::StatusCode) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .map_or_else(|| format!("the analyst answered {status}"), str::to_owned)
}

impl Api for HttpApi {
    async fn profile(&self, ticker: &str, mic: &str, as_of: Option<&str>) -> Result<Value> {
        let mut request = self
            .client
            .get(format!("{}/profiles/{ticker}/{mic}", self.base));
        if let Some(as_of) = as_of {
            request = request.query(&[("as_of", as_of)]);
        }
        let response = request.send().await.map_err(|e| unreachable_error(&e))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(body)
        } else {
            Err(anyhow!(error_line(&body, status)))
        }
    }

    async fn refresh(&self, ticker: &str, mic: &str, kind: &str) -> Result<Queued> {
        let response = self
            .client
            .post(format!("{}/profiles/{ticker}/{mic}/{kind}", self.base))
            .send()
            .await
            .map_err(|e| unreachable_error(&e))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let id = body.get("run_id").and_then(Value::as_i64);
        let paused = body
            .get("paused_until")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match (status.as_u16(), id) {
            (202, Some(id)) => Ok(Queued::New(id, paused)),
            (200, Some(id)) => Ok(Queued::AlreadyActive(id, paused)),
            _ => Err(anyhow!(error_line(&body, status))),
        }
    }

    async fn run(&self, id: i64) -> Result<Option<Value>> {
        let response = self
            .client
            .get(format!("{}/profile-runs/{id}", self.base))
            .send()
            .await
            .map_err(|e| unreachable_error(&e))?;
        match response.status().as_u16() {
            200 => Ok(Some(response.json().await.context("unreadable answer")?)),
            404 => Ok(None),
            other => Err(anyhow!("the analyst answered {other} for profile run {id}")),
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn day(mic: &str, rfc3339: &str) -> String {
    local_time(mic, rfc3339)
        .split(' ')
        .next()
        .unwrap_or(rfc3339)
        .to_owned()
}

/// A JSON value as indented lines: strings and numbers inline, arrays as
/// bullets, objects as `key: value`.
fn render_value(value: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match value {
        Value::Null => out.push_str(&format!("{pad}-\n")),
        Value::String(s) => out.push_str(&format!("{pad}{s}\n")),
        Value::Array(items) if items.is_empty() => out.push_str(&format!("{pad}(none)\n")),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(fields) => {
                        let line = fields
                            .iter()
                            .filter(|(_, v)| !v.is_null())
                            .map(|(k, v)| format!("{k}: {}", inline(v)))
                            .collect::<Vec<_>>()
                            .join("; ");
                        out.push_str(&format!("{pad}- {line}\n"));
                    }
                    other => out.push_str(&format!("{pad}- {}\n", inline(other))),
                }
            }
        }
        Value::Object(fields) => {
            for (k, v) in fields {
                match v {
                    Value::Array(_) | Value::Object(_) => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        render_value(v, indent + 2, out);
                    }
                    other => out.push_str(&format!("{pad}{k}: {}\n", inline(other))),
                }
            }
        }
        other => out.push_str(&format!("{pad}{other}\n")),
    }
}

fn inline(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        Value::Array(items) => items.iter().map(inline).collect::<Vec<_>>().join(", "),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| format!("{k} {}", inline(v)))
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// A stored fact: a derived row can have a `source` of its own (an upcoming
/// event's calendar source), so a fact is a row with a `key` and a source object.
fn is_fact(row: &Value) -> bool {
    row.get("key").is_some() && row.get("source").is_some_and(Value::is_object)
}

/// A profile as readable sections; each stored fact carries a footnote number
/// and the sources are listed at the end with their as-of date and URL.
pub fn render_profile(profile: &Value) -> String {
    let ticker = text(profile, "ticker").unwrap_or("?");
    let mic = text(profile, "exchange_mic").unwrap_or("?");
    let mut out = format!("{ticker}:{mic}  company profile\n");
    match text(profile, "as_of") {
        Some(as_of) => out.push_str(&format!("as known at {}\n", local_time(mic, as_of))),
        None => out.push_str("as known now\n"),
    }
    let last = |key| text(profile, key).map_or_else(|| "never".to_owned(), |t| day(mic, t));
    out.push_str(&format!(
        "last static run {}, last dynamic run {}\n",
        last("last_static"),
        last("last_dynamic")
    ));
    out.push_str("Facts come from automated research: check the sources.\n");

    let mut notes: Vec<String> = Vec::new();
    let sections = profile
        .get("sections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if sections.is_empty() {
        out.push_str("\nno facts stored yet\n");
    }
    for (section, facts) in &sections {
        out.push_str(&format!("\n{}\n", section.to_uppercase().replace('_', " ")));
        let Some(facts) = facts.as_array() else {
            continue;
        };
        if facts.is_empty() {
            out.push_str("  (none)\n");
        }
        if !facts.iter().any(is_fact) {
            render_value(&Value::Array(facts.clone()), 2, &mut out);
            continue;
        }
        for fact in facts {
            if !is_fact(fact) {
                render_value(&Value::Array(vec![fact.clone()]), 2, &mut out);
                continue;
            }
            let key = text(fact, "key").unwrap_or("?");
            let source = fact.get("source").cloned().unwrap_or(Value::Null);
            let mut note = text(&source, "name").unwrap_or("unknown source").to_owned();
            if let Some(as_of) = text(fact, "as_of") {
                note.push_str(&format!(", as of {}", day(mic, as_of)));
            }
            if let Some(url) = text(&source, "url") {
                note.push_str(&format!(", {url}"));
            }
            let number = match notes.iter().position(|n| *n == note) {
                Some(i) => i + 1,
                None => {
                    notes.push(note);
                    notes.len()
                }
            };
            out.push_str(&format!("  {key} [{number}]\n"));
            render_value(fact.get("value").unwrap_or(&Value::Null), 4, &mut out);
        }
    }
    if !notes.is_empty() {
        out.push_str("\nSOURCES\n");
        for (i, note) in notes.iter().enumerate() {
            out.push_str(&format!("  [{}] {note}\n", i + 1));
        }
    }
    out
}

/// One line for a run: id, company, kind, status and what it stored.
pub fn render_run(run: &Value) -> String {
    let mut line = format!(
        "profile run {} of {}:{}  {}{}  status: {}",
        run.get("run_id").and_then(Value::as_i64).unwrap_or(0),
        text(run, "ticker").unwrap_or("?"),
        text(run, "exchange_mic").unwrap_or("?"),
        text(run, "kind").unwrap_or("?"),
        text(run, "section").map_or_else(String::new, |s| format!(" ({s})")),
        text(run, "status").unwrap_or("?"),
    );
    if let Some(stored) = run.get("facts_stored").and_then(Value::as_i64) {
        let unchanged = run
            .get("facts_unchanged")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        line.push_str(&format!("  facts stored {stored}, unchanged {unchanged}"));
    }
    if let Some(detail) = text(run, "detail") {
        line.push_str(&format!("\n  {detail}"));
    }
    line
}

/// What a command ended with.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Done.
    Ok,
    /// The followed run failed, timed out or was cancelled.
    RunFailed,
    /// Following was stopped.
    Interrupted,
}

/// `nexus analyst profile show`.
///
/// # Errors
///
/// One line from the analyst, or when it is unreachable.
pub async fn show<A: Api>(
    api: &A,
    ticker: &str,
    mic: &str,
    as_of: Option<&str>,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let profile = api.profile(ticker, mic, as_of).await?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&profile)?)?;
    } else {
        write!(out, "{}", render_profile(&profile))?;
    }
    Ok(Outcome::Ok)
}

/// `nexus analyst profile refresh`: queues a run and prints its id.
///
/// # Errors
///
/// One line from the analyst, or when it is unreachable.
pub async fn refresh<A: Api>(
    api: &A,
    ticker: &str,
    mic: &str,
    kind: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let queued = api.refresh(ticker, mic, kind).await?;
    let (id, state, paused) = match queued {
        Queued::New(id, paused) => (id, "queued", paused),
        Queued::AlreadyActive(id, paused) => (id, "already_active", paused),
    };
    if json {
        let mut answer = serde_json::json!({"run_id": id, "status": state});
        if let Some(until) = &paused {
            answer["paused_until"] = serde_json::json!(until);
        }
        writeln!(out, "{answer}")?;
    } else if state == "queued" {
        writeln!(
            out,
            "queued {kind} profile run {id}; follow it with: nexus analyst profile status {id}"
        )?;
    } else {
        writeln!(out, "a {kind} profile run is already active (run {id}); follow it with: nexus analyst profile status {id}")?;
    }
    if let (Some(until), false) = (paused, json) {
        writeln!(
            out,
            "Claude is paused until {until} (usage limit); the run starts after that"
        )?;
    }
    Ok(Outcome::Ok)
}

#[allow(clippy::too_many_arguments)]
/// `nexus analyst profile status`: follows a run (every `interval`, printing
/// each status change to `progress`) or shows it once.
///
/// # Errors
///
/// An unknown id, or an unreachable analyst.
pub async fn status<A: Api>(
    api: &A,
    id: i64,
    follow: bool,
    interval: Duration,
    json: bool,
    progress: &mut dyn Write,
    out: &mut dyn Write,
    stop: impl Future<Output = ()>,
) -> Result<Outcome> {
    tokio::pin!(stop);
    let mut last_status = String::new();
    loop {
        let run = api
            .run(id)
            .await
            .map_err(|e| {
                anyhow!(
                    "{e}. Profile run {id} goes on; resume with: nexus analyst profile status {id}"
                )
            })?
            .ok_or_else(|| anyhow!("no profile run {id}"))?;
        let status = text(&run, "status").unwrap_or("").to_owned();
        let finished = is_terminal(&status);
        if finished || !follow {
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&run)?)?;
            } else {
                writeln!(out, "{}", render_run(&run))?;
            }
            return Ok(
                if matches!(status.as_str(), "failed" | "timed_out" | "cancelled") {
                    Outcome::RunFailed
                } else {
                    Outcome::Ok
                },
            );
        }
        if status != last_status {
            writeln!(progress, "{}", render_run(&run))?;
            last_status = status;
        }
        tokio::select! {
            () = &mut stop => {
                writeln!(progress, "stopped following; profile run {id} goes on. Resume with: nexus analyst profile status {id}")?;
                return Ok(Outcome::Interrupted);
            }
            () = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn profile() -> Value {
        json!({
            "ticker": "ABC", "exchange_mic": "XSTO", "as_of": null,
            "last_static": "2026-11-01T10:00:00Z", "last_dynamic": null,
            "sections": {
                "classification": [
                    {"key": "gics", "value": {"sector": "Industrials", "industry": "Machinery"},
                     "source": {"name": "Annual report 2025", "url": "https://src.example/ar"},
                     "as_of": "2026-02-10T00:00:00Z", "observed_at": "2026-11-01T10:00:00Z"},
                    {"key": "description", "value": "Makes machines",
                     "source": {"name": "Annual report 2025", "url": "https://src.example/ar"},
                     "as_of": "2026-02-10T00:00:00Z", "observed_at": "2026-11-01T10:00:00Z"}
                ],
                "competitors": [
                    {"key": "competitors", "value": [{"name": "Bee Co", "ticker": "BBB", "why": "same customers"}],
                     "source": {"name": "Company site", "url": null}, "as_of": null, "observed_at": "2026-11-01T10:00:00Z"}
                ],
                "upcoming_events": [
                    {"expected_date": "2027-02-10", "event_type": "annual_report", "fiscal_period": null,
                     "source": "mfn", "known_at": "2026-11-01T00:00:00Z"}
                ]
            }
        })
    }

    #[test]
    fn a_profile_renders_sections_with_footnoted_sources() {
        let out = render_profile(&profile());
        assert!(out.starts_with("ABC:XSTO  company profile\nas known now\n"));
        assert!(out.contains("last static run 2026-11-01, last dynamic run never"));
        assert!(out.contains(
            "CLASSIFICATION\n  gics [1]\n    industry: Machinery\n    sector: Industrials"
        ));
        assert!(
            out.contains("  description [1]\n    Makes machines"),
            "same source, same footnote:\n{out}"
        );
        assert!(
            out.contains("  competitors [2]\n    - name: Bee Co; ticker: BBB; why: same customers")
        );
        assert!(out
            .contains("UPCOMING EVENTS\n  - event_type: annual_report; expected_date: 2027-02-10; known_at: 2026-11-01T00:00:00Z; source: mfn"));
        assert!(out.contains("[1] Annual report 2025, as of 2026-02-10, https://src.example/ar"));
        assert!(out.contains("[2] Company site"));
        assert!(out.contains("automated research"));
        assert!(
            !out.contains("unknown source") && !out.contains("? ["),
            "{out}"
        );
    }

    #[test]
    fn a_point_in_time_profile_and_an_empty_one_say_so() {
        let mut at = profile();
        at["as_of"] = json!("2026-03-01T00:00:00Z");
        assert!(render_profile(&at).contains("as known at 2026-03-01 01:00:00 Europe/Stockholm"));
        let empty = json!({"ticker": "ABC", "exchange_mic": "XSTO", "sections": {}});
        assert!(render_profile(&empty).contains("no facts stored yet"));
    }

    #[test]
    fn a_run_is_one_line_with_what_it_stored() {
        let run = json!({"run_id": 4, "ticker": "ABC", "exchange_mic": "XSTO", "kind": "static",
            "status": "succeeded", "facts_stored": 12, "facts_unchanged": 3});
        assert_eq!(
            render_run(&run),
            "profile run 4 of ABC:XSTO  static  status: succeeded  facts stored 12, unchanged 3"
        );
        let failed = json!({"run_id": 5, "ticker": "ABC", "exchange_mic": "XSTO", "kind": "section", "section": "board",
            "status": "failed", "detail": "upload rejected"});
        assert!(render_run(&failed).contains("section (board)  status: failed"));
        assert!(render_run(&failed).ends_with("\n  upload rejected"));
    }

    struct Fake {
        runs: RefCell<VecDeque<Value>>,
        queued: RefCell<Option<Queued>>,
    }

    impl Api for Fake {
        async fn profile(&self, _: &str, _: &str, _: Option<&str>) -> Result<Value> {
            Ok(profile())
        }
        async fn refresh(&self, _: &str, _: &str, _: &str) -> Result<Queued> {
            Ok(self.queued.borrow().clone().expect("a queued answer"))
        }
        async fn run(&self, _: i64) -> Result<Option<Value>> {
            let mut runs = self.runs.borrow_mut();
            Ok(if runs.len() > 1 {
                runs.pop_front()
            } else {
                runs.front().cloned()
            })
        }
    }

    fn run(status: &str) -> Value {
        json!({"run_id": 9, "ticker": "ABC", "exchange_mic": "XSTO", "kind": "static", "status": status})
    }

    fn fake(statuses: &[&str]) -> Fake {
        Fake {
            runs: RefCell::new(statuses.iter().map(|s| run(s)).collect()),
            queued: RefCell::new(Some(Queued::New(9, None))),
        }
    }

    #[tokio::test]
    async fn the_loop_prints_each_status_once_until_the_run_ends() {
        let api = fake(&["queued", "queued", "running", "succeeded"]);
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = status(
            &api,
            9,
            true,
            Duration::from_millis(1),
            false,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Ok);
        let progress = String::from_utf8(progress).unwrap();
        assert_eq!(progress.matches("status: queued").count(), 1);
        assert_eq!(progress.matches("status: running").count(), 1);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("status: succeeded"));
    }

    #[tokio::test]
    async fn a_failed_run_ends_with_run_failed_and_json_is_the_run_alone() {
        let api = fake(&["failed"]);
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = status(
            &api,
            9,
            true,
            Duration::from_millis(1),
            true,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::RunFailed);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["status"], "failed");
        assert!(progress.is_empty());
    }

    #[tokio::test]
    async fn stopping_prints_how_to_resume() {
        let api = fake(&["running"]);
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = status(
            &api,
            9,
            true,
            Duration::from_secs(3600),
            false,
            &mut progress,
            &mut out,
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Interrupted);
        assert!(String::from_utf8(progress)
            .unwrap()
            .contains("Resume with: nexus analyst profile status 9"));
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn refresh_prints_the_run_id_or_the_active_run() {
        let api = fake(&["queued"]);
        let mut out = Vec::new();
        refresh(&api, "ABC", "XSTO", "static", false, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "queued static profile run 9; follow it with: nexus analyst profile status 9\n"
        );

        *api.queued.borrow_mut() = Some(Queued::AlreadyActive(4, None));
        let mut out = Vec::new();
        refresh(&api, "ABC", "XSTO", "dynamic", true, &mut out)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"run_id": 4, "status": "already_active"})
        );
    }

    #[tokio::test]
    async fn show_json_is_the_profile() {
        let api = fake(&["queued"]);
        let mut out = Vec::new();
        show(&api, "ABC", "XSTO", None, true, &mut out)
            .await
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), profile());
    }

    #[tokio::test]
    async fn the_http_api_maps_the_analysts_answers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/profiles/ABC/XSTO"))
            .and(query_param("as_of", "2026-03-01"))
            .respond_with(ResponseTemplate::new(200).set_body_json(profile()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/ABC/XSTO/static"))
            .respond_with(
                ResponseTemplate::new(202).set_body_json(json!({"status": "queued", "run_id": 3})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/ABC/XSTO/dynamic"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "already_active", "run_id": 8})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/OFF/XSTO/dynamic"))
            .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                "error": "dynamic profiles are disabled (PROFILE_DYNAMIC_ENABLED)"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/profiles/ZZZ/XSTO/static"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "ZZZ:XSTO is not a registered company"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/profile-runs/99"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"error": "no such profile run"})),
            )
            .mount(&server)
            .await;
        let api = HttpApi::new(server.uri());
        assert_eq!(
            api.profile("ABC", "XSTO", Some("2026-03-01"))
                .await
                .unwrap()["ticker"],
            "ABC"
        );
        assert_eq!(
            api.refresh("ABC", "XSTO", "static").await.unwrap(),
            Queued::New(3, None)
        );
        assert_eq!(
            api.refresh("ABC", "XSTO", "dynamic").await.unwrap(),
            Queued::AlreadyActive(8, None)
        );
        assert_eq!(
            api.refresh("ZZZ", "XSTO", "static")
                .await
                .unwrap_err()
                .to_string(),
            "ZZZ:XSTO is not a registered company"
        );
        assert_eq!(
            api.refresh("OFF", "XSTO", "dynamic")
                .await
                .unwrap_err()
                .to_string(),
            "dynamic profiles are disabled (PROFILE_DYNAMIC_ENABLED)",
            "a 409 shows the analyst's own text, one line"
        );
        assert!(api.run(99).await.unwrap().is_none());
        let down = HttpApi::new("http://127.0.0.1:1".into());
        let error = down.run(1).await.unwrap_err().to_string();
        assert!(error.starts_with("the analyst is unreachable") && !error.contains('\n'));
    }
}
