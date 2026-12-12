//! The shared pause of the Claude Jobs after a usage or rate limit (NEX-335).

mod common;

use std::sync::Arc;
use std::time::Duration as StdDuration;

use analyst::api::ApiState;
use analyst::pause::{Admission, ClaudePause, JobKind, PauseSettings};
use analyst::profile::job::ProfileLauncher;
use analyst::profile::scheduler::ProfileScheduler;
use analyst::profile::NewProfileRun;
use analyst::profile::{ProfileKind, Trigger};
use analyst::scheduler::{Scheduler, SchedulerConfig};
use analyst::store::RunRecord;
use analyst::{Clock, RunResult, TargetStatus};
use analyst::{KernelRegistry, KernelRuntime, RuntimeConfig};
use chrono::{DateTime, Duration, Utc};
use common::{date, time, utc, FakeProfileLauncher, Settings, World};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::atomic::AtomicBool;

struct Rig {
    world: World,
    pause: Arc<ClaudePause>,
    scheduler: Scheduler,
    profiles: ProfileScheduler,
    profile_launcher: Arc<FakeProfileLauncher>,
}

fn settings() -> PauseSettings {
    PauseSettings {
        pause: Duration::minutes(30),
        pause_max: Duration::hours(5),
        prep_min_lead: Duration::hours(1),
    }
}

impl Rig {
    async fn new(pool: PgPool, now: DateTime<Utc>) -> Rig {
        let world = World::with(
            pool,
            now,
            Settings {
                max_concurrent: 3,
                ..Settings::default()
            },
        )
        .await;
        let pause = Arc::new(ClaudePause::new(
            world.store.clone(),
            world.clock.clone(),
            settings(),
        ));
        let scheduler = Scheduler::new(
            world.store.clone(),
            world.signal.clone(),
            SchedulerConfig {
                prep_lead: StdDuration::from_secs(12 * 3600),
                prep_min_lead: StdDuration::from_secs(3600),
                prep_max_concurrent: 3,
                prep_max_attempts: 3,
                tick: StdDuration::from_secs(60),
            },
            world.clock.clone(),
            world.launcher.clone(),
        )
        .with_pause(Arc::clone(&pause));
        let profile_launcher = Arc::new(FakeProfileLauncher::new());
        let profiles = ProfileScheduler::new(
            world.store.clone(),
            world.signal.clone(),
            profile_launcher.clone() as Arc<dyn ProfileLauncher>,
            world.clock.clone(),
            5,
            StdDuration::from_secs(10),
        )
        .with_pause(Arc::clone(&pause));
        Rig {
            world,
            pause,
            scheduler,
            profiles,
            profile_launcher,
        }
    }

    async fn report(&self, ticker: &str, day: u32) {
        self.world.add_company(ticker, "XSTO").await;
        self.world
            .schedule(ticker, "XSTO", date(2026, 12, day), Some(time(8, 0)))
            .await;
    }

    async fn queue_profiles(&self, count: usize) {
        for i in 0..count {
            let ticker = format!("P{i:02}");
            self.world.add_company(&ticker, "XSTO").await;
            self.world
                .store
                .enqueue_profile_run(
                    &ticker,
                    "XSTO",
                    &ProfileKind::Static,
                    Trigger::Backfill,
                    None,
                    self.world.clock.now(),
                )
                .await
                .expect("queued");
        }
    }

    async fn limit_prep(&self, run_id: i64, resets_at: Option<DateTime<Utc>>) {
        let record = RunRecord {
            rate_limit_resets_at: resets_at,
            ..RunRecord::default()
        };
        self.scheduler
            .finish_recorded(run_id, RunResult::RateLimited, Some("limit"), &record)
            .await
            .expect("finished");
    }

    async fn until(&self) -> Option<DateTime<Utc>> {
        self.pause.state().await.expect("state").paused_until
    }

    async fn step(&self) -> i32 {
        self.pause.state().await.expect("state").step
    }
}

#[sqlx::test]
async fn a_rate_limited_run_pauses_every_kind_of_job(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    rig.report("AAA", 10).await;
    rig.queue_profiles(20).await;
    let first = rig.scheduler.pass().await.expect("pass");
    assert_eq!(first.started, 1);
    let run_id = rig.world.launcher.launched()[0].run_id;
    rig.limit_prep(run_id, None).await;
    assert_eq!(rig.until().await, Some(utc(2026, 12, 9, 19, 30)));

    rig.report("BBB", 10).await;
    for minutes in [0, 10, 29] {
        rig.world
            .clock
            .set(utc(2026, 12, 9, 19, 0) + Duration::minutes(minutes));
        assert_eq!(rig.scheduler.pass().await.expect("pass").started, 0);
        assert_eq!(rig.profiles.pass().await.expect("pass").started, 0);
    }
    assert!(rig.profile_launcher.launched().is_empty());
    assert_eq!(rig.world.launcher.launched().len(), 1);
    assert!(matches!(
        rig.pause.admit(JobKind::Test).await.expect("admit"),
        Admission::Paused(_)
    ));
}

