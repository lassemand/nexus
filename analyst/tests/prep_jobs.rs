//! The Kubernetes launcher and the Job watcher against a fake Kubernetes API,
//! with the analyst's database and signal's real schema.

mod common;

use std::sync::Arc;
use std::time::Duration;

use analyst::launcher::{JOB_TTL, PREP_SECRET};
use analyst::{
    Clock, JobSettings, KubeLauncher, NewNote, PrepInput, PrepLauncher, PrepWatcher,
    ReconcileReport, TargetStatus,
};
use chrono::{DateTime, Utc};
use common::kube::{End, FakeKube, NAMESPACE};
use common::{date, time, utc, World};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

fn settings() -> JobSettings {
    JobSettings {
        image: "registry/nexus-analyst-prep:0.1.0".into(),
        namespace: NAMESPACE.into(),
        timeout: Duration::from_secs(1800),
        upload_url: "http://analyst.analyst.svc.cluster.local:8081/kernels".into(),
        secret_name: PREP_SECRET.into(),
        ttl: JOB_TTL,
        cpu_request: "1".into(),
        memory_request: "2Gi".into(),
        memory_limit: "4Gi".into(),
    }
}

async fn world(pool: PgPool, kube: &FakeKube, now: DateTime<Utc>) -> World {
    let client = kube.client();
    World::with_launcher(pool, now, move |signal, clock| {
        Arc::new(KubeLauncher::new(
            client,
            signal,
            clock as Arc<dyn Clock>,
            settings(),
        )) as Arc<dyn PrepLauncher>
    })
    .await
}

fn watcher(w: &World, kube: &FakeKube) -> PrepWatcher {
    PrepWatcher::new(
        kube.client(),
        NAMESPACE,
        w.store.clone(),
        w.scheduler.clone(),
        w.clock.clone(),
    )
}

async fn register(w: &World, ticker: &str, mic: &str, slug: Option<&str>) {
    w.add_company(ticker, mic).await;
    sqlx::query(
        "UPDATE companies SET name = $3, mfn_slug = $4 WHERE ticker = $1 AND exchange_mic = $2",
    )
    .bind(ticker)
    .bind(mic)
    .bind(format!("{ticker} Group AB"))
    .bind(slug)
    .execute(&w.signal_writer)
    .await
    .expect("company details");
}

async fn released(w: &World, ticker: &str, news_id: &str, at: DateTime<Utc>, correction: bool) {
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, description, status, \
             source, source_id, url, lang, report_kind, is_correction) \
         VALUES ($1, 'XSTO', $2, $3, $4, 'occurred', 'mfn', $5, $6, 'en', 'interim', $7)",
    )
    .bind(ticker)
    .bind(if correction { "report_correction" } else { "quarterly_report" })
    .bind(at)
    .bind(format!("Interim report {news_id}"))
    .bind(news_id)
    .bind(format!("https://mfn.se/a/x/{news_id}"))
    .bind(correction)
    .execute(&w.signal_writer)
    .await
    .expect("released report");
}

#[derive(Debug, sqlx::FromRow)]
struct Run {
    id: i64,
    outcome: String,
    detail: Option<String>,
    job_name: Option<String>,
    upload_token_hash: Option<String>,
}

async fn runs(w: &World) -> Vec<Run> {
    sqlx::query_as(
        "SELECT id, outcome, detail, job_name, upload_token_hash FROM prep_runs ORDER BY id",
    )
    .fetch_all(&w.analyst)
    .await
    .expect("runs")
}

