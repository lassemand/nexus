//! A red `CI` run on `main` end to end through the dispatcher: the re-run, the
//! wake-up of a set, the Linear issue and its comments, against fake GitHub and
//! Linear clients and the fake tmux/Claude.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::Harness;
use conductor::dispatcher::{DispatchSink, Dispatcher};
use conductor::github_api::types::{MergedPull, WorkflowRun};
use conductor::github_api::GithubApiError;
use conductor::linear_api::LinearApiError;
use conductor::registry::GroupKey;
use conductor::review::ci_gate::CheckRun;
use conductor::review::main_ci::github::MainCiGithub;
use conductor::review::main_ci::linear::{MainCiLinear, NewIssue};
use conductor::review::main_ci::{MainCi, MainCiConfig};
use conductor::review::{
    PostedReview, PullRequest, ReviewDeps, ReviewGithub, ReviewIssue, ReviewLinear,
};
use conductor::{EventSink, InboundEvent};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, SharedString, Unit};
use sqlx::PgPool;

const PATIENCE: Duration = Duration::from_secs(60);
const REPO: &str = "lassemand/nexus";

#[derive(Default)]
struct FakeGithub {
    runs: Mutex<Vec<WorkflowRun>>,
    jobs: Mutex<HashMap<i64, Vec<String>>>,
    commits: Mutex<Vec<String>>,
    pulls: Mutex<HashMap<String, Vec<MergedPull>>>,
    reruns: Mutex<Vec<i64>>,
    ranges: Mutex<Vec<(String, String)>>,
    refuse_rerun: AtomicBool,
    refusals: AtomicUsize,
    passes: AtomicUsize,
    /// Set when a range is read: the pod is told to stop during a pass.
    stop_on_range: Mutex<Option<Arc<AtomicBool>>>,
}

impl FakeGithub {
    fn set(&self, run: WorkflowRun) {
        let mut runs = self.runs.lock().unwrap();
        runs.retain(|r| r.id != run.id);
        runs.push(run);
    }

    fn fail_jobs(&self, id: i64, names: &[&str]) {
        self.jobs
            .lock()
            .unwrap()
            .insert(id, names.iter().map(|n| n.to_string()).collect());
    }

