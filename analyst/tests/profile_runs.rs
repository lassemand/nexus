//! The static profile runs: what queues them (registrations, the backfill, a
//! released annual report, the admin API), how the scheduler starts them under
//! its own concurrency limit, and what `PROFILE_INPUT` holds.

mod common;

use std::sync::Arc;
use std::time::Duration;

use analyst::profile::admin;
use analyst::profile::job::ProfileLauncher;
use analyst::profile::queue::Enqueued;
use analyst::profile::scheduler::ProfileScheduler;
use analyst::profile::triggers::{ManualOutcome, ProfileTriggers, RegistrationOutcome};
use analyst::profile::{validate, ProfileKind, ProfileSchema, Trigger};
use analyst::store::RunRecord;
use analyst::{Clock, ReleaseInput, ReportKind};
use chrono::{DateTime, Utc};
use common::{date, time, utc, FakeProfileLauncher, Settings, World};
use model::generated::TickerRegistration;
use prost::Message;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::Notify;

const MAX_AGE: Duration = Duration::from_secs(365 * 24 * 3600);

struct Rig {
    world: World,
    triggers: ProfileTriggers,
    scheduler: ProfileScheduler,
    launcher: Arc<FakeProfileLauncher>,
    wake: Arc<Notify>,
}

impl Rig {
    async fn new(pool: PgPool) -> Rig {
        Rig::with(pool, Settings::default(), 2).await
    }

    async fn with(pool: PgPool, settings: Settings, slots: u32) -> Rig {
        let world = World::with(pool, utc(2026, 12, 7, 8, 0), settings).await;
        let wake = Arc::new(Notify::new());
        let launcher = Arc::new(FakeProfileLauncher::new());
        let triggers = ProfileTriggers::new(
            world.store.clone(),
            world.signal.clone(),
            world.clock.clone(),
            wake.clone(),
            MAX_AGE,
        )
        .with_dynamic_enabled(true)
        .with_launcher(launcher.clone() as Arc<dyn ProfileLauncher>);
        let scheduler = ProfileScheduler::new(
            world.store.clone(),
            world.signal.clone(),
            launcher.clone() as Arc<dyn ProfileLauncher>,
            world.clock.clone(),
            slots,
            Duration::from_secs(10),
        );
        Rig {
            world,
            triggers,
            scheduler,
            launcher,
            wake,
        }
    }

    async fn company(&self, ticker: &str) {
        self.world.add_company(ticker, "XSTO").await;
    }

    async fn status_of(&self, id: i64) -> String {
        self.world
            .store
            .profile_run(id)
            .await
            .expect("run")
            .expect("exists")
            .status
    }

    async fn complete_static(&self, ticker: &str, at: DateTime<Utc>) {
        let kind = ProfileKind::Static;
        let queued = self
            .world
            .store
            .enqueue_profile_run(ticker, "XSTO", &kind, Trigger::Manual, None, at)
            .await
            .expect("queued");
        let Enqueued::Queued(id) = queued else {
            panic!("expected a new run, got {queued:?}");
        };
        let claimed = self
            .world
            .store
            .claim_profile_run(at, &[])
            .await
            .expect("claim")
            .expect("a queued run");
        assert_eq!(claimed.id, id);
        let facts = validate(
            ProfileSchema::bundled(),
            &kind.scope(),
            &json!([{"section": "identity", "key": "reporting_currency", "value": "SEK",
                     "source_name": "annual report"}]),
            at,
        )
        .expect("valid");
        self.world
            .store
            .store_profile_upload(id, &facts, &RunRecord::default(), at)
            .await
            .expect("stored");
    }
}

fn registration(ticker: &str, mic: &str, unregister: bool) -> Vec<u8> {
    TickerRegistration {
        ticker: ticker.to_owned(),
        exchange_mic: mic.to_owned(),
        currency: "SEK".to_owned(),
        unregister,
        ..TickerRegistration::default()
    }
    .encode_to_vec()
}

async fn notified(wake: &Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(50), wake.notified())
        .await
        .is_ok()
}

#[sqlx::test]
async fn a_registration_queues_a_static_run_and_wakes_the_scheduler(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let outcome = rig
        .triggers
        .on_registration(&registration("acm", "XSTO", false))
        .await
        .expect("handled");
    let RegistrationOutcome::Queued(id) = outcome else {
        panic!("expected a queued run, got {outcome:?}");
    };
    assert!(notified(&rig.wake).await, "the scheduler is woken at once");
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (
            run.ticker.as_str(),
            run.exchange_mic.as_str(),
            run.kind.as_str()
        ),
        ("ACM", "XSTO", "static")
    );
    assert_eq!(
        (run.trigger.as_str(), run.status.as_str()),
        ("registered", "queued")
    );
    assert_eq!(run.queued_at, rig.world.clock.now());

    let again = rig
        .triggers
        .on_registration(&registration("ACM", "XSTO", false))
        .await
        .expect("handled");
    assert_eq!(
        again,
        RegistrationOutcome::AlreadyActive(id),
        "one active static run per company"
    );
}

