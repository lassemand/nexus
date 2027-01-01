//! Dispatcher behaviour that manual testing does not reveal: two runs in one
//! session, the concurrency cap being exceeded, and events lost across a
//! restart. Measured from the fake claude's log rather than from internals.

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use common::{git, linear_event, max_overlap, Harness};
use conductor::registry::{GroupKey, GroupState, RunResult};
use conductor::EventSink;
use sqlx::PgPool;

/// Generous enough for slow CI, short enough to fail fast.
/// How long any test may wait for work it expects to happen.
///
/// A ceiling for contention, not an expected duration: these suites run ~19
/// database-backed tests at once on a two-core runner, each spawning git and a
/// bash fake, and observed wall-clock time for this suite has ranged from 4s to
/// 31s on identical code. A wrong assertion still fails immediately — only
/// "the work never happened" waits this out — so a high ceiling costs nothing
/// when things work and stops a loaded runner being reported as a bug.
const PATIENCE: Duration = Duration::from_secs(60);

fn group(name: &str) -> GroupKey {
    GroupKey::Named(name.into())
}

// ── serialisation within a group ─────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn runs_in_one_group_never_overlap_and_keep_order(pool: PgPool) {
    let h = Harness::new(pool).with_fake(80, 0, None, false);
    let (_d, sink) = h.start();

    for n in 1..=3 {
        sink.submit(linear_event(
            &format!("NEX-{n}"),
            "serial",
            Some(&format!("d{n}")),
        ));
    }

    assert!(
        h.wait_for_runs(3, PATIENCE).await,
        "expected 3 runs, saw {:?}",
        h.starts().len()
    );

    // The whole point: one session is never driven by two processes at once.
    assert_eq!(
        max_overlap(&h.runs()),
        1,
        "runs in a group must not overlap"
    );

    let starts = h.starts();
    let issues: Vec<String> = starts
        .iter()
        .map(|r| {
            let prompt = r.argv.last().cloned().unwrap_or_default();
            prompt
        })
        .collect();
    assert!(issues[0].contains("NEX-1"), "first run was {:?}", issues[0]);
    assert!(issues[1].contains("NEX-2"));
    assert!(issues[2].contains("NEX-3"));

    // One live session serves the whole set: started once, then pasted into.
    let (first_id, first_resumed) = starts[0].session().expect("session arg");
    assert!(!first_resumed, "the first run must not resume");
    assert_eq!(h.fake.started.lock().unwrap().len(), 1, "one tmux session");
    // Fresh (--session-id) and resumed (--resume) runs both carry the model.
    for run in &starts {
        assert_eq!(run.model(), Some("sonnet"), "argv was {:?}", run.argv);
    }
    for later in &starts[1..] {
        let (id, _) = later.session().expect("session arg");
        assert_eq!(id, first_id, "the session id must be stable across runs");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_lost_first_enter_is_resent_until_the_turn_starts(pool: PgPool) {
    // The production failure this encodes: Claude Code's TUI did not act on the
    // Enter that arrived with the paste, so every task sat unsent in the
    // composer and delivery timed out. Sending Enter again submitted it.
    let h = Harness::new(pool).with_fake(60, 0, None, false);
    *h.fake.swallow_enters.lock().unwrap() = 1;
    let (_d, sink) = h.start();

    sink.submit(linear_event("NEX-1", "lost-enter", Some("d1")));

    assert!(
        h.wait_for_runs(1, PATIENCE).await,
        "a swallowed first Enter must not cost the delivery"
    );
    let key = group("lost-enter");
    assert!(
        h.group(&key)
            .await
            .expect("group")
            .delivery_blocked
            .is_none(),
        "delivery must not be blocked once a later Enter lands"
    );
    // The crucial half: the text was pasted once. Re-pasting could run a task
    // twice, which is why only the Enter is repeated.
    let pastes = h.fake.delivered.lock().unwrap().len();
    assert_eq!(pastes, 1, "the prompt must be pasted exactly once");
}

// ── the global cap ───────────────────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn concurrency_is_capped_across_groups(pool: PgPool) {
    let h = Harness::new(pool).with_fake(300, 0, None, false);
    let (_d, sink) = h.start();

    for n in 0..8 {
        sink.submit(linear_event(
            &format!("NEX-{n}"),
            &format!("grp-{n}"),
            Some(&format!("d{n}")),
        ));
    }

    assert!(
        h.wait_for_runs(8, PATIENCE).await,
        "all 8 groups should finish"
    );
    assert!(
        max_overlap(&h.runs()) <= 5,
        "cap is 5, observed {}",
        max_overlap(&h.runs())
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_lower_cap_is_respected(pool: PgPool) {
    let h = Harness::new(pool)
        .with_max_sessions(2)
        .with_fake(250, 0, None, false);
    let (_d, sink) = h.start();

    for n in 0..5 {
        sink.submit(linear_event(
            &format!("NEX-{n}"),
            &format!("grp-{n}"),
            Some(&format!("d{n}")),
        ));
    }

    // Every run must finish before overlap can be measured at all, so this is
    // the test most exposed to a loaded runner. See PATIENCE.
    assert!(h.wait_for_runs(5, PATIENCE).await);
    assert!(
        max_overlap(&h.runs()) <= 2,
        "observed {}",
        max_overlap(&h.runs())
    );
}

// ── idempotency ──────────────────────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn a_repeated_delivery_runs_once(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let (_d, sink) = h.start();

    sink.submit(linear_event("NEX-1", "dedup", Some("same")));
    sink.submit(linear_event("NEX-1", "dedup", Some("same")));

    assert!(h.wait_for_runs(1, PATIENCE).await);
    // Give any second run time to appear before concluding it did not.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.starts().len(),
        1,
        "a duplicate delivery must not run twice"
    );
}

