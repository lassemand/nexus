//! Fakes shared by the architect tests.

use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Utc;
use serde_json::{json, Value};

use super::dependabot::DEPENDABOT;
use super::github::ArchitectGithub;
use super::linear::{ArchitectLinear, Setup};
use super::prompt::Plan;
use super::session::{ArchitectSession, Outcome};
use super::store::Job;
use super::Kind;
use crate::github_api::GithubApiError;
use crate::linear_api::LinearApiError;
use crate::review::ci_gate::CheckRun;

pub const REPO: &str = "o/r";

pub fn job(kind: Kind) -> Job {
    let now = Utc::now();
    Job {
        id: 1,
        dedupe_key: "dependabot-pr-7".into(),
        kind,
        subject: "abc".into(),
        repo: REPO.into(),
        pr_number: 7,
        state: "running".into(),
        attempts: 1,
        not_before: now,
        issue_identifier: None,
        note: None,
        created_at: now,
        updated_at: now,
    }
}

pub fn check(name: &str, status: &str, conclusion: &str) -> CheckRun {
    CheckRun {
        name: name.into(),
        status: status.into(),
        conclusion: (status == "completed").then(|| conclusion.into()),
        url: format!("https://github.com/{REPO}/actions/runs/5/job/9"),
        completed_at: None,
    }
}

pub struct FakeGithub {
    pub pull: Mutex<Value>,
    pub update: String,
    pub checks: Vec<CheckRun>,
    pub log: Option<String>,
    pub commit_reads: Mutex<usize>,
}

impl FakeGithub {
    pub fn green(update: &str) -> Self {
        Self {
            pull: Mutex::new(json!({
                "title": "chore(deps): bump a",
                "body": "Release notes",
                "html_url": "https://github.com/o/r/pull/7",
                "head": { "sha": "abc" },
                "state": "open",
                "merged": false,
            })),
            update: update.into(),
            checks: vec![check("moon ci (crates)", "completed", "success")],
            log: Some("2026-01-01T00:00:11.0Z error: boom\n".into()),
            commit_reads: Mutex::new(0),
        }
    }

    pub fn red() -> Self {
        Self {
            checks: vec![
                check("moon ci (crates)", "completed", "failure"),
                check("plan", "completed", "success"),
                check("ci-ok", "completed", "failure"),
            ],
            ..Self::green("minor")
        }
    }

    pub fn close(&self, merged: bool) {
        let mut pull = self.pull.lock().unwrap();
        pull["state"] = json!("closed");
        pull["merged"] = json!(merged);
    }
}

#[async_trait::async_trait]
impl ArchitectGithub for FakeGithub {
    async fn json(&self, path: &str) -> Result<Value, GithubApiError> {
        Ok(if path.contains("/commits?") {
            *self.commit_reads.lock().unwrap() += 1;
            let message = format!(
                "bump\n\n---\nupdated-dependencies:\n- dependency-name: a\n  update-type: version-update:semver-{}\n...\n",
                self.update
            );
            json!([{ "author": { "login": DEPENDABOT }, "commit": { "message": message } }])
        } else if path.contains("/files?") {
            json!([
                { "filename": "Cargo.lock", "status": "modified", "additions": 1, "deletions": 1 },
                { "filename": "Cargo.toml", "status": "modified", "additions": 1, "deletions": 1, "patch": "-x\n+y" },
            ])
        } else if path.contains("/actions/jobs/") {
            json!({ "steps": [{
                "name": "test",
                "conclusion": "failure",
                "started_at": "2026-01-01T00:00:10Z",
                "completed_at": "2026-01-01T00:00:20Z",
            }] })
        } else {
            self.pull.lock().unwrap().clone()
        })
    }
    async fn checks(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        Ok(self.checks.clone())
    }
    async fn job_log(&self, _: &str, _: u64) -> Result<String, GithubApiError> {
        self.log.clone().ok_or(GithubApiError::Status(410))
    }
}