#[sqlx::test]
async fn a_registration_without_a_mic_is_a_us_listing_and_junk_is_ignored(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let outcome = rig
        .triggers
        .on_registration(&registration("abc", "", false))
        .await
        .expect("handled");
    let RegistrationOutcome::Queued(id) = outcome else {
        panic!("expected a queued run, got {outcome:?}");
    };
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.exchange_mic, "XNAS");
    for bad in [
        registration("  ", "XSTO", false),
        b"\xff\xfe not protobuf".to_vec(),
    ] {
        let outcome = rig.triggers.on_registration(&bad).await.expect("handled");
        assert!(
            matches!(outcome, RegistrationOutcome::Invalid(_)),
            "{outcome:?}"
        );
    }
    assert_eq!(
        rig.world
            .store
            .profile_queue_depth(rig.world.clock.now())
            .await
            .expect("depth"),
        1
    );
}

#[sqlx::test]
async fn a_fresh_profile_is_not_rebuilt_but_a_stale_one_is(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.complete_static("ACM", utc(2026, 11, 27, 8, 0)).await;
    let outcome = rig
        .triggers
        .on_registration(&registration("ACM", "XSTO", false))
        .await
        .expect("handled");
    assert_eq!(outcome, RegistrationOutcome::Fresh);
    assert_eq!(
        rig.world
            .store
            .profile_queue_depth(rig.world.clock.now())
            .await
            .expect("depth"),
        0
    );
    assert!(!notified(&rig.wake).await);

    rig.world.clock.set(utc(2027, 12, 1, 8, 0));
    let outcome = rig
        .triggers
        .on_registration(&registration("ACM", "XSTO", false))
        .await
        .expect("handled");
    assert!(
        matches!(outcome, RegistrationOutcome::Queued(_)),
        "{outcome:?}"
    );
}

#[sqlx::test]
async fn an_unregistration_cancels_queued_and_claimed_runs_and_keeps_the_history(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for ticker in ["AAA", "BBB", "RUN"] {
        rig.company(ticker).await;
    }
    rig.complete_static("AAA", utc(2025, 1, 1, 8, 0)).await;
    let mut ids = Vec::new();
    for ticker in ["AAA", "BBB", "RUN"] {
        let outcome = rig
            .triggers
            .on_registration(&registration(ticker, "XSTO", false))
            .await
            .expect("handled");
        let id = match outcome {
            RegistrationOutcome::Queued(id) => id,
            other => panic!("{ticker}: {other:?}"),
        };
        ids.push(id);
    }
    let claimed = rig
        .world
        .store
        .claim_profile_run(rig.world.clock.now(), &[ids[0], ids[1]])
        .await
        .expect("claim")
        .expect("the RUN run");
    assert_eq!(claimed.id, ids[2]);

    for ticker in ["AAA", "RUN"] {
        let outcome = rig
            .triggers
            .on_registration(&registration(ticker, "XSTO", true))
            .await
            .expect("handled");
        assert!(
            matches!(outcome, RegistrationOutcome::Unregistered { .. }),
            "{outcome:?}"
        );
    }
    assert_eq!(rig.status_of(ids[0]).await, "cancelled");
    assert_eq!(
        rig.status_of(ids[1]).await,
        "queued",
        "another company's run is untouched"
    );
    assert_eq!(
        rig.status_of(ids[2]).await,
        "cancelled",
        "a claimed run is cancelled too"
    );
    assert!(
        rig.launcher.deleted().is_empty(),
        "a claimed run has no Job to delete"
    );
    let (runs,): (i64,) = sqlx::query_as("SELECT count(*) FROM profile_runs")
        .fetch_one(&rig.world.analyst)
        .await
        .expect("count");
    assert_eq!(runs, 4, "history is kept");
    let cancelled = rig
        .world
        .store
        .profile_run(ids[0])
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(cancelled.detail.as_deref(), Some("company_unregistered"));
    assert!(cancelled.finished_at.is_some());
}

#[sqlx::test]
async fn an_unregistration_stops_a_running_run_and_deletes_its_job(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("RUN").await;
    rig.company("OTHER").await;
    let RegistrationOutcome::Queued(running) = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", false))
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    let RegistrationOutcome::Queued(other) = rig
        .triggers
        .on_registration(&registration("OTHER", "XSTO", false))
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 2);
    let queued = match rig
        .triggers
        .request_dynamic("RUN", "XSTO")
        .await
        .expect("queued")
    {
        ManualOutcome::Queued(id) => id,
        other => panic!("{other:?}"),
    };

    let outcome = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", true))
        .await
        .expect("handled");
    assert_eq!(
        outcome,
        RegistrationOutcome::Unregistered {
            cancelled: 2,
            stopped: 1
        }
    );
    let run = rig
        .world
        .store
        .profile_run(running)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("cancelled", Some("company_unregistered"))
    );
    assert!(run.finished_at.is_some());
    assert_eq!(
        rig.launcher.deleted(),
        [format!("fake-profile-{running}")],
        "the running run's Job is deleted, and only it"
    );
    assert_eq!(
        rig.status_of(queued).await,
        "cancelled",
        "a queued dynamic run of the company is cancelled as before"
    );
    assert_eq!(
        rig.status_of(other).await,
        "running",
        "another company's running run is untouched"
    );

    let again = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", true))
        .await
        .expect("handled");
    assert_eq!(
        again,
        RegistrationOutcome::Unregistered {
            cancelled: 0,
            stopped: 0
        },
        "a second unregistration finds nothing to stop"
    );
    assert_eq!(rig.launcher.deleted().len(), 1);
}