// ── worktrees ────────────────────────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn each_group_runs_in_its_own_worktree(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let (_d, sink) = h.start();

    sink.submit(linear_event("NEX-1", "alpha", Some("d1")));
    sink.submit(linear_event("NEX-2", "beta", Some("d2")));
    assert!(h.wait_for_runs(2, PATIENCE).await);

    let starts = h.starts();
    let mut dirs: Vec<String> = starts.iter().map(|r| r.cwd.clone()).collect();
    dirs.sort();
    dirs.dedup();
    assert_eq!(dirs.len(), 2, "two groups must not share a checkout");

    for run in &starts {
        // Each worktree needs its own build cache, or parallel runs serialise on
        // cargo's lock.
        let expected = format!("{}/target", run.cwd);
        assert_eq!(run.env_cargo_target_dir.as_deref(), Some(expected.as_str()));

        let branch = git(
            std::path::Path::new(&run.cwd),
            &["branch", "--show-current"],
        );
        assert!(
            branch.trim().starts_with("agent/"),
            "on branch {}",
            branch.trim()
        );
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn an_existing_agent_branch_is_checked_out_not_recreated(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    // The branch exists in the repo but has no worktree.
    git(&h.repo, &["branch", "agent/reuse"]);

    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "reuse", Some("d1")));

    assert!(
        h.wait_for_runs(1, PATIENCE).await,
        "the run should not fail on an existing branch"
    );
    let run = &h.starts()[0];
    let branch = git(
        std::path::Path::new(&run.cwd),
        &["branch", "--show-current"],
    );
    assert_eq!(branch.trim(), "agent/reuse");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_foreign_directory_at_the_worktree_path_is_left_alone(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    // Something that is not a worktree, holding work that must not be destroyed.
    let squatter = h.worktrees.join("squat");
    std::fs::create_dir_all(&squatter).expect("mkdir");
    std::fs::write(squatter.join("precious.txt"), "do not delete").expect("write");

    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "squat", Some("d1")));

    // The run cannot proceed, but the group must not be left wedged.
    let key = group("squat");
    // Wait for the terminal state instead of assuming a fixed delay reaches it.
    // The start path has to fail, record StartFailed and reset the group, and
    // 1.2s was not enough on a loaded runner: the assertion read the group while
    // it was still `Starting` and failed there rather than on anything real.
    assert!(
        h.wait_for_state(&key, PATIENCE, |s| matches!(s, GroupState::NoSession))
            .await,
        "the group must not stay Starting"
    );
    // Only now is "nothing was spawned" a settled fact rather than a race.
    assert!(h.starts().is_empty(), "nothing should have been spawned");
    assert_eq!(
        std::fs::read_to_string(squatter.join("precious.txt")).expect("still there"),
        "do not delete",
        "the directory's contents must be untouched"
    );
    let group = h.group(&key).await.expect("group exists");
    assert_eq!(
        group.last_run.expect("an outcome").result,
        RunResult::StartFailed
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn branches_created_by_the_agent_are_recorded(pool: PgPool) {
    // Routing a later PR comment back here depends on having seen the branch.
    let h = Harness::new(pool).with_fake(50, 0, Some("git checkout -b feature/x"), false);
    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "branches", Some("d1")));

    assert!(h.wait_for_runs(1, PATIENCE).await);
    let key = group("branches");

    // Branches are recorded when the run completes, so poll for it.
    let mut branches = Default::default();
    for _ in 0..100 {
        if let Some(g) = h.group(&key).await {
            if g.branches.iter().any(|b| b == "feature/x") {
                branches = g.branches;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        branches.contains("feature/x"),
        "the agent's own branch must be recorded for later PR routing; saw {branches:?}"
    );
    assert!(
        branches.iter().any(|b| b.starts_with("agent/")),
        "the branch the worktree started on must be kept too; saw {branches:?}"
    );
}

// ── failure and timeout ──────────────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn a_session_that_never_starts_is_recorded_and_backed_off(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.start_timeout = Duration::from_millis(300);
    h.config.start_backoff = Duration::from_secs(60);
    h.fake
        .send_session_start
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "failing", Some("d1")));
    let key = group("failing");

    assert!(
        h.wait_for_group(&key, PATIENCE, |g| {
            g.last_run
                .as_ref()
                .is_some_and(|o| o.result == RunResult::StartFailed)
        })
        .await,
        "the failed start should be recorded"
    );
    // Not retried in a loop, and the event is kept for later.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        h.fake.started.lock().unwrap().len(),
        1,
        "no retry while backed off"
    );
    assert!(h.fake.killed.lock().unwrap().contains(&key.slug()));
    let g = h.group(&key).await.expect("group");
    assert_eq!(g.state, GroupState::NoSession);
    assert_eq!(g.pending.len(), 1, "the event stays queued");
}