pub fn ticket(n: u32) -> Value {
    json!({
        "id": format!("i-{n}"),
        "identifier": format!("NEX-{n}"),
        "createdAt": Utc::now(),
        "state": { "type": "backlog", "name": "Backlog" },
        "assignee": { "id": "u-backend" },
        "labels": { "nodes": [{ "id": "l-dep" }] },
    })
}

#[derive(Default)]
pub struct FakeLinear {
    pub open: Mutex<Vec<Value>>,
    pub updates: Mutex<Vec<(String, Value)>>,
    pub comments: Mutex<Vec<(String, String)>>,
    /// Searches answered with nothing before `open` shows.
    pub lag: Mutex<usize>,
    pub refuse_comments: Mutex<usize>,
}

#[async_trait::async_trait]
impl ArchitectLinear for FakeLinear {
    async fn tickets(&self, marker: &str) -> Result<Vec<Value>, LinearApiError> {
        assert_eq!(marker, "<!-- architect-ticket:dependabot-pr-7 -->");
        let mut lag = self.lag.lock().unwrap();
        if *lag > 0 {
            *lag -= 1;
            return Ok(Vec::new());
        }
        Ok(self.open.lock().unwrap().clone())
    }
    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError> {
        assert_eq!(labels, ["dependabot"]);
        Ok(Setup {
            team_id: "t-nex".into(),
            state_id: "s-backlog".into(),
            assignee_id: "u-backend".into(),
            labels: vec![json!({ "id": "l-dep", "name": "dependabot" })],
        })
    }
    async fn update(&self, id: &str, fields: Value) -> Result<(), LinearApiError> {
        self.updates.lock().unwrap().push((id.into(), fields));
        Ok(())
    }
    async fn comment(&self, id: &str, body: &str) -> Result<(), LinearApiError> {
        let mut refuse = self.refuse_comments.lock().unwrap();
        if *refuse > 0 {
            *refuse -= 1;
            return Err(LinearApiError::Unsuccessful);
        }
        self.comments.lock().unwrap().push((id.into(), body.into()));
        Ok(())
    }
}

type Act = Box<dyn Fn(&Plan) -> Outcome + Send + Sync>;

/// A session that does what `act` says and keeps what it was given.
pub struct FakeSession {
    pub jobs_dir: PathBuf,
    pub act: Mutex<Act>,
    pub plans: Mutex<Vec<Plan>>,
    pub prompts: Mutex<Vec<String>>,
}

impl FakeSession {
    pub fn new(jobs_dir: PathBuf) -> Self {
        Self {
            jobs_dir,
            act: Mutex::new(Box::new(|_| done())),
            plans: Mutex::default(),
            prompts: Mutex::default(),
        }
    }

    pub fn does(&self, act: impl Fn(&Plan) -> Outcome + Send + Sync + 'static) {
        *self.act.lock().unwrap() = Box::new(act);
    }
}

/// A session that ended well after its write.
pub fn done() -> Outcome {
    Outcome {
        status: Some(0),
        written: true,
        subtype: Some("success".into()),
        text: "ok\n\nLINEAR_ISSUE: NEX-1".into(),
        ..Outcome::default()
    }
}

#[async_trait::async_trait]
impl ArchitectSession for FakeSession {
    async fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    async fn run(&self, job: &str) -> std::io::Result<Outcome> {
        let dir = self.jobs_dir.join(job);
        let plan: Plan = serde_json::from_slice(&std::fs::read(dir.join("plan.json"))?)?;
        assert!(dir.join("repo/README.md").is_file(), "the checkout of main");
        assert!(!dir.join("repo/.git").exists());
        assert!(dir.join("context/1-dependencies.txt").is_file());
        self.prompts
            .lock()
            .unwrap()
            .push(std::fs::read_to_string(dir.join("prompt.md"))?);
        let outcome = (self.act.lock().unwrap())(&plan);
        self.plans.lock().unwrap().push(plan);
        Ok(outcome)
    }
}
