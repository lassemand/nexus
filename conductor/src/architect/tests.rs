use super::testing::*;
use super::*;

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

    s.github.pull.lock().unwrap()["head"]["sha"] = json!("def");
    s.session.does(|plan| {
        assert_eq!(plan.issue.as_ref().unwrap()["identifier"], "NEX-1");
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
        let mut wrong = ticket(1);
        wrong["state"]["type"] = json!("unstarted");
        wrong["assignee"] = Value::Null;
        wrong["labels"]["nodes"] = json!([{ "id": "l-dep" }, { "id": "l-session" }]);
        linear.open.lock().unwrap().push(wrong);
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