#[sqlx::test]
async fn a_failed_job_delete_still_cancels_the_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("RUN").await;
    let RegistrationOutcome::Queued(id) = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", false))
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    rig.launcher
        .fail_deletes_with(Some("the API server is away"));
    let outcome = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", true))
        .await
        .expect("a failed delete is not an error: the watcher's sweep retries");
    assert_eq!(
        outcome,
        RegistrationOutcome::Unregistered {
            cancelled: 1,
            stopped: 1
        }
    );
    assert_eq!(rig.status_of(id).await, "cancelled");
}

/// A launcher whose Job creation races with an unregistration: the company is
/// unregistered while the Job is being created.
struct UnregisteredDuringLaunch {
    inner: Arc<FakeProfileLauncher>,
    triggers: ProfileTriggers,
}

#[async_trait::async_trait]
impl ProfileLauncher for UnregisteredDuringLaunch {
    async fn launch(
        &self,
        run: &analyst::profile::ProfileRun,
        input_json: &str,
    ) -> Result<analyst::LaunchInfo, analyst::LaunchError> {
        let outcome = self
            .triggers
            .unregister(&run.ticker, &run.exchange_mic)
            .await
            .expect("unregistered");
        assert_eq!(
            outcome,
            RegistrationOutcome::Unregistered {
                cancelled: 1,
                stopped: 0
            },
            "the run has no Job name yet: only cancelled"
        );
        self.inner.launch(run, input_json).await
    }

    async fn delete_profile_job(&self, name: &str) -> Result<(), analyst::LaunchError> {
        self.inner.delete_profile_job(name).await
    }
}

#[sqlx::test]
async fn a_run_cancelled_while_its_job_is_created_keeps_no_job(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("RUN").await;
    let RegistrationOutcome::Queued(id) = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", false))
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    let inner = Arc::new(FakeProfileLauncher::new());
    let launcher = Arc::new(UnregisteredDuringLaunch {
        inner: inner.clone(),
        triggers: rig.triggers.clone(),
    });
    let scheduler = ProfileScheduler::new(
        rig.world.store.clone(),
        rig.world.signal.clone(),
        launcher as Arc<dyn ProfileLauncher>,
        rig.world.clock.clone(),
        2,
        Duration::from_secs(10),
    );
    let pass = scheduler.pass().await.expect("pass");
    assert_eq!((pass.started, pass.cancelled), (0, 1));
    assert_eq!(
        inner.deleted(),
        [format!("fake-profile-{id}")],
        "the Job created for a cancelled run is deleted at once"
    );
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("cancelled", Some("company_unregistered"))
    );
    assert!(run.job_name.is_none(), "the cancelled run records no Job");
    assert!(run.upload_token_hash.is_none(), "nor an upload token");
    assert_eq!(
        scheduler.pass().await.expect("pass"),
        analyst::profile::scheduler::ProfilePass::default(),
        "nothing is launched for it later"
    );
    assert_eq!(inner.launched().len(), 1);
}

#[sqlx::test]
async fn the_backfill_queues_exactly_the_companies_without_a_profile(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for ticker in ["PRO", "NEW", "ACT", "BAD", "OLD"] {
        rig.company(ticker).await;
    }
    rig.complete_static("PRO", utc(2026, 11, 1, 8, 0)).await;
    rig.complete_static("OLD", utc(2024, 1, 1, 8, 0)).await;
    assert!(matches!(
        rig.world
            .store
            .enqueue_profile_run(
                "ACT",
                "XSTO",
                &ProfileKind::Static,
                Trigger::Manual,
                None,
                rig.world.clock.now()
            )
            .await
            .expect("queued"),
        Enqueued::Queued(_)
    ));
    let Enqueued::Queued(failed) = rig
        .world
        .store
        .enqueue_profile_run(
            "BAD",
            "XSTO",
            &ProfileKind::Static,
            Trigger::Manual,
            None,
            rig.world.clock.now(),
        )
        .await
        .expect("queued")
    else {
        panic!("queued")
    };
    rig.world
        .store
        .cancel_profile_run(failed, "test", rig.world.clock.now())
        .await
        .expect("cancelled");

    let report = rig.triggers.backfill().await.expect("backfill");
    assert_eq!(
        (
            report.queued,
            report.profiled,
            report.active,
            report.skipped
        ),
        (2, 2, 1, 0),
        "NEW and BAD are queued; PRO and OLD have a profile; ACT is queued already"
    );
    let queued: Vec<(String, String)> = sqlx::query_as(
        "SELECT ticker, trigger FROM profile_runs WHERE status = 'queued' AND trigger = 'backfill' ORDER BY ticker",
    )
    .fetch_all(&rig.world.analyst)
    .await
    .expect("queued");
    assert_eq!(
        queued,
        vec![
            ("BAD".to_owned(), "backfill".to_owned()),
            ("NEW".to_owned(), "backfill".to_owned())
        ]
    );
    let again = rig.triggers.backfill().await.expect("backfill");
    assert_eq!(
        (again.queued, again.active),
        (0, 3),
        "a second start queues nothing new"
    );
}