#[sqlx::test(migrations = "./migrations")]
async fn an_unconfirmed_paste_halts_delivery_and_is_never_repeated(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(50, 0, None, false);
    h.config.deliver_timeout = Duration::from_millis(300);
    h.fake
        .send_prompt_submit
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (_d, sink) = h.start();
    let key = group("blocked");
    sink.submit(linear_event("NEX-1", "blocked", Some("d1")));

    assert!(
        h.wait_for_group(&key, PATIENCE, |g| g.delivery_blocked.is_some())
            .await,
        "an unconfirmed paste must block the set"
    );
    sink.submit(linear_event("NEX-2", "blocked", Some("d2")));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        h.fake.delivered.lock().unwrap().len(),
        1,
        "never pasted twice"
    );
    assert_eq!(h.group(&key).await.expect("group").pending.len(), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_human_typing_while_ready_is_a_human_turn(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let (_d, sink) = h.start();
    let key = group("human");
    sink.submit(linear_event("NEX-1", "human", Some("d1")));
    // Ready *and* done: the session is briefly Ready before the task is pasted.
    assert!(
        h.wait_for_group(&key, PATIENCE, |g| matches!(
            g.state,
            GroupState::Ready { .. }
        ) && !g.issues.is_empty())
            .await
    );

    h.fake.hook(&key.slug(), "UserPromptSubmit").await;
    let g = h.group(&key).await.expect("group");
    assert!(matches!(
        g.state,
        GroupState::Busy {
            delivered_event: None,
            ..
        }
    ));
    // Nothing is pasted into a busy set.
    sink.submit(linear_event("NEX-2", "human", Some("d2")));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.fake.delivered.lock().unwrap().len(), 1);

    h.fake.hook(&key.slug(), "Stop").await;
    assert!(
        h.wait_for(PATIENCE, |hh| hh.fake.delivered.lock().unwrap().len() == 2)
            .await
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn the_live_session_limit_evicts_the_idlest_unattached_session(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(30, 0, None, false);
    h.config.max_live_sessions = 2;
    let (_d, sink) = h.start();
    for name in ["one", "two"] {
        sink.submit(linear_event(&format!("NEX-{name}"), name, Some(name)));
        let key = group(name);
        assert!(
            h.wait_for_group(&key, PATIENCE, |g| matches!(
                g.state,
                GroupState::Ready { .. }
            ) && !g.issues.is_empty())
                .await
        );
    }
    // "one" is attached and "two" is more recent: only "one" is idlest, but it
    // is protected, so "two" goes.
    h.fake.set_clients("one", &["viewer"]);
    sink.submit(linear_event("NEX-three", "three", Some("three")));
    assert!(
        h.wait_for_group(&group("three"), PATIENCE, |g| !g.issues.is_empty())
            .await
    );
    assert!(h.fake.has("one"), "an attached session is never evicted");
    assert!(!h.fake.has("two"), "the idle unattached one made room");
    assert_eq!(h.state_of(&group("two")).await, Some(GroupState::NoSession));
}

#[sqlx::test(migrations = "./migrations")]
async fn a_run_that_ignores_sigterm_is_killed_and_recorded_as_timed_out(pool: PgPool) {
    let h = Harness::new(pool)
        .with_run_timeout(Duration::from_millis(400))
        // Sleeps far past the timeout and refuses to stop politely.
        .with_fake(10_000, 0, None, true);
    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "timeout", Some("d1")));

    let key = group("timeout");

    // Poll the registry until the outcome lands.
    let mut outcome = None;
    for _ in 0..150 {
        if let Some(g) = h.group(&key).await {
            if let Some(o) = g.last_run.clone() {
                outcome = Some(o);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let outcome = outcome.expect("the run should have been stopped and recorded");
    assert_eq!(outcome.result, RunResult::TimedOut);

    // Escape was tried first; the fake ignores it and never sends Stop, so the
    // session is killed after the grace period and the event is not re-queued.
    assert!(
        h.wait_for_state(&key, PATIENCE, |s| *s == GroupState::NoSession)
            .await
    );
    assert_eq!(*h.fake.interrupted.lock().unwrap(), vec![key.slug()]);
    assert!(h.fake.killed.lock().unwrap().contains(&key.slug()));
    assert!(h.group(&key).await.expect("group").pending.is_empty());
}

// ── state changed from outside the process ───────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn an_attached_group_waits_until_it_is_idle_again(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let key = group("attached");

    // Create the group and mark it Attached, as the CLI would from another
    // process, using this process's own pid so it looks alive.
    {
        let mut txn = h.registry.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("create");
        txn.commit().await.expect("commit");
    }
    sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Attached {
            pid: std::process::id(),
            // Must be this process's real start time: on Linux the registry
            // verifies it against /proc, and a fabricated value would be read as
            // a recycled pid, resetting the group and defeating the test.
            started_at: live_process_start(std::process::id()),
        }))
        .execute(&h.pool)
        .await
        .expect("set attached");

    let (_d, sink) = h.start();
    sink.submit(linear_event("NEX-1", "attached", Some("d1")));

    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        h.starts().is_empty(),
        "an attached group must not be started"
    );

    // Release it; the periodic re-scan should pick the event up without being told.
    sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Idle))
        .execute(&h.pool)
        .await
        .expect("set idle");

    assert!(
        h.wait_for_runs(1, PATIENCE).await,
        "the re-scan should have found the released group"
    );
}