#[sqlx::test]
async fn a_rate_limited_preparation_waits_for_the_pause_end_and_keeps_its_attempt(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    rig.report("AAA", 10).await;
    rig.scheduler.pass().await.expect("pass");
    let run_id = rig.world.launcher.launched()[0].run_id;
    assert_eq!(rig.world.target("AAA").await.prep_attempts, 1);
    rig.limit_prep(run_id, None).await;

    let target = rig.world.target("AAA").await;
    assert_eq!(target.status().expect("status"), TargetStatus::Waiting);
    assert_eq!(target.prep_attempts, 0);
    assert_eq!(target.retry_after, Some(utc(2026, 12, 9, 19, 30)));
    let (reason,): (Option<String>,) =
        sqlx::query_as("SELECT failure_reason FROM prep_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&rig.world.analyst)
            .await
            .expect("row");
    assert_eq!(reason, None, "the Job's reason is stored with the record");
}

#[sqlx::test]
async fn a_preparation_that_cannot_wait_for_the_pause_ends_as_when_out_of_time(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    rig.report("AAA", 10).await;
    rig.scheduler.pass().await.expect("pass");
    let run_id = rig.world.launcher.launched()[0].run_id;
    rig.limit_prep(run_id, Some(utc(2026, 12, 10, 6, 30))).await;
    assert_eq!(
        rig.world.target("AAA").await.status().expect("status"),
        TargetStatus::Failed
    );
    assert_eq!(rig.until().await, Some(utc(2026, 12, 10, 6, 30)));
}

#[sqlx::test]
async fn only_the_probe_escalates_and_three_limits_together_pause_for_30_minutes(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    for (ticker, _) in [("AAA", 0), ("BBB", 0), ("CCC", 0)] {
        rig.report(ticker, 10).await;
    }
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 3);
    rig.world.clock.advance(Duration::minutes(2));
    for request in rig.world.launcher.launched() {
        rig.limit_prep(request.run_id, None).await;
    }
    assert_eq!(rig.step().await, 1);
    assert_eq!(rig.until().await, Some(utc(2026, 12, 9, 19, 32)));
}

#[sqlx::test]
async fn the_backoff_doubles_up_to_the_cap_and_a_probe_that_works_resets_it(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    let mut now = rig.world.clock.now();
    for minutes in [30, 60, 120, 240, 300, 300] {
        let until = rig
            .pause
            .rate_limited(JobKind::Profile, 1, now, None)
            .await
            .expect("paused");
        assert_eq!(until, now + Duration::minutes(minutes));
        now = until;
        rig.world.clock.set(now);
        assert_eq!(
            rig.pause.admit(JobKind::Profile).await.expect("admit"),
            Admission::Admitted,
            "the probe"
        );
        assert_eq!(
            rig.pause.admit(JobKind::Profile).await.expect("admit"),
            Admission::ProbeInFlight,
            "exactly one"
        );
    }
    rig.pause.resolved().await.expect("resolved");
    assert_eq!(rig.step().await, 0);
    assert_eq!(
        rig.pause.admit(JobKind::Profile).await.expect("admit"),
        Admission::Admitted
    );
    let until = rig
        .pause
        .rate_limited(JobKind::Profile, 2, now, None)
        .await
        .expect("paused");
    assert_eq!(
        until,
        now + Duration::minutes(30),
        "the backoff starts over"
    );
}

#[sqlx::test]
async fn a_reported_reset_time_is_used_even_beyond_the_cap(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    let reset = utc(2026, 12, 12, 9, 0);
    let until = rig
        .pause
        .rate_limited(JobKind::Preparation, 1, rig.world.clock.now(), Some(reset))
        .await
        .expect("paused");
    assert_eq!(until, reset);
    assert_eq!(rig.until().await, Some(reset));
}