#[sqlx::test]
async fn the_backfill_stays_inside_the_allowlist(pool: PgPool) {
    let settings = Settings {
        allowlist: vec![("AAA".to_owned(), "XSTO".to_owned())],
        ..Settings::default()
    };
    let rig = Rig::with(pool, settings, 2).await;
    for ticker in ["AAA", "BBB"] {
        rig.company(ticker).await;
    }
    let report = rig.triggers.backfill().await.expect("backfill");
    assert_eq!((report.queued, report.skipped), (1, 1));
    let outcome = rig
        .triggers
        .on_registration(&registration("BBB", "XSTO", false))
        .await
        .expect("handled");
    assert_eq!(outcome, RegistrationOutcome::NotAllowed);
}

#[sqlx::test]
async fn at_most_the_concurrency_limit_runs_at_once_and_the_oldest_goes_first(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for ticker in ["C1", "C2", "C3", "C4", "C5"] {
        rig.company(ticker).await;
        rig.triggers
            .on_registration(&registration(ticker, "XSTO", false))
            .await
            .expect("handled");
        rig.world.clock.advance(chrono::Duration::seconds(1));
    }
    let pass = rig.scheduler.pass().await.expect("pass");
    assert_eq!(pass.started, 2);
    assert_eq!(rig.launcher.tickers(), ["C1", "C2"]);
    assert_eq!(
        rig.world
            .store
            .running_profile_count()
            .await
            .expect("count"),
        2
    );
    assert_eq!(
        rig.world
            .store
            .profile_queue_depth(rig.world.clock.now())
            .await
            .expect("depth"),
        3
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        0,
        "the slots are full"
    );

    let first = rig.launcher.launched()[0].0.id;
    rig.world
        .store
        .finish_profile_run(
            first,
            analyst::profile::ProfileRunEnd::Failed,
            Some("test"),
            &RunRecord::default(),
            rig.world.clock.now(),
        )
        .await
        .expect("finished");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    assert_eq!(rig.launcher.tickers(), ["C1", "C2", "C3"]);
    let run = rig
        .world
        .store
        .profile_run(first + 1)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        run.job_name.as_deref(),
        Some(format!("fake-profile-{}", first + 1).as_str())
    );
    assert_eq!(
        run.upload_token_hash.as_deref(),
        Some(format!("hash-{}", first + 1).as_str())
    );
    assert_eq!(
        run.started_at,
        rig.world.clock.now(),
        "started_at is the launch"
    );
}

#[sqlx::test]
async fn profile_runs_never_take_a_preparation_slot(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for ticker in ["P1", "P2", "AAA"] {
        rig.company(ticker).await;
    }
    for ticker in ["P1", "P2"] {
        rig.triggers
            .on_registration(&registration(ticker, "XSTO", false))
            .await
            .expect("handled");
    }
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 2);
    rig.world
        .schedule("AAA", "XSTO", date(2026, 12, 7), Some(time(15, 0)))
        .await;
    let pass = rig.world.scheduler.pass().await.expect("preparation pass");
    assert_eq!(
        pass.started, 1,
        "both profile slots are busy and the preparation still starts"
    );
}

#[sqlx::test]
async fn a_failed_launch_frees_the_slot_and_fails_the_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let Ok(RegistrationOutcome::Queued(id)) = rig
        .triggers
        .on_registration(&registration("ACM", "XSTO", false))
        .await
    else {
        panic!("queued")
    };
    rig.launcher.fail_with(Some("the Job was refused"));
    let pass = rig.scheduler.pass().await.expect("pass");
    assert_eq!((pass.started, pass.failed), (0, 1));
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.status, "failed");
    assert_eq!(run.detail.as_deref(), Some("launch: the Job was refused"));
    assert_eq!(
        rig.world
            .store
            .running_profile_count()
            .await
            .expect("count"),
        0
    );
}

#[sqlx::test]
async fn a_company_signal_has_not_stored_yet_waits_then_is_cancelled(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let Ok(RegistrationOutcome::Queued(id)) = rig
        .triggers
        .on_registration(&registration("NEW", "XSTO", false))
        .await
    else {
        panic!("queued")
    };
    let pass = rig.scheduler.pass().await.expect("pass");
    assert_eq!((pass.started, pass.deferred), (0, 1));
    assert_eq!(
        rig.status_of(id).await,
        "queued",
        "deferred runs keep their place"
    );
    assert_eq!(
        rig.world
            .store
            .running_profile_count()
            .await
            .expect("count"),
        0
    );

    rig.company("NEW").await;
    rig.world.clock.advance(chrono::Duration::seconds(30));
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        1,
        "started once signal has the company"
    );

    let Ok(RegistrationOutcome::Queued(ghost)) = rig
        .triggers
        .on_registration(&registration("GONE", "XSTO", false))
        .await
    else {
        panic!("queued")
    };
    rig.world.clock.advance(chrono::Duration::minutes(6));
    let pass = rig.scheduler.pass().await.expect("pass");
    assert_eq!(pass.cancelled, 1);
    let run = rig
        .world
        .store
        .profile_run(ghost)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("cancelled", Some("the company is not registered"))
    );
}

