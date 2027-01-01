use super::testing::*;
use super::*;
use crate::github_api::types::{RunJob, WorkflowRun};

struct Setup {
    pool: PgPool,
    architect: Arc<Architect>,
    github: Arc<FakeGithub>,
    linear: Arc<FakeLinear>,
    session: Arc<FakeSession>,
    _dir: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup(pool: PgPool, github: FakeGithub) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("clone");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "main\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    git(&repo, &["remote", "add", "origin", "."]);
    let jobs_dir = dir.path().join("jobs");
    std::fs::create_dir(&jobs_dir).unwrap();
    let (github, linear) = (Arc::new(github), Arc::new(FakeLinear::default()));
    let session = Arc::new(FakeSession::new(jobs_dir.clone()));
    let architect = Arc::new(Architect::new(
        ArchitectConfig {
            repo: REPO.into(),
            repo_root: repo,
            jobs_dir,
            max_sessions: 1,
            search_wait: Duration::from_millis(1),
            release_workflows: vec!["release-auto.yml".into(), "release-conductor.yml".into()],
            release_poll_interval: Duration::from_secs(600),
        },
        pool.clone(),
        github.clone(),
        linear.clone(),
        session.clone(),
        Arc::default(),
    ));
    Setup {
        pool,
        architect,
        github,
        linear,
        session,
        _dir: dir,
    }
}

fn pull(head: &str) -> PullRequest {
    PullRequest {
        repo: REPO.into(),
        number: 7,
        url: "https://github.com/o/r/pull/7".into(),
        open: true,
        head_sha: head.into(),
        head_ref: "dependabot/cargo/a".into(),
        head_repo: Some(REPO.into()),
        base_repo: Some(REPO.into()),
        body: String::new(),
        author: DEPENDABOT.into(),
        draft: false,
    }
}

impl Setup {
    /// Queues a job for the current checks of `head`.
    async fn note(&self, head: &str) -> Noted {
        self.architect
            .on_checks(&pull(head), &self.github.checks)
            .await
    }

    /// Runs the next job, however long it has to wait, and returns its row.
    async fn run_next(&self) -> Job {
        let later = Utc::now() + chrono::Duration::days(1);
        let job = store::claim(&self.pool, later).await.unwrap().unwrap();
        let id = job.id;
        self.architect.run_job(job).await;
        self.jobs().await.into_iter().find(|j| j.id == id).unwrap()
    }

    async fn jobs(&self) -> Vec<Job> {
        store::list(&self.pool, 100).await.unwrap()
    }