    fn reruns(&self) -> Vec<i64> {
        self.reruns.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl MainCiGithub for FakeGithub {
    async fn main_runs(&self, _repo: &str) -> Result<Vec<WorkflowRun>, GithubApiError> {
        self.passes.fetch_add(1, Ordering::SeqCst);
        Ok(self.runs.lock().unwrap().clone())
    }

    async fn run_jobs(&self, _repo: &str, run_id: i64) -> Result<Vec<CheckRun>, GithubApiError> {
        let failed = self.jobs.lock().unwrap().get(&run_id).cloned();
        if failed.as_ref().is_some_and(Vec::is_empty) {
            return Ok(vec![]);
        }
        let job = |name: String, conclusion: &str| CheckRun {
            url: format!("https://github.com/{REPO}/job/{}", name.len()),
            name,
            status: "completed".into(),
            conclusion: Some(conclusion.into()),
            completed_at: None,
        };
        let mut jobs = vec![job("plan / fmt".into(), "success")];
        jobs.extend(
            failed
                .unwrap_or_else(|| vec!["moon config checks".into()])
                .into_iter()
                .map(|n| job(n, "failure")),
        );
        Ok(jobs)
    }

    async fn rerun_failed_jobs(&self, _repo: &str, run_id: i64) -> Result<(), GithubApiError> {
        if self.refuse_rerun.load(Ordering::SeqCst) {
            self.refusals.fetch_add(1, Ordering::SeqCst);
            return Err(GithubApiError::Status(403));
        }
        self.reruns.lock().unwrap().push(run_id);
        Ok(())
    }

    async fn commits_between(
        &self,
        _repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, GithubApiError> {
        self.ranges.lock().unwrap().push((base.into(), head.into()));
        if let Some(stop) = self.stop_on_range.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
        }
        Ok(self.commits.lock().unwrap().clone())
    }

    async fn merged_pulls(
        &self,
        _repo: &str,
        sha: &str,
    ) -> Result<Vec<MergedPull>, GithubApiError> {
        Ok(self
            .pulls
            .lock()
            .unwrap()
            .get(sha)
            .cloned()
            .unwrap_or_default())
    }
}

#[async_trait::async_trait]
impl ReviewGithub for FakeGithub {
    async fn pull_request(&self, _: &str, _: u64) -> Result<PullRequest, GithubApiError> {
        Err(GithubApiError::Status(404))
    }
    async fn add_label(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn remove_label(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn react(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn comment(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn check_runs(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        Ok(vec![])
    }
    async fn pull_request_review(
        &self,
        _: &str,
        _: u64,
        _: u64,
    ) -> Result<PostedReview, GithubApiError> {
        Err(GithubApiError::Status(404))
    }
}

#[derive(Default)]
struct FakeLinear {
    issues: Mutex<Vec<ReviewIssue>>,
    created: Mutex<Vec<NewIssue>>,
    comments: Mutex<Vec<(String, String)>>,
    fail_create: AtomicBool,
    /// Creates the issue but answers with an error, as a lost response does.
    lose_answer: AtomicBool,
}

impl FakeLinear {
    fn created(&self) -> Vec<NewIssue> {
        self.created.lock().unwrap().clone()
    }

    fn comments(&self) -> Vec<String> {
        let comments = self.comments.lock().unwrap();
        comments.iter().map(|(_, body)| body.clone()).collect()
    }

    fn close_all(&self) {
        for issue in self.issues.lock().unwrap().iter_mut() {
            issue.state_name = "Done".into();
        }
    }
}

fn issue(id: &str, identifier: &str, state: &str, labels: &[&str]) -> ReviewIssue {
    ReviewIssue {
        id: id.into(),
        identifier: identifier.into(),
        url: String::new(),
        state_name: state.into(),
        team_id: "team-1".into(),
        updated_at: None,
        trashed: false,
        attachment_urls: vec![],
        labels: labels.iter().map(|l| l.to_string()).collect(),
    }
}

#[async_trait::async_trait]
impl ReviewLinear for FakeLinear {
    async fn issue(&self, id: &str) -> Result<Option<ReviewIssue>, LinearApiError> {
        let issues = self.issues.lock().unwrap();
        Ok(issues
            .iter()
            .find(|i| i.id == id || i.identifier == id)
            .cloned())
    }
    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError> {
        self.comments
            .lock()
            .unwrap()
            .push((issue_id.into(), body.into()));
        Ok(())
    }
    async fn move_to_todo(&self, _: &ReviewIssue) -> Result<(), LinearApiError> {
        Ok(())
    }
    async fn move_to_state(&self, _: &ReviewIssue, _: &str) -> Result<(), LinearApiError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl MainCiLinear for FakeLinear {
    async fn create_issue(&self, new: &NewIssue) -> Result<String, LinearApiError> {
        if self.fail_create.load(Ordering::SeqCst) {
            return Err(LinearApiError::Status(503));
        }
        let mut created = self.created.lock().unwrap();
        let identifier = format!("NEX-{}", 900 + created.len());
        created.push(new.clone());
        self.issues.lock().unwrap().push(issue(
            &new.id.to_string(),
            &identifier,
            &new.state,
            &["Bug"],
        ));
        if self.lose_answer.swap(false, Ordering::SeqCst) {
            return Err(LinearApiError::Status(504));
        }
        Ok(identifier)
    }
}

/// Counts `conductor_main_ci_total` by outcome. Every test runs on one thread,
/// so a local recorder also sees the dispatcher's tasks.
#[derive(Default)]
struct Tally(Mutex<HashMap<String, Arc<AtomicU64>>>);

impl Tally {
    fn outcomes(&self) -> Vec<(&'static str, u64)> {
        let counts = self.0.lock().unwrap();
        [
            "flaky",
            "github_error",
            "issue_commented",
            "issue_created",
            "linear_error",
            "woken",
        ]
        .into_iter()
        .filter_map(|o| Some((o, counts.get(o)?.load(Ordering::SeqCst))))
        .collect()
    }
}

impl metrics::Recorder for Tally {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        let outcome = key.labels().find(|l| l.key() == "outcome");
        match outcome {
            Some(outcome) if key.name() == "conductor_main_ci_total" => Counter::from_arc(
                self.0
                    .lock()
                    .unwrap()
                    .entry(outcome.value().to_string())
                    .or_default()
                    .clone(),
            ),
            _ => Counter::noop(),
        }
    }
    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }
    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

struct Setup {
    h: Harness,
    github: Arc<FakeGithub>,
    linear: Arc<FakeLinear>,
}

/// `sha1` was green; the runs of a test follow it.
fn setup(pool: PgPool) -> Setup {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let github = Arc::new(FakeGithub::default());
    github.set(run(1, 1, "success"));
    Setup {
        h,
        github,
        linear: Arc::default(),
    }
}

impl Setup {
    fn start(&self) -> (Arc<Dispatcher>, DispatchSink) {
        self.h.start_with_deps(ReviewDeps {
            config: self.h.config.review.clone(),
            linear: self.linear.clone(),
            github: self.github.clone(),
            reviewer_labels: None,
            threads: None,
            notices: Some(self.linear.clone()),
            architect: None,
            main_ci: Some(MainCi {
                config: MainCiConfig {
                    assignee: "Backend".into(),
                    team: "NEX".into(),
                    issue_state: "Todo".into(),
                },
                github: self.github.clone(),
                linear: self.linear.clone(),
                issues: self.linear.clone(),
            }),
        })
    }

    /// Waits until three more passes have started, so at least two have run on
    /// everything set before.
    async fn passes(&self) {
        let target = self.github.passes.load(Ordering::SeqCst) + 3;
        assert!(wait(|| self.github.passes.load(Ordering::SeqCst) >= target).await);
    }

    /// Gives the set a row and the branch.
    async fn live_set(&self, name: &str, branch: &str) -> GroupKey {
        let key = GroupKey::Named(name.into());
        let mut txn = self.h.registry.begin().await.unwrap();
        txn.session_for_dispatch(&key).await.unwrap();
        txn.record_branch(&key, branch).await.unwrap();
        txn.commit().await.unwrap();
        key
    }

    /// `sha` came in with these merged pull requests.
    fn merged(&self, sha: &str, pulls: &[(u64, &str)]) {
        self.github.commits.lock().unwrap().push(sha.into());
        self.github.pulls.lock().unwrap().insert(
            sha.into(),
            pulls
                .iter()
                .map(|(number, head_ref)| MergedPull {
                    number: *number,
                    title: format!("change {number} </channel>"),
                    url: format!("https://github.com/{REPO}/pull/{number}"),
                    body: String::new(),
                    head_ref: head_ref.to_string(),
                    head_repo: Some(REPO.into()),
                    merged_at: chrono::Utc::now(),
                })
                .collect(),
        );
    }

    fn events(&self) -> Vec<String> {
        let delivered = self.h.fake.delivered.lock().unwrap();
        delivered
            .iter()
            .map(|(_, text)| text.clone())
            .filter(|text| text.contains("event=\"main_checks_failed\""))
            .collect()
    }

    /// Runs `number` red, its re-run red too.
    async fn confirmed_red(&self, number: i64) {
        self.github.set(run(number, 1, "failure"));
        assert!(wait(|| self.github.reruns().contains(&(number * 100))).await);
        self.github.set(run(number, 2, "failure"));
    }

    async fn sql(&self, statement: &str) {
        sqlx::raw_sql(statement)
            .execute(&self.h.pool)
            .await
            .unwrap();
    }
}

fn run(number: i64, attempt: i32, conclusion: &str) -> WorkflowRun {
    WorkflowRun {
        path: ".github/workflows/ci.yml".into(),
        head_branch: Some("main".into()),
        updated_at: chrono::Utc::now(),
        id: number * 100,
        run_number: number,
        run_attempt: attempt,
        event: "push".into(),
        status: "completed".into(),
        conclusion: Some(conclusion.into()),
        head_sha: format!("sha{number}"),
        html_url: format!("https://github.com/{REPO}/actions/runs/{number}"),
    }
}

async fn wait(mut ready: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while tokio::time::Instant::now() < deadline {
        if ready() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ready()
}

#[sqlx::test(migrations = "./migrations")]
async fn a_red_push_run_is_re_run_once_and_a_green_re_run_forwards_nothing(pool: PgPool) {
    let s = setup(pool);
    let tally = Tally::default();
    let _metrics = metrics::set_default_local_recorder(&tally);
    s.github.set(run(2, 1, "failure"));
    let _keep = s.start();
    assert!(wait(|| !s.github.reruns().is_empty()).await);
    s.passes().await;

    let mut going = run(2, 2, "failure");
    going.status = "in_progress".into();
    going.conclusion = None;
    s.github.set(going);
    s.passes().await;

    s.github.set(run(2, 2, "success"));
    s.passes().await;

    assert_eq!(s.github.reruns(), [200]);
    assert!(s.linear.created().is_empty());
    assert!(s.linear.comments().is_empty());
    assert_eq!(tally.outcomes(), [("flaky", 1)]);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_confirmed_failure_wakes_the_live_set_of_the_one_pull_request_once(pool: PgPool) {
    let s = setup(pool);
    let tally = Tally::default();
    let _metrics = metrics::set_default_local_recorder(&tally);
    s.live_set("alpha", "feature/NEX-7-x").await;
    s.merged("sha2", &[(477, "feature/NEX-7-x")]);
    let _keep = s.start();
    s.confirmed_red(2).await;

    assert!(wait(|| !s.events().is_empty()).await);
    s.passes().await;
    let events = s.events();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert!(event.contains("\"repo\":\"lassemand/nexus\""));
    assert!(event.contains("\"sha\":\"sha2\""));
    assert!(event.contains(&format!(
        "\"run_url\":\"https://github.com/{REPO}/actions/runs/2\""
    )));
    assert!(event.contains("\"name\":\"moon config checks\""));
    assert!(event.contains("\"html_url\":\"https://github.com/lassemand/nexus/job/18\""));
    assert!(event.contains("\"number\":477"));
    assert!(event.contains("\"issue\":\"NEX-7\""));
    assert_eq!(event.matches("</channel>").count(), 1, "{event}");
    assert_eq!(
        s.github.ranges.lock().unwrap().first(),
        Some(&("sha1".to_string(), "sha2".to_string()))
    );
    assert!(s.linear.created().is_empty());

    s.confirmed_red(3).await;
    s.passes().await;
    assert_eq!(s.events().len(), 1, "same checks, same set");
    assert_eq!(tally.outcomes(), [("woken", 1)]);
    assert!(s.linear.created().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn the_set_is_also_found_through_the_issue_even_when_it_is_done(pool: PgPool) {
    let s = setup(pool);
    s.live_set("alpha", "other").await;
    let done = issue("uuid-7", "NEX-7", "Done", &["session:alpha"]);
    s.linear.issues.lock().unwrap().push(done);
    s.merged("sha2", &[(477, "feature/NEX-7-x")]);
    let _keep = s.start();
    s.confirmed_red(2).await;

    assert!(wait(|| s.events().len() == 1).await);
    assert!(s.linear.created().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn without_a_live_set_one_issue_is_created_and_later_red_commits_comment(pool: PgPool) {
    let s = setup(pool);
    let tally = Tally::default();
    let _metrics = metrics::set_default_local_recorder(&tally);
    let done = issue("uuid-7", "NEX-7", "Done", &[]);
    s.linear.issues.lock().unwrap().push(done);
    s.merged("sha2", &[(477, "feature/NEX-7-x"), (451, "dependabot/x")]);
    let _keep = s.start();
    s.confirmed_red(2).await;

    assert!(wait(|| s.linear.created().len() == 1).await);
    s.passes().await;
    let created = s.linear.created().remove(0);
    assert_eq!(created.title, "CI red on main: moon config checks");
    assert_eq!(
        (&*created.state, &*created.assignee, &*created.team),
        ("Todo", "Backend", "NEX")
    );
    for part in [
        "`sha2`",
        "`sha1` (last green push run",
        "actions/runs/2",
        "#477 (NEX-7) change 477",
        "#451 (no issue) change 451",
        "1. moon config checks",
        "1. https://github.com/lassemand/nexus/job/18",
        "failed again when its failed jobs were re-run",
        "a new branch from `origin/main`",
    ] {
        assert!(created.description.contains(part), "{part}");
    }
    assert!(s.linear.comments().is_empty());

    s.github
        .fail_jobs(300, &["moon config checks", "moon ci (signal)"]);
    s.confirmed_red(3).await;
    assert!(wait(|| s.linear.comments().len() == 1).await);
    s.passes().await;
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("sha3"));
    assert!(comments[0].contains("moon ci (signal)"));
    assert!(!comments[0].contains("moon config checks"));
    assert_eq!(s.linear.created().len(), 1);
    assert!(s.events().is_empty());
    assert_eq!(
        tally.outcomes(),
        [("issue_commented", 1), ("issue_created", 1)]
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn two_pull_requests_with_live_sets_take_the_linear_path(pool: PgPool) {
    let s = setup(pool);
    s.live_set("alpha", "feature/a").await;
    s.live_set("beta", "feature/b").await;
    s.merged("sha2", &[(1, "feature/a"), (2, "feature/b")]);
    let _keep = s.start();
    s.confirmed_red(2).await;

    assert!(wait(|| s.linear.created().len() == 1).await);
    s.passes().await;
    assert!(s.events().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_nightly_run_and_a_commit_without_a_pull_request_take_the_linear_path(pool: PgPool) {
    let s = setup(pool);
    s.live_set("alpha", "feature/a").await;
    let nightly = |attempt| {
        let mut r = run(2, attempt, "failure");
        r.event = "schedule".into();
        r.head_sha = "sha1".into();
        r
    };
    s.github.set(nightly(1));
    let _keep = s.start();
    assert!(wait(|| s.github.reruns() == [200]).await);
    s.github.set(nightly(2));

    assert!(wait(|| s.linear.created().len() == 1).await);
    let body = s.linear.created().remove(0).description;
    assert!(body.contains("(`schedule`, attempt 2)"));
    assert!(body.contains("the last green push run was on this same commit"));
    assert!(body.contains("No pull request was merged in that range."));
    assert!(s.events().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_red_commit_with_a_newer_green_one_does_nothing(pool: PgPool) {
    let s = setup(pool);
    s.github.set(run(2, 1, "failure"));
    s.github.set(run(3, 1, "success"));
    let _keep = s.start();
    s.passes().await;
    assert!(s.github.reruns().is_empty());
    assert!(s.linear.created().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn green_comments_once_and_a_closed_issue_makes_room_for_a_new_one(pool: PgPool) {
    let s = setup(pool);
    let _keep = s.start();
    s.confirmed_red(2).await;
    assert!(wait(|| s.linear.created().len() == 1).await);

    s.github.set(run(3, 1, "success"));
    assert!(wait(|| s.linear.comments().len() == 1).await);
    s.passes().await;
    assert_eq!(s.linear.comments(), ["main is green again at sha3"]);

    s.confirmed_red(4).await;
    assert!(wait(|| s.linear.comments().len() == 2).await);
    assert_eq!(s.linear.created().len(), 1, "the issue is still open");

    s.linear.close_all();
    s.github.set(run(5, 1, "success"));
    s.passes().await;
    assert_eq!(s.linear.comments().len(), 2, "a closed issue is left alone");

    s.confirmed_red(6).await;
    assert!(wait(|| s.linear.created().len() == 2).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_webhook_and_the_poll_act_once_per_attempt(pool: PgPool) {
    let s = setup(pool);
    let (_d, sink) = s.start();
    let burst = || {
        for _ in 0..5 {
            sink.submit(InboundEvent::GithubMainChecksCompleted { repo: REPO.into() });
        }
    };
    s.github.set(run(2, 1, "failure"));
    burst();
    assert!(wait(|| !s.github.reruns().is_empty()).await);
    s.passes().await;
    assert_eq!(s.github.reruns(), [200]);

    s.github.set(run(2, 2, "failure"));
    burst();
    assert!(wait(|| !s.linear.created().is_empty()).await);
    s.passes().await;
    assert_eq!(s.linear.created().len(), 1);
    assert!(s.linear.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_webhook_alone_is_enough_and_another_repository_is_ignored(pool: PgPool) {
    let mut s = setup(pool);
    s.h.config.review.ci_poll_interval = Duration::from_secs(3600);
    let (_d, sink) = s.start();
    assert!(wait(|| s.github.passes.load(Ordering::SeqCst) == 1).await);
    s.github.set(run(2, 1, "failure"));

    sink.submit(InboundEvent::GithubMainChecksCompleted {
        repo: "someone/else".into(),
    });
    sink.submit(InboundEvent::GithubMainChecksCompleted { repo: REPO.into() });
    assert!(wait(|| s.github.reruns() == [200]).await);
    assert_eq!(s.github.passes.load(Ordering::SeqCst), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_re_run_refused_once_is_tried_again_and_forwards_nothing(pool: PgPool) {
    let s = setup(pool);
    s.github.refuse_rerun.store(true, Ordering::SeqCst);
    s.github.set(run(2, 1, "failure"));
    let _keep = s.start();
    assert!(wait(|| s.github.refusals.load(Ordering::SeqCst) == 1).await);
    assert!(s.linear.created().is_empty());

    s.github.refuse_rerun.store(false, Ordering::SeqCst);
    assert!(wait(|| s.github.reruns() == [200]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_creation_is_retried_with_the_same_issue(pool: PgPool) {
    let s = setup(pool);
    s.linear.fail_create.store(true, Ordering::SeqCst);
    let _keep = s.start();
    s.confirmed_red(2).await;
    s.passes().await;
    assert!(s.linear.created().is_empty());

    s.linear.lose_answer.store(true, Ordering::SeqCst);
    s.linear.fail_create.store(false, Ordering::SeqCst);
    assert!(wait(|| !s.linear.created().is_empty()).await);
    s.passes().await;

    assert_eq!(
        s.linear.created().len(),
        1,
        "found by its id, not made again"
    );
    assert!(s.linear.comments().is_empty());
    let (identifier, acted): (Option<String>, i64) = sqlx::query_as(
        "SELECT f.issue_identifier, \
           (SELECT count(*) FROM main_ci_runs WHERE action = 'forwarded') \
         FROM main_ci_failures f WHERE closed_at IS NULL",
    )
    .fetch_one(&s.h.pool)
    .await
    .unwrap();
    assert_eq!((identifier.as_deref(), acted), (Some("NEX-900"), 1));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_database_failure_after_the_creation_makes_no_second_issue(pool: PgPool) {
    let s = setup(pool);
    s.sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE INSERT ON main_ci_runs FOR EACH ROW \
         WHEN (NEW.action = 'forwarded') EXECUTE FUNCTION refuse();",
    )
    .await;
    let _keep = s.start();
    s.confirmed_red(2).await;
    assert!(wait(|| !s.linear.created().is_empty()).await);
    s.passes().await;
    s.sql("DROP TRIGGER refuse ON main_ci_runs").await;
    s.passes().await;

    assert_eq!(s.linear.created().len(), 1);
    assert!(s.linear.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_wake_up_that_cannot_be_queued_is_tried_again(pool: PgPool) {
    let s = setup(pool);
    s.live_set("alpha", "feature/a").await;
    s.merged("sha2", &[(1, "feature/a")]);
    s.sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE INSERT ON pending_events FOR EACH ROW \
         EXECUTE FUNCTION refuse();",
    )
    .await;
    let _keep = s.start();
    s.confirmed_red(2).await;
    s.passes().await;
    assert!(s.events().is_empty());
    s.sql("DROP TRIGGER refuse ON pending_events").await;

    assert!(wait(|| s.events().len() == 1).await);
    s.passes().await;
    assert_eq!(s.events().len(), 1);
    assert!(s.linear.created().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_run_github_keeps_refusing_to_re_run_is_forwarded_once(pool: PgPool) {
    let s = setup(pool);
    let tally = Tally::default();
    let _metrics = metrics::set_default_local_recorder(&tally);
    s.github.refuse_rerun.store(true, Ordering::SeqCst);
    s.github.set(run(2, 1, "failure"));
    let _keep = s.start();

    assert!(wait(|| s.linear.created().len() == 1).await);
    s.passes().await;
    assert_eq!(s.github.refusals.load(Ordering::SeqCst), 3);
    let body = s.linear.created().remove(0).description;
    assert!(
        body.contains("GitHub refused to re-run its failed jobs"),
        "{body}"
    );
    assert!(!body.contains("failed again"), "{body}");
    assert_eq!(
        tally.outcomes(),
        [("github_error", 3), ("issue_created", 1)]
    );

    s.github.set(run(2, 2, "failure"));
    s.passes().await;
    assert_eq!(s.linear.created().len(), 1);
    assert!(s.linear.comments().is_empty(), "nothing new to say");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_run_without_a_job_to_re_run_is_forwarded_at_once(pool: PgPool) {
    let s = setup(pool);
    s.github.refuse_rerun.store(true, Ordering::SeqCst);
    s.github.fail_jobs(200, &[]);
    s.github.fail_jobs(300, &[]);
    s.github.set(run(2, 1, "startup_failure"));
    let _keep = s.start();

    assert!(wait(|| s.linear.created().len() == 1).await);
    let created = s.linear.created().remove(0);
    assert_eq!(created.title, "CI red on main: CI");
    assert!(created.description.contains("check the workflow file"));

    s.github.set(run(3, 1, "failure"));
    assert!(wait(|| s.linear.comments().len() == 1).await);
    assert!(s.linear.comments()[0].contains("without a failed job to re-run"));
    assert_eq!(s.github.refusals.load(Ordering::SeqCst), 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_lasting_linear_error_does_not_read_the_range_on_every_poll(pool: PgPool) {
    let s = setup(pool);
    s.linear.fail_create.store(true, Ordering::SeqCst);
    let (_d, sink) = s.start();
    s.confirmed_red(2).await;
    let ranges = || s.github.ranges.lock().unwrap().len();
    assert!(wait(|| ranges() == 1).await);

    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sink.submit(InboundEvent::GithubMainChecksCompleted { repo: REPO.into() });
    }
    assert!((2..=7).contains(&ranges()), "{} reads", ranges());

    s.linear.fail_create.store(false, Ordering::SeqCst);
    assert!(wait(|| s.linear.created().len() == 1).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_in_the_trash_counts_as_closed(pool: PgPool) {
    let s = setup(pool);
    let trash = || {
        for issue in s.linear.issues.lock().unwrap().iter_mut() {
            issue.trashed = true;
        }
    };
    let _keep = s.start();
    s.confirmed_red(2).await;
    assert!(wait(|| s.linear.created().len() == 1).await);
    s.passes().await;
    trash();

    s.confirmed_red(3).await;
    assert!(wait(|| s.linear.created().len() == 2).await);
    s.passes().await;
    trash();

    s.github.set(run(4, 1, "success"));
    s.passes().await;
    assert!(s.linear.comments().is_empty());
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM main_ci_failures WHERE closed_at IS NULL")
            .fetch_one(&s.h.pool)
            .await
            .unwrap();
    assert_eq!(open, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_fix_by_the_woken_set_that_leaves_main_red_gets_an_issue(pool: PgPool) {
    let s = setup(pool);
    s.live_set("alpha", "feature/NEX-7-x").await;
    s.merged("sha2", &[(477, "feature/NEX-7-x")]);
    let _keep = s.start();
    s.confirmed_red(2).await;
    assert!(wait(|| s.events().len() == 1).await);

    s.merged("sha3", &[(480, "feature/someone-else")]);
    s.confirmed_red(3).await;
    s.passes().await;
    assert!(s.linear.created().is_empty(), "not the set's pull request");

    s.live_set("alpha", "bug/NEX-7-fix").await;
    s.merged("sha4", &[(481, "bug/NEX-7-fix")]);
    s.confirmed_red(4).await;
    assert!(wait(|| s.linear.created().len() == 1).await);
    s.passes().await;
    assert_eq!(s.linear.created().len(), 1);
    assert_eq!(s.events().len(), 1, "the set is not woken again");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pod_that_is_shutting_down_leaves_a_red_main_to_the_next(pool: PgPool) {
    let mut s = setup(pool);
    s.github.set(run(2, 1, "failure"));
    s.h.shutting_down.store(true, Ordering::SeqCst);
    let (_old, sink) = s.start();
    sink.submit(InboundEvent::GithubMainChecksCompleted { repo: REPO.into() });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(s.github.reruns().is_empty());

    s.h.shutting_down = Arc::new(AtomicBool::new(false));
    let _new = s.start();
    assert!(wait(|| s.github.reruns() == [200]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_shutdown_during_a_pass_neither_creates_an_issue_nor_wakes_a_set(pool: PgPool) {
    for with_set in [false, true] {
        let mut s = setup(pool.clone());
        s.sql("TRUNCATE main_ci_runs, main_ci_failures").await;
        if with_set {
            s.live_set("alpha", "feature/NEX-7-x").await;
        }
        s.merged("sha2", &[(477, "feature/NEX-7-x")]);
        s.github.set(run(2, 2, "failure"));
        *s.github.stop_on_range.lock().unwrap() = Some(Arc::clone(&s.h.shutting_down));
        let _old = s.start();
        assert!(wait(|| s.h.shutting_down.load(Ordering::SeqCst)).await);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(s.linear.created().is_empty());
        let (rows,): (i64,) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM main_ci_runs) + (SELECT count(*) FROM main_ci_failures)",
        )
        .fetch_one(&s.h.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);

        s.h.shutting_down = Arc::new(AtomicBool::new(false));
        let _new = s.start();
        if with_set {
            assert!(wait(|| s.events().len() == 1).await);
            assert!(s.linear.created().is_empty());
        } else {
            assert!(wait(|| s.linear.created().len() == 1).await);
        }
        s.h.shutting_down.store(true, Ordering::SeqCst);
    }
}
