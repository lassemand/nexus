//! Fakes shared by the architect tests.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::dependabot::DEPENDABOT;
use super::github::ArchitectGithub;
use super::linear::{ArchitectLinear, Setup, Ticket};
use super::prompt::{LabelRef, Plan};
use super::session::{ArchitectSession, Outcome};
use super::store::Job;
use super::Kind;
use crate::github_api::types::{
    Annotation, ChangedFile, CommitInfo, PullDetail, RunJob, Step, WorkflowRun,
};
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
    pub pull: Mutex<PullDetail>,
    pub update: String,
    pub checks: Vec<CheckRun>,
    pub log: Option<String>,
    pub commit_reads: Mutex<usize>,
    pub runs: Mutex<Vec<WorkflowRun>>,
    /// The jobs of each attempt of every run.
    pub attempts: Mutex<Vec<Vec<RunJob>>>,
    /// The plan notice of each job that has one.
    pub notices: Mutex<HashMap<u64, String>>,
}

impl FakeGithub {
    pub fn green(update: &str) -> Self {
        Self {
            pull: Mutex::new(PullDetail {
                title: "chore(deps): bump a".into(),
                body: "Release notes".into(),
                url: "https://github.com/o/r/pull/7".into(),
                head_sha: "abc".into(),
                open: true,
                merged: false,
            }),
            update: update.into(),
            checks: vec![check("moon ci (crates)", "completed", "success")],
            log: Some("2026-01-01T00:00:11.0Z error: boom\n".into()),
            commit_reads: Mutex::new(0),
            runs: Mutex::default(),
            attempts: Mutex::default(),
            notices: Mutex::default(),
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
        pull.open = false;
        pull.merged = merged;
    }
}

#[async_trait::async_trait]
impl ArchitectGithub for FakeGithub {
    async fn pull(&self, _: &str, _: u64) -> Result<PullDetail, GithubApiError> {
        Ok(self.pull.lock().unwrap().clone())
    }
    async fn commits(&self, _: &str, _: u64) -> Result<Vec<CommitInfo>, GithubApiError> {
        *self.commit_reads.lock().unwrap() += 1;
        Ok(vec![CommitInfo {
            author: DEPENDABOT.into(),
            message: format!(
                "bump\n\n---\nupdated-dependencies:\n- dependency-name: a\n  update-type: version-update:semver-{}\n...\n",
                self.update
            ),
        }])
    }
    async fn files(&self, _: &str, _: u64) -> Result<Vec<ChangedFile>, GithubApiError> {
        let file = |name: &str, patch: Option<&str>| ChangedFile {
            filename: name.into(),
            status: "modified".into(),
            additions: 1,
            deletions: 1,
            patch: patch.map(str::to_string),
        };
        Ok(vec![
            file("Cargo.lock", None),
            file("Cargo.toml", Some("-x\n+y")),
        ])
    }
    async fn checks(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        Ok(self.checks.clone())
    }
    async fn job_steps(&self, _: &str, _: u64) -> Result<Vec<Step>, GithubApiError> {
        Ok(vec![Step {
            name: "test".into(),
            conclusion: Some("failure".into()),
            started_at: "2026-01-01T00:00:10Z".parse().ok(),
            completed_at: "2026-01-01T00:00:20Z".parse().ok(),
        }])
    }
    async fn job_log(&self, _: &str, _: u64) -> Result<String, GithubApiError> {
        self.log.clone().ok_or(GithubApiError::Status(410))
    }
    async fn runs(
        &self,
        _: &str,
        workflow: &str,
        _: DateTime<Utc>,
    ) -> Result<Vec<WorkflowRun>, GithubApiError> {
        let mut runs = self.runs.lock().unwrap().clone();
        runs.retain(|run| run.path.ends_with(workflow));
        Ok(runs)
    }
    async fn run_jobs(&self, _: &str, _: i64, attempt: i32) -> Result<Vec<RunJob>, GithubApiError> {
        let attempts = self.attempts.lock().unwrap();
        attempts
            .get(attempt as usize - 1)
            .cloned()
            .ok_or(GithubApiError::Status(404))
    }
    async fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, GithubApiError> {
        Ok(
            ["conductor-v0.8.0", "conductor-v0.10.0", "conductor-v0.9.0"]
                .map(String::from)
                .to_vec(),
        )
    }
    async fn range(&self, _: &str, base: &str, head: &str) -> Result<Vec<String>, GithubApiError> {
        Ok(vec![format!(
            "Merge pull request #9 from o/x\n\nfeature(x): {base} to {head}"
        )])
    }
    async fn annotations(&self, _: &str, job: u64) -> Result<Vec<Annotation>, GithubApiError> {
        let notices = self.notices.lock().unwrap();
        Ok(notices
            .get(&job)
            .map(|message| Annotation {
                title: Some("release-plan".into()),
                message: Some(message.clone()),
            })
            .into_iter()
            .collect())
    }
}

pub fn ticket(n: u32) -> Ticket {
    Ticket {
        id: format!("i-{n}"),
        identifier: format!("NEX-{n}"),
        url: format!("https://linear.app/x/NEX-{n}"),
        created_at: Utc::now(),
        state_type: "backlog".into(),
        state_name: "Backlog".into(),
        assignee_id: Some("u-backend".into()),
        label_ids: vec!["l-dep".into()],
    }
}

#[derive(Default)]
pub struct FakeLinear {
    pub open: Mutex<Vec<Ticket>>,
    pub updates: Mutex<Vec<(String, Value)>>,
    pub comments: Mutex<Vec<(String, String)>>,
    /// Searches answered with nothing before `open` shows.
    pub lag: Mutex<usize>,
    pub refuse_comments: Mutex<usize>,
}

#[async_trait::async_trait]
impl ArchitectLinear for FakeLinear {
    async fn tickets(&self, marker: &str) -> Result<Vec<Ticket>, LinearApiError> {
        let known = ["dependabot-pr-7", "release-nexus", "release-conductor"];
        assert!(known
            .iter()
            .any(|key| marker == format!("<!-- architect-ticket:{key} -->")));
        let mut lag = self.lag.lock().unwrap();
        if *lag > 0 {
            *lag -= 1;
            return Ok(Vec::new());
        }
        Ok(self.open.lock().unwrap().clone())
    }
    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError> {
        assert!(labels == ["dependabot"] || labels == ["release-failure"]);
        Ok(Setup {
            team_id: "t-nex".into(),
            state_id: "s-backlog".into(),
            assignee_id: "u-backend".into(),
            labels: vec![LabelRef {
                id: "l-dep".into(),
                name: "dependabot".into(),
            }],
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
        assert!(dir.join("context").read_dir()?.next().is_some());
        self.prompts
            .lock()
            .unwrap()
            .push(std::fs::read_to_string(dir.join("prompt.md"))?);
        let outcome = (self.act.lock().unwrap())(&plan);
        self.plans.lock().unwrap().push(plan);
        Ok(outcome)
    }
}