async fn report(rig: &Rig, id: &str, kind: &str, lang: &str, at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, description, status,
             source, source_id, url, lang, report_kind, is_correction)
         VALUES ('ACM', 'XSTO', $1, $2, $3, 'occurred', 'mfn', $4, $5, $6, 'interim', false)",
    )
    .bind(kind)
    .bind(at)
    .bind(format!("Report {id}"))
    .bind(id)
    .bind(format!("https://mfn.se/a/acme/{id}"))
    .bind(lang)
    .execute(&rig.world.signal_writer)
    .await
    .expect("report");
}

#[sqlx::test]
async fn profile_input_names_the_company_the_latest_reports_and_the_current_profile(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    sqlx::query(
        "UPDATE companies SET name = 'Acme AB', mfn_slug = 'acme', isin = 'SE0000000001' WHERE ticker = 'ACM'",
    )
    .execute(&rig.world.signal_writer)
    .await
    .expect("details");
    report(
        &rig,
        "annual-old",
        "annual_report",
        "en",
        utc(2025, 3, 1, 7, 0),
    )
    .await;
    report(
        &rig,
        "annual-en",
        "annual_report",
        "en",
        utc(2026, 3, 5, 7, 0),
    )
    .await;
    report(
        &rig,
        "annual-sv",
        "annual_report",
        "sv",
        utc(2026, 3, 5, 7, 1),
    )
    .await;
    report(
        &rig,
        "q3",
        "quarterly_report",
        "en",
        utc(2026, 10, 20, 6, 0),
    )
    .await;
    report(&rig, "q2", "quarterly_report", "en", utc(2026, 7, 15, 6, 0)).await;
    rig.complete_static("ACM", utc(2026, 6, 1, 8, 0)).await;

    rig.triggers
        .request_static("ACM", "XSTO")
        .await
        .expect("queued");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    let (run, input) = rig.launcher.launched().remove(0);
    assert_eq!(run.trigger, "manual");
    let input: Value = serde_json::from_str(&input).expect("JSON");
    assert_eq!(
        input["company"],
        json!({"ticker": "ACM", "exchange_mic": "XSTO", "name": "Acme AB", "isin": "SE0000000001",
               "mfn_slug": "acme", "currency": "SEK", "news_url": "https://mfn.se/all/a/acme"})
    );
    assert_eq!(input["mode"], "static");
    assert_eq!(input["languages"], json!(["sv", "en"]));
    assert_eq!(input["started_at"], "2026-12-07T08:00:00Z");
    let reports: Vec<(String, String, String)> = input["reports"]
        .as_array()
        .expect("reports")
        .iter()
        .map(|r| {
            (
                r["kind"].as_str().unwrap_or("").to_owned(),
                r["news_id"].as_str().unwrap_or("").to_owned(),
                r["lang"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        reports,
        vec![
            ("annual".to_owned(), "annual-sv".to_owned(), "sv".to_owned()),
            ("annual".to_owned(), "annual-en".to_owned(), "en".to_owned()),
            ("interim".to_owned(), "q3".to_owned(), "en".to_owned()),
        ],
        "the newest annual (both languages) and the newest interim"
    );
    assert_eq!(
        input["reports"][0]["url"],
        "https://mfn.se/a/acme/annual-sv"
    );
    assert_eq!(
        input["current_profile"]["identity"]["reporting_currency"]["value"], "SEK",
        "a refresh starts from what is stored"
    );
    assert_eq!(
        input["current_profile"]["identity"]["reporting_currency"]["source_name"],
        "annual report"
    );
}

#[sqlx::test]
async fn a_new_company_input_has_no_profile_and_no_reports(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("NEW").await;
    rig.triggers
        .on_registration(&registration("NEW", "XSTO", false))
        .await
        .expect("handled");
    rig.scheduler.pass().await.expect("pass");
    let (_, input) = rig.launcher.launched().remove(0);
    let input: Value = serde_json::from_str(&input).expect("JSON");
    assert_eq!(input["current_profile"], Value::Null);
    assert_eq!(input["reports"], json!([]));
    assert_eq!(
        input["company"]["name"], "NEW",
        "a nameless company is named by its ticker"
    );
    assert_eq!(input["company"]["mfn_slug"], Value::Null);
    assert_eq!(input["company"]["isin"], Value::Null);
}

fn annual(
    ticker: &str,
    period: Option<&str>,
    published_at: DateTime<Utc>,
    lang: &str,
) -> ReleaseInput {
    ReleaseInput {
        news_id: format!("{ticker}-{lang}-{published_at}"),
        ticker: ticker.to_owned(),
        exchange_mic: "XSTO".to_owned(),
        lang: lang.to_owned(),
        kind: ReportKind::Annual,
        fiscal_period: period.map(str::to_owned),
        published_at,
        text: "Annual report".to_owned(),
    }
}

#[sqlx::test]
async fn a_released_annual_report_queues_one_refresh_per_fiscal_year(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let en = annual("ACM", Some("2025"), utc(2026, 12, 5, 7, 0), "en");
    let sv = annual("ACM", Some("2025"), utc(2026, 12, 5, 7, 0), "sv");
    let first = rig.triggers.on_annual_report(&en).await.expect("handled");
    let Some(Enqueued::Queued(id)) = first else {
        panic!("expected a queued refresh, got {first:?}");
    };
    assert!(notified(&rig.wake).await);
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.trigger.as_str(), run.trigger_key.as_deref()),
        ("annual_report", Some("2025"))
    );
    assert_eq!(
        rig.triggers.on_annual_report(&sv).await.expect("handled"),
        Some(Enqueued::AlreadyFired),
        "the other language copy fires nothing"
    );

    rig.scheduler.pass().await.expect("pass");
    rig.world
        .store
        .finish_profile_run(
            id,
            analyst::profile::ProfileRunEnd::Failed,
            Some("test"),
            &RunRecord::default(),
            rig.world.clock.now(),
        )
        .await
        .expect("finished");
    assert_eq!(
        rig.triggers.on_annual_report(&en).await.expect("handled"),
        Some(Enqueued::AlreadyFired),
        "once per fiscal year, even after the run ended"
    );

    let next = annual("ACM", Some("2026"), utc(2027, 3, 4, 7, 0), "en");
    assert!(matches!(
        rig.triggers.on_annual_report(&next).await.expect("handled"),
        Some(Enqueued::Queued(_))
    ));
}

#[sqlx::test]
async fn an_annual_report_too_old_when_consumed_queues_nothing_and_keeps_the_year_open(
    pool: PgPool,
) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.world.clock.now();
    let old = annual("ACM", Some("2025"), now - chrono::Duration::days(30), "en");
    assert_eq!(rig.triggers.on_annual_report(&old).await.expect("ok"), None);
    let count = |rig: &Rig| {
        let pool = rig.world.analyst.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM profile_runs")
                .fetch_one(&pool)
                .await
                .expect("count")
        }
    };
    assert_eq!(count(&rig).await, 0);

    let recent = annual("ACM", Some("2025"), now - chrono::Duration::hours(1), "sv");
    assert!(matches!(
        rig.triggers.on_annual_report(&recent).await.expect("ok"),
        Some(Enqueued::Queued(_))
    ));
}