fn env(job: &Value, name: &str) -> Option<String> {
    job["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .expect("env")
        .iter()
        .find(|v| v["name"] == name)
        .and_then(|v| v["value"].as_str().map(str::to_owned))
}

async fn due_world(pool: PgPool, kube: &FakeKube, slug: Option<&str>) -> World {
    let w = world(pool, kube, utc(2026, 12, 9, 19, 0)).await;
    register(&w, "AAA", "XSTO", slug).await;
    w.schedule("AAA", "XSTO", date(2026, 12, 10), Some(time(8, 0)))
        .await;
    w
}

#[sqlx::test]
async fn a_due_report_starts_a_job_with_its_input_and_a_hashed_token(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    for month in 1..=10u32 {
        released(
            &w,
            "AAA",
            &format!("r{month:02}"),
            utc(2026, month, 20, 6, 0),
            false,
        )
        .await;
    }
    released(&w, "AAA", "c10", utc(2026, 10, 21, 6, 0), true).await;
    released(&w, "AAA", "later", utc(2026, 12, 9, 19, 30), false).await;
    w.store
        .insert_note(&NewNote {
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            fiscal_period: None,
            text: "margins matter".into(),
            author: "tester".into(),
            created_at: utc(2026, 12, 9, 12, 0),
            received_at: utc(2026, 12, 9, 12, 0),
            source_event_id: uuid::Uuid::from_u128(1),
        })
        .await
        .expect("note");

    let report = w.scheduler.pass().await.expect("pass");
    assert_eq!((report.started, report.launch_failed), (1, 0));

    let posted = kube.posted();
    assert_eq!(posted.len(), 1);
    let job = &posted[0];
    assert_eq!(job["metadata"]["namespace"], NAMESPACE);
    assert_eq!(
        job["metadata"]["labels"]["app.kubernetes.io/name"],
        "analyst-prep"
    );
    assert_eq!(
        job["spec"]["template"]["metadata"]["labels"]["app.kubernetes.io/name"],
        "analyst-prep"
    );
    assert_eq!(job["spec"]["backoffLimit"], 0);
    assert_eq!(job["spec"]["activeDeadlineSeconds"], 1800);
    assert_eq!(job["spec"]["ttlSecondsAfterFinished"], 86_400);
    assert_eq!(
        job["spec"]["template"]["spec"]["automountServiceAccountToken"],
        false
    );
    assert_eq!(job["spec"]["template"]["spec"]["restartPolicy"], "Never");

    let token = env(job, "PREP_UPLOAD_TOKEN").expect("token");
    assert!(token.len() >= 64);
    let input: PrepInput =
        serde_json::from_str(&env(job, "PREP_INPUT").expect("input")).expect("PREP_INPUT");
    assert_eq!(input.company.ticker, "AAA");
    assert_eq!(input.company.exchange_mic, "XSTO");
    assert_eq!(input.company.name, "AAA Group AB");
    assert_eq!(input.company.mfn_slug, "aaa-group");
    assert_eq!(input.company.currency, "SEK");
    assert_eq!(input.company.news_url, "https://mfn.se/all/a/aaa-group");
    assert_eq!(input.report.kind, "interim");
    assert_eq!(input.report.expected_at, "2026-12-10T07:00:00Z");
    assert!(input.report.expected_time_known);
    assert_eq!(input.languages, ["sv", "en"]);
    assert_eq!(input.prep_started_at, "2026-12-09T19:00:00Z");
    let ids: Vec<&str> = input
        .previous_reports
        .iter()
        .map(|r| r.news_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["r10", "r09", "r08", "r07", "r06", "r05", "r04", "r03"]
    );
    assert_eq!(
        input.previous_reports[0].published_at,
        "2026-10-20T06:00:00Z"
    );
    assert_eq!(input.previous_reports[0].title, "Interim report r10");
    assert_eq!(input.previous_reports[0].lang, "en");
    assert_eq!(input.notes.len(), 1);
    assert_eq!(input.notes[0].text, "margins matter");

    let runs = runs(&w).await;
    assert_eq!(runs.len(), 1);
    let name = job["metadata"]["name"].as_str().expect("name");
    assert_eq!(runs[0].job_name.as_deref(), Some(name));
    assert_eq!(
        runs[0].upload_token_hash.as_deref(),
        Some(hex::encode(Sha256::digest(token.as_bytes())).as_str())
    );
    assert_eq!(runs[0].outcome, "running");
}

#[sqlx::test]
async fn a_company_without_a_slug_starts_no_job(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, None).await;

    let report = w.scheduler.pass().await.expect("pass");
    assert_eq!((report.started, report.launch_failed), (0, 1));
    assert!(kube.posted().is_empty());
    let runs = runs(&w).await;
    assert_eq!(runs[0].outcome, "failed");
    assert_eq!(runs[0].detail.as_deref(), Some("AAA:XSTO has no mfn_slug"));
    assert_eq!(
        w.target("AAA").await.status().expect("status"),
        TargetStatus::Waiting
    );
}

