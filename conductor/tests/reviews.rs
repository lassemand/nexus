//! Automatic reviews end to end through the dispatcher: triggers, the review
//! set and its own slot, the verdict and its side effects, against fake
//! Linear and GitHub clients and the fake tmux/Claude.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{git, linear_event, Harness};
use conductor::architect::github::ArchitectGithub;
use conductor::architect::linear::{ArchitectLinear, Setup as TicketSetup, Ticket};
use conductor::architect::session::{ArchitectSession, Outcome};
use conductor::architect::{Architect, ArchitectConfig};
use conductor::dispatcher::{ensure_review_checkout, remove_review_checkout};
use conductor::github::{DependencyReviewLabel, ReviewCommand};
use conductor::github_api::types::{
    Annotation, ChangedFile, CommitInfo, PullDetail, RunJob, Step, WorkflowRun,
};
use conductor::github_api::GithubApiError;
use conductor::linear::IssueStateChange;
use conductor::linear_api::LinearApiError;
use conductor::registry::{GroupKey, GroupState};
use conductor::review::ci_gate::CheckRun;
use conductor::review::dependency::{self, DependencyReview};
use conductor::review::threads::{ThreadInfo, ThreadSession, ThreadsApi};
use conductor::review::{
    store, IssueInReview, PostedReview, PrComment, PullRequest, ReviewGithub, ReviewIssue,
    ReviewLinear, Trigger,
};
use conductor::sessions::SessionsCommand;
use conductor::{EventSink, InboundEvent};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, SharedString, Unit};
use sqlx::PgPool;

const PATIENCE: Duration = Duration::from_secs(60);
const REPO: &str = "lassemand/nexus";
const ISSUE_ID: &str = "uuid-nex-1";

#[derive(Default)]
struct FakeLinear {
    issues: Mutex<Vec<ReviewIssue>>,
    comments: Mutex<Vec<(String, String)>>,
    moved: Mutex<Vec<String>>,
    moves: Mutex<Vec<String>>,
    fail_writes: AtomicBool,
    fail_move: AtomicBool,
    fail_reads: AtomicBool,
    issue_reads: std::sync::atomic::AtomicUsize,
    entered: Mutex<HashMap<String, chrono::DateTime<chrono::Utc>>>,
    lists: std::sync::atomic::AtomicUsize,
    fail_lists: AtomicBool,
    tickets: Mutex<Vec<Ticket>>,
    ticket_searches: Mutex<Vec<String>>,
    fail_search: AtomicBool,
    attached: Mutex<HashMap<String, String>>,
}

impl FakeLinear {
    fn comments(&self) -> Vec<String> {
        self.comments
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| b.clone())
            .collect()
    }
}

#[async_trait::async_trait]
impl ReviewLinear for FakeLinear {
    async fn issue(&self, id: &str) -> Result<Option<ReviewIssue>, LinearApiError> {
        self.issue_reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(LinearApiError::Status(503));
        }
        Ok(self
            .issues
            .lock()
            .unwrap()
            .iter()
            .find(|i| i.id == id || i.identifier.eq_ignore_ascii_case(id))
            .cloned())
    }

    async fn issue_for_pr_url(&self, url: &str) -> Result<Option<String>, LinearApiError> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(LinearApiError::Status(503));
        }
        Ok(self.attached.lock().unwrap().get(url).cloned())
    }

    async fn issues_in_state(&self, state: &str) -> Result<Vec<IssueInReview>, LinearApiError> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        if self.fail_lists.load(Ordering::SeqCst) {
            return Err(LinearApiError::Status(503));
        }
        let entered = self.entered.lock().unwrap();
        Ok(self
            .issues
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.state_name.eq_ignore_ascii_case(state))
            .filter_map(|i| {
                Some(IssueInReview {
                    issue: i.clone(),
                    entered_at: *entered.get(&i.id)?,
                })
            })
            .collect())
    }

    async fn open_tickets(&self, marker: &str) -> Result<Vec<Ticket>, LinearApiError> {
        self.ticket_searches.lock().unwrap().push(marker.into());
        if self.fail_search.load(Ordering::SeqCst) {
            return Err(LinearApiError::Unauthorized);
        }
        Ok(self.tickets.lock().unwrap().clone())
    }

    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(LinearApiError::Unauthorized);
        }
        self.comments
            .lock()
            .unwrap()
            .push((issue_id.to_string(), body.to_string()));
        Ok(())
    }

    async fn move_to_todo(&self, issue: &ReviewIssue) -> Result<(), LinearApiError> {
        if self.fail_writes.load(Ordering::SeqCst) || self.fail_move.load(Ordering::SeqCst) {
            return Err(LinearApiError::Unauthorized);
        }
        self.moved.lock().unwrap().push(issue.id.clone());
        Ok(())
    }

    async fn move_to_state(&self, issue: &ReviewIssue, state: &str) -> Result<(), LinearApiError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(LinearApiError::Unauthorized);
        }
        self.moves.lock().unwrap().push(state.to_string());
        for i in self.issues.lock().unwrap().iter_mut() {
            if i.id == issue.id {
                i.state_name = state.to_string();
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Ci {
    #[default]
    Green,
    Pending,
    NoChecks,
    Failed,
    Error,
}

#[derive(Default)]
struct FakeGithub {
    prs: Mutex<HashMap<u64, PullRequest>>,
    added: Mutex<Vec<(u64, String)>>,
    removed: Mutex<Vec<(u64, String)>>,
    reactions: Mutex<Vec<(u64, String)>>,
    comments: Mutex<Vec<(u64, String)>>,
    ci: Mutex<Ci>,
    ci_of: Mutex<HashMap<String, Ci>>,
    check_calls: std::sync::atomic::AtomicUsize,
    push_after_first_check: Mutex<Option<(u64, String)>>,
    completed_at: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    review_author: Mutex<Option<String>>,
    commit_authors: Mutex<Vec<String>>,
    pr_comments: Mutex<Vec<PrComment>>,
}

impl FakeGithub {
    fn set_ci(&self, ci: Ci) {
        *self.ci.lock().unwrap() = ci;
    }

    fn set_head(&self, number: u64, sha: &str) {
        if let Some(pr) = self.prs.lock().unwrap().get_mut(&number) {
            pr.head_sha = sha.to_string();
        }
    }
}

#[async_trait::async_trait]
impl ReviewGithub for FakeGithub {
    async fn pull_request(&self, _repo: &str, number: u64) -> Result<PullRequest, GithubApiError> {
        self.prs
            .lock()
            .unwrap()
            .get(&number)
            .cloned()
            .ok_or(GithubApiError::Status(404))
    }
    async fn open_pull_requests(&self, _repo: &str) -> Result<Vec<PullRequest>, GithubApiError> {
        Ok(self
            .prs
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.open)
            .cloned()
            .collect())
    }
    async fn add_label(&self, _repo: &str, number: u64, label: &str) -> Result<(), GithubApiError> {
        self.added.lock().unwrap().push((number, label.into()));
        Ok(())
    }
    async fn remove_label(
        &self,
        _repo: &str,
        number: u64,
        label: &str,
    ) -> Result<(), GithubApiError> {
        self.removed.lock().unwrap().push((number, label.into()));
        Ok(())
    }
    async fn react(
        &self,
        _repo: &str,
        comment_id: u64,
        content: &str,
    ) -> Result<(), GithubApiError> {
        self.reactions
            .lock()
            .unwrap()
            .push((comment_id, content.into()));
        Ok(())
    }
    async fn comment(&self, _repo: &str, number: u64, body: &str) -> Result<(), GithubApiError> {
        self.comments.lock().unwrap().push((number, body.into()));
        Ok(())
    }
    async fn pull_request_review(
        &self,
        _repo: &str,
        number: u64,
        review_id: u64,
    ) -> Result<PostedReview, GithubApiError> {
        if review_id != 77 {
            return Err(GithubApiError::Status(404));
        }
        let author = self
            .review_author
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "annette-review[bot]".into());
        let commit_id = self
            .prs
            .lock()
            .unwrap()
            .get(&number)
            .map(|p| p.head_sha.clone());
        Ok(PostedReview {
            author,
            commit_id: commit_id.ok_or(GithubApiError::Status(404))?,
        })
    }
    async fn commit_authors(&self, _: &str, _: u64) -> Result<Vec<String>, GithubApiError> {
        Ok(self.commit_authors.lock().unwrap().clone())
    }
    async fn pr_comments(&self, _: &str, _: u64) -> Result<Vec<PrComment>, GithubApiError> {
        Ok(self.pr_comments.lock().unwrap().clone())
    }
    async fn check_runs(&self, _repo: &str, sha: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        self.check_calls.fetch_add(1, Ordering::SeqCst);
        let own = self.ci_of.lock().unwrap().get(sha).copied();
        let mode = own.unwrap_or(*self.ci.lock().unwrap());
        let push = self.push_after_first_check.lock().unwrap().take();
        if let Some((number, sha)) = push {
            self.set_head(number, &sha);
            self.set_ci(Ci::Pending);
        }
        let run = |status: &str, conclusion: Option<&str>| CheckRun {
            name: "build".into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_string),
            url: "https://github.com/lassemand/nexus/runs/1".into(),
            completed_at: *self.completed_at.lock().unwrap(),
        };
        match mode {
            Ci::Green => Ok(vec![run("completed", Some("success"))]),
            Ci::Pending => Ok(vec![run("in_progress", None)]),
            Ci::NoChecks => Ok(vec![]),
            Ci::Failed => Ok(vec![run("completed", Some("failure"))]),
            Ci::Error => Err(GithubApiError::Status(502)),
        }
    }
}

/// A harness with one issue, NEX-1, whose open PR #316 has `main`'s head.
struct Setup {
    h: Harness,
    linear: Arc<FakeLinear>,
    github: Arc<FakeGithub>,
    sha: String,
}

fn setup(h: Harness) -> Setup {
    let sha = git(&h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let linear = Arc::new(FakeLinear::default());
    linear.issues.lock().unwrap().push(ReviewIssue {
        id: ISSUE_ID.into(),
        identifier: "NEX-1".into(),
        url: "https://linear.app/nexusboard/issue/NEX-1".into(),
        state_name: "In Review".into(),
        team_id: "team-1".into(),
        updated_at: None,
        trashed: false,
        attachment_urls: vec![
            format!("https://github.com/{REPO}/pull/316"),
            format!("https://github.com/{REPO}/pull/300"),
        ],
        labels: vec![],
    });
    let github = Arc::new(FakeGithub::default());
    for (number, open) in [(316, true), (300, false)] {
        github.prs.lock().unwrap().insert(
            number,
            PullRequest {
                repo: REPO.into(),
                number,
                url: format!("https://github.com/{REPO}/pull/{number}"),
                open,
                head_sha: sha.clone(),
                head_ref: "feature/NEX-1-thing".into(),
                head_repo: Some(REPO.into()),
                base_repo: Some(REPO.into()),
                body: String::new(),
                author: "nexus-mcp[bot]".into(),
                draft: false,
            },
        );
    }
    Setup {
        h,
        linear,
        github,
        sha,
    }
}

fn verdict_cmd(verdict: &str, sha: &str) -> String {
    format!(
        "mkdir -p .review && printf '%s' '{{\"verdict\":\"{verdict}\",\"prs\":[{{\"number\":316,\"head_sha\":\"{sha}\",\"review_id\":77,\"blocking\":1,\"non_blocking\":0}}],\"summary\":\"Found things.\"}}' > .review/verdict.json"
    )
}

fn entered(state: &str, delivery: &str) -> InboundEvent {
    InboundEvent::LinearIssueStateChanged {
        change: IssueStateChange {
            issue_id: ISSUE_ID.into(),
            identifier: "NEX-1".into(),
            state_name: state.into(),
            state_type: "started".into(),
            changed_at: None,
        },
        delivery_id: Some(delivery.into()),
    }
}

fn review_key() -> GroupKey {
    GroupKey::review("NEX-1").expect("valid key")
}

async fn send_backs(h: &Harness) -> i32 {
    store::state(&h.pool, ISSUE_ID)
        .await
        .unwrap()
        .map(|s| s.send_backs)
        .unwrap_or(0)
}

async fn seed_send_backs(h: &Harness, n: usize) {
    for _ in 0..n {
        store::add_send_back(&h.pool, ISSUE_ID, "NEX-1")
            .await
            .unwrap();
    }
}

fn set_issue_state(linear: &FakeLinear, state: &str) {
    linear.issues.lock().unwrap()[0].state_name = state.into();
}

async fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while tokio::time::Instant::now() < deadline {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    done()
}

/// Waits until a review was delivered and its set is closed and forgotten.
async fn wait_for_closed(h: &Harness) -> bool {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while review_prompts(h).is_empty() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    loop {
        let gone = h.group(&review_key()).await.is_none();
        let no_run = store::run(&h.pool, ISSUE_ID).await.unwrap().is_none();
        if gone && no_run {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn review_prompts(h: &Harness) -> Vec<String> {
    h.fake
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(slug, _)| slug == "review-nex-1")
        .map(|(_, text)| text.clone())
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn changes_requested_sends_the_issue_back_to_todo(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let cmd = format!(
        "git rev-parse HEAD > ../review-head.txt && {}",
        verdict_cmd("changes_requested", &s.sha)
    );
    s.h.fake.set_turn(50, Some(&cmd));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(
        wait_until(|| !s.linear.moved.lock().unwrap().is_empty()).await,
        "no send-back"
    );
    assert!(wait_for_closed(&s.h).await, "the review set must be closed");
    assert_eq!(send_backs(&s.h).await, 1);
    assert!(store::head_sent_back(&s.h.pool, ISSUE_ID, &s.sha)
        .await
        .unwrap());
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(
        comments[0].starts_with("Review send-back 1 of 2"),
        "{}",
        comments[0]
    );
    assert!(comments[0].contains("pull/316#pullrequestreview-77"));
    assert_eq!(*s.linear.moved.lock().unwrap(), vec![ISSUE_ID.to_string()]);

    let prompts = review_prompts(&s.h);
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(prompt.contains("Linear issue: NEX-1"));
    assert!(prompt.contains(&format!(
        "PR: number=316 url=https://github.com/{REPO}/pull/316 head_sha={}",
        s.sha
    )));
    assert!(
        !prompt.contains("number=300"),
        "a closed PR is not reviewed"
    );
    assert!(prompt.contains("Review number: 1"));
    assert!(prompt.contains("Send-backs so far: 0"));
    assert!(prompt.contains("Send-back limit: 2"));
    assert!(prompt.contains("Trigger: automatic"));
    assert!(prompt.contains("/review-nex-1/.review/verdict.json"));

    let start =
        s.h.starts()
            .into_iter()
            .find(|r| r.cwd.ends_with("review-nex-1"))
            .expect("the review ran in its own worktree");
    assert!(start.argv.contains(&"--agent=reviewer".to_string()));
    assert_eq!(start.model(), Some("opus"));
    let head = std::fs::read_to_string(s.h.checkouts.join("review-head.txt")).unwrap();
    assert_eq!(head.trim(), s.sha, "worktree at the PR head");
}

#[sqlx::test(migrations = "./migrations")]
async fn approve_comments_and_leaves_the_issue_in_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0].starts_with("Review approved"));
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
    assert_eq!(
        *s.github.removed.lock().unwrap(),
        vec![(316, "needs-human".to_string())]
    );
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(state.reviews_total, 1);
    assert_eq!(state.last_verdict.as_deref(), Some("approve"));
}

struct FakeThreads {
    threads: HashMap<String, ThreadInfo>,
    resolved: Arc<Mutex<Vec<String>>>,
    refuse: Vec<String>,
}

struct FakeThreadSession {
    threads: HashMap<String, ThreadInfo>,
    resolved: Arc<Mutex<Vec<String>>>,
    refuse: Vec<String>,
}

#[async_trait::async_trait]
impl ThreadsApi for FakeThreads {
    async fn open(&self) -> Result<Box<dyn ThreadSession>, GithubApiError> {
        Ok(Box::new(FakeThreadSession {
            threads: self.threads.clone(),
            resolved: Arc::clone(&self.resolved),
            refuse: self.refuse.clone(),
        }))
    }
}

#[async_trait::async_trait]
impl ThreadSession for FakeThreadSession {
    async fn inspect(&self, id: &str) -> Result<Option<ThreadInfo>, GithubApiError> {
        Ok(self.threads.get(id).cloned())
    }
    async fn resolve(&self, id: &str) -> Result<(), GithubApiError> {
        if self.refuse.iter().any(|r| r == id) {
            return Err(GithubApiError::Malformed(
                "Resource not accessible by integration".into(),
            ));
        }
        self.resolved.lock().unwrap().push(id.to_string());
        Ok(())
    }
}

fn thread(number: u64, author: &str, resolved: bool) -> ThreadInfo {
    ThreadInfo {
        repo: REPO.into(),
        number,
        first_author: author.into(),
        resolved,
    }
}

fn verdict_with_threads(verdict: &str, sha: &str, threads: &[&str]) -> String {
    let ids = threads
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "mkdir -p .review && printf '%s' '{{\"verdict\":\"{verdict}\",\"prs\":[{{\"number\":316,\"head_sha\":\"{sha}\",\"review_id\":77,\"blocking\":0,\"non_blocking\":0,\"resolved_threads\":[{ids}]}}],\"summary\":\"Checked.\"}}' > .review/verdict.json"
    )
}