#[sqlx::test]
async fn after_a_pause_one_probe_starts_and_a_preparation_goes_before_profiles(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    rig.report("AAA", 10).await;
    rig.scheduler.pass().await.expect("pass");
    let run_id = rig.world.launcher.launched()[0].run_id;
    rig.limit_prep(run_id, None).await;
    rig.queue_profiles(20).await;

    rig.world.clock.set(utc(2026, 12, 9, 19, 31));
    assert_eq!(
        rig.profiles.pass().await.expect("pass").started,
        0,
        "a preparation is waiting"
    );
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    assert_eq!(rig.world.launcher.launched().len(), 2);

    assert_eq!(
        rig.profiles.pass().await.expect("pass").started,
        0,
        "the probe is in flight"
    );
    assert!(rig.profile_launcher.launched().is_empty());
}

#[sqlx::test]
async fn a_probe_that_is_rate_limited_pauses_again_with_the_next_step(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    rig.queue_profiles(3).await;
    assert_eq!(rig.profiles.pass().await.expect("pass").started, 3);
    let first = rig.profile_launcher.launched()[0].0.clone();
    let until = rig
        .pause
        .rate_limited(JobKind::Profile, first.id, first.started_at, None)
        .await
        .expect("paused");
    assert_eq!(until, utc(2026, 12, 9, 12, 30));
    rig.world.clock.set(until);
    assert_eq!(rig.profiles.pass().await.expect("pass").started, 0);
    assert_eq!(rig.step().await, 1);
    rig.world
        .store
        .requeue_rate_limited_profile_run(first.id, until, "limit")
        .await
        .expect("requeued");
    assert_eq!(rig.profiles.pass().await.expect("pass").started, 1);
    let probe = rig.profile_launcher.launched()[3].0.clone();
    assert_eq!(probe.id, first.id, "the requeued run keeps its place");
    let next = rig
        .pause
        .rate_limited(JobKind::Profile, probe.id, probe.started_at, None)
        .await
        .expect("paused");
    assert_eq!(next, until + Duration::hours(1));
}

#[sqlx::test]
async fn a_rate_limited_profile_is_queued_again_at_the_pause_end(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    rig.queue_profiles(1).await;
    rig.profiles.pass().await.expect("pass");
    let run = rig.profile_launcher.launched()[0].0.clone();
    let until = rig
        .pause
        .rate_limited(JobKind::Profile, run.id, run.started_at, None)
        .await
        .expect("paused");
    assert!(rig
        .world
        .store
        .requeue_rate_limited_profile_run(run.id, until, "limit")
        .await
        .expect("requeued"));
    let row: (String, DateTime<Utc>, i32, Option<String>) = sqlx::query_as(
        "SELECT status, run_after, rate_limited_count, failure_reason FROM profile_runs WHERE id = $1",
    )
    .bind(run.id)
    .fetch_one(&rig.world.analyst)
    .await
    .expect("row");
    assert_eq!(
        row,
        (
            "queued".to_owned(),
            until,
            1,
            Some("rate_limited".to_owned())
        )
    );
}

#[sqlx::test]
async fn the_pause_survives_a_restart(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    rig.queue_profiles(5).await;
    rig.profiles.pass().await.expect("pass");
    let run = rig.profile_launcher.launched()[0].0.clone();
    rig.pause
        .rate_limited(JobKind::Profile, run.id, run.started_at, None)
        .await
        .expect("paused");

    let restarted = Arc::new(ClaudePause::new(
        rig.world.store.clone(),
        rig.world.clock.clone(),
        settings(),
    ));
    let profiles = ProfileScheduler::new(
        rig.world.store.clone(),
        rig.world.signal.clone(),
        rig.profile_launcher.clone() as Arc<dyn ProfileLauncher>,
        rig.world.clock.clone(),
        5,
        StdDuration::from_secs(10),
    )
    .with_pause(restarted);
    let before = rig.profile_launcher.launched().len();
    assert_eq!(profiles.pass().await.expect("pass").started, 0);
    assert_eq!(rig.profile_launcher.launched().len(), before);
}

#[sqlx::test]
async fn a_profile_never_jumps_a_waiting_preparation(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 19, 0)).await;
    rig.report("AAA", 10).await;
    rig.queue_profiles(2).await;
    rig.world.clock.set(utc(2026, 12, 9, 18, 0));
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 0);
    rig.world.clock.set(utc(2026, 12, 9, 19, 0));
    assert_eq!(
        rig.profiles.pass().await.expect("pass").started,
        0,
        "no pause, and still a preparation is waiting to start"
    );
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    assert_eq!(rig.profiles.pass().await.expect("pass").started, 2);
}