#[sqlx::test]
async fn a_rejected_create_keeps_the_token_out_of_the_error(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    kube.reject_creates(422);

    let report = w.scheduler.pass().await.expect("pass");
    assert_eq!(report.launch_failed, 1);
    let token = env(&kube.posted()[0], "PREP_UPLOAD_TOKEN").expect("token");
    let runs = runs(&w).await;
    let detail = runs[0].detail.clone().expect("detail");
    assert!(detail.contains("cannot create Job"), "{detail}");
    assert!(detail.contains("<redacted>"), "{detail}");
    assert!(!detail.contains(&token));
    assert_eq!(runs[0].upload_token_hash, None);
}

async fn started(w: &World, kube: &FakeKube) -> (i64, String) {
    assert_eq!(w.scheduler.pass().await.expect("pass").started, 1);
    let run = runs(w).await.pop().expect("a run");
    let name = run.job_name.expect("job name");
    assert_eq!(kube.jobs().len(), 1);
    (run.id, name)
}

async fn outcome_after(pool: PgPool, end: End) -> (Run, TargetStatus, ReconcileReport) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    let (_, name) = started(&w, &kube).await;
    let watcher = watcher(&w, &kube);
    let (idle, _) = watcher.relist().await.expect("relist");
    assert_eq!((idle.finished, idle.watched), (0, 1));
    kube.end_job(&name, end);
    let (report, _) = watcher.relist().await.expect("relist");
    let (again, _) = watcher.relist().await.expect("relist");
    assert_eq!(again.finished, 0);
    let run = runs(&w).await.pop().expect("run");
    (run, w.target("AAA").await.status().expect("status"), report)
}

#[sqlx::test]
async fn a_failed_job_fails_the_run_and_retries(pool: PgPool) {
    let (run, status, report) = outcome_after(pool, End::Failed).await;
    assert_eq!(report.finished, 1);
    assert_eq!(run.outcome, "failed");
    assert_eq!(
        run.detail.as_deref(),
        Some("BackoffLimitExceeded: Job has reached the specified backoff limit")
    );
    assert_eq!(status, TargetStatus::Waiting);
}

#[sqlx::test]
async fn a_job_past_its_deadline_times_the_run_out(pool: PgPool) {
    let (run, status, report) = outcome_after(pool, End::Deadline).await;
    assert_eq!(report.finished, 1);
    assert_eq!(run.outcome, "timed_out");
    assert_eq!(status, TargetStatus::Waiting);
}

#[sqlx::test]
async fn a_job_that_succeeded_without_an_upload_fails_the_run(pool: PgPool) {
    let (run, status, report) = outcome_after(pool, End::Succeeded).await;
    assert_eq!(report.finished, 1);
    assert_eq!(run.outcome, "failed");
    assert_eq!(run.detail.as_deref(), Some("no_upload"));
    assert_eq!(status, TargetStatus::Waiting);
}

#[sqlx::test]
async fn a_closed_run_is_left_alone(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    let (run_id, name) = started(&w, &kube).await;
    w.scheduler
        .finish_run(run_id, analyst::RunResult::Succeeded, None)
        .await
        .expect("accepted");
    kube.end_job(&name, End::Succeeded);

    let (report, _) = watcher(&w, &kube).relist().await.expect("relist");
    assert_eq!(report.finished, 0);
    let run = runs(&w).await.pop().expect("run");
    assert_eq!((run.outcome.as_str(), run.detail), ("succeeded", None));
    assert_eq!(
        w.target("AAA").await.status().expect("status"),
        TargetStatus::Ready
    );
}