async fn resolves_listed_threads(pool: PgPool, verdict: &str, expect_comment: &str) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(
        50,
        Some(&verdict_with_threads(
            verdict,
            &s.sha,
            &[
                "PRRT_ok",
                "PRRT_human",
                "PRRT_elsewhere",
                "PRRT_done",
                "PRRT_refused",
            ],
        )),
    );
    let resolved = Arc::new(Mutex::new(Vec::new()));
    let threads = Arc::new(FakeThreads {
        threads: HashMap::from([
            ("PRRT_ok".to_string(), thread(316, "annette-review", false)),
            ("PRRT_human".to_string(), thread(316, "someone", false)),
            (
                "PRRT_elsewhere".to_string(),
                thread(999, "annette-review", false),
            ),
            ("PRRT_done".to_string(), thread(316, "annette-review", true)),
            (
                "PRRT_refused".to_string(),
                thread(316, "annette-review", false),
            ),
        ]),
        resolved: Arc::clone(&resolved),
        refuse: vec!["PRRT_refused".into()],
    });
    let (_d, sink) =
        s.h.start_with_threads(s.linear.clone(), s.github.clone(), None, Some(threads));

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*resolved.lock().unwrap(), vec!["PRRT_ok".to_string()]);
    let comment = s.linear.comments()[0].clone();
    assert!(comment.starts_with(expect_comment), "{comment}");
    assert!(comment.contains("could not resolve"), "{comment}");
    assert!(comment.contains("PRRT_refused"), "{comment}");
    for skipped in ["PRRT_ok", "PRRT_human", "PRRT_elsewhere", "PRRT_done"] {
        assert!(!comment.contains(skipped), "{skipped} in {comment}");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn an_approval_resolves_the_threads_she_accepts_and_lists_the_ones_left_open(pool: PgPool) {
    resolves_listed_threads(pool, "approve", "Review approved").await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_send_back_resolves_accepted_threads_too_and_still_sends_back(pool: PgPool) {
    resolves_listed_threads(pool, "changes_requested", "Review send-back 1 of").await;
}

#[sqlx::test(migrations = "./migrations")]
async fn at_the_limit_no_review_runs_and_one_notice_is_posted(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    seed_send_backs(&s.h, 2).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    sink.submit(entered("In Review", "d1"));
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        s.linear.comments(),
        vec!["Automatic review limit reached (2 send-backs). Comment `/review` on the PR to request another review.".to_string()],
        "one notice, even when the webhook is redelivered"
    );
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(316, "needs-human".to_string())]
    );
    assert!(s.h.group(&review_key()).await.is_none(), "no review set");
    assert!(review_prompts(&s.h).is_empty());
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert!(state.limit_notice_sent_at.is_some());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_manual_review_at_the_limit_runs_and_is_not_dispatched_to_the_author(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    seed_send_backs(&s.h, 2).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(InboundEvent::ReviewCommand {
        command: ReviewCommand {
            repo: REPO.into(),
            pr_number: 316,
            comment_id: Some(42),
            label: None,
            login: "lassemand".into(),
        },
        delivery_id: Some("gh-1".into()),
    });

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert!(review_prompts(&s.h)[0].contains("Trigger: manual"));
    assert_eq!(
        *s.github.reactions.lock().unwrap(),
        vec![(42, "eyes".to_string())]
    );
    let slugs: Vec<String> = s.h.fake.started.lock().unwrap().clone();
    assert_eq!(
        slugs,
        vec!["review-nex-1".to_string()],
        "nothing reached an author set"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_comment_router_path_and_the_bot_filter(pool: PgPool) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let router = conductor::http::router(conductor::http::AppState {
        sink: Arc::new(sink),
        shutting_down: Arc::clone(&s.h.shutting_down),
        intake: conductor::intake::Intake {
            github_webhook_secret: None,
            watched_github_users: vec!["lassemand".into(), "annette-review[bot]".into()],
            review_bot_login: Some("annette-review[bot]".into()),
            review_label: "review".into(),
        },
    });
    let post = |login: &str, body: &str, delivery: &str| {
        let payload = serde_json::json!({
            "action": "created",
            "issue": { "number": 316, "pull_request": { "url": "u" } },
            "comment": { "id": 7, "body": body, "user": { "login": login } },
            "repository": { "full_name": REPO }
        });
        Request::builder()
            .method("POST")
            .uri("/webhook/github")
            .header("X-GitHub-Event", "issue_comment")
            .header("X-GitHub-Delivery", delivery)
            .body(Body::from(payload.to_string()))
            .unwrap()
    };

    router
        .clone()
        .oneshot(post("annette-review[bot]", "Please fix this", "g1"))
        .await
        .unwrap();
    router
        .clone()
        .oneshot(post("stranger", "/review", "g2"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        s.h.registry.snapshot().await.unwrap().is_empty(),
        "nothing dispatched"
    );

    router
        .clone()
        .oneshot(post("lassemand", "/review", "g3"))
        .await
        .unwrap();
    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert_eq!(
        *s.h.fake.started.lock().unwrap(),
        vec!["review-nex-1".to_string()]
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn adding_the_review_label_queues_a_manual_review_and_removes_the_label(pool: PgPool) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let router = conductor::http::router(conductor::http::AppState {
        sink: Arc::new(sink),
        shutting_down: Arc::clone(&s.h.shutting_down),
        intake: conductor::intake::Intake {
            github_webhook_secret: None,
            watched_github_users: vec!["lassemand".into()],
            review_bot_login: Some("annette-review[bot]".into()),
            review_label: "review".into(),
        },
    });
    let post = |sender: &str, delivery: &str| {
        let payload = serde_json::json!({
            "action": "labeled",
            "number": 316,
            "label": { "name": "review" },
            "sender": { "login": sender },
            "repository": { "full_name": REPO }
        });
        Request::builder()
            .method("POST")
            .uri("/webhook/github")
            .header("X-GitHub-Event", "pull_request")
            .header("X-GitHub-Delivery", delivery)
            .body(Body::from(payload.to_string()))
            .unwrap()
    };

    router
        .clone()
        .oneshot(post("stranger", "p1"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        s.h.registry.snapshot().await.unwrap().is_empty(),
        "nothing queued"
    );
    assert!(
        s.github.removed.lock().unwrap().is_empty(),
        "a stranger's label is left alone"
    );

    router
        .clone()
        .oneshot(post("lassemand", "p2"))
        .await
        .unwrap();
    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert!(review_prompts(&s.h)[0].contains("Trigger: manual"));
    assert!(
        s.github.reactions.lock().unwrap().is_empty(),
        "no comment to react to"
    );
    assert!(wait_until(|| !s.github.removed.lock().unwrap().is_empty()).await);
    let removed = s.github.removed.lock().unwrap().clone();
    assert_eq!(
        removed
            .iter()
            .filter(|(_, label)| label == "review")
            .count(),
        1,
        "exactly one removal of the review label: {removed:?}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_second_label_while_a_review_runs_starts_nothing_but_is_removed(pool: PgPool) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake
        .set_turn(3000, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let router = conductor::http::router(conductor::http::AppState {
        sink: Arc::new(sink),
        shutting_down: Arc::clone(&s.h.shutting_down),
        intake: conductor::intake::Intake {
            github_webhook_secret: None,
            watched_github_users: vec!["lassemand".into()],
            review_bot_login: Some("annette-review[bot]".into()),
            review_label: "review".into(),
        },
    });
    let post = |delivery: &str| {
        let payload = serde_json::json!({
            "action": "labeled",
            "number": 316,
            "label": { "name": "Review" },
            "sender": { "login": "lassemand" },
            "repository": { "full_name": REPO }
        });
        Request::builder()
            .method("POST")
            .uri("/webhook/github")
            .header("X-GitHub-Event", "pull_request")
            .header("X-GitHub-Delivery", delivery)
            .body(Body::from(payload.to_string()))
            .unwrap()
    };

    router.clone().oneshot(post("p1")).await.unwrap();
    assert!(wait_until(|| s.github.removed.lock().unwrap().len() == 1).await);
    assert!(wait_until(|| !s.h.fake.started.lock().unwrap().is_empty()).await);
    router.clone().oneshot(post("p2")).await.unwrap();
    assert!(wait_until(|| s.github.removed.lock().unwrap().len() == 2).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *s.h.fake.started.lock().unwrap(),
        vec!["review-nex-1".to_string()],
        "only one review started"
    );
    assert_eq!(
        *s.github.removed.lock().unwrap(),
        vec![(316, "Review".to_string()), (316, "Review".to_string())]
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_missing_verdict_fails_the_review_without_a_send_back(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(
        s.linear.comments(),
        vec!["Automatic review failed: the reviewer wrote no verdict file. Comment `/review` on the PR to retry.".to_string()]
    );
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_that_runs_too_long_is_interrupted_and_failed(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(5_000, 0, None, false);
    h.config.review.timeout = Duration::from_millis(500);
    let s = setup(h);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert!(s
        .h
        .fake
        .interrupted
        .lock()
        .unwrap()
        .contains(&"review-nex-1".to_string()));
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 1);
    assert!(
        comments[0].starts_with("Automatic review failed: the review took longer"),
        "{}",
        comments[0]
    );
    assert_eq!(send_backs(&s.h).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn moving_the_issue_to_done_mid_review_interrupts_it(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(10_000, 0, None, false));
    s.h.fake
        .set_turn(10_000, Some(&verdict_cmd("changes_requested", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    sink.submit(entered("Done", "d2"));

    assert!(wait_for_closed(&s.h).await);
    assert!(s
        .h
        .fake
        .interrupted
        .lock()
        .unwrap()
        .contains(&"review-nex-1".to_string()));
    assert!(s.linear.comments().is_empty());
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_head_discards_the_verdict_and_queues_one_new_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    s.h.fake
        .set_turn(800, Some(&verdict_cmd("changes_requested", &s.sha)));
    std::fs::write(s.h.repo.join("NEW.md"), "new\n").unwrap();
    git(&s.h.repo, &["add", "NEW.md"]);
    git(&s.h.repo, &["commit", "-m", "new head"]);
    git(
        &s.h.repo,
        &["push", "origin", "HEAD:refs/heads/feature/NEX-1-thing"],
    );
    let new_sha = git(&s.h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    s.github.set_head(316, &new_sha);
    s.h.fake
        .set_turn(50, Some(&verdict_cmd("approve", &new_sha)));

    assert!(
        wait_until(|| review_prompts(&s.h).len() >= 2).await,
        "a second review"
    );
    assert!(review_prompts(&s.h)[1].contains(&format!("head_sha={new_sha}")));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(wait_for_closed(&s.h).await);
    assert!(
        s.linear.moved.lock().unwrap().is_empty(),
        "the stale verdict did nothing"
    );
    assert_eq!(send_backs(&s.h).await, 0);
    assert_eq!(review_prompts(&s.h).len(), 2, "exactly one new review");
    assert!(s.linear.comments()[0].starts_with("Review approved"));
}

#[sqlx::test(migrations = "./migrations")]
async fn two_triggers_for_one_issue_make_one_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(1_500, 0, None, false));
    s.h.fake
        .set_turn(1_500, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    sink.submit(entered("In Review", "d2"));
    sink.submit(InboundEvent::ReviewCommand {
        command: ReviewCommand {
            repo: REPO.into(),
            pr_number: 316,
            comment_id: Some(1),
            label: None,
            login: "lassemand".into(),
        },
        delivery_id: Some("g1".into()),
    });

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert_eq!(s.linear.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_has_its_own_slot_when_implementation_slots_are_full(pool: PgPool) {
    let s = setup(
        Harness::new(pool)
            .with_fake(3_000, 0, None, false)
            .with_max_sessions(1),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let author = GroupKey::Named("author".into());

    sink.submit(linear_event("NEX-2", "author", Some("t1")));
    assert!(
        s.h.wait_for_state(&author, PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    sink.submit(entered("In Review", "d1"));

    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await,
        "the review must start while the implementation slot is taken"
    );
    assert!(matches!(
        s.h.state_of(&author).await,
        Some(GroupState::Busy { .. })
    ));
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_with_no_open_pr_gets_a_comment_and_no_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.prs.lock().unwrap().get_mut(&316).unwrap().open = false;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0].contains("no open pull request"));
    assert!(s.h.group(&review_key()).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_send_back_whose_linear_writes_keep_failing_counts_as_failed(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake
        .set_turn(50, Some(&verdict_cmd("changes_requested", &s.sha)));
    s.linear.fail_writes.store(true, Ordering::SeqCst);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(send_backs(&s.h).await, 0, "no send-back counted");
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(state.last_verdict.as_deref(), Some("failed"));
}

#[sqlx::test(migrations = "./migrations")]
async fn an_automatic_trigger_for_an_issue_no_longer_in_review_starts_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_issue_state(&s.linear, "Done");
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(s.h.group(&review_key()).await.is_none(), "no review set");
    assert!(store::run(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert!(s.linear.comments().is_empty());
    assert!(s.linear.moved.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_verdict_for_an_issue_that_left_review_unseen_moves_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    s.h.fake
        .set_turn(800, Some(&verdict_cmd("changes_requested", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    set_issue_state(&s.linear, "Done");

    assert!(wait_for_closed(&s.h).await);
    assert!(
        s.linear.moved.lock().unwrap().is_empty(),
        "a Done issue must stay Done"
    );
    assert!(s.linear.comments().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(state.last_verdict.as_deref(), Some("discarded"));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_reused_review_checkout_is_moved_to_the_commit_under_review(pool: PgPool) {
    let h = Harness::new(pool);
    let launch = h.config.review_launch.clone().unwrap();
    let first = git(&h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let path = ensure_review_checkout(&h.repo, &launch, &h.worktrees, "review-nex-9", &first)
        .await
        .unwrap();
    std::fs::write(h.repo.join("NEXT.md"), "next\n").unwrap();
    git(&h.repo, &["add", "NEXT.md"]);
    git(&h.repo, &["commit", "-m", "next"]);
    git(&h.repo, &["push", "origin", "HEAD:refs/heads/feature/next"]);
    let second = git(&h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(first, second);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).trim(), first);

    let again = ensure_review_checkout(&h.repo, &launch, &h.worktrees, "review-nex-9", &second)
        .await
        .unwrap();

    assert_eq!(again, path);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).trim(), second);
    assert!(path.join("NEXT.md").exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_waiting_for_a_slot_is_not_failed_as_stuck(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let issue = ReviewIssue {
        id: "uuid-nex-2".into(),
        identifier: "NEX-2".into(),
        url: "https://linear.app/nexusboard/issue/NEX-2".into(),
        state_name: "In Review".into(),
        team_id: "team-1".into(),
        updated_at: None,
        trashed: false,
        attachment_urls: vec![format!("https://github.com/{REPO}/pull/316")],
        labels: vec![],
    };
    s.linear.issues.lock().unwrap().push(issue);

    sink.submit(entered("In Review", "d1"));
    sink.submit(InboundEvent::LinearIssueStateChanged {
        change: IssueStateChange {
            issue_id: "uuid-nex-2".into(),
            identifier: "NEX-2".into(),
            state_name: "In Review".into(),
            state_type: "started".into(),
            changed_at: None,
        },
        delivery_id: Some("d2".into()),
    });

    assert!(wait_until(|| s.linear.comments().len() >= 2).await);
    let comments = s.linear.comments();
    assert!(
        comments.iter().all(|c| !c.contains("did not start")),
        "{comments:?}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn attaching_to_a_queued_review_set_starts_the_review_agent_and_model(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    {
        let mut txn = s.h.registry.begin().await.unwrap();
        txn.session_for_dispatch(&review_key()).await.unwrap();
        store::set_worktree_ref(txn.conn(), "review-nex-1", &s.sha)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }

    let terminal = common::FakeTerminal::interactive();
    let (code, text) =
        s.h.sessions_on(
            SessionsCommand::Attach {
                group: "review-nex-1".into(),
                read_only: false,
                force: false,
            },
            &terminal,
        )
        .await;

    assert_eq!(code, 0, "{text}");
    let argv =
        s.h.fake
            .session_argv("review-nex-1")
            .expect("the review session was started");
    assert!(argv.contains(&"--agent=reviewer".to_string()), "{argv:?}");
    assert!(
        argv.windows(2).any(|w| w == ["--model", "opus"]),
        "{argv:?}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_move_leaves_the_send_back_counted_with_its_comment(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake
        .set_turn(50, Some(&verdict_cmd("changes_requested", &s.sha)));
    s.linear.fail_move.store(true, Ordering::SeqCst);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| s.linear.comments().len() >= 2).await);

    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 1, "the posted comment is counted");
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(state.last_verdict.as_deref(), Some("failed"));

    s.linear.fail_move.store(false, Ordering::SeqCst);
    sink.submit(entered("In Review", "d2"));
    assert!(wait_until(|| !s.linear.moved.lock().unwrap().is_empty()).await);
    assert!(wait_for_closed(&s.h).await);
    let comments = s.linear.comments();
    assert!(comments[0].starts_with("Review send-back 1 of 2"));
    assert!(
        comments
            .iter()
            .any(|c| c.starts_with("Review send-back 2 of 2")),
        "the second send-back must not repeat 1 of 2: {comments:?}"
    );
    assert_eq!(send_backs(&s.h).await, 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_never_closes_a_session_label_set_that_shares_its_name(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let named = GroupKey::Named("review-nex-1".into());
    {
        let mut txn = s.h.registry.begin().await.unwrap();
        txn.session_for_dispatch(&named).await.unwrap();
        txn.commit().await.unwrap();
    }
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    let group = s.h.group(&named).await.expect("the named set survives");
    assert_eq!(group.key, named);
    assert!(store::run(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert!(s.linear.comments()[0].contains("is not a review set"));
}

#[sqlx::test(migrations = "./migrations")]
async fn pull_requests_in_another_repository_are_commented_on_and_skipped(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    s.linear.issues.lock().unwrap()[0]
        .attachment_urls
        .insert(0, "https://github.com/other/repo/pull/5".into());
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| s.linear.comments().len() >= 2).await);
    let comments = s.linear.comments();
    assert!(
        comments
            .iter()
            .any(|c| c.contains("other/repo#5") && c.contains(REPO)),
        "{comments:?}"
    );
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_limit_notice_is_not_repeated_until_a_send_back_changes_the_count(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    seed_send_backs(&s.h, 2).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    sink.submit(entered("In Review", "d2"));
    sink.submit(entered("In Review", "d3"));
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        s.linear.comments().len(),
        1,
        "one notice per send-back count"
    );
    assert_eq!(s.github.added.lock().unwrap().len(), 1);

    store::reset(&s.h.pool, "NEX-1").await.unwrap();
    seed_send_backs(&s.h, 2).await;
    sink.submit(entered("In Review", "d4"));
    assert!(wait_until(|| s.linear.comments().len() == 2).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_run_keeps_the_pull_request_a_review_command_named(pool: PgPool) {
    let h = Harness::new(pool);
    let run = store::ReviewRun {
        issue_id: ISSUE_ID.into(),
        identifier: "NEX-1".into(),
        issue_url: "u".into(),
        group_slug: "review-nex-1".into(),
        trigger: Trigger::Manual,
        review_number: 1,
        prs: vec![],
        created_at: chrono::Utc::now(),
        cancelled_at: None,
        extra: Some((REPO.into(), 316)),
    };
    let mut conn = h.pool.acquire().await.unwrap();
    assert!(store::insert_run(&mut conn, &run).await.unwrap());
    drop(conn);

    let read = store::run(&h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(read.extra, Some((REPO.to_string(), 316)));
}

fn checks_done(delivery: &str, sha: &str) -> InboundEvent {
    InboundEvent::GithubChecksCompleted {
        repo: REPO.into(),
        head_sha: sha.into(),
        pr_numbers: vec![],
        delivery_id: Some(delivery.into()),
    }
}

async fn watch_of(h: &Harness) -> Option<store::CiWatch> {
    store::watch(&h.pool, ISSUE_ID).await.unwrap()
}

async fn assert_no_review(s: &Setup) {
    assert!(s.h.group(&review_key()).await.is_none(), "no review set");
    assert!(store::run(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert!(review_prompts(&s.h).is_empty());
    assert!(!s
        .h
        .fake
        .started
        .lock()
        .unwrap()
        .contains(&"review-nex-1".to_string()));
}

#[sqlx::test(migrations = "./migrations")]
async fn entering_review_with_ci_running_bounces_to_in_progress_and_watches(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    assert_eq!(
        s.linear.comments(),
        vec![format!(
            "CI not finished on {REPO} PR 316; moved back until it passes."
        )]
    );
    let watch = watch_of(&s.h).await.expect("watched");
    assert_eq!(watch.prs[0].head_sha, s.sha);
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn entering_review_with_no_checks_yet_counts_as_pending(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::NoChecks);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    assert!(watch_of(&s.h).await.is_some());
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn entering_review_with_failed_ci_goes_to_todo_without_a_send_back(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Failed);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*s.linear.moved.lock().unwrap(), vec![ISSUE_ID.to_string()]);
    assert!(s.linear.moves.lock().unwrap().is_empty());
    let comment = &s.linear.comments()[0];
    assert!(comment.contains("[build](https://github.com/lassemand/nexus/runs/1)"));
    assert_eq!(send_backs(&s.h).await, 0);
    assert!(watch_of(&s.h).await.is_none());
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn all_green_starts_the_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert!(s.linear.moves.lock().unwrap().is_empty());
    assert!(watch_of(&s.h).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_watched_issue_that_turns_green_is_promoted_and_reviewed_through_the_gate(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    s.github.set_ci(Ci::Green);
    sink.submit(checks_done("c1", &s.sha));

    assert!(
        wait_until(|| s.linear.moves.lock().unwrap().len() == 2).await,
        "promoted"
    );
    assert_eq!(
        *s.linear.moves.lock().unwrap(),
        vec!["In Progress", "In Review"]
    );
    assert!(watch_of(&s.h).await.is_none());
    sink.submit(entered("In Review", "d2"));
    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn two_in_review_events_while_ci_runs_move_and_comment_once(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));
    sink.submit(entered("In Review", "d2"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    assert_eq!(s.linear.comments().len(), 1);
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_github_error_is_not_green_and_the_issue_is_bounced_and_watched(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Error);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    assert!(watch_of(&s.h).await.is_some());
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_push_between_the_check_and_the_queueing_starts_no_review(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    *s.github.push_after_first_check.lock().unwrap() = Some((316, "f".repeat(40)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    let watch = watch_of(&s.h).await.expect("watched");
    assert_eq!(watch.prs[0].head_sha, "f".repeat(40));
    assert_no_review(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_head_on_a_watched_pull_request_resets_the_watch(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    let before = watch_of(&s.h).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.github.set_head(316, &"b".repeat(40));

    sink.submit(InboundEvent::GithubPrPushed {
        repo: REPO.into(),
        pr_number: 316,
        head_sha: "b".repeat(40),
        delivery_id: Some("p1".into()),
    });

    let mut after = before.clone();
    for _ in 0..500 {
        after = watch_of(&s.h).await.unwrap();
        if after.prs[0].head_sha != before.prs[0].head_sha {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(after.prs[0].head_sha, "b".repeat(40));
    assert!(after.created_at > before.created_at);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_watched_issue_that_is_done_drops_the_watch_and_moves_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    set_issue_state(&s.linear, "Done");
    sink.submit(InboundEvent::LinearIssueStateChanged {
        change: IssueStateChange {
            issue_id: ISSUE_ID.into(),
            identifier: "NEX-1".into(),
            state_name: "Done".into(),
            state_type: "completed".into(),
            changed_at: None,
        },
        delivery_id: Some("d2".into()),
    });
    s.github.set_ci(Ci::Green);

    let mut gone = false;
    for _ in 0..500 {
        if watch_of(&s.h).await.is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(gone, "watch dropped");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_moved_by_hand_while_watched_is_left_alone(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    set_issue_state(&s.linear, "Backlog");
    s.github.set_ci(Ci::Green);
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
    assert!(watch_of(&s.h).await.is_some(), "the watch stays");
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_catches_a_lost_webhook(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    s.github.set_ci(Ci::Green);

    assert!(
        wait_until(|| s.linear.moves.lock().unwrap().len() == 2).await,
        "promoted by the poll"
    );
    assert_eq!(s.linear.moves.lock().unwrap()[1], "In Review");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failure_on_a_watched_issue_sends_it_to_todo_and_stops_watching(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    s.github.set_ci(Ci::Failed);
    sink.submit(checks_done("c1", &s.sha));

    assert!(wait_until(|| !s.linear.moved.lock().unwrap().is_empty()).await);
    assert!(wait_until(|| s.linear.comments().len() == 2).await);
    assert!(watch_of(&s.h).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn the_watch_times_out_with_a_comment_and_the_issue_stays_in_progress(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.ci_max_wait = Duration::from_millis(400);
    let s = setup(h);
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| s.linear.comments().len() == 2).await);
    assert!(s.linear.comments()[1].contains("stops watching"));
    assert!(watch_of(&s.h).await.is_none());
    assert_eq!(*s.linear.moves.lock().unwrap(), vec!["In Progress"]);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_redelivered_checks_webhook_makes_no_second_move(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);

    s.github.set_ci(Ci::Green);
    sink.submit(checks_done("c1", &s.sha));
    sink.submit(checks_done("c1", &s.sha));
    assert!(wait_until(|| s.linear.moves.lock().unwrap().len() == 2).await);
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        *s.linear.moves.lock().unwrap(),
        vec!["In Progress", "In Review"]
    );
    assert_eq!(s.linear.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_manual_review_skips_the_gate_even_with_ci_red(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Failed);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(InboundEvent::ReviewCommand {
        command: ReviewCommand {
            repo: REPO.into(),
            pr_number: 316,
            comment_id: Some(42),
            label: None,
            login: "lassemand".into(),
        },
        delivery_id: Some("gh-1".into()),
    });

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert!(review_prompts(&s.h)[0].contains("Trigger: manual"));
    assert!(s.linear.moves.lock().unwrap().is_empty());
}

fn set_author(github: &FakeGithub, number: u64, login: &str) {
    github.prs.lock().unwrap().get_mut(&number).unwrap().author = login.into();
}

fn manual(login: &str, delivery: &str) -> InboundEvent {
    InboundEvent::ReviewCommand {
        command: ReviewCommand {
            repo: REPO.into(),
            pr_number: 316,
            comment_id: Some(9),
            label: None,
            login: login.into(),
        },
        delivery_id: Some(delivery.into()),
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pull_request_by_a_watched_user_is_reviewed(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "lassemand");
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pull_request_by_the_author_app_is_reviewed(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "nexus-mcp[bot]");
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_author_match_ignores_case(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "LassemAND");
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_outside_author_gets_no_review_and_no_side_effect_on_an_automatic_trigger(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "stranger");
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(
        s.linear.comments(),
        vec![format!(
            "Review not started: no pull request by an allowed author ({REPO} PR 316 by stranger)"
        )]
    );
    assert!(s.h.group(&review_key()).await.is_none());
    assert!(store::run(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert!(
        s.linear.moves.lock().unwrap().is_empty(),
        "the issue stays in review: no state move"
    );
    assert!(store::watch(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert_eq!(
        s.github.check_calls.load(Ordering::SeqCst),
        0,
        "the CI gate never ran"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn an_outside_author_gets_no_review_on_a_review_command_either(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "stranger");
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(manual("lassemand", "c1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0]
        .starts_with("Review not started: no pull request by an allowed author"));
    assert!(s.h.group(&review_key()).await.is_none());
    assert!(s.github.reactions.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_command_from_an_outsider_on_an_allowed_pr_still_reaches_the_trigger_check(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "lassemand");
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(manual("lassemand", "c1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn mixed_pull_requests_review_only_the_allowed_ones(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    {
        let mut prs = s.github.prs.lock().unwrap();
        let other = prs.get_mut(&300).unwrap();
        other.open = true;
        other.author = "stranger".into();
    }
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    let prompts = review_prompts(&s.h);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("number=316"));
    assert!(!prompts[0].contains("number=300"));
    assert!(s
        .linear
        .comments()
        .iter()
        .any(|c| c.contains(&format!("{REPO} PR 300 by stranger")) && c.contains("not allowed")));
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unknown_author_login_is_not_allowed(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    set_author(&s.github, 316, "");
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0].contains("by an unknown author"));
    assert!(s.h.group(&review_key()).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn an_identity_that_is_not_ready_starts_no_session_and_says_why(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let dir = h.state.join("unready-identity");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("not-ready"), "the reviewer key is not usable\n").unwrap();
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.identity_dir = dir;
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch);
    let s = setup(h);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert_eq!(
        s.linear.comments(),
        vec![
            "Review not started: the reviewer identity is not ready (the reviewer key is not usable)"
                .to_string()
        ]
    );
    assert!(s.h.group(&review_key()).await.is_none());
    assert!(store::run(&s.h.pool, ISSUE_ID).await.unwrap().is_none());
    assert!(s.linear.moves.lock().unwrap().is_empty());
    assert!(s.linear.moved.lock().unwrap().is_empty());
}

fn fake_app(dir: &std::path::Path, answer: &str) -> conductor::review::app::ReviewerApp {
    use std::os::unix::fs::PermissionsExt;
    let helper = dir.join("app-helper");
    std::fs::write(&helper, format!("#!/bin/sh\ncat <<'EOF'\n{answer}\nEOF\n")).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    conductor::review::app::ReviewerApp {
        helper,
        app_id: "1".into(),
        installation_id: "2".into(),
        key_path: dir.join("key.pem"),
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_token_with_contents_write_starts_no_session_and_says_the_identity_is_not_ready(
    pool: PgPool,
) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.app = Some(fake_app(
        &h.state,
        r#"{"token":"ghs_bad","permissions":{"contents":"write","pull_requests":"write"}}"#,
    ));
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch.clone());
    let s = setup(h);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    let comment = s.linear.comments()[0].clone();
    assert!(
        comment.starts_with("Review not started: the reviewer identity is not ready (")
            && comment.contains("contents: write"),
        "{comment}"
    );
    assert!(!comment.contains("ghs_bad"));
    assert!(s.h.group(&review_key()).await.is_none());
    assert!(!launch.identity_dir.join("token").exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_read_only_token_is_written_for_the_session_before_it_starts(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.app = Some(fake_app(
        &h.state,
        r#"{"token":"ghs_read","permissions":{"contents":"read","pull_requests":"write","issues":"read","metadata":"read"}}"#,
    ));
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch.clone());
    let s = setup(h);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    assert_eq!(
        std::fs::read_to_string(launch.identity_dir.join("token")).unwrap(),
        "ghs_read"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn no_review_identity_directory_at_all_also_starts_no_session(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review_launch = None;
    h.config.review.launch = None;
    let s = setup(h);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0]
        .starts_with("Review not started: the reviewer identity is not ready ("));
    assert!(s.h.group(&review_key()).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_checkout_is_made_through_the_switch_in_a_standalone_clone(pool: PgPool) {
    let h = Harness::new(pool);
    let launch = h.config.review_launch.clone().unwrap();
    let sha = git(&h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let path = ensure_review_checkout(&h.repo, &launch, &h.worktrees, "review-nex-9", &sha)
        .await
        .unwrap();

    assert_eq!(path, h.checkouts.join("review-nex-9"));
    assert!(
        path.join(".git").is_dir(),
        ".git is a directory, not a link back to the author's repository"
    );
    assert!(!path.join(".git/commondir").exists());
    let repo_git = std::fs::canonicalize(h.repo.join(".git")).unwrap();
    let clone_git = std::fs::canonicalize(path.join(".git")).unwrap();
    assert_ne!(repo_git, clone_git);
    assert!(
        !h.repo.join(".git/worktrees").exists(),
        "no worktree is registered in the author's repository"
    );
    assert!(
        !h.worktrees.join("review-nex-9").exists(),
        "the checkout is not in the author's worktrees"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn removal_goes_through_the_switch_and_still_handles_old_worktrees(pool: PgPool) {
    let h = Harness::new(pool);
    let launch = h.config.review_launch.clone().unwrap();
    let sha = git(&h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let path = ensure_review_checkout(&h.repo, &launch, &h.worktrees, "review-nex-9", &sha)
        .await
        .unwrap();
    remove_review_checkout(&h.repo, Some(&launch), &path)
        .await
        .unwrap();
    assert!(!path.exists());

    std::fs::create_dir_all(&h.worktrees).unwrap();
    let old = h.worktrees.join("review-nex-8");
    git(
        &h.repo,
        &["worktree", "add", "--detach", old.to_str().unwrap(), &sha],
    );
    remove_review_checkout(&h.repo, Some(&launch), &old)
        .await
        .unwrap();
    assert!(!old.exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn closing_a_review_removes_its_checkout_without_running_git_in_it(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_for_closed(&s.h).await);
    assert!(!s.h.checkouts.join("review-nex-1").exists());
}

async fn forged_verdict_fails_without_a_send_back(pool: PgPool, tamper: impl FnOnce(&Setup)) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    tamper(&s);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(wait_for_closed(&s.h).await);
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(
        comments[0].starts_with("Automatic review failed: the verdict was rejected:"),
        "{comments:?}"
    );
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert!(s.linear.moves.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
    let state = store::state(&s.h.pool, ISSUE_ID).await.unwrap().unwrap();
    assert_eq!(state.last_verdict.as_deref(), Some("failed"));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_verdict_naming_a_review_someone_else_posted_is_rejected(pool: PgPool) {
    forged_verdict_fails_without_a_send_back(pool, |s| {
        *s.github.review_author.lock().unwrap() = Some("nexus-mcp[bot]".into());
    })
    .await;
}

#[test]
fn a_verdict_that_is_a_link_or_too_large_is_never_read() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret.json");
    std::fs::write(
        &secret,
        r#"{"verdict":"approve","prs":[],"summary":"leaked"}"#,
    )
    .unwrap();
    let link = dir.path().join("verdict.json");
    std::os::unix::fs::symlink(&secret, &link).unwrap();
    let err = conductor::review::read_verdict(&link, &[], None).unwrap_err();
    assert!(err.contains("could not be read"), "{err}");

    let big = dir.path().join("big.json");
    std::fs::write(&big, vec![b' '; 300 * 1024]).unwrap();
    let err = conductor::review::read_verdict(&big, &[], None).unwrap_err();
    assert!(err.contains("could not be read"), "{err}");

    let ok = dir.path().join("ok.json");
    std::fs::write(&ok, r#"{"verdict":"approve","prs":[],"summary":"fine"}"#).unwrap();
    assert!(conductor::review::read_verdict(&ok, &[], None).is_ok());
}

const AGENT_SET: &str = "agent-set";
const BRANCH: &str = "feature/NEX-1-thing";

async fn own_branch(h: &Harness, key: &GroupKey) {
    let mut txn = h.registry.begin().await.expect("begin");
    txn.session_for_dispatch(key).await.expect("create the set");
    txn.commit().await.expect("commit");
    sqlx::query("UPDATE session_groups SET branches = ARRAY[$2] WHERE slug = $1")
        .bind(key.slug())
        .bind(BRANCH)
        .execute(&h.pool)
        .await
        .expect("record the branch");
}

fn agent_set() -> GroupKey {
    GroupKey::Named(AGENT_SET.into())
}

fn pr_checks_done(delivery: &str, sha: &str, numbers: &[u64]) -> InboundEvent {
    InboundEvent::GithubChecksCompleted {
        repo: REPO.into(),
        head_sha: sha.into(),
        pr_numbers: numbers.to_vec(),
        delivery_id: Some(delivery.into()),
    }
}

fn pr_ready_event(delivery: &str, sha: &str) -> InboundEvent {
    InboundEvent::GithubPrReady {
        repo: REPO.into(),
        pr_number: 316,
        head_sha: sha.into(),
        delivery_id: Some(delivery.into()),
    }
}

fn set_draft(github: &FakeGithub, draft: bool) {
    github.prs.lock().unwrap().get_mut(&316).unwrap().draft = draft;
}

async fn entered_state(
    s: &Setup,
    sink: &conductor::dispatcher::DispatchSink,
    state: &str,
    delivery: &str,
) {
    set_issue_state(&s.linear, state);
    sink.submit(entered(state, delivery));
    let pool = s.h.pool.clone();
    let want = state.to_string();
    let mut seen = false;
    for _ in 0..500 {
        if let Ok(Some((name, _))) = store::state_entered(&pool, ISSUE_ID).await {
            if name == want {
                seen = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen, "the state change was recorded");
    tokio::time::sleep(Duration::from_millis(30)).await;
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
}

async fn seed_state(s: &Setup, state: &str) {
    set_issue_state(&s.linear, state);
    store::record_state_entered(&s.h.pool, ISSUE_ID, state, chrono::Utc::now())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
}

fn agent_prompts(h: &Harness, event: &str) -> Vec<String> {
    h.fake
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(slug, text)| slug == AGENT_SET && text.contains(&format!("event=\"{event}\"")))
        .map(|(_, text)| text.clone())
        .collect()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

fn moves(s: &Setup) -> Vec<String> {
    s.linear.moves.lock().unwrap().clone()
}

async fn head_action(s: &Setup, sha: &str) -> Option<String> {
    store::head_action(&s.h.pool, REPO, 316, sha).await.unwrap()
}

/// Waits for the promotion's record, which follows its Linear move.
async fn wait_promoted(s: &Setup) -> bool {
    wait_until_async(|| async { head_action(s, &s.sha).await.as_deref() == Some("promoted") }).await
}

#[sqlx::test(migrations = "./migrations")]
async fn green_on_a_ready_pr_moves_the_issue_to_review_once_per_head(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert!(wait_promoted(&s).await);
    set_issue_state(&s.linear, "In Progress");
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    settle().await;
    assert_eq!(moves(&s), vec!["In Review"]);
    assert!(agent_prompts(&s.h, "pr_checks_passed").is_empty());
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn green_on_a_ready_pr_in_todo_is_promoted_when_it_turned_green_after_the_move(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "Todo", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn green_on_a_draft_wakes_the_set_once_and_moves_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    settle().await;

    let prompts = agent_prompts(&s.h, "pr_checks_passed");
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("\"issue\":\"NEX-1\""));
    assert!(prompts[0].contains(&s.sha));
    assert!(prompts[0].contains(BRANCH));
    assert!(moves(&s).is_empty());
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("woken_passed")
    );
}

async fn red_case(pool: PgPool, draft: bool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, draft);
    s.github.set_ci(Ci::Failed);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| !agent_prompts(&s.h, "pr_checks_failed").is_empty()).await);
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;

    let prompts = agent_prompts(&s.h, "pr_checks_failed");
    assert_eq!(prompts.len(), 1, "draft={draft}");
    assert!(prompts[0].contains("\"name\":\"build\""));
    assert!(prompts[0].contains("https://github.com/lassemand/nexus/runs/1"));
    assert!(moves(&s).is_empty());
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(s.linear.issues.lock().unwrap()[0].state_name, "In Progress");
}

#[sqlx::test(migrations = "./migrations")]
async fn red_on_a_ready_pr_wakes_the_set_once_with_the_failed_runs(pool: PgPool) {
    red_case(pool, false).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn red_on_a_draft_wakes_the_set_once_with_the_failed_runs(pool: PgPool) {
    red_case(pool, true).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_draft_woken_for_green_is_promoted_at_once_when_it_becomes_ready(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);

    set_draft(&s.github, false);
    sink.submit(pr_ready_event("r1", &s.sha));

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    sink.submit(pr_ready_event("r2", &s.sha));
    settle().await;
    assert_eq!(moves(&s), vec!["In Review"]);
    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn ready_for_review_on_a_pending_head_promotes_when_ci_turns_green(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Pending);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;
    assert!(moves(&s).is_empty());
    assert_eq!(head_action(&s, &s.sha).await, None);

    s.github.set_ci(Ci::Green);
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_head_a_review_sent_back_is_never_promoted_again_but_a_new_head_is(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    store::add_sent_back_heads(&s.h.pool, ISSUE_ID, "NEX-1", std::slice::from_ref(&s.sha))
        .await
        .unwrap();
    entered_state(&s, &sink, "Todo", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;
    assert!(moves(&s).is_empty());
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("not_promotable")
    );

    entered_state(&s, &sink, "In Progress", "e2").await;
    s.github.set_head(316, "newhead");
    sink.submit(pr_checks_done("c2", "newhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("not_promotable")
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_moved_to_todo_by_hand_on_a_green_pr_stays_until_a_new_head_turns_green(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    tokio::time::sleep(Duration::from_millis(30)).await;
    set_issue_state(&s.linear, "Todo");
    sink.submit(entered("Todo", "e1"));
    assert!(
        wait_until_async(|| async {
            store::state_entered(&s.h.pool, ISSUE_ID)
                .await
                .unwrap()
                .is_some()
        })
        .await
    );

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;
    assert!(moves(&s).is_empty());

    s.github.set_head(316, "newhead");
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    sink.submit(pr_checks_done("c2", "newhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

async fn wait_until_async<F, Fut>(mut done: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..500 {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[sqlx::test(migrations = "./migrations")]
async fn at_deploy_nothing_that_completed_before_the_issue_entered_its_state_is_promoted(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let now = chrono::Utc::now();
    {
        let mut issues = s.linear.issues.lock().unwrap();
        issues[0].state_name = "In Progress".into();
        issues[0].updated_at = Some(now - chrono::Duration::minutes(5));
    }
    *s.github.completed_at.lock().unwrap() = Some(now - chrono::Duration::hours(1));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    settle().await;
    assert!(moves(&s).is_empty());
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("not_promotable")
    );

    s.github.set_head(316, "newhead");
    *s.github.completed_at.lock().unwrap() = Some(now);
    sink.submit(pr_checks_done("c2", "newhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_stale_head_is_ignored_and_the_new_head_gets_its_own_result(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    s.github.set_head(316, "newhead");

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    settle().await;
    assert!(moves(&s).is_empty());
    assert_eq!(head_action(&s, &s.sha).await, None);

    sink.submit(pr_checks_done("c2", "newhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_restart_between_completion_and_action_repeats_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);

    let (_d2, sink2) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink2.submit(pr_checks_done("c9", &s.sha, &[316]));
    settle().await;

    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
    assert!(moves(&s).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_in_the_ci_watch_is_left_to_the_gate(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    store::upsert_watch(
        &s.h.pool,
        &store::CiWatch {
            issue_id: ISSUE_ID.into(),
            identifier: "NEX-1".into(),
            prs: vec![conductor::review::PrUnderReview {
                repo: REPO.into(),
                number: 316,
                url: String::new(),
                head_sha: "elsewhere".into(),
                head_ref: BRANCH.into(),
            }],
            created_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    settle().await;

    assert!(
        wait_until(|| moves(&s) == vec!["In Review"]).await,
        "the gate promotes"
    );
    settle().await;
    assert_eq!(moves(&s), vec!["In Review"], "one move, made by the gate");
    assert!(agent_prompts(&s.h, "pr_checks_passed").is_empty());
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());
    assert_ne!(head_action(&s, &s.sha).await.as_deref(), Some("promoted"));
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_done_or_canceled_or_in_review_before_its_checks_completed_is_ignored(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    for (i, state) in ["In Review", "Done", "Canceled"].into_iter().enumerate() {
        set_issue_state(&s.linear, state);
        let sha = format!("head{i}");
        s.github.set_head(316, &sha);
        sink.submit(pr_checks_done(&format!("c{i}"), &sha, &[316]));
    }
    settle().await;

    assert!(moves(&s).is_empty());
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pr_no_set_owns_and_the_sets_that_may_not_own_one_get_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Failed);
    own_branch(&s.h, &review_key()).await;
    own_branch(&s.h, &GroupKey::Named("gh-lassemand-nexus-pr-316".into())).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    settle().await;

    assert!(moves(&s).is_empty());
    let delivered = s.h.fake.delivered.lock().unwrap().clone();
    assert!(
        delivered.iter().all(|(_, t)| !t.contains("pr_checks_")),
        "no checks result was queued: {delivered:?}"
    );
    assert_eq!(head_action(&s, &s.sha).await, None);
    assert_eq!(
        unowned_row(&s).await,
        Some((s.sha.clone(), None)),
        "the unowned head is noted, not skipped"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_closed_or_merged_pr_is_ignored(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[300]));
    settle().await;

    assert!(moves(&s).is_empty());
    assert_eq!(
        store::head_action(&s.h.pool, REPO, 300, &s.sha)
            .await
            .unwrap(),
        None
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn unfinished_checks_and_unreadable_github_do_nothing_and_record_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    for (i, ci) in [Ci::Pending, Ci::NoChecks, Ci::Error]
        .into_iter()
        .enumerate()
    {
        s.github.set_ci(ci);
        sink.submit(pr_checks_done(&format!("c{i}"), &s.sha, &[316]));
    }
    settle().await;

    assert!(moves(&s).is_empty());
    assert_eq!(head_action(&s, &s.sha).await, None);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_acts_on_a_finished_head_when_the_webhook_was_lost(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    settle().await;
    assert_eq!(moves(&s), vec!["In Review"]);
    assert_eq!(head_action(&s, &s.sha).await.as_deref(), Some("promoted"));
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_wakes_the_set_once_for_a_draft_with_red_checks(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    settle().await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_promotes_a_woken_draft_that_became_ready_without_an_event(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);
    assert!(moves(&s).is_empty());

    set_draft(&s.github, false);

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    settle().await;
    assert_eq!(moves(&s), vec!["In Review"]);
    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_promotes_a_ready_head_whose_red_run_was_rerun_to_green(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);

    s.github.set_ci(Ci::Green);
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_woken_draft_made_ready_on_a_sent_back_head_stops_the_poll_rereading_it(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Progress").await;
    store::add_sent_back_heads(&s.h.pool, ISSUE_ID, "NEX-1", std::slice::from_ref(&s.sha))
        .await
        .unwrap();
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);

    set_draft(&s.github, false);

    let sha = s.sha.clone();
    assert!(
        wait_until_async(|| async {
            store::head_action(&s.h.pool, REPO, 316, &sha)
                .await
                .unwrap()
                .as_deref()
                == Some("not_promotable")
        })
        .await
    );
    assert!(moves(&s).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_woken_ready_head_whose_issue_is_then_in_review_is_left_alone_for_good(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);

    set_draft(&s.github, false);
    set_issue_state(&s.linear, "In Review");

    let sha = s.sha.clone();
    assert!(
        wait_until_async(|| async {
            store::head_action(&s.h.pool, REPO, 316, &sha)
                .await
                .unwrap()
                .as_deref()
                == Some("not_promotable")
        })
        .await
    );
    assert!(moves(&s).is_empty());
}

async fn wait_for_action(s: &Setup, action: &str) -> bool {
    wait_until_async(|| async { head_action(s, &s.sha).await.as_deref() == Some(action) }).await
}

async fn new_red_head_in_review(pool: PgPool, draft: bool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, draft);
    s.github.set_ci(Ci::Failed);
    seed_send_backs(&s.h, 1).await;
    seed_state(&s, "In Review").await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    settle().await;

    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
    assert_eq!(moves(&s), vec!["In Progress"]);
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].starts_with(&format!(
        "CI failed on {REPO} PR 316 at {}; moved back to In Progress until it passes.",
        &s.sha[..7]
    )));
    assert!(comments[0].contains("[build](https://github.com/lassemand/nexus/runs/1)"));
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("woken_failed")
    );
    assert_eq!(send_backs(&s.h).await, 1);
    assert!(s.linear.moved.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_red_ready_head_in_review_wakes_the_set_and_moves_to_in_progress(pool: PgPool) {
    new_red_head_in_review(pool, false).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_red_draft_head_in_review_wakes_the_set_and_moves_to_in_progress(pool: PgPool) {
    new_red_head_in_review(pool, true).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_green_draft_head_in_review_wakes_the_set_once_and_moves_nothing(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Review").await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    settle().await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);

    set_draft(&s.github, false);
    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;
    set_draft(&s.github, true);
    sink.submit(pr_checks_done("c3", &s.sha, &[316]));
    settle().await;

    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
    assert!(moves(&s).is_empty());
    assert!(s.linear.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_green_ready_head_in_review_is_ignored_until_a_late_check_turns_it_red(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    seed_state(&s, "In Review").await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_for_action(&s, "ignored").await);
    settle().await;
    assert!(moves(&s).is_empty());
    assert!(agent_prompts(&s.h, "pr_checks_passed").is_empty());
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());

    s.github.set_ci(Ci::Failed);
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    assert_eq!(moves(&s), vec!["In Progress"]);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_wakes_the_set_for_a_draft_head_recorded_ignored_before_this_shipped(
    pool: PgPool,
) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Review").await;
    assert!(
        store::claim_head(&s.h.pool, REPO, 316, &s.sha, "ignored", chrono::Utc::now())
            .await
            .unwrap()
    );
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);
    settle().await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("woken_passed")
    );
    assert!(moves(&s).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_head_that_finished_before_the_issue_entered_review_wakes_nobody(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    set_draft(&s.github, true);
    seed_state(&s, "In Review").await;
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now() - chrono::Duration::hours(1));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_for_action(&s, "ignored").await);
    settle().await;

    assert!(agent_prompts(&s.h, "pr_checks_passed").is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_fixed_head_after_the_red_move_is_promoted_and_reviewed(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Review").await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Progress"]).await);

    entered_state(&s, &sink, "In Progress", "e1").await;
    s.github.set_head(316, "fixedhead");
    s.github.set_ci(Ci::Green);
    sink.submit(pr_checks_done("c2", "fixedhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Progress", "In Review"]).await);

    s.github.set_head(316, &s.sha);
    sink.submit(entered("In Review", "e2"));
    assert!(wait_until(|| !review_prompts(&s.h).is_empty()).await);
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_linear_error_on_the_red_move_queues_nothing_and_the_poll_succeeds_once(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Review").await;
    s.linear.fail_writes.store(true, Ordering::SeqCst);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| s.linear.issue_reads.load(Ordering::SeqCst) > 0).await);
    settle().await;
    assert_eq!(head_action(&s, &s.sha).await, None);
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());
    assert!(moves(&s).is_empty());

    s.linear.fail_writes.store(false, Ordering::SeqCst);
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    settle().await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
    assert_eq!(moves(&s), vec!["In Progress"]);
    assert_eq!(s.linear.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_running_when_the_head_goes_red_is_discarded_and_answered(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    s.h.fake.set_turn(
        800,
        Some(&verdict_counts_cmd(
            "changes_requested",
            &s.sha,
            Some(77),
            1,
            0,
        )),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );

    s.github.set_ci(Ci::Failed);
    s.github.set_head(316, "redhead");
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    sink.submit(pr_checks_done("c1", "redhead", &[316]));

    assert!(wait_until(|| moves(&s) == vec!["In Progress"]).await);
    assert!(wait_until(|| feedback_for_agent(&s.h).len() == 1).await);
    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_for_agent(&s.h)[0].contains("\"discarded\":true"));
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
    assert_eq!(moves(&s), vec!["In Progress"]);
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
    assert_eq!(review_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_cancelled_by_the_red_move_still_reaches_the_author(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(60_000, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    s.h.fake.set_turn(50, None);
    let checkout = s.h.group(&review_key()).await.unwrap().worktree;
    let written = std::process::Command::new("sh")
        .arg("-c")
        .arg(verdict_counts_cmd(
            "changes_requested",
            &s.sha,
            Some(77),
            1,
            0,
        ))
        .current_dir(&checkout)
        .status()
        .unwrap();
    assert!(written.success());

    s.github.set_ci(Ci::Failed);
    s.github.set_head(316, "redhead");
    *s.github.completed_at.lock().unwrap() = Some(chrono::Utc::now());
    sink.submit(pr_checks_done("c1", "redhead", &[316]));
    assert!(wait_until(|| moves(&s) == vec!["In Progress"]).await);
    sink.submit(entered("In Progress", "d2"));

    assert!(wait_until(|| feedback_for_agent(&s.h).len() == 1).await);
    assert!(wait_for_closed(&s.h).await);
    settle().await;
    let feedback = feedback_for_agent(&s.h);
    assert_eq!(feedback.len(), 1);
    assert!(feedback[0].contains("\"discarded\":true"));
    assert!(
        feedback[0].contains("the issue left review"),
        "{}",
        feedback[0]
    );
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
    assert_eq!(moves(&s), vec!["In Progress"]);
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_ignored_head_whose_wake_up_fails_after_the_red_move_is_woken_by_the_poll(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Review").await;
    assert!(
        store::claim_head(&s.h.pool, REPO, 316, &s.sha, "ignored", chrono::Utc::now())
            .await
            .unwrap()
    );
    sqlx::query(
        "CREATE FUNCTION refuse_action() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$",
    )
    .execute(&s.h.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_action BEFORE INSERT OR UPDATE ON pr_checks_actions \
         FOR EACH ROW EXECUTE FUNCTION refuse_action()",
    )
    .execute(&s.h.pool)
    .await
    .unwrap();
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| moves(&s) == vec!["In Progress"]).await);
    settle().await;
    assert!(agent_prompts(&s.h, "pr_checks_failed").is_empty());

    sqlx::query("DROP TRIGGER refuse_action ON pr_checks_actions")
        .execute(&s.h.pool)
        .await
        .unwrap();
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    settle().await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_failed").len(), 1);
    assert_eq!(moves(&s), vec!["In Progress"]);
    assert_eq!(
        head_action(&s, &s.sha).await.as_deref(),
        Some("woken_failed")
    );
}

/// Creates `key` with only its worktree's own branch recorded, as a set looks
/// whose agent pushed the pull request's branch as `HEAD:<branch>`.
async fn set_without_the_branch(h: &Harness, key: &GroupKey) {
    let mut txn = h.registry.begin().await.expect("begin");
    txn.session_for_dispatch(key).await.expect("create the set");
    txn.record_branch(key, &format!("agent/{}", key.slug()))
        .await
        .expect("record the worktree branch");
    txn.commit().await.expect("commit");
}

async fn branches_of(h: &Harness, key: &GroupKey) -> Vec<String> {
    h.registry
        .group_by_slug(&key.slug())
        .await
        .unwrap()
        .expect("the set exists")
        .branches
        .into_iter()
        .collect()
}

async fn unowned_row(s: &Setup) -> Option<(String, Option<chrono::DateTime<chrono::Utc>>)> {
    sqlx::query_as("SELECT last_head_sha, commented_at FROM pr_unowned WHERE pr_number = 316")
        .fetch_optional(&s.h.pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn a_branch_the_set_never_checked_out_is_promoted_through_its_issue_and_recorded(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let set = GroupKey::Issue("NEX-1".into());
    set_without_the_branch(&s.h, &set).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert!(wait_promoted(&s).await);
    assert!(branches_of(&s.h, &set).await.contains(&BRANCH.to_string()));
    assert_eq!(unowned_row(&s).await, None);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_finds_a_session_label_set_through_the_attached_issue(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    s.github.prs.lock().unwrap().get_mut(&316).unwrap().head_ref = "fix-the-thing".into();
    s.linear.issues.lock().unwrap()[0].labels = vec!["Bug".into(), "session:agent-set".into()];
    s.linear.attached.lock().unwrap().insert(
        format!("https://github.com/{REPO}/pull/316"),
        "NEX-1".into(),
    );
    set_without_the_branch(&s.h, &agent_set()).await;
    seed_state(&s, "In Progress").await;
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert!(branches_of(&s.h, &agent_set())
        .await
        .contains(&"fix-the-thing".to_string()));
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_lookup_that_fails_on_linear_is_retried_by_the_poll(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    let set = GroupKey::Issue("NEX-1".into());
    set_without_the_branch(&s.h, &set).await;
    seed_state(&s, "In Progress").await;
    s.linear.fail_reads.store(true, Ordering::SeqCst);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    settle().await;
    assert!(moves(&s).is_empty());
    assert_eq!(head_action(&s, &s.sha).await, None);
    assert_eq!(
        unowned_row(&s).await,
        None,
        "a Linear error is not no_owner"
    );

    s.linear.fail_reads.store(false, Ordering::SeqCst);
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unowned_pr_is_noted_per_head_and_commented_on_once_after_half_an_hour(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    let comments = |s: &Setup| {
        s.linear
            .comments()
            .into_iter()
            .filter(|c| c.contains("no conductor set owns it"))
            .count()
    };

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until_async(|| async { unowned_row(&s).await.is_some() }).await);
    settle().await;
    assert_eq!(unowned_row(&s).await, Some((s.sha.clone(), None)));
    assert_eq!(comments(&s), 0, "no comment before 30 minutes");
    assert!(moves(&s).is_empty());
    assert_eq!(head_action(&s, &s.sha).await, None);

    sqlx::query(
        "UPDATE pr_unowned SET first_seen_at = now() - interval '31 minutes', \
         issue_checked_at = now() - interval '11 minutes'",
    )
    .execute(&s.h.pool)
    .await
    .unwrap();
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    assert!(wait_until(|| comments(&s) == 1).await);

    let new_head = "b".repeat(40);
    s.github.set_head(316, &new_head);
    sink.submit(pr_checks_done("c3", &new_head, &[316]));
    assert!(
        wait_until_async(|| async {
            unowned_row(&s).await.map(|(h, _)| h) == Some(new_head.clone())
        })
        .await
    );
    settle().await;
    assert_eq!(
        comments(&s),
        1,
        "one comment per pull request, not per head"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unowned_head_is_looked_up_on_linear_again_only_after_ten_minutes(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    entered_state(&s, &sink, "In Progress", "e1").await;
    let reads = |s: &Setup| s.linear.issue_reads.load(Ordering::SeqCst);

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until_async(|| async { unowned_row(&s).await.is_some() }).await);
    settle().await;
    let after_first = reads(&s);

    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    settle().await;
    assert_eq!(reads(&s), after_first, "no Linear read within ten minutes");

    sqlx::query("UPDATE pr_unowned SET issue_checked_at = now() - interval '11 minutes'")
        .execute(&s.h.pool)
        .await
        .unwrap();
    sink.submit(pr_checks_done("c3", &s.sha, &[316]));
    assert!(wait_until(|| reads(&s) > after_first).await);

    own_branch(&s.h, &GroupKey::Issue("NEX-1".into())).await;
    sink.submit(pr_checks_done("c4", &s.sha, &[316]));
    assert!(
        wait_until(|| moves(&s) == vec!["In Review"]).await,
        "a branch recorded meanwhile is found at once"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn note_unowned_reports_each_head_once(pool: PgPool) {
    let now = chrono::Utc::now();
    let first = store::note_unowned(&pool, REPO, 7, "AAA", now)
        .await
        .unwrap();
    assert!(first.new_head);
    assert_eq!(first.commented_at, None);
    let again = store::note_unowned(&pool, REPO, 7, "aaa", now)
        .await
        .unwrap();
    assert!(!again.new_head);
    let next = store::note_unowned(&pool, REPO, 7, "bbb", now + chrono::Duration::minutes(5))
        .await
        .unwrap();
    assert!(next.new_head);
    assert_eq!(
        next.first_seen_at.timestamp_micros(),
        first.first_seen_at.timestamp_micros(),
        "the spell starts at the first head"
    );

    assert!(
        !store::claim_unowned_comment(&pool, REPO, 7, now - chrono::Duration::minutes(1), now)
            .await
            .unwrap(),
        "too early"
    );
    assert!(store::claim_unowned_comment(&pool, REPO, 7, now, now)
        .await
        .unwrap());
    assert!(!store::claim_unowned_comment(&pool, REPO, 7, now, now)
        .await
        .unwrap());
    store::clear_unowned(&pool, REPO, 7).await.unwrap();
    assert!(
        store::note_unowned(&pool, REPO, 7, "bbb", now)
            .await
            .unwrap()
            .commented_at
            .is_some(),
        "a commented pull request keeps its row"
    );
}

fn verdict_counts_cmd(
    verdict: &str,
    sha: &str,
    review: Option<u64>,
    blocking: u32,
    non_blocking: u32,
) -> String {
    let id = review
        .map(|r| format!("\"review_id\":{r},"))
        .unwrap_or_default();
    format!(
        "mkdir -p .review && printf '%s' '{{\"verdict\":\"{verdict}\",\"prs\":[{{\"number\":316,\"head_sha\":\"{sha}\",{id}\"blocking\":{blocking},\"non_blocking\":{non_blocking}}}],\"summary\":\"Looked.\"}}' > .review/verdict.json"
    )
}

fn feedback_prompts(h: &Harness) -> Vec<(String, String)> {
    h.fake
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, text)| text.contains("event=\"review_feedback\""))
        .cloned()
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn an_approval_with_non_blocking_findings_reaches_the_author_once(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.h.fake.set_turn(
        50,
        Some(&verdict_counts_cmd("approve", &s.sha, Some(77), 0, 2)),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| feedback_for_agent(&s.h).len() == 1).await);
    assert!(wait_for_closed(&s.h).await);
    settle().await;
    let prompts = feedback_for_agent(&s.h);
    assert_eq!(prompts.len(), 1);
    let p = &prompts[0];
    assert!(p.contains("\"review_id\":77"), "{p}");
    assert!(p.contains("pull/316#pullrequestreview-77"));
    assert!(p.contains("\"non_blocking\":2"));
    assert!(p.contains("\"verdict\":\"approve\""));
    assert!(p.contains("\"issue\":\"NEX-1\""));
    assert!(p.contains("\"discarded\":false"));
    assert!(p.contains("When Annette approves with comments"));
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert!(moves(&s).is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
}

fn feedback_for_agent(h: &Harness) -> Vec<String> {
    feedback_prompts(h)
        .into_iter()
        .filter(|(slug, _)| slug == AGENT_SET)
        .map(|(_, t)| t)
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn an_approval_without_non_blocking_findings_sends_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.h.fake.set_turn(
        50,
        Some(&verdict_counts_cmd("approve", &s.sha, Some(77), 0, 0)),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_send_back_sends_no_review_feedback(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.h.fake.set_turn(
        50,
        Some(&verdict_counts_cmd(
            "changes_requested",
            &s.sha,
            Some(77),
            1,
            3,
        )),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.linear.moved.lock().unwrap().is_empty()).await);
    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
    assert_eq!(send_backs(&s.h).await, 1);
}

async fn discard_while_running(
    s: &Setup,
    cmd: &str,
) -> (
    Arc<conductor::dispatcher::Dispatcher>,
    conductor::dispatcher::DispatchSink,
) {
    s.h.fake.set_turn(800, Some(cmd));
    let (d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    set_issue_state(&s.linear, "Done");
    (d, sink)
}

#[sqlx::test(migrations = "./migrations")]
async fn a_discarded_verdict_with_a_posted_review_reaches_the_author_and_moves_nothing(
    pool: PgPool,
) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let _keep = discard_while_running(
        &s,
        &verdict_counts_cmd("changes_requested", &s.sha, Some(77), 1, 0),
    )
    .await;

    assert!(wait_until(|| feedback_for_agent(&s.h).len() == 1).await);
    assert!(wait_for_closed(&s.h).await);
    settle().await;
    let prompts = feedback_for_agent(&s.h);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("\"discarded\":true"), "{}", prompts[0]);
    assert!(prompts[0].contains("the issue is now Done"));
    assert!(prompts[0].contains("\"verdict\":\"changes_requested\""));
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert!(moves(&s).is_empty());
    assert!(s.linear.comments().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_discarded_verdict_without_a_posted_review_sends_nothing(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    let _keep = discard_while_running(
        &s,
        &verdict_counts_cmd("changes_requested", &s.sha, None, 1, 0),
    )
    .await;

    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_already_sent_is_not_sent_again(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    assert!(
        store::claim_feedback(&s.h.pool, REPO, 316, 77, chrono::Utc::now())
            .await
            .unwrap()
    );
    assert!(
        !store::claim_feedback(&s.h.pool, REPO, 316, 77, chrono::Utc::now())
            .await
            .unwrap()
    );
    s.h.fake.set_turn(
        50,
        Some(&verdict_counts_cmd("approve", &s.sha, Some(77), 0, 2)),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_closed_pull_request_gets_no_review_feedback(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(800, 0, None, false));
    own_branch(&s.h, &agent_set()).await;
    s.h.fake.set_turn(
        800,
        Some(&verdict_counts_cmd("approve", &s.sha, Some(77), 0, 2)),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    assert!(
        s.h.wait_for_state(&review_key(), PATIENCE, |st| matches!(
            st,
            GroupState::Busy { .. }
        ))
        .await
    );
    s.github.prs.lock().unwrap().get_mut(&316).unwrap().open = false;

    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pull_request_no_set_owns_gets_no_feedback_and_no_set(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(
        50,
        Some(&verdict_counts_cmd("approve", &s.sha, Some(77), 0, 2)),
    );
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(entered("In Review", "d1"));

    assert!(wait_for_closed(&s.h).await);
    settle().await;
    assert!(feedback_prompts(&s.h).is_empty());
    let groups = s.h.registry.snapshot().await.unwrap();
    assert!(
        groups.iter().all(|g| !g.key.slug().starts_with("gh-")),
        "{:?}",
        groups.iter().map(|g| g.key.slug()).collect::<Vec<_>>()
    );
}

fn reviewer_labels(
    ready: bool,
) -> (
    conductor::review::ReviewerLabels,
    Arc<FakeGithub>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    if ready {
        std::fs::write(dir.path().join("ready"), "").unwrap();
    }
    let github = Arc::new(FakeGithub::default());
    let labels = conductor::review::ReviewerLabels {
        github: github.clone(),
        launch: conductor::dispatcher::ReviewLaunch {
            app: None,
            launcher: "unused".into(),
            identity_dir: dir.path().to_path_buf(),
            switch: "unused".into(),
            checkout_root: dir.path().join("checkouts"),
            reviewer_uid: 1001,
        },
    };
    (labels, github, dir)
}

#[sqlx::test(migrations = "./migrations")]
async fn the_needs_human_labels_are_changed_as_the_reviewer(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (labels, annette, _dir) = reviewer_labels(true);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) =
        s.h.start_with_reviewer_labels(s.linear.clone(), s.github.clone(), Some(labels));

    sink.submit(entered("In Review", "d1"));
    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| !annette.removed.lock().unwrap().is_empty()).await);
    assert_eq!(
        *annette.removed.lock().unwrap(),
        vec![(316, "needs-human".to_string())]
    );
    assert!(s.github.removed.lock().unwrap().is_empty());

    seed_send_backs(&s.h, 2).await;
    sink.submit(entered("In Review", "d2"));
    assert!(wait_until(|| !annette.added.lock().unwrap().is_empty()).await);
    assert_eq!(
        *annette.added.lock().unwrap(),
        vec![(316, "needs-human".to_string())]
    );
    assert!(s.github.added.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn the_review_label_is_removed_as_the_reviewer(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (labels, annette, _dir) = reviewer_labels(true);
    let (_d, sink) =
        s.h.start_with_reviewer_labels(s.linear.clone(), s.github.clone(), Some(labels));

    sink.submit(InboundEvent::ReviewCommand {
        command: ReviewCommand {
            repo: REPO.into(),
            pr_number: 316,
            comment_id: None,
            label: Some("review".into()),
            login: "lassemand".into(),
        },
        delivery_id: Some("l1".into()),
    });

    assert!(wait_until(|| !annette.removed.lock().unwrap().is_empty()).await);
    assert_eq!(
        *annette.removed.lock().unwrap(),
        vec![(316, "review".to_string())]
    );
    assert!(s.github.removed.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn labels_fall_back_to_the_author_app_while_the_identity_is_not_ready(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (labels, annette, _dir) = reviewer_labels(false);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, sink) =
        s.h.start_with_reviewer_labels(s.linear.clone(), s.github.clone(), Some(labels));

    sink.submit(entered("In Review", "d1"));

    assert!(wait_until(|| !s.github.removed.lock().unwrap().is_empty()).await);
    assert_eq!(
        *s.github.removed.lock().unwrap(),
        vec![(316, "needs-human".to_string())]
    );
    assert!(annette.removed.lock().unwrap().is_empty());
}

/// The architect's side of GitHub and Linear for pull request #316, with a
/// session that must not start: only the queue is under test here.
struct ArchitectFakes {
    commented: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ArchitectGithub for ArchitectFakes {
    async fn pull(&self, _: &str, _: u64) -> Result<PullDetail, GithubApiError> {
        Err(GithubApiError::Status(404))
    }
    async fn commits(&self, _: &str, _: u64) -> Result<Vec<CommitInfo>, GithubApiError> {
        Ok(vec![])
    }
    async fn files(&self, _: &str, _: u64) -> Result<Vec<ChangedFile>, GithubApiError> {
        Ok(vec![])
    }
    async fn checks(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        Ok(vec![])
    }
    async fn job_steps(&self, _: &str, _: u64) -> Result<Vec<Step>, GithubApiError> {
        Ok(vec![])
    }
    async fn runs(
        &self,
        _: &str,
        _: &str,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<WorkflowRun>, GithubApiError> {
        Ok(vec![])
    }
    async fn run_jobs(&self, _: &str, _: i64, _: i32) -> Result<Vec<RunJob>, GithubApiError> {
        Ok(vec![])
    }
    async fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, GithubApiError> {
        Ok(vec![])
    }
    async fn range(&self, _: &str, _: &str, _: &str) -> Result<Vec<String>, GithubApiError> {
        Ok(vec![])
    }
    async fn annotations(&self, _: &str, _: u64) -> Result<Vec<Annotation>, GithubApiError> {
        Ok(vec![])
    }
    async fn job_log(&self, _: &str, _: u64) -> Result<String, GithubApiError> {
        Err(GithubApiError::Status(404))
    }
}

#[async_trait::async_trait]
impl ArchitectLinear for ArchitectFakes {
    async fn tickets(&self, _: &str) -> Result<Vec<Ticket>, LinearApiError> {
        Ok(vec![Ticket {
            id: "ticket".into(),
            identifier: "NEX-9".into(),
            url: String::new(),
            created_at: chrono::Utc::now(),
            state_type: "backlog".into(),
            state_name: "Backlog".into(),
            assignee_id: None,
            label_ids: vec![],
        }])
    }
    async fn setup(&self, _: &[&str]) -> Result<TicketSetup, LinearApiError> {
        Err(LinearApiError::Status(503))
    }
    async fn update(&self, _: &str, _: serde_json::Value) -> Result<(), LinearApiError> {
        Err(LinearApiError::Status(503))
    }
    async fn comment(&self, _: &str, body: &str) -> Result<(), LinearApiError> {
        self.commented.lock().unwrap().push(body.into());
        Ok(())
    }
}

#[async_trait::async_trait]
impl ArchitectSession for ArchitectFakes {
    async fn ready(&self) -> Result<(), String> {
        Err("no session in this test".into())
    }
    async fn run(&self, _: &str) -> std::io::Result<Outcome> {
        Err(std::io::Error::other("no session in this test"))
    }
}

/// Starts conductor with an architect whose queue is not run, and #316 as a
/// pull request by Dependabot.
fn start_with_architect(
    s: &Setup,
) -> (
    Arc<conductor::dispatcher::Dispatcher>,
    conductor::dispatcher::DispatchSink,
    Arc<ArchitectFakes>,
) {
    {
        let mut prs = s.github.prs.lock().unwrap();
        let pr = prs.get_mut(&316).unwrap();
        pr.author = "dependabot[bot]".into();
        pr.head_ref = DEPENDABOT_BRANCH.into();
    }
    let fakes = Arc::new(ArchitectFakes {
        commented: Mutex::default(),
    });
    let architect = Architect::new(
        ArchitectConfig {
            repo: REPO.into(),
            repo_root: s.h.repo.clone(),
            jobs_dir: s.h.repo.join("jobs"),
            max_sessions: 1,
            search_wait: Duration::from_millis(1),
            release_workflows: vec![],
            release_poll_interval: Duration::from_secs(600),
        },
        s.h.pool.clone(),
        fakes.clone(),
        fakes.clone(),
        fakes.clone(),
        Arc::default(),
    );
    let (d, sink) = s.h.start_with_deps(conductor::review::ReviewDeps {
        config: s.h.config.review.clone(),
        linear: s.linear.clone(),
        github: s.github.clone(),
        reviewer_labels: None,
        threads: None,
        notices: Some(s.linear.clone()),
        architect: Some(Arc::new(architect)),
        main_ci: None,
    });
    (d, sink, fakes)
}

const DEPENDABOT_BRANCH: &str = "dependabot/cargo/a-2.0.0";

async fn architect_jobs(s: &Setup) -> Vec<conductor::architect::store::Job> {
    conductor::architect::store::list(&s.h.pool, 100)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn a_red_dependabot_pr_queues_one_architect_job_and_is_never_unowned(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Failed);
    let (_d, sink, _) = start_with_architect(&s);

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until_async(|| async { !architect_jobs(&s).await.is_empty() }).await);
    sink.submit(pr_checks_done("c2", &s.sha, &[316]));
    settle().await;
    let jobs = architect_jobs(&s).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].subject, s.sha);
    assert_eq!(unowned_row(&s).await, None);
    assert_eq!(head_action(&s, &s.sha).await, None);

    let next = "b".repeat(40);
    s.github.set_head(316, &next);
    sink.submit(pr_checks_done("c3", &next, &[316]));
    assert!(wait_until_async(|| async { architect_jobs(&s).await.len() == 2 }).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_covers_dependabot_prs_too(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    s.github.set_ci(Ci::Failed);
    let _running = start_with_architect(&s);
    assert!(wait_until_async(|| async { architect_jobs(&s).await.len() == 1 }).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_dependabot_pr_a_set_works_on_wakes_that_set(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink, _) = start_with_architect(&s);
    let mut txn = s.h.registry.begin().await.unwrap();
    txn.session_for_dispatch(&agent_set()).await.unwrap();
    txn.record_branch(&agent_set(), DEPENDABOT_BRANCH)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    s.linear.attached.lock().unwrap().insert(
        format!("https://github.com/{REPO}/pull/316"),
        "NEX-1".into(),
    );
    entered_state(&s, &sink, "In Progress", "e1").await;
    s.github.set_ci(Ci::Failed);

    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
    assert!(architect_jobs(&s).await.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_closed_dependabot_pr_is_told_on_its_ticket_once(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink, fakes) = start_with_architect(&s);
    for _ in 0..2 {
        sink.submit(InboundEvent::DependabotPrClosed {
            repo: REPO.into(),
            pr_number: 316,
            merged: true,
            delivery_id: Some("x1".into()),
        });
    }
    let commented = || fakes.commented.lock().unwrap().clone();
    assert!(wait_until(|| !commented().is_empty()).await);
    settle().await;
    assert_eq!(commented(), ["PR #316 merged"]);
}

const DEP_PR: u64 = 480;
const UPDATER: &str = "updater[bot]";
const DEP_SET: &str = "review-dep-lassemand-nexus-pr-480";

fn decision(sha: &str) -> PrComment {
    let updates = r#"[{"name":"rdkafka","old":"0.36.2","new":"1.0.0","update":"major"}]"#;
    PrComment {
        author: UPDATER.into(),
        body: format!(
            "Not auto-merged: major update of `rdkafka`.\n\n\
             <!-- dependabot-automerge major {sha} -->\n\
             <!-- dependabot-automerge updates {} -->",
            hex::encode(updates)
        ),
    }
}

/// [`setup`] with a green major Dependabot pull request, #480, that CI has
/// commented on, and `UPDATER` allowed to ask for its review.
fn dependency_setup(mut h: Harness) -> Setup {
    h.config.review.dependency_bots = vec![UPDATER.into()];
    let s = setup(h);
    s.github.prs.lock().unwrap().insert(
        DEP_PR,
        PullRequest {
            repo: REPO.into(),
            number: DEP_PR,
            url: format!("https://github.com/{REPO}/pull/{DEP_PR}"),
            open: true,
            head_sha: s.sha.clone(),
            head_ref: "dependabot/cargo/rdkafka-1.0.0".into(),
            head_repo: Some(REPO.into()),
            base_repo: Some(REPO.into()),
            body: "Release notes: the consumer API changed.".into(),
            author: "dependabot[bot]".into(),
            draft: false,
        },
    );
    *s.github.commit_authors.lock().unwrap() = vec!["dependabot[bot]".into()];
    s.github.pr_comments.lock().unwrap().push(decision(&s.sha));
    s
}

fn labelled(sender: &str, delivery: &str) -> InboundEvent {
    InboundEvent::DependencyReviewLabelled {
        label: DependencyReviewLabel {
            repo: REPO.into(),
            pr_number: DEP_PR,
            sender: sender.into(),
        },
        delivery_id: Some(delivery.into()),
    }
}

fn dependency_verdict(verdict: &str, sha: &str) -> String {
    format!(
        "mkdir -p .review && printf '%s' '{{\"verdict\":\"{verdict}\",\"prs\":[{{\"number\":{DEP_PR},\"head_sha\":\"{sha}\",\"review_id\":77,\"blocking\":1,\"non_blocking\":2,\"blocking_titles\":[\"StreamConsumer::recv is gone\"]}}],\"summary\":\"s\"}}' > .review/verdict.json"
    )
}

fn dependency_prompts(h: &Harness) -> Vec<String> {
    h.fake
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(slug, _)| slug == DEP_SET)
        .map(|(_, text)| text.clone())
        .collect()
}

async fn dependency_rows(h: &Harness) -> Vec<DependencyReview> {
    dependency::reviews_of(&h.pool, REPO, DEP_PR).await.unwrap()
}

/// Waits until the pull request has `n` dependency reviews, all over.
async fn dependency_reviews_done(h: &Harness, n: usize) -> Vec<DependencyReview> {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let rows = dependency_rows(h).await;
        if rows.len() == n && rows.iter().all(|r| r.state == "done") {
            return rows;
        }
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Nothing a dependency review does may reach an issue or an author's set.
async fn assert_only_the_pull_request_was_touched(s: &Setup) {
    assert_eq!(s.linear.issue_reads.load(Ordering::SeqCst), 0);
    assert!(s.linear.moved.lock().unwrap().is_empty());
    assert!(s.linear.moves.lock().unwrap().is_empty());
    assert_eq!(send_backs(&s.h).await, 0);
    assert!(s.github.comments.lock().unwrap().is_empty());
    let delivered = s.h.fake.delivered.lock().unwrap().clone();
    assert!(delivered.iter().all(|(slug, _)| slug == DEP_SET));
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_events")
        .fetch_one(&s.h.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

fn ticket(id: &str, state_type: &str) -> Ticket {
    Ticket {
        id: id.into(),
        identifier: "NEX-9".into(),
        url: String::new(),
        created_at: chrono::Utc::now(),
        state_type: state_type.into(),
        state_name: state_type.into(),
        assignee_id: None,
        label_ids: vec![],
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn an_approved_dependency_review_only_takes_the_label_off(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.linear
        .tickets
        .lock()
        .unwrap()
        .push(ticket("t", "backlog"));
    let head = s.h.state.join("dependency-head.txt");
    let cmd = format!(
        "git rev-parse HEAD > {} && {}",
        head.display(),
        dependency_verdict("approve", &s.sha)
    );
    s.h.fake.set_turn(50, Some(&cmd));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(labelled("Updater[bot]", "d1"));

    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("approve"), "{rows:?}");
    assert_eq!(rows[0].review_id, Some(77));
    assert_eq!(std::fs::read_to_string(head).unwrap().trim(), s.sha);
    let prompts = dependency_prompts(&s.h);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("rdkafka: 0.36.2 -> 1.0.0 (major)"));
    assert!(prompts[0].contains("the consumer API changed"));
    assert_eq!(
        *s.github.removed.lock().unwrap(),
        vec![(DEP_PR, "review".to_string())]
    );
    assert!(s.github.added.lock().unwrap().is_empty());
    assert!(s.linear.comments().is_empty());
    assert!(s.linear.ticket_searches.lock().unwrap().is_empty());
    let key = GroupKey::dependency_review(REPO, DEP_PR);
    assert_eq!(key.slug(), DEP_SET);
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while s.h.group(&key).await.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "the set stays open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_only_the_pull_request_was_touched(&s).await;
}

async fn changes_requested_with(s: &Setup) {
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("changes_requested", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("changes_requested"));
    assert!(wait_until(|| !s.linear.ticket_searches.lock().unwrap().is_empty()).await);
    assert_eq!(
        s.linear.ticket_searches.lock().unwrap()[0],
        "<!-- architect-ticket:dependabot-pr-480 -->"
    );
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(DEP_PR, "needs-human".to_string())]
    );
    assert_only_the_pull_request_was_touched(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn requested_changes_are_told_on_the_open_ticket(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    *s.linear.tickets.lock().unwrap() = vec![ticket("old", "completed"), ticket("open", "backlog")];
    changes_requested_with(&s).await;
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let comments = s.linear.comments.lock().unwrap().clone();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!(comments[0].0, "open");
    assert!(comments[0].1.contains("pull/480#pullrequestreview-77"));
    assert!(comments[0].1.contains("- StreamConsumer::recv is gone"));
}

#[sqlx::test(migrations = "./migrations")]
async fn requested_changes_without_an_open_ticket_comment_nowhere(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.linear
        .tickets
        .lock()
        .unwrap()
        .push(ticket("t", "completed"));
    changes_requested_with(&s).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(s.linear.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn requested_changes_survive_a_linear_error(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.linear.fail_search.store(true, Ordering::SeqCst);
    changes_requested_with(&s).await;
    assert!(s.linear.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_without_a_verdict_needs_a_human_and_is_not_retried(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(50, Some("true"));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("failed"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(dependency_prompts(&s.h).len(), 1);
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(DEP_PR, "needs-human".to_string())]
    );
    assert!(s.linear.comments().is_empty());
    assert_only_the_pull_request_was_touched(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn one_dependency_review_per_head(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    dependency_reviews_done(&s.h, 1).await;

    sink.submit(labelled(UPDATER, "d2"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(dependency_rows(&s.h).await.len(), 1);
    assert_eq!(dependency_prompts(&s.h).len(), 1);

    git(&s.h.repo, &["commit", "--allow-empty", "-m", "rebased"]);
    git(&s.h.repo, &["push", "origin", "HEAD:main"]);
    let next = git(&s.h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    s.github.set_head(DEP_PR, &next);
    s.github.pr_comments.lock().unwrap().push(decision(&next));
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &next)));
    sink.submit(labelled(UPDATER, "d3"));
    let rows = dependency_reviews_done(&s.h, 2).await;
    assert_eq!(rows[1].pr.head_sha, next);
    assert_eq!(rows[1].outcome.as_deref(), Some("approve"), "{rows:?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_newer_head_replaces_a_running_dependency_review(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake.set_turn(20_000, None);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    assert!(wait_until(|| dependency_prompts(&s.h).len() == 1).await);

    git(&s.h.repo, &["commit", "--allow-empty", "-m", "rebased"]);
    git(&s.h.repo, &["push", "origin", "HEAD:main"]);
    let next = git(&s.h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    s.github.set_head(DEP_PR, &next);
    s.github.pr_comments.lock().unwrap().push(decision(&next));
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &next)));
    sink.submit(labelled(UPDATER, "d2"));

    let rows = dependency_reviews_done(&s.h, 2).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("failed"));
    assert_eq!(rows[1].outcome.as_deref(), Some("approve"), "{rows:?}");
    assert!(s.github.added.lock().unwrap().is_empty());
    assert_eq!(s.github.removed.lock().unwrap().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_label_that_does_not_qualify_starts_nothing(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let edit = |f: &dyn Fn(&mut PullRequest)| {
        f(s.github.prs.lock().unwrap().get_mut(&DEP_PR).unwrap());
    };
    let settle = || tokio::time::sleep(Duration::from_millis(300));

    sink.submit(labelled("stranger[bot]", "sender"));
    settle().await;
    edit(&|pr| pr.author = "someone".into());
    sink.submit(labelled(UPDATER, "author"));
    settle().await;
    edit(&|pr| {
        pr.author = "dependabot[bot]".into();
        pr.open = false;
    });
    sink.submit(labelled(UPDATER, "closed"));
    settle().await;
    edit(&|pr| pr.open = true);
    for (n, authors) in [
        vec!["dependabot[bot]", "someone"],
        vec!["dependabot[bot]", ""],
        vec![],
    ]
    .into_iter()
    .enumerate()
    {
        *s.github.commit_authors.lock().unwrap() = authors.into_iter().map(String::from).collect();
        sink.submit(labelled(UPDATER, &format!("commits-{n}")));
        settle().await;
    }
    *s.github.commit_authors.lock().unwrap() = vec!["dependabot[bot]".into(), UPDATER.into()];
    let decided = std::mem::take(&mut *s.github.pr_comments.lock().unwrap());
    sink.submit(labelled(UPDATER, "no-decision"));
    settle().await;
    *s.github.pr_comments.lock().unwrap() = decided;
    for ci in [Ci::Pending, Ci::NoChecks, Ci::Failed] {
        s.github.set_ci(ci);
        sink.submit(labelled(UPDATER, &format!("ci-{}", ci as u8)));
        settle().await;
    }

    assert!(dependency_rows(&s.h).await.is_empty());
    assert!(s.github.added.lock().unwrap().is_empty());
    assert!(s.github.removed.lock().unwrap().is_empty());
    assert!(s.linear.comments().is_empty());
    assert_only_the_pull_request_was_touched(&s).await;

    s.github.set_ci(Ci::Green);
    sink.submit(labelled(UPDATER, "qualifies"));
    assert!(wait_until(|| dependency_prompts(&s.h).len() == 1).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn without_a_configured_bot_no_dependency_review_starts(pool: PgPool) {
    let mut s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.config.review.dependency_bots.clear();
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(dependency_rows(&s.h).await.is_empty());
    assert!(dependency_prompts(&s.h).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_dependency_review_never_gets_a_token_that_can_write_contents(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.app = Some(fake_app(
        &h.state,
        r#"{"token":"ghs_bad","permissions":{"contents":"write","pull_requests":"write"}}"#,
    ));
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch.clone());
    let s = dependency_setup(h);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    sink.submit(labelled(UPDATER, "d1"));

    let rows = dependency_reviews_done(&s.h, 1).await;
    let reason = rows[0].reason.clone().unwrap();
    assert!(reason.contains("contents: write"), "{reason}");
    assert!(dependency_prompts(&s.h).is_empty());
    assert!(!launch.identity_dir.join("token").exists());
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(DEP_PR, "needs-human".to_string())]
    );
    assert_only_the_pull_request_was_touched(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_dependency_review_session_gets_the_read_only_token(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.app = Some(fake_app(
        &h.state,
        r#"{"token":"ghs_read","permissions":{"contents":"read","pull_requests":"write","issues":"read","metadata":"read"}}"#,
    ));
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch.clone());
    let s = dependency_setup(h);
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("approve"), "{rows:?}");
    assert_eq!(
        std::fs::read_to_string(launch.identity_dir.join("token")).unwrap(),
        "ghs_read"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_labelled_webhook_from_the_bot_starts_a_dependency_review(pool: PgPool) {
    use tower::ServiceExt;
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let router = conductor::http::router(conductor::http::AppState {
        sink: Arc::new(sink),
        shutting_down: Arc::clone(&s.h.shutting_down),
        intake: conductor::intake::Intake {
            github_webhook_secret: None,
            watched_github_users: vec!["lassemand".into()],
            review_bot_login: Some("annette-review[bot]".into()),
            review_label: "review".into(),
        },
    });
    let payload = serde_json::json!({
        "action": "labeled",
        "number": DEP_PR,
        "label": { "name": "review" },
        "sender": { "login": UPDATER },
        "repository": { "full_name": REPO }
    });
    let request = axum::http::Request::post("/webhook/github")
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "d1")
        .body(axum::body::Body::from(payload.to_string()))
        .unwrap();
    assert!(router.oneshot(request).await.unwrap().status().is_success());
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("approve"), "{rows:?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_set_that_cannot_be_closed_fails_the_next_head_once(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    let switch = s.h.config.review_launch.clone().unwrap().switch;
    let removes = s.h.state.join("removes.txt");
    let script = std::fs::read_to_string(&switch).unwrap();
    let refusing = script.replace(
        r#"--remove) rm -rf "$checkouts/$2" ;;"#,
        &format!("--remove) echo x >> '{}'; exit 1 ;;", removes.display()),
    );
    assert_ne!(script, refusing);
    std::fs::write(&switch, refusing).unwrap();
    let attempts = || std::fs::read_to_string(&removes).map_or(0, |t| t.lines().count());
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("approve", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("approve"), "{rows:?}");
    assert!(wait_until(|| attempts() > 0).await);

    git(&s.h.repo, &["commit", "--allow-empty", "-m", "rebased"]);
    git(&s.h.repo, &["push", "origin", "HEAD:main"]);
    let next = git(&s.h.repo, &["rev-parse", "HEAD"]).trim().to_string();
    s.github.set_head(DEP_PR, &next);
    s.github.pr_comments.lock().unwrap().push(decision(&next));
    sink.submit(labelled(UPDATER, "d2"));

    let rows = dependency_reviews_done(&s.h, 2).await;
    assert_eq!(rows[1].outcome.as_deref(), Some("failed"));
    let reason = rows[1].reason.clone().unwrap();
    assert!(reason.contains("cannot be closed"), "{reason}");
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(DEP_PR, "needs-human".to_string())]
    );
    let after = attempts();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(attempts(), after, "the close must not be retried in a loop");
    assert_eq!(dependency_prompts(&s.h).len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_set_is_kept_until_the_verdict_is_handled(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.linear_write_budget = Duration::from_secs(3);
    let s = dependency_setup(h);
    s.linear.fail_search.store(true, Ordering::SeqCst);
    s.h.fake
        .set_turn(50, Some(&dependency_verdict("changes_requested", &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    assert!(wait_until(|| !s.linear.ticket_searches.lock().unwrap().is_empty()).await);
    let key = GroupKey::dependency_review(REPO, DEP_PR);
    assert!(s.h.group(&key).await.is_some());
    assert_eq!(dependency_rows(&s.h).await[0].state, "running");
    let rows = dependency_reviews_done(&s.h, 1).await;
    assert_eq!(rows[0].outcome.as_deref(), Some("changes_requested"));
}

/// Runs a review to `verdict` while Postgres refuses to close its row, and
/// lets the write through after a few attempts.
async fn end_while_the_row_cannot_be_closed(s: &Setup, verdict: &str) -> DependencyReview {
    for sql in [
        "CREATE FUNCTION refuse_done() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'read-only'; END $$",
        "CREATE TRIGGER refuse_done BEFORE UPDATE ON dependency_reviews \
         FOR EACH ROW WHEN (NEW.state = 'done') EXECUTE FUNCTION refuse_done()",
    ] {
        sqlx::query(sql).execute(&s.h.pool).await.unwrap();
    }
    s.h.fake
        .set_turn(50, Some(&dependency_verdict(verdict, &s.sha)));
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(labelled(UPDATER, "d1"));
    assert!(wait_until(|| !s.github.removed.lock().unwrap().is_empty()).await);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(dependency_rows(&s.h).await[0].state, "running");
    let key = GroupKey::dependency_review(REPO, DEP_PR);
    assert!(s.h.group(&key).await.is_some(), "the set must be kept");
    sqlx::query("DROP TRIGGER refuse_done ON dependency_reviews")
        .execute(&s.h.pool)
        .await
        .unwrap();
    let row = dependency_reviews_done(&s.h, 1).await.remove(0);
    assert_eq!(row.outcome.as_deref(), Some(verdict), "{row:?}");
    assert_eq!(s.github.removed.lock().unwrap().len(), 1);
    row
}

#[sqlx::test(migrations = "./migrations")]
async fn an_approval_that_cannot_be_recorded_yet_stays_an_approval(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    end_while_the_row_cannot_be_closed(&s, "approve").await;
    assert!(s.github.added.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn side_effects_are_not_repeated_while_the_row_cannot_be_closed(pool: PgPool) {
    let s = dependency_setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.linear
        .tickets
        .lock()
        .unwrap()
        .push(ticket("t", "backlog"));
    end_while_the_row_cannot_be_closed(&s, "changes_requested").await;
    assert_eq!(
        *s.github.added.lock().unwrap(),
        vec![(DEP_PR, "needs-human".to_string())]
    );
    assert_eq!(s.linear.comments().len(), 1);
}

/// NEX-1 in review since now, with every webhook of that move lost.
fn missed(h: Harness) -> Setup {
    let s = setup(h);
    s.linear
        .entered
        .lock()
        .unwrap()
        .insert(ISSUE_ID.into(), chrono::Utc::now());
    s
}

fn missed_in(pool: PgPool) -> Setup {
    missed(Harness::new(pool).with_fake(50, 0, None, false))
}

/// Waits until `n` whole catch-up passes have run from now on.
async fn catch_up_passes(s: &Setup, n: usize) {
    let from = s.linear.lists.load(Ordering::SeqCst);
    assert!(wait_until(|| s.linear.lists.load(Ordering::SeqCst) > from + n).await);
}

fn assert_linear_untouched(s: &Setup) {
    assert!(s.linear.comments().is_empty(), "{:?}", s.linear.comments());
    assert!(moves(s).is_empty(), "{:?}", moves(s));
    assert!(s.linear.moved.lock().unwrap().is_empty());
}

async fn assert_no_catch_up(s: Setup) {
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    catch_up_passes(&s, 3).await;
    assert_no_review(&s).await;
    assert_linear_untouched(&s);
}

const SIBLING_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// Attaches #317 to NEX-1, on a head of its own with this CI result.
fn add_sibling(s: &Setup, ci: Ci, draft: bool) {
    let mut prs = s.github.prs.lock().unwrap();
    let mut pr = prs[&316].clone();
    pr.number = 317;
    pr.url = format!("https://github.com/{REPO}/pull/317");
    pr.head_sha = SIBLING_HEAD.into();
    pr.draft = draft;
    s.linear.issues.lock().unwrap()[0]
        .attachment_urls
        .push(pr.url.clone());
    prs.insert(317, pr);
    set_sibling_ci(s, ci);
}

fn set_sibling_ci(s: &Setup, ci: Ci) {
    s.github
        .ci_of
        .lock()
        .unwrap()
        .insert(SIBLING_HEAD.into(), ci);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_lost_review_trigger_is_caught_up_once_and_not_again_after_a_push(pool: PgPool) {
    let s = missed_in(pool);
    s.h.fake
        .set_turn(600, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0].starts_with("Review approved"));
    catch_up_passes(&s, 2).await;
    assert_eq!(review_prompts(&s.h).len(), 1);
    let entered = s.linear.entered.lock().unwrap()[ISSUE_ID];
    let (state, recorded) = store::state_entered(&s.h.pool, ISSUE_ID)
        .await
        .unwrap()
        .expect("the entry is recorded, so a late webhook cannot cancel its review");
    assert_eq!(state, "In Review");
    assert_eq!(recorded.timestamp_micros(), entered.timestamp_micros());
    assert!(review_prompts(&s.h)[0].contains("Trigger: automatic"));

    s.github.set_head(316, &"b".repeat(40));
    catch_up_passes(&s, 3).await;
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert_eq!(s.linear.comments().len(), 1);
    assert!(moves(&s).is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_review_is_not_retried_by_the_catch_up(pool: PgPool) {
    let s = missed_in(pool);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());

    assert!(wait_until(|| !s.linear.comments().is_empty()).await);
    assert!(s.linear.comments()[0].starts_with("Automatic review failed"));
    assert!(wait_for_closed(&s.h).await);
    catch_up_passes(&s, 3).await;
    assert_eq!(review_prompts(&s.h).len(), 1);
    assert_eq!(s.linear.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_entry_into_review_with_its_webhook_lost_gets_a_new_review(pool: PgPool) {
    let s = missed_in(pool);
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert!(wait_for_closed(&s.h).await);
    catch_up_passes(&s, 2).await;
    assert_eq!(review_prompts(&s.h).len(), 1);

    sqlx::query(
        "UPDATE review_state SET last_queued_at = last_queued_at - interval '1 hour', \
         last_review_at = last_review_at - interval '1 hour'",
    )
    .execute(&s.h.pool)
    .await
    .unwrap();

    assert!(wait_until(|| review_prompts(&s.h).len() == 2).await);
    assert!(wait_for_closed(&s.h).await);
    catch_up_passes(&s, 2).await;
    assert_eq!(review_prompts(&s.h).len(), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_finished_since_the_entry_counts_without_a_queue_time(pool: PgPool) {
    let s = missed_in(pool);
    sqlx::query(
        "INSERT INTO review_state (issue_id, identifier, last_review_at) VALUES ($1, 'NEX-1', now())",
    )
    .bind(ISSUE_ID)
    .execute(&s.h.pool)
    .await
    .unwrap();
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_red_pull_request_is_not_caught_up(pool: PgPool) {
    let s = missed_in(pool);
    s.github.set_ci(Ci::Failed);
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pending_pull_request_is_caught_up_when_it_turns_green(pool: PgPool) {
    let s = missed_in(pool);
    s.github.set_ci(Ci::Pending);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    catch_up_passes(&s, 3).await;
    assert_no_review(&s).await;
    assert_linear_untouched(&s);

    s.github.set_ci(Ci::Green);
    assert!(wait_until(|| review_prompts(&s.h).len() == 1).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn one_pending_pull_request_of_two_is_not_caught_up(pool: PgPool) {
    let s = missed_in(pool);
    add_sibling(&s, Ci::Pending, false);
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_push_between_the_catch_up_check_and_the_trigger_moves_nothing(pool: PgPool) {
    let s = missed_in(pool);
    *s.github.push_after_first_check.lock().unwrap() = Some((316, "b".repeat(40)));
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn an_outside_author_is_not_caught_up(pool: PgPool) {
    let s = missed_in(pool);
    set_author(&s.github, 316, "stranger");
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_without_an_open_pull_request_is_not_caught_up(pool: PgPool) {
    let s = missed_in(pool);
    s.github.prs.lock().unwrap().get_mut(&316).unwrap().open = false;
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_at_the_send_back_limit_is_not_caught_up(pool: PgPool) {
    let s = missed_in(pool);
    seed_send_backs(&s.h, 2).await;
    assert_no_catch_up(s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn nothing_is_caught_up_while_the_identity_is_not_ready(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    let dir = h.state.join("unready-identity");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("not-ready"), "no key\n").unwrap();
    let mut launch = h.config.review_launch.clone().unwrap();
    launch.identity_dir = dir;
    h.config.review_launch = Some(launch.clone());
    h.config.review.launch = Some(launch);
    assert_no_catch_up(missed(h)).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn with_reviews_disabled_nothing_is_caught_up(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.enabled = false;
    let s = missed(h);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    settle().await;
    assert_eq!(s.linear.lists.load(Ordering::SeqCst), 0);
    assert_no_review(&s).await;
    assert_linear_untouched(&s);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_catch_up_retries_after_a_linear_and_a_github_error(pool: PgPool) {
    let s = missed_in(pool);
    let tally = Tally("conductor_review_catchup_total", Mutex::default());
    let _metrics = metrics::set_default_local_recorder(&tally);
    s.linear.fail_lists.store(true, Ordering::SeqCst);
    s.github.set_ci(Ci::Error);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    catch_up_passes(&s, 2).await;
    assert!(tally.of("linear_error") >= 2);
    assert_eq!(tally.of("github_error"), 0);
    s.linear.fail_lists.store(false, Ordering::SeqCst);
    catch_up_passes(&s, 2).await;
    assert!(tally.of("github_error") >= 1);
    assert_eq!(tally.of("queued"), 0);
    assert_no_review(&s).await;
    assert_linear_untouched(&s);

    s.github.set_ci(Ci::Green);
    assert!(wait_until(|| review_prompts(&s.h).len() == 1).await);
    catch_up_passes(&s, 2).await;
    assert_eq!(tally.of("queued"), 1);
}

/// NEX-1 in progress with #316 green and ready and #317 as given.
async fn two_pull_requests(pool: PgPool, ci: Ci, draft: bool) -> Setup {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = setup(h);
    own_branch(&s.h, &agent_set()).await;
    add_sibling(&s, ci, draft);
    seed_state(&s, "In Progress").await;
    s
}

async fn assert_waiting(s: &Setup, sink: &conductor::dispatcher::DispatchSink) {
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    catch_up_passes(s, 3).await;
    assert!(moves(s).is_empty(), "{:?}", moves(s));
    assert_eq!(head_action(s, &s.sha).await, None, "nothing claimed");
}

async fn assert_promoted_once(s: &Setup) {
    assert!(wait_until(|| !moves(s).is_empty()).await);
    catch_up_passes(s, 3).await;
    assert_eq!(moves(s), vec!["In Review"]);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_issue_is_promoted_once_when_its_last_pull_request_turns_green(pool: PgPool) {
    let s = two_pull_requests(pool, Ci::Pending, false).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert_waiting(&s, &sink).await;

    set_sibling_ci(&s, Ci::Green);
    assert_promoted_once(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_draft_sibling_holds_the_promotion_until_it_is_ready(pool: PgPool) {
    let s = two_pull_requests(pool, Ci::Green, true).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert_waiting(&s, &sink).await;
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_passed").len() == 1).await);

    s.github.prs.lock().unwrap().get_mut(&317).unwrap().draft = false;
    assert_promoted_once(&s).await;
    assert_eq!(agent_prompts(&s.h, "pr_checks_passed").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unreadable_sibling_holds_the_promotion_and_a_closed_one_does_not(pool: PgPool) {
    let s = two_pull_requests(pool, Ci::Error, false).await;
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert_waiting(&s, &sink).await;

    s.github.prs.lock().unwrap().get_mut(&317).unwrap().open = false;
    assert_promoted_once(&s).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_sibling_by_an_outside_author_does_not_hold_the_promotion(pool: PgPool) {
    let s = two_pull_requests(pool, Ci::Pending, false).await;
    set_author(&s.github, 317, "stranger");
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    assert_promoted_once(&s).await;
}

async fn queued_events(s: &Setup) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM pending_events")
        .fetch_one(&s.h.pool)
        .await
        .unwrap()
}

fn polled(pool: PgPool) -> Setup {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    setup(h)
}

/// Starts a pod that is shutting down, hands it the finished checks and
/// expects it to do nothing; then lets a new pod take over.
async fn shutting_down_pod_does_nothing(
    s: &mut Setup,
) -> (
    Arc<conductor::dispatcher::Dispatcher>,
    conductor::dispatcher::DispatchSink,
) {
    s.h.shutting_down.store(true, Ordering::SeqCst);
    let (_old, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let recorded = head_action(s, &s.sha).await;
    let watched = watch_of(&s.h).await;
    sink.submit(pr_checks_done("c1", &s.sha, &[316]));
    sink.submit(pr_ready_event("r1", &s.sha));
    settle().await;
    assert_linear_untouched(s);
    assert_eq!(head_action(s, &s.sha).await, recorded);
    assert_eq!(watch_of(&s.h).await, watched);
    assert_eq!(queued_events(s).await, 0);

    s.h.shutting_down = Arc::new(AtomicBool::new(false));
    s.h.start_with_reviews(s.linear.clone(), s.github.clone())
}

#[sqlx::test(migrations = "./migrations")]
async fn a_green_pull_request_is_promoted_by_the_next_pod_not_the_one_shutting_down(pool: PgPool) {
    let mut s = polled(pool);
    own_branch(&s.h, &agent_set()).await;
    seed_state(&s, "In Progress").await;
    let _new = shutting_down_pod_does_nothing(&mut s).await;
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_red_pull_request_in_review_is_moved_by_the_next_pod(pool: PgPool) {
    let mut s = polled(pool);
    own_branch(&s.h, &agent_set()).await;
    s.github.set_ci(Ci::Failed);
    seed_state(&s, "In Review").await;
    store::claim_head(&s.h.pool, REPO, 316, &s.sha, "ignored", chrono::Utc::now())
        .await
        .unwrap();
    let _new = shutting_down_pod_does_nothing(&mut s).await;
    assert!(wait_until(|| moves(&s) == vec!["In Progress"]).await);
    assert!(wait_until(|| agent_prompts(&s.h, "pr_checks_failed").len() == 1).await);
}

async fn watched_issue(pool: PgPool, ci: Ci) -> Setup {
    let s = polled(pool);
    s.github.set_ci(ci);
    set_issue_state(&s.linear, "In Progress");
    let watch = store::CiWatch {
        issue_id: ISSUE_ID.into(),
        identifier: "NEX-1".into(),
        prs: vec![conductor::review::PrUnderReview {
            repo: REPO.into(),
            number: 316,
            url: format!("https://github.com/{REPO}/pull/316"),
            head_sha: s.sha.clone(),
            head_ref: BRANCH.into(),
        }],
        created_at: chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap(),
    };
    store::upsert_watch(&s.h.pool, &watch).await.unwrap();
    s
}

#[sqlx::test(migrations = "./migrations")]
async fn a_watched_issue_is_promoted_by_the_next_pod(pool: PgPool) {
    let mut s = watched_issue(pool, Ci::Green).await;
    let _new = shutting_down_pod_does_nothing(&mut s).await;
    assert!(wait_until(|| moves(&s) == vec!["In Review"]).await);
    assert!(watch_of(&s.h).await.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_watched_issue_with_red_ci_is_sent_to_todo_by_the_next_pod(pool: PgPool) {
    let mut s = watched_issue(pool, Ci::Failed).await;
    let _new = shutting_down_pod_does_nothing(&mut s).await;
    assert!(wait_until(|| s.linear.moved.lock().unwrap().len() == 1).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_move_being_retried_when_the_pod_shuts_down_is_given_up_without_a_trace(pool: PgPool) {
    let s = polled(pool);
    own_branch(&s.h, &agent_set()).await;
    seed_state(&s, "In Progress").await;
    s.linear.fail_writes.store(true, Ordering::SeqCst);
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    let tally = Tally("conductor_pr_checks_total", Mutex::default());
    let _metrics = metrics::set_default_local_recorder(&tally);
    assert!(wait_until_async(|| async { head_action(&s, &s.sha).await.is_some() }).await);

    s.h.shutting_down.store(true, Ordering::SeqCst);
    s.linear.fail_writes.store(false, Ordering::SeqCst);

    assert!(wait_until_async(|| async { head_action(&s, &s.sha).await.is_none() }).await);
    settle().await;
    assert_linear_untouched(&s);
    assert_eq!(head_action(&s, &s.sha).await, None);
    assert_eq!(tally.of("linear_error"), 0, "not a Linear failure");
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unfinished_entry_into_review_is_not_bounced_while_shutting_down(pool: PgPool) {
    let s = setup(Harness::new(pool).with_fake(50, 0, None, false));
    s.github.set_ci(Ci::Pending);
    s.h.shutting_down.store(true, Ordering::SeqCst);
    let (_d, sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    sink.submit(entered("In Review", "d1"));
    settle().await;
    assert_linear_untouched(&s);
    assert!(watch_of(&s.h).await.is_none());
}

/// Counts one metric by outcome. Every test runs on one thread, so a local
/// recorder also sees the dispatcher's tasks.
struct Tally(
    &'static str,
    Mutex<HashMap<String, Arc<std::sync::atomic::AtomicU64>>>,
);

impl Tally {
    fn of(&self, outcome: &str) -> u64 {
        let counts = self.1.lock().unwrap();
        counts.get(outcome).map_or(0, |c| c.load(Ordering::SeqCst))
    }
}

impl metrics::Recorder for Tally {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        match key.labels().find(|l| l.key() == "outcome") {
            Some(outcome) if key.name() == self.0 => Counter::from_arc(
                self.1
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

#[sqlx::test(migrations = "./migrations")]
async fn the_catch_up_says_what_it_left_out_only_once_the_review_is_queued(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.review.repo = Some(REPO.into());
    let s = missed(h);
    add_sibling(&s, Ci::Green, false);
    set_author(&s.github, 317, "stranger");
    s.linear.issues.lock().unwrap()[0]
        .attachment_urls
        .push("https://github.com/other/repo/pull/5".into());
    s.h.fake.set_turn(50, Some(&verdict_cmd("approve", &s.sha)));
    sqlx::raw_sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE INSERT ON review_runs FOR EACH ROW \
         EXECUTE FUNCTION refuse();",
    )
    .execute(&s.h.pool)
    .await
    .unwrap();
    let (_d, _sink) = s.h.start_with_reviews(s.linear.clone(), s.github.clone());
    catch_up_passes(&s, 3).await;
    assert_linear_untouched(&s);

    sqlx::raw_sql("DROP TRIGGER refuse ON review_runs")
        .execute(&s.h.pool)
        .await
        .unwrap();
    assert!(wait_for_closed(&s.h).await);
    assert!(wait_until(|| s.linear.comments().len() == 3).await);
    catch_up_passes(&s, 2).await;
    let comments = s.linear.comments();
    assert_eq!(comments.len(), 3, "{comments:?}");
    let with = |part: &str| comments.iter().filter(|c| c.contains(part)).count();
    assert_eq!((with("other/repo#5"), with("stranger")), (1, 1));
    assert_eq!(review_prompts(&s.h).len(), 1);
}