#[sqlx::test]
async fn an_annual_report_six_days_old_still_queues_a_refresh(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.world.clock.now();
    let release = annual("ACM", Some("2025"), now - chrono::Duration::days(6), "en");
    assert!(matches!(
        rig.triggers.on_annual_report(&release).await.expect("ok"),
        Some(Enqueued::Queued(_))
    ));
}

#[sqlx::test]
async fn a_company_history_of_old_annual_reports_queues_no_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.world.clock.now();
    for years in 0..4 {
        let published = now - chrono::Duration::days(60 + 365 * years);
        let period = (2025 - years as i32).to_string();
        let release = annual("ACM", Some(&period), published, "en");
        assert_eq!(
            rig.triggers.on_annual_report(&release).await.expect("ok"),
            None
        );
    }
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM profile_runs")
        .fetch_one(&rig.world.analyst)
        .await
        .expect("count");
    assert_eq!(runs, 0);
}

#[sqlx::test]
async fn an_annual_report_without_a_period_counts_for_the_year_before_its_publication(
    pool: PgPool,
) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let release = annual("ACM", None, utc(2026, 12, 5, 7, 0), "en");
    let Some(Enqueued::Queued(id)) = rig
        .triggers
        .on_annual_report(&release)
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.trigger_key.as_deref(), Some("2025"));
    let copy = annual("ACM", Some("2025"), utc(2026, 12, 5, 7, 0), "sv");
    assert_eq!(
        rig.triggers.on_annual_report(&copy).await.expect("handled"),
        Some(Enqueued::AlreadyFired),
        "a language copy with the period and one without are the same fiscal year"
    );
    let stranger = annual("ZZZ", Some("2025"), utc(2026, 12, 5, 7, 0), "en");
    assert_eq!(
        rig.triggers
            .on_annual_report(&stranger)
            .await
            .expect("handled"),
        None,
        "a company that is not registered gets nothing"
    );
}

struct Admin {
    base: String,
    client: reqwest::Client,
}

impl Admin {
    async fn start(triggers: ProfileTriggers) -> Admin {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(admin::serve(listener, triggers, std::future::pending()));
        Admin {
            base,
            client: reqwest::Client::new(),
        }
    }