    /// Makes the session create ticket `n`.
    fn creates(&self, n: u32) {
        let linear = self.linear.clone();
        self.session.does(move |plan| {
            assert_eq!(plan.issue, None);
            linear.open.lock().unwrap().push(ticket(n));
            done()
        });
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn only_finished_checks_that_need_a_ticket_queue_a_job(pool: PgPool) {
    let s = setup(pool, FakeGithub::green("minor"));
    let on = |pr: PullRequest, runs: Vec<CheckRun>| {
        let architect = s.architect.clone();
        async move { architect.on_checks(&pr, &runs).await }
    };
    let failed = |conclusion| vec![check("a", "completed", conclusion)];

    assert_eq!(on(pull("h"), vec![]).await, Noted::Nothing);
    let mut running = failed("failure");
    running.push(check("b", "in_progress", ""));
    assert_eq!(
        on(pull("h"), running).await,
        Noted::Nothing,
        "unfinished checks"
    );
    let mut other = pull("h");
    other.author = "someone".into();
    assert_eq!(on(other, failed("failure")).await, Noted::Nothing);
    for head_repo in [Some("fork/r".to_string()), None] {
        let mut fork = pull("h");
        fork.head_repo = head_repo;
        assert_eq!(on(fork, failed("failure")).await, Noted::Nothing);
    }
    for _ in 0..2 {
        assert_eq!(on(pull("h"), failed("success")).await, Noted::Nothing);
    }
    assert_eq!(
        *s.github.commit_reads.lock().unwrap(),
        1,
        "a settled head is read once"
    );
    assert!(s.jobs().await.is_empty());

    for (n, conclusion) in ["failure", "timed_out", "cancelled", "action_required"]
        .into_iter()
        .enumerate()
    {
        let head = format!("red-{n}");
        assert_eq!(
            on(pull(&head), failed(conclusion)).await,
            Noted::Queued,
            "{conclusion}"
        );
        assert_eq!(
            on(pull(&head), failed(conclusion)).await,
            Noted::Nothing,
            "a rerun of the same head"
        );
    }
    let jobs = s.jobs().await;
    assert_eq!(jobs.len(), 4);
    assert!(jobs
        .iter()
        .all(|j| j.kind == Kind::DependabotCiFailed && j.dedupe_key == "dependabot-pr-7"));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_green_major_queues_its_own_kind(pool: PgPool) {
    let s = setup(pool, FakeGithub::green("major"));
    assert_eq!(s.note("abc").await, Noted::Queued);
    assert_eq!(s.jobs().await[0].kind, Kind::DependabotMajor);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_first_red_head_creates_a_ticket_and_the_next_comments_on_it(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.creates(1);
    s.note("abc").await;
    let job = s.run_next().await;
    assert_eq!(
        (job.state.as_str(), job.issue_identifier.as_deref()),
        ("done", Some("NEX-1"))
    );
    assert!(s.linear.updates.lock().unwrap().is_empty());
    assert!(s.session.prompts.lock().unwrap()[0].contains("error: boom"));

    s.github.pull.lock().unwrap().head_sha = "def".into();
    s.session.does(|plan| {
        assert_eq!(plan.issue.as_ref().unwrap().identifier, "NEX-1");
        done()
    });
    assert_eq!(s.note("def").await, Noted::Queued);
    let job = s.run_next().await;
    assert_eq!(
        (job.state.as_str(), job.issue_identifier.as_deref()),
        ("done", Some("NEX-1"))
    );
    assert_eq!(s.linear.open.lock().unwrap().len(), 1);
    let left = std::fs::read_dir(&s.session.jobs_dir).unwrap().count();
    assert_eq!(left, 0, "job folders are removed");
}

#[sqlx::test(migrations = "./migrations")]
async fn wrong_fields_are_corrected_and_a_late_ticket_is_found(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let linear = s.linear.clone();
    s.session.does(move |_| {
        *linear.lag.lock().unwrap() = 2;
        linear.open.lock().unwrap().push(Ticket {
            state_type: "unstarted".into(),
            assignee_id: None,
            label_ids: vec!["l-dep".into(), "l-session".into()],
            ..ticket(1)
        });
        done()
    });
    s.note("abc").await;
    assert_eq!(s.run_next().await.state, "done");
    assert_eq!(
        *s.linear.updates.lock().unwrap(),
        [(
            "i-1".to_string(),
            json!({"stateId": "s-backlog", "assigneeId": "u-backend", "labelIds": ["l-dep"]})
        )]
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_session_that_writes_nothing_is_tried_three_times(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.session.does(|_| Outcome {
        status: Some(124),
        ..Outcome::default()
    });
    s.note("abc").await;
    for attempt in 1..=2 {
        let job = s.run_next().await;
        assert_eq!((job.state.as_str(), job.attempts), ("queued", attempt));
        assert!(job.not_before > Utc::now(), "it backs off");
    }
    let job = s.run_next().await;
    assert_eq!((job.state.as_str(), job.attempts), ("failed", 3));
    assert!(
        job.note.as_deref().unwrap().contains("exit 124"),
        "{:?}",
        job.note
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn an_open_ticket_without_a_new_comment_is_a_failure(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.linear.open.lock().unwrap().push(ticket(1));
    s.session.does(|_| Outcome {
        written: false,
        ..done()
    });
    s.note("abc").await;
    let job = s.run_next().await;
    assert_eq!(job.state, "queued");
    assert!(job.note.unwrap().contains("did not comment on NEX-1"));
}

#[sqlx::test(migrations = "./migrations")]
async fn several_tickets_fail_at_once_and_are_named(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let linear = s.linear.clone();
    s.session.does(move |_| {
        linear.open.lock().unwrap().extend([ticket(1), ticket(2)]);
        done()
    });
    s.note("abc").await;
    let job = s.run_next().await;
    assert_eq!((job.state.as_str(), job.attempts), ("failed", 1));
    assert!(job.note.unwrap().contains("NEX-1, NEX-2"));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_usage_limit_costs_no_attempt_and_pauses_the_queue(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let reset = Utc::now() + chrono::Duration::hours(2);
    s.session.does(move |_| Outcome {
        rate_limited: true,
        resets_at: Some(reset),
        ..Outcome::default()
    });
    s.note("abc").await;
    let job = s.run_next().await;
    assert_eq!((job.state.as_str(), job.attempts), ("queued", 0));
    assert!((job.not_before - reset).num_seconds().abs() <= 1);
    assert!(s.architect.paused());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_retry_takes_over_the_ticket_its_lost_attempt_created(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.note("abc").await;
    store::claim(&s.pool, Utc::now()).await.unwrap().unwrap();
    s.linear.open.lock().unwrap().push(ticket(1));
    s.architect.recover().await;
    s.session.does(|_| panic!("no second session"));
    let job = s.run_next().await;
    assert_eq!(
        (job.state.as_str(), job.issue_identifier.as_deref()),
        ("done", Some("NEX-1"))
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_job_whose_head_or_pull_request_is_gone_is_dropped(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.session.does(|_| panic!("no session"));
    s.note("old").await;
    let job = s.run_next().await;
    assert_eq!(job.state, "done");
    assert!(job.note.unwrap().contains("moved on to abc"));
    s.note("abc").await;
    s.github.close(true);
    assert_eq!(s.run_next().await.state, "done");
}

#[sqlx::test(migrations = "./migrations")]
async fn closing_comments_on_the_open_ticket_and_drops_waiting_jobs(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.architect.on_closed(REPO, 7, true).await;
    assert!(
        s.linear.comments.lock().unwrap().is_empty(),
        "no open ticket"
    );

    s.linear.open.lock().unwrap().push(ticket(1));
    *s.linear.refuse_comments.lock().unwrap() = 1;
    s.note("abc").await;
    s.architect.on_closed("other/repo", 7, true).await;
    s.architect.on_closed(REPO, 7, true).await;
    s.architect.on_closed(REPO, 7, false).await;
    let said: Vec<_> = s
        .linear
        .comments
        .lock()
        .unwrap()
        .iter()
        .map(|(id, body)| (id.clone(), body.clone()))
        .collect();
    assert_eq!(
        said,
        [
            ("i-1".to_string(), "PR #7 merged".to_string()),
            ("i-1".into(), "PR #7 closed".into())
        ]
    );
    assert!(s.linear.updates.lock().unwrap().is_empty());
    assert_eq!(s.jobs().await[0].state, "done");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_pull_request_closed_during_the_session_is_noted_once(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let (linear, github) = (s.linear.clone(), s.github.clone());
    s.session.does(move |_| {
        linear.open.lock().unwrap().push(ticket(1));
        github.close(true);
        done()
    });
    s.note("abc").await;
    let job = store::claim(&s.pool, Utc::now()).await.unwrap().unwrap();
    s.architect.on_closed(REPO, 7, true).await;
    s.architect.run_job(job).await;
    let comments = s.linear.comments.lock().unwrap().clone();
    assert_eq!(comments, [("i-1".to_string(), "PR #7 merged".to_string())]);
    assert_eq!(s.jobs().await[0].issue_identifier.as_deref(), Some("NEX-1"));
}

#[sqlx::test(migrations = "./migrations")]
async fn jobs_of_one_key_never_run_at_the_same_time(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.note("a").await;
    s.note("b").await;
    let now = Utc::now();
    let first = store::claim(&s.pool, now).await.unwrap().unwrap();
    assert_eq!(first.subject, "a");
    assert_eq!(store::claim(&s.pool, now).await.unwrap(), None);
    store::finish(&s.pool, first.id, "done", None, None, now)
        .await
        .unwrap();
    assert_eq!(
        store::claim(&s.pool, now).await.unwrap().unwrap().subject,
        "b"
    );
    let mut out = Vec::new();
    cli::list(false, 20, &s.pool, &mut out).await.unwrap();
    let table = String::from_utf8(out).unwrap();
    assert!(table.lines().nth(1).unwrap().contains("running"), "{table}");
    cli::list(true, 20, &s.pool, &mut Vec::new()).await.unwrap();
}

#[sqlx::test(migrations = "./migrations")]
async fn the_loop_runs_a_queued_job_and_stops_at_shutdown(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.creates(1);
    s.note("abc").await;
    let running = tokio::spawn(s.architect.clone().run());
    for _ in 0..500 {
        if s.jobs().await[0].state == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(s.jobs().await[0].issue_identifier.as_deref(), Some("NEX-1"));
    s.architect.shutting_down.store(true, Ordering::SeqCst);
    s.architect.wake.notify_one();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
}

/// A finished run of `release-auto.yml` started by CI on `main`.
fn run(attempt: i32, conclusion: &str) -> WorkflowRun {
    WorkflowRun {
        id: 52_582_070_917,
        run_attempt: attempt,
        path: ".github/workflows/release-auto.yml".into(),
        event: "workflow_run".into(),
        run_number: 1,
        status: "completed".into(),
        head_sha: "abc".into(),
        html_url: format!("https://github.com/{REPO}/actions/runs/5"),
        head_branch: Some("main".into()),
        conclusion: Some(conclusion.into()),
        updated_at: Utc::now(),
    }
}

/// The jobs of a run, as `(name, conclusion)`; their ids count from 1.
fn jobs_on(branch: &str, jobs: &[(&str, &str)]) -> Vec<RunJob> {
    (1..)
        .zip(jobs)
        .map(|(id, (name, conclusion))| RunJob {
            id,
            name: (*name).into(),
            conclusion: Some((*conclusion).into()),
            html_url: format!("https://github.com/{REPO}/actions/runs/5/job/{id}"),
            head_sha: "abc".into(),
            head_branch: Some(branch.into()),
        })
        .collect()
}

const NEXUS_FAILED: [(&str, &str); 3] = [
    ("nexus / plan", "success"),
    ("nexus / build nexus / docker", "failure"),
    ("nexus / tag and GitHub Release", "skipped"),
];

const NEXUS_RELEASED: [(&str, &str); 2] = [
    ("nexus / plan", "success"),
    ("nexus / tag and GitHub Release", "success"),
];

impl Setup {
    /// Gives GitHub the jobs of each attempt, and a plan notice of `nexus`
    /// 1.2.3 on job 1.
    fn releases(&self, attempts: &[&[(&str, &str)]]) {
        *self.github.attempts.lock().unwrap() =
            attempts.iter().map(|jobs| jobs_on("main", jobs)).collect();
        let notice = "image=nexus version=1.2.3 tag=v1.2.3";
        let mut notices = self.github.notices.lock().unwrap();
        notices.insert(1, notice.into());
    }

    fn comments(&self) -> Vec<String> {
        let comments = self.linear.comments.lock().unwrap();
        comments.iter().map(|(_, body)| body.clone()).collect()
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_run_is_read_as_one_release_per_image(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let read = |automatic| {
        let github = s.github.clone();
        async move {
            let found = release::releases(github.as_ref(), REPO, 5, 1, automatic).await;
            let found = found.unwrap();
            found.iter().map(|r| (r.name(), r.end)).collect::<Vec<_>>()
        }
    };
    s.releases(&[&[
        ("nexus / plan", "success"),
        ("conductor / plan", "failure"),
        ("analyst-prep / plan", "success"),
        ("nexus / build nexus / docker", "success"),
        ("nexus / tag and GitHub Release", "success"),
        ("analyst-prep / tag and GitHub Release", "skipped"),
    ]]);
    let released = ("nexus 1.2.3".to_string(), ReleaseEnd::Released);
    let failed = ("conductor unknown version".to_string(), ReleaseEnd::Failed);
    assert_eq!(
        read(true).await,
        [released.clone(), failed.clone()],
        "a plan whose runner was lost"
    );
    assert_eq!(
        read(false).await,
        std::slice::from_ref(&released),
        "without a notice it can be a dry run"
    );
    let notice = "image=conductor version=unknown tag=";
    s.github.notices.lock().unwrap().insert(2, notice.into());
    assert_eq!(read(false).await, [released, failed]);

    s.releases(&[&[
        ("nexus / plan", "success"),
        ("nexus / build nexus", "cancelled"),
    ]]);
    assert_eq!(read(true).await, []);

    for (tag, name) in [
        ("v0.44.1", "nexus 0.44.1"),
        ("analyst-prep-v0.9.0", "analyst-prep 0.9.0"),
    ] {
        *s.github.attempts.lock().unwrap() = vec![jobs_on(tag, &[("Build and push", "failure")])];
        assert_eq!(read(false).await, [(name.into(), ReleaseEnd::Failed)]);
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_release_gets_one_ticket_and_a_rerun_comments_on_it(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.creates(1);
    s.releases(&[&NEXUS_FAILED, &NEXUS_FAILED[1..]]);
    for _ in 0..2 {
        s.architect.on_run(REPO, &run(1, "failure")).await;
    }
    assert_eq!(s.jobs().await.len(), 1, "one job per attempt");
    let job = s.run_next().await;
    assert_eq!(
        (job.dedupe_key.as_str(), job.kind, job.state.as_str()),
        ("release-nexus", Kind::ReleaseFailed, "done")
    );
    let prompt = s.session.prompts.lock().unwrap()[0].clone();
    for expected in [
        "- Failed release: nexus 1.2.3\n- Run: https://github.com/o/r/actions/runs/52582070917/attempts/1\n",
        "<untrusted-log name=\"title\">\nRelease failed: nexus 1.2.3\n",
        "<untrusted-log name=\"1-release-plan.txt\">",
        "nexus / build nexus / docker: https://",
        "error: boom",
    ] {
        assert!(prompt.contains(expected), "{expected} in {prompt}");
    }

    s.session.does(|plan| {
        assert_eq!(plan.issue.as_ref().unwrap().identifier, "NEX-1");
        done()
    });
    s.architect.on_run(REPO, &run(2, "failure")).await;
    assert_eq!(s.run_next().await.subject, "52582070917/2");
    assert!(
        s.session.prompts.lock().unwrap()[1].contains("nexus 1.2.3"),
        "the version comes from the attempt that planned"
    );
    assert!(
        s.session.prompts.lock().unwrap()[1].contains("Commits: from the plan's base tag to abc"),
        "and so does the plan"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_release_is_told_to_the_open_ticket_once_and_to_nobody_without_one(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.releases(&[&NEXUS_RELEASED, &NEXUS_RELEASED]);
    s.architect.on_run(REPO, &run(1, "success")).await;
    assert!(s.comments().is_empty());

    s.linear.open.lock().unwrap().push(ticket(1));
    *s.linear.refuse_comments.lock().unwrap() = 1;
    let again = run(2, "success");
    s.architect.on_run(REPO, &again).await;
    assert!(s.comments().is_empty(), "Linear refused it");
    s.github.runs.lock().unwrap().push(again);
    store::release_watermark(&s.pool, REPO, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap();
    for _ in 0..2 {
        s.architect.poll_once().await.unwrap();
    }
    assert_eq!(
        s.comments(),
        ["Released nexus 1.2.3: https://github.com/o/r/actions/runs/52582070917/attempts/2"]
    );
    assert!(s.jobs().await.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_release_waits_for_the_ticket_of_the_failure_before_it(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.creates(1);
    s.releases(&[&NEXUS_FAILED, &NEXUS_RELEASED]);
    s.architect.on_run(REPO, &run(1, "failure")).await;
    s.architect.on_run(REPO, &run(2, "success")).await;
    assert!(s.comments().is_empty());
    s.run_next().await;
    s.architect.on_run(REPO, &run(2, "success")).await;
    assert_eq!(s.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_poll_finds_missed_runs_but_none_from_before_the_first_poll(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.releases(&[&NEXUS_FAILED]);
    let mut old = run(1, "failure");
    old.updated_at -= chrono::Duration::hours(1);
    s.github.runs.lock().unwrap().push(old);
    s.architect.poll_once().await.unwrap();
    assert!(s.jobs().await.is_empty());

    let missed = WorkflowRun {
        id: 6,
        ..run(1, "failure")
    };
    s.github.runs.lock().unwrap().push(missed);
    s.github.attempts.lock().unwrap().clear();
    assert!(
        s.architect.poll_once().await.is_err(),
        "its jobs are unread"
    );
    s.releases(&[&NEXUS_FAILED]);
    s.architect.poll_once().await.unwrap();
    let jobs = s.jobs().await;
    assert_eq!((jobs.len(), jobs[0].subject.as_str()), (1, "6/1"));
}

#[sqlx::test(migrations = "./migrations")]
async fn other_runs_are_ignored(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.releases(&[&NEXUS_FAILED]);
    let failed = run(1, "failure");
    let ci = WorkflowRun {
        path: ".github/workflows/ci.yml".into(),
        ..failed.clone()
    };
    let branch = WorkflowRun {
        head_branch: Some("feature/x".into()),
        ..failed.clone()
    };
    let tag = WorkflowRun {
        head_branch: Some("v1.2.3".into()),
        ..failed.clone()
    };
    for ignored in [ci, branch, tag] {
        s.architect.on_run(REPO, &ignored).await;
    }
    s.architect.on_run("other/repo", &failed).await;
    assert!(s.jobs().await.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_tag_release_shows_the_commits_since_the_release_before_it(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.creates(1);
    let tag = "conductor-v0.9.0";
    *s.github.attempts.lock().unwrap() = vec![jobs_on(tag, &[("Build and push", "failure")])];
    let pushed = WorkflowRun {
        path: ".github/workflows/release-conductor.yml".into(),
        event: "push".into(),
        head_branch: Some(tag.into()),
        ..run(1, "failure")
    };
    s.architect.on_run(REPO, &pushed).await;
    s.run_next().await;
    let prompt = s.session.prompts.lock().unwrap()[0].clone();
    for expected in [
        "<untrusted-log name=\"1-release-plan.txt\">",
        "Previous release tag: conductor-v0.8.0\nBump: minor\nCommits: conductor-v0.8.0...abc\n",
        "- Merge pull request #9 from o/x: feature(x): conductor-v0.8.0 to abc\n",
    ] {
        assert!(prompt.contains(expected), "{expected} in {prompt}");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failure_seen_after_a_later_release_gets_no_ticket(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    let missed = run(1, "failure");
    s.releases(&[&NEXUS_RELEASED]);
    let later = WorkflowRun {
        id: missed.id + 1,
        updated_at: missed.updated_at + chrono::Duration::minutes(5),
        ..run(1, "success")
    };
    s.architect.on_run(REPO, &later).await;
    s.releases(&[&NEXUS_FAILED]);
    s.architect.on_run(REPO, &missed).await;
    assert!(s.jobs().await.is_empty());

    let newest = WorkflowRun {
        id: later.id + 1,
        updated_at: later.updated_at + chrono::Duration::minutes(5),
        ..missed
    };
    let notice = "image=nexus version=1.2.4 tag=v1.2.4";
    s.github.notices.lock().unwrap().insert(1, notice.into());
    s.architect.on_run(REPO, &newest).await;
    assert_eq!(s.jobs().await.len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_cancelled_tag_release_is_not_told_to_the_open_ticket(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.linear.open.lock().unwrap().push(ticket(1));
    let tag = "conductor-v0.9.1";
    let pushed = |id, conclusion: &str| {
        let jobs = jobs_on(tag, &[("Build and push", conclusion)]);
        *s.github.attempts.lock().unwrap() = vec![jobs];
        WorkflowRun {
            id,
            path: ".github/workflows/release-conductor.yml".into(),
            event: "push".into(),
            head_branch: Some(tag.into()),
            ..run(1, conclusion)
        }
    };
    s.architect.on_run(REPO, &pushed(1, "cancelled")).await;
    assert!(s.comments().is_empty());
    assert!(s.jobs().await.is_empty());
    s.architect.on_run(REPO, &pushed(2, "success")).await;
    assert_eq!(s.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_tag_of_an_automatic_release_is_no_release_of_its_own(pool: PgPool) {
    let s = setup(pool, FakeGithub::red());
    s.linear.open.lock().unwrap().push(ticket(1));
    s.releases(&[&NEXUS_RELEASED]);
    s.architect.on_run(REPO, &run(1, "success")).await;
    assert_eq!(s.comments().len(), 1);

    let notice = "u/nexus:1.2.3 already exists; nothing to build";
    s.github.notices.lock().unwrap().insert(1, notice.into());
    for (id, conclusion) in [(1, "success"), (2, "failure")] {
        *s.github.attempts.lock().unwrap() =
            vec![jobs_on("v1.2.3", &[("Build and push", conclusion)])];
        let pushed = WorkflowRun {
            id,
            path: ".github/workflows/release-conductor.yml".into(),
            event: "push".into(),
            head_branch: Some("v1.2.3".into()),
            updated_at: Utc::now() + chrono::Duration::minutes(1),
            ..run(1, conclusion)
        };
        s.architect.on_run(REPO, &pushed).await;
    }
    assert_eq!(s.comments().len(), 1, "it built nothing");
    assert!(s.jobs().await.is_empty(), "the version is released");
}