#[sqlx::test]
async fn a_manual_profile_request_during_a_pause_is_queued_and_says_when_it_ends(pool: PgPool) {
    use analyst::profile::admin;
    use analyst::profile::triggers::ProfileTriggers;
    use tokio::sync::Notify;

    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    rig.world.add_company("ACM", "XSTO").await;
    let triggers = ProfileTriggers::new(
        rig.world.store.clone(),
        rig.world.signal.clone(),
        rig.world.clock.clone(),
        Arc::new(Notify::new()),
        StdDuration::from_secs(365 * 24 * 3600),
    )
    .with_pause(Arc::clone(&rig.pause));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("port");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(admin::serve(listener, triggers, std::future::pending()));
    let client = reqwest::Client::new();

    let free: serde_json::Value = client
        .post(format!("{base}/profiles/ACM/XSTO/static"))
        .send()
        .await
        .expect("answer")
        .json()
        .await
        .expect("json");
    assert!(free.get("paused_until").is_none(), "{free}");

    let until = rig
        .pause
        .rate_limited(JobKind::Profile, 1, rig.world.clock.now(), None)
        .await
        .expect("paused");
    let answer = client
        .post(format!("{base}/profiles/ACM/XSTO/static"))
        .send()
        .await
        .expect("answer");
    let body: serde_json::Value = answer.json().await.expect("json");
    assert_eq!(body["status"], "already_active", "{body}");
    assert_eq!(body["paused_until"], serde_json::json!(until));
}

#[sqlx::test]
async fn a_job_that_outlived_the_pause_does_not_release_the_probe(pool: PgPool) {
    let rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    let old_start = utc(2026, 12, 9, 11, 0);
    let until = rig
        .pause
        .rate_limited(JobKind::Preparation, 1, old_start, None)
        .await
        .expect("paused");
    rig.world.clock.set(until + Duration::minutes(1));
    assert_eq!(
        rig.pause.admit(JobKind::Preparation).await.expect("admit"),
        Admission::Admitted
    );
    rig.pause.release_run(old_start).await.expect("released");
    assert!(
        rig.pause
            .state()
            .await
            .expect("state")
            .probe_started_at
            .is_some(),
        "an older Job ending is not the probe ending"
    );
    assert_eq!(
        rig.pause.admit(JobKind::Preparation).await.expect("admit"),
        Admission::ProbeInFlight
    );
    rig.pause
        .release_run(rig.world.clock.now())
        .await
        .expect("released");
    assert!(rig
        .pause
        .state()
        .await
        .expect("state")
        .probe_started_at
        .is_none());
}

#[sqlx::test]
async fn a_rate_limited_profile_abort_through_the_api_requeues_the_run(pool: PgPool) {
    let mut rig = Rig::new(pool, utc(2026, 12, 9, 12, 0)).await;
    let token = "token";
    let run_id = rig
        .world
        .store
        .start_profile_run(&NewProfileRun {
            ticker: "ACM".to_owned(),
            exchange_mic: "XSTO".to_owned(),
            kind: ProfileKind::Static,
            trigger: Trigger::Manual,
            job_name: None,
            upload_token_hash: Some(hex::encode(Sha256::digest(token.as_bytes()))),
            image: None,
            started_at: rig.world.clock.now(),
        })
        .await
        .expect("run");
    let state = ApiState {
        store: rig.world.store.clone(),
        scheduler: Arc::new(std::mem::replace(
            &mut rig.scheduler,
            Scheduler::new(
                rig.world.store.clone(),
                rig.world.signal.clone(),
                SchedulerConfig {
                    prep_lead: StdDuration::from_secs(1),
                    prep_min_lead: StdDuration::from_secs(1),
                    prep_max_concurrent: 1,
                    prep_max_attempts: 1,
                    tick: StdDuration::from_secs(1),
                },
                rig.world.clock.clone(),
                rig.world.launcher.clone(),
            ),
        )),
        runtime: Arc::new(KernelRuntime::new(RuntimeConfig::default()).expect("engine")),
        registry: Arc::new(KernelRegistry::new()),
        clock: rig.world.clock.clone(),
        ready: Arc::new(AtomicBool::new(true)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free port");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(analyst::api::serve(listener, state, std::future::pending()));
    let response = reqwest::Client::new()
        .post(format!("{base}/profiles"))
        .bearer_auth(token)
        .json(&json!({"abort": "usage limit", "failure_reason": "rate_limited"}))
        .send()
        .await
        .expect("answers");
    assert_eq!(response.status().as_u16(), 200);
    let until = rig
        .pause
        .state()
        .await
        .expect("state")
        .paused_until
        .expect("paused");
    let row: (String, DateTime<Utc>) =
        sqlx::query_as("SELECT status, run_after FROM profile_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&rig.world.analyst)
            .await
            .expect("row");
    assert_eq!(row, ("queued".to_owned(), until));
    assert_eq!(rig.step().await, 1);
}