    async fn start_with_reads(rig: &Rig) -> Admin {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let profiles = analyst::Profiles::new(
            rig.world.store.clone(),
            rig.world.signal.pool().clone(),
            rig.world.clock.clone(),
        );
        let app = admin::router(rig.triggers.clone())
            .merge(admin::read_router(profiles, rig.world.store.clone()));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Admin {
            base,
            client: reqwest::Client::new(),
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("the server answers");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base))
            .send()
            .await
            .expect("the server answers");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

#[sqlx::test]
async fn the_admin_api_queues_a_static_run_on_request(pool: PgPool) {
    let settings = Settings {
        allowlist: vec![
            ("ACM".to_owned(), "XSTO".to_owned()),
            ("VOLV B".to_owned(), "XSTO".to_owned()),
        ],
        ..Settings::default()
    };
    let rig = Rig::with(pool, settings, 2).await;
    rig.company("ACM").await;
    rig.company("VOLV B").await;
    rig.complete_static("ACM", utc(2026, 12, 1, 8, 0)).await;
    let admin = Admin::start(rig.triggers.clone()).await;

    let (status, body) = admin.post("/profiles/ACM/XSTO/static").await;
    assert_eq!(
        status, 202,
        "a manual run ignores the age of the profile: {body}"
    );
    assert_eq!(body["status"], "queued");
    let id = body["run_id"].as_i64().expect("a run id");
    let run = rig
        .world
        .store
        .profile_run(id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.trigger, "manual");

    let (status, again) = admin.post("/profiles/acm/xsto/static").await;
    assert_eq!(status, 200);
    assert_eq!(again, json!({"status": "already_active", "run_id": id}));

    let (status, spaced) = admin.post("/profiles/VOLV%20B/XSTO/static").await;
    assert_eq!(status, 202, "{spaced}");
    let (status, body) = admin.post("/profiles/NOPE/XSTO/static").await;
    assert_eq!(status, 403, "outside the allowlist: {body}");
    let (status, dynamic) = admin.post("/profiles/ACM/XSTO/dynamic").await;
    assert_eq!(
        status, 202,
        "a dynamic run is queued beside the static one: {dynamic}"
    );
    let dynamic_run = rig
        .world
        .store
        .profile_run(dynamic["run_id"].as_i64().expect("a run id"))
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (dynamic_run.kind.as_str(), dynamic_run.trigger.as_str()),
        ("dynamic", "manual")
    );
    let (status, again) = admin.post("/profiles/ACM/XSTO/dynamic").await;
    assert_eq!(status, 200, "one dynamic run at a time: {again}");
    assert_eq!(
        again,
        json!({"status": "already_active", "run_id": dynamic["run_id"]})
    );
    let (status, _) = admin.post("/profiles/ACM/XSTO/section").await;
    assert_eq!(status, 404, "only the static and dynamic runs are offered");
}

#[sqlx::test]
async fn the_admin_api_returns_the_profile_and_a_run_in_the_shape_the_cli_reads(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    rig.complete_static("ACM", utc(2026, 12, 1, 8, 0)).await;
    let admin = Admin::start_with_reads(&rig).await;

    let (status, profile) = admin.get("/profiles/ACM/XSTO").await;
    assert_eq!(status, 200, "{profile}");
    assert_eq!(profile["ticker"], "ACM");
    let fact = &profile["sections"]["identity"][0];
    assert_eq!(fact["key"], "reporting_currency");
    assert_eq!(fact["value"], "SEK");
    assert_eq!(fact["source"]["name"], "annual report");
    assert!(fact["observed_at"].is_string());
    assert!(profile["sections"]["upcoming_events"].is_array());
    assert!(profile["sections"]["insider_transactions"].is_array());
    assert!(profile["last_static"].is_string(), "{profile}");
    assert!(profile["last_dynamic"].is_null());

    let (status, earlier) = admin.get("/profiles/ACM/XSTO?as_of=2026-11-01").await;
    assert_eq!(status, 200);
    assert!(
        earlier["last_static"].is_null(),
        "no look-ahead in the run dates"
    );
    let (status, _) = admin.get("/profiles/ACM/XSTO?as_of=yesterday").await;
    assert_eq!(status, 400);

    let (status, run) = admin.get("/profile-runs/1").await;
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["kind"], "static");
    assert_eq!(run["facts_stored"], 1);
    let (status, _) = admin.get("/profile-runs/999").await;
    assert_eq!(status, 404);
}

#[sqlx::test]
async fn the_admin_api_refuses_a_company_that_is_not_registered(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let admin = Admin::start(rig.triggers.clone()).await;
    let (status, body) = admin.post("/profiles/NOPE/XSTO/static").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        rig.triggers
            .request_static("NOPE", "XSTO")
            .await
            .expect("handled"),
        ManualOutcome::NotRegistered
    );
    assert_eq!(
        rig.world
            .store
            .profile_queue_depth(rig.world.clock.now())
            .await
            .expect("depth"),
        0
    );
}