// ── shutdown and recovery ────────────────────────────────────────────────────

#[sqlx::test(migrations = "./migrations")]
async fn shutdown_refuses_webhooks_and_stops_runs_without_requeueing(pool: PgPool) {
    let h = Harness::new(pool)
        .with_shutdown_grace(Duration::from_millis(200))
        .with_fake(10_000, 0, None, true);
    let (dispatcher, sink) = h.start();
    sink.submit(linear_event("NEX-1", "draining", Some("d1")));

    // Wait until the run is actually in flight.
    assert!(
        h.wait_for(PATIENCE, |hh| !hh.starts().is_empty()).await,
        "a run should have started"
    );

    Arc::clone(&dispatcher).shutdown().await;
    assert!(
        h.shutting_down.load(Ordering::SeqCst),
        "draining must be visible to the HTTP layer so it can answer 503"
    );

    let group = h.group(&group("draining")).await.expect("group");
    assert!(
        group.pending.is_empty(),
        "an interrupted event must not be re-queued; re-running it could open a duplicate PR"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_dispatcher_picks_up_events_left_by_a_crashed_one(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);

    // Queue work without ever running a scheduler: the shape a crash leaves.
    for n in 1..=3 {
        let key = group(&format!("crash-{n}"));
        let mut txn = h.registry.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("create");
        txn.enqueue(
            &key,
            &linear_event(&format!("NEX-{n}"), &format!("crash-{n}"), None),
        )
        .await
        .expect("enqueue");
        txn.commit().await.expect("commit");
    }

    let (_d, _sink) = h.start();
    assert!(
        h.wait_for_runs(3, PATIENCE).await,
        "a restart must not lose accepted events"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_group_left_running_on_a_dead_pid_is_recovered(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let key = group("dead");

    // A process that has certainly exited.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn");
    let dead_pid = child.id();
    child.wait().expect("wait");

    {
        let mut txn = h.registry.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("create");
        txn.enqueue(&key, &linear_event("NEX-1", "dead", None))
            .await
            .expect("enqueue");
        txn.commit().await.expect("commit");
    }
    sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Running {
            pid: dead_pid,
            started_at: chrono::Utc::now(),
        }))
        .execute(&h.pool)
        .await
        .expect("set running");

    let (_d, _sink) = h.start();
    assert!(
        h.wait_for_runs(1, PATIENCE).await,
        "the dead run should be reset and its event run"
    );
}

/// Wall-clock start time of a running process, as the registry computes it.
///
/// Duplicated in the test rather than exposed from the crate: the point is to
/// build a record the production code will *accept*, so deriving it the same way
/// from the same source is the honest way to do it.
#[cfg(target_os = "linux")]
fn live_process_start(pid: u32) -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("/proc stat");
    // Field 2 is the command and may contain spaces and parens, so start after
    // the last ')'. The remainder begins at field 3, so field 22 is index 19.
    let ticks: u64 = stat
        .rsplit_once(')')
        .expect("comm")
        .1
        .split_whitespace()
        .nth(19)
        .expect("starttime")
        .parse()
        .expect("numeric");
    let hz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .expect("sysconf")
        .expect("clk_tck") as u64;
    let btime: i64 = std::fs::read_to_string("/proc/stat")
        .expect("/proc/stat")
        .lines()
        .find_map(|l| l.strip_prefix("btime "))
        .expect("btime")
        .trim()
        .parse()
        .expect("numeric");
    chrono::Utc
        .timestamp_opt(btime + (ticks / hz) as i64, 0)
        .single()
        .expect("valid time")
}