#[sqlx::test]
async fn after_a_restart_every_running_run_is_reconciled(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, utc(2026, 12, 9, 18, 0)).await;
    for ticker in ["AAA", "BBB", "CCC"] {
        register(&w, ticker, "XSTO", Some(&ticker.to_lowercase())).await;
        w.schedule(ticker, "XSTO", date(2026, 12, 10), Some(time(8, 0)))
            .await;
    }
    w.scheduler
        .pass()
        .await
        .expect("first pass creates the targets");
    let mut ids = Vec::new();
    for ticker in ["AAA", "BBB", "CCC"] {
        let target = w.target(ticker).await;
        let run = w
            .store
            .start_preparation(target.id, w.clock.now())
            .await
            .expect("start")
            .expect("a run");
        let name = format!("analyst-prep-{}-000000", run.id);
        w.store
            .set_run_launch(run.id, Some(&name), Some(&format!("hash-{}", run.id)), None)
            .await
            .expect("launch");
        ids.push((run.id, name));
    }
    kube.add_job(&ids[1].1, ids[1].0);
    kube.end_job(&ids[1].1, End::Failed);
    kube.add_job(&ids[2].1, ids[2].0);
    kube.add_job("analyst-prep-999-ffffff", 999);
    kube.end_job("analyst-prep-999-ffffff", End::Succeeded);

    let report = watcher(&w, &kube).reconcile().await.expect("reconcile");
    assert_eq!((report.missing, report.finished, report.watched), (1, 1, 1));
    let runs = runs(&w).await;
    let by_id = |id: i64| runs.iter().find(|r| r.id == id).expect("run");
    assert_eq!(by_id(ids[0].0).outcome, "failed");
    assert_eq!(by_id(ids[0].0).detail.as_deref(), Some("job_missing"));
    assert_eq!(by_id(ids[1].0).outcome, "failed");
    assert_eq!(by_id(ids[2].0).outcome, "running");
}

#[sqlx::test]
async fn a_run_without_a_job_is_missing_only_after_the_grace(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    let (_, _) = started(&w, &kube).await;
    let run = runs(&w).await.pop().expect("run");
    sqlx::query("UPDATE prep_runs SET job_name = 'analyst-prep-gone' WHERE id = $1")
        .bind(run.id)
        .execute(&w.analyst)
        .await
        .expect("renamed");
    let watcher = watcher(&w, &kube);

    let (report, _) = watcher.relist().await.expect("relist");
    assert_eq!(report.missing, 0);
    w.clock.set(utc(2026, 12, 9, 19, 2));
    let (report, _) = watcher.relist().await.expect("relist");
    assert_eq!(report.missing, 1);
    assert_eq!(runs(&w).await[0].detail.as_deref(), Some("job_missing"));
}

#[sqlx::test]
async fn the_watch_reports_a_failed_job_within_seconds(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = due_world(pool, &kube, Some("aaa-group")).await;
    let (run_id, name) = started(&w, &kube).await;
    let watcher = Arc::new(watcher(&w, &kube));
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let running = {
        let watcher = watcher.clone();
        tokio::spawn(async move {
            watcher
                .run(async move {
                    let _ = stop_rx.wait_for(|s| *s).await;
                })
                .await;
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    kube.end_job(&name, End::Deadline);

    let mut outcome = String::new();
    for _ in 0..100 {
        outcome = runs(&w).await.pop().expect("run").outcome;
        if outcome != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(outcome, "timed_out", "run {run_id}");
    let _ = stop_tx.send(true);
    running.await.expect("the watcher stops");
}

#[tokio::test]
async fn the_fake_api_lists_and_watches_through_the_real_client() {
    use futures_util::TryStreamExt;
    use k8s_openapi::api::batch::v1::Job;
    use kube::api::{ListParams, WatchEvent, WatchParams};

    let kube = FakeKube::start().await;
    kube.add_job("analyst-prep-1-aaaaaa", 1);
    kube.end_job("analyst-prep-1-aaaaaa", End::Deadline);
    let jobs: kube::Api<Job> = kube::Api::namespaced(kube.client(), NAMESPACE);

    let list = jobs
        .list(&ListParams::default().labels(analyst::launcher::JOB_SELECTOR))
        .await
        .expect("list");
    assert_eq!(list.items.len(), 1);
    assert_eq!(
        analyst::job_state(&list.items[0]),
        analyst::JobState::TimedOut
    );

    let events: Vec<WatchEvent<Job>> = jobs
        .watch(&WatchParams::default(), "0")
        .await
        .expect("watch")
        .try_collect()
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    let WatchEvent::Modified(job) = &events[0] else {
        panic!("a MODIFIED event, got {:?}", events[0]);
    };
    assert_eq!(analyst::run_id_of(job), Some(1));
}