#[sqlx::test]
async fn the_database_allows_one_active_static_run_and_one_annual_trigger_per_year(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let now = rig.world.clock.now();
    let store = &rig.world.store;
    let kind = ProfileKind::Static;
    let first = store
        .enqueue_profile_run("ACM", "XSTO", &kind, Trigger::Registered, None, now)
        .await
        .expect("queued");
    let Enqueued::Queued(id) = first else {
        panic!("{first:?}")
    };
    assert_eq!(
        store
            .enqueue_profile_run("ACM", "XSTO", &kind, Trigger::Backfill, None, now)
            .await
            .expect("queued"),
        Enqueued::AlreadyActive(id)
    );
    assert!(
        matches!(
            store
                .enqueue_profile_run("ACM", "XNAS", &kind, Trigger::Registered, None, now)
                .await
                .expect("queued"),
            Enqueued::Queued(_)
        ),
        "the same ticker on another exchange is another company"
    );
    let dynamic = store
        .enqueue_profile_run(
            "ACM",
            "XSTO",
            &ProfileKind::Dynamic,
            Trigger::Schedule,
            None,
            now,
        )
        .await
        .expect("queued");
    assert!(
        matches!(dynamic, Enqueued::Queued(_)),
        "only static runs are limited to one: {dynamic:?}"
    );
    let raw = sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at)
         VALUES ('ACM', 'XSTO', 'static', 'manual', 'running', now(), now())",
    )
    .execute(&rig.world.analyst)
    .await;
    assert!(
        raw.is_err(),
        "a second active static run is refused by the database"
    );
    let closed = sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at)
         VALUES ('ACM', 'XSTO', 'static', 'manual', 'succeeded', now(), now())",
    )
    .execute(&rig.world.analyst)
    .await;
    assert!(closed.is_err(), "a closed run needs a finish time");
}

fn config(extra: &[(&'static str, &'static str)]) -> analyst::Config {
    let mut pairs = vec![
        ("DATABASE_URL", "postgres://a"),
        ("SIGNAL_DATABASE_URL", "postgres://b"),
        ("KAFKA_BROKERS", "kafka:9092"),
    ];
    pairs.extend_from_slice(extra);
    analyst::Config::from_lookup(|name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    })
    .expect("valid")
}

#[sqlx::test]
async fn the_admin_api_answers_whenever_the_prep_image_is_set(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let triggers = |config: &analyst::Config| {
        config.profiles_enabled().then(|| {
            ProfileTriggers::new(
                rig.world.store.clone(),
                rig.world.signal.clone(),
                rig.world.clock.clone(),
                rig.wake.clone(),
                config.profile_static_max_age,
            )
            .with_dynamic_enabled(config.profile_dynamic_enabled)
        })
    };
    assert!(
        triggers(&config(&[])).is_none(),
        "without PREP_IMAGE nothing profile-related runs"
    );
    for extra in [
        vec![
            ("PREP_IMAGE", "nexus-analyst-prep:0.3.0"),
            ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
        ],
        vec![
            ("PREP_IMAGE", "nexus-analyst-prep:0.3.0"),
            ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
            ("PROFILE_ENABLED", "false"),
        ],
    ] {
        let config = config(&extra);
        let triggers = triggers(&config).expect("profiles are on with a PREP_IMAGE");
        let admin = Admin::start(triggers).await;
        let (status, body) = admin.post("/profiles/ACM/XSTO/static").await;
        assert!(status == 202 || status == 200, "{extra:?}: {status} {body}");
        assert!(body["run_id"].as_i64().is_some(), "{body}");
    }
}

#[sqlx::test]
async fn a_run_cancelled_after_its_claim_never_gets_a_job(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("RUN").await;
    let RegistrationOutcome::Queued(id) = rig
        .triggers
        .on_registration(&registration("RUN", "XSTO", false))
        .await
        .expect("handled")
    else {
        panic!("queued")
    };
    let mut lock = rig
        .world
        .signal_writer
        .begin()
        .await
        .expect("a transaction");
    sqlx::query("LOCK TABLE companies IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("signal's companies locked");
    let scheduler = Arc::new(ProfileScheduler::new(
        rig.world.store.clone(),
        rig.world.signal.clone(),
        rig.launcher.clone() as Arc<dyn ProfileLauncher>,
        rig.world.clock.clone(),
        2,
        Duration::from_secs(10),
    ));
    let pass = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.pass().await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while rig.status_of(id).await != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run is claimed while the company read waits on the lock");
    assert_eq!(
        rig.triggers
            .unregister("RUN", "XSTO")
            .await
            .expect("unregistered"),
        RegistrationOutcome::Unregistered {
            cancelled: 1,
            stopped: 0
        }
    );
    lock.rollback().await.expect("lock released");

    let pass = pass.await.expect("the pass ends").expect("pass");
    assert_eq!((pass.started, pass.cancelled), (0, 1));
    assert!(
        rig.launcher.launched().is_empty(),
        "the re-check before the launch creates no Job for a cancelled run"
    );
    assert!(
        rig.launcher.deleted().is_empty(),
        "so there is none to delete"
    );
    assert_eq!(rig.status_of(id).await, "cancelled");
}