/// On macOS there is no `/proc`, so liveness is `kill(pid, 0)` alone and any
/// recorded start time is accepted.
#[cfg(not(target_os = "linux"))]
fn live_process_start(_pid: u32) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

#[sqlx::test(migrations = "./migrations")]
async fn a_group_running_on_a_live_process_is_left_alone(pool: PgPool) {
    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let key = group("live");

    // Something genuinely running, with the start time the registry will verify.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 5"])
        .spawn()
        .expect("spawn");
    let live_pid = child.id();
    let started_at = live_process_start(live_pid);

    {
        let mut txn = h.registry.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("create");
        txn.enqueue(&key, &linear_event("NEX-1", "live", None))
            .await
            .expect("enqueue");
        txn.commit().await.expect("commit");
    }
    sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Running {
            pid: live_pid,
            started_at,
        }))
        .execute(&h.pool)
        .await
        .expect("set running");

    let (_d, _sink) = h.start();
    tokio::time::sleep(Duration::from_millis(1000)).await;

    // Starting a second run here would mean two processes driving one session.
    assert!(
        h.starts().is_empty(),
        "a group whose process is still alive must not be started again"
    );
    let group = h.group(&key).await.expect("group");
    assert!(
        matches!(group.state, GroupState::Running { .. }),
        "state was {:?}",
        group.state
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[sqlx::test(migrations = "./migrations")]
async fn a_webhook_posted_to_the_router_reaches_a_run(pool: PgPool) {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let h = Harness::new(pool).with_fake(50, 0, None, false);
    let (_dispatcher, sink) = h.start();

    let router = conductor::http::router(conductor::http::AppState {
        sink: Arc::new(sink),
        shutting_down: Arc::clone(&h.shutting_down),
        intake: conductor::intake::Intake {
            github_webhook_secret: None,
            watched_github_users: vec!["lassemand".into()],
            review_bot_login: None,
            review_label: "review".into(),
        },
    });

    // A real transition into Todo, as Linear would send it.
    let payload = serde_json::json!({
        "action": "create",
        "type": "Issue",
        "data": {
            "identifier": "NEX-500",
            "title": "end to end",
            "description": "d",
            "state": { "name": "Todo" },
            "labels": [{ "name": "session:e2e" }]
        }
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header("content-type", "application/json")
                .header("Linear-Delivery", "e2e-1")
                .body(Body::from(payload.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        h.wait_for_runs(1, PATIENCE).await,
        "a posted webhook should end in a run"
    );
    let run = &h.starts()[0];
    assert!(
        run.argv.last().expect("prompt").contains("NEX-500"),
        "the prompt should carry the issue"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_turn_whose_session_vanished_is_resumed_in_the_same_conversation(pool: PgPool) {
    let mut h = Harness::new(pool).with_fake(60_000, 0, None, false);
    let resume = conductor::recovery::ResumeSettings {
        delay: Duration::from_millis(300),
        max: 2,
    };
    h.config.resume = resume;
    h.registry = h.registry.clone().with_resume(resume);
    let (_d, sink) = h.start();
    let key = group("vanish");

    sink.submit(linear_event("NEX-1", "vanish", Some("d1")));
    assert!(
        h.wait_for_state(&key, PATIENCE, |s| matches!(s, GroupState::Busy { .. }))
            .await,
        "the task never started"
    );
    let first = h.fake.session_argv("vanish").expect("session");
    h.fake.crash("vanish");

    assert!(
        h.wait_for(PATIENCE, |h| h.fake.delivered.lock().unwrap().len() >= 2)
            .await,
        "the lost turn was never resumed"
    );
    let delivered = h.fake.delivered.lock().unwrap().clone();
    let (_, prompt) = &delivered[1];
    assert!(
        prompt.starts_with("<conductor-resume issue=\"NEX-1\""),
        "{prompt}"
    );
    assert!(prompt.contains("session vanished"), "{prompt}");
    assert!(
        prompt.contains(&delivered[0].1),
        "the original task follows the preamble"
    );

    let second = h.fake.session_argv("vanish").expect("restarted session");
    let id = |argv: &[String]| {
        let i = argv
            .iter()
            .position(|a| a == "--session-id" || a == "--resume")
            .expect("session flag");
        (argv[i].clone(), argv[i + 1].clone())
    };
    assert_eq!(first.iter().filter(|a| *a == "--resume").count(), 0);
    assert_eq!(id(&second), ("--resume".to_string(), id(&first).1));
    assert!(
        second.contains(&"sonnet".to_string()),
        "the set's model again"
    );
    let g = h.group(&key).await.expect("group");
    assert_eq!(g.last_run.expect("outcome").result, RunResult::Lost);
}
