//! The company profile in `PREP_INPUT` (NEX-322): read as of the preparation's
//! start, absent when the company has none, trimmed when the input would not
//! fit an environment variable. The Job is created on a fake Kubernetes API,
//! with the analyst's database and signal's real schema.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use analyst::launcher::{JOB_TTL, PREP_SECRET};
use analyst::profile::input::MAX_PREP_INPUT_BYTES;
use analyst::{JobSettings, KubeLauncher, PrepInput, PrepLauncher, PrepRequest, Profiles, Store};
use chrono::{DateTime, Utc};
use common::kube::{FakeKube, NAMESPACE};
use common::{date, time, utc, World};
use serde_json::{json, Value};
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

fn now() -> DateTime<Utc> {
    utc(2026, 12, 9, 19, 0)
}

async fn world(pool: PgPool, kube: &FakeKube, with_profiles: bool) -> World {
    let client = kube.client();
    let analyst = pool.clone();
    let w = World::with_launcher(pool, now(), move |signal, clock| {
        let launcher = KubeLauncher::new(client, signal.clone(), settings());
        let launcher = if with_profiles {
            launcher.with_profiles(Profiles::new(
                Store::new(analyst),
                signal.pool().clone(),
                clock,
            ))
        } else {
            launcher
        };
        Arc::new(launcher) as Arc<dyn PrepLauncher>
    })
    .await;
    w.add_company("AAA", "XSTO").await;
    sqlx::query(
        "UPDATE companies SET name = 'AAA Group AB', mfn_slug = 'aaa-group' WHERE ticker = 'AAA'",
    )
    .execute(&w.signal_writer)
    .await
    .expect("company details");
    w.schedule("AAA", "XSTO", date(2026, 12, 10), Some(time(8, 0)))
        .await;
    w
}

fn env(job: &Value, name: &str) -> Option<String> {
    job["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .expect("env")
        .iter()
        .find(|v| v["name"] == name)
        .and_then(|v| v["value"].as_str().map(str::to_owned))
}

/// The raw `PREP_INPUT` text and its JSON, of the only Job created.
fn input_of(kube: &FakeKube) -> (String, Value) {
    let posted = kube.posted();
    assert_eq!(posted.len(), 1, "one Job");
    let text = env(&posted[0], "PREP_INPUT").expect("PREP_INPUT");
    let value = serde_json::from_str(&text).expect("JSON");
    (text, value)
}

async fn start(w: &World) {
    let report = w.scheduler.pass().await.expect("pass");
    assert_eq!((report.started, report.launch_failed), (1, 0));
}

async fn standard_facts(w: &World) {
    w.profile_fact(
        "AAA",
        "watched_kpis",
        "kpis",
        json!([{"name": "order intake", "why": "leads sales"}]),
        utc(2026, 5, 1, 0, 0),
        utc(2026, 6, 1, 0, 0),
    )
    .await;
    w.profile_fact(
        "AAA",
        "guidance",
        "in_force",
        json!({"text": "growth of 5 to 8 percent"}),
        utc(2026, 12, 9, 11, 0),
        utc(2026, 12, 9, 12, 0),
    )
    .await;
    w.profile_fact(
        "AAA",
        "board",
        "members",
        json!([{"name": "A. Chair"}]),
        utc(2026, 12, 9, 20, 0),
        utc(2026, 12, 9, 20, 30),
    )
    .await;
}

#[sqlx::test]
async fn a_preparation_gets_the_profile_as_of_its_start(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, true).await;
    standard_facts(&w).await;
    start(&w).await;
    let (_, input) = input_of(&kube);
    let profile = &input["profile"];
    assert_eq!(
        profile["as_of"], "2026-12-09T19:00:00Z",
        "the preparation's start"
    );
    let sections: Vec<&str> = profile["sections"]
        .as_object()
        .expect("sections")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sections,
        ["guidance", "watched_kpis"],
        "the board fact was only known after the start"
    );
    let kpis = &profile["sections"]["watched_kpis"]["kpis"];
    assert_eq!(kpis["value"][0]["name"], "order intake");
    assert_eq!(kpis["source_name"], "the annual report");
    assert_eq!(kpis["source_url"], "https://example.com/ar");
    assert_eq!(kpis["as_of"], "2026-05-01T00:00:00Z");
    assert!(profile["derived"]["upcoming_events"].is_array());
    let typed: PrepInput = serde_json::from_value(input).expect("PrepInput");
    assert!(typed.profile.is_some());
}

#[sqlx::test]
async fn a_company_without_a_profile_prepares_without_the_field(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, true).await;
    start(&w).await;
    let (_, input) = input_of(&kube);
    assert!(input.get("profile").is_none(), "{input}");
    assert_eq!(input["company"]["ticker"], "AAA");
    assert!(input["previous_reports"].is_array());
}

#[sqlx::test]
async fn a_launcher_without_profiles_never_adds_the_field(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, false).await;
    standard_facts(&w).await;
    start(&w).await;
    let (_, input) = input_of(&kube);
    assert!(input.get("profile").is_none());
}

#[sqlx::test]
async fn a_fact_superseded_before_the_start_is_read_as_its_newest_version(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, true).await;
    w.profile_fact(
        "AAA",
        "guidance",
        "in_force",
        json!({"text": "old"}),
        utc(2026, 8, 1, 0, 0),
        utc(2026, 8, 1, 0, 0),
    )
    .await;
    w.profile_fact(
        "AAA",
        "guidance",
        "in_force",
        json!({"text": "new"}),
        utc(2026, 11, 1, 0, 0),
        utc(2026, 11, 1, 0, 0),
    )
    .await;
    w.profile_fact(
        "AAA",
        "guidance",
        "in_force",
        json!({"text": "future"}),
        utc(2026, 12, 15, 0, 0),
        utc(2026, 12, 15, 0, 0),
    )
    .await;
    start(&w).await;
    let (_, input) = input_of(&kube);
    assert_eq!(
        input["profile"]["sections"]["guidance"]["in_force"]["value"]["text"],
        "new"
    );
}

#[sqlx::test]
async fn a_large_profile_drops_the_announcements_summary_and_keeps_the_input_under_the_limit(
    pool: PgPool,
) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, true).await;
    standard_facts(&w).await;
    w.profile_fact(
        "AAA",
        "announcements_summary",
        "items",
        json!({"items": ["x".repeat(MAX_PREP_INPUT_BYTES + 5_000)]}),
        utc(2026, 12, 1, 0, 0),
        utc(2026, 12, 1, 0, 0),
    )
    .await;
    start(&w).await;
    let (text, input) = input_of(&kube);
    assert!(text.len() <= MAX_PREP_INPUT_BYTES, "{} bytes", text.len());
    assert!(input["profile"]["sections"]
        .get("announcements_summary")
        .is_none());
    assert!(input["profile"]["sections"].get("watched_kpis").is_some());
    assert!(input["profile"]["sections"].get("guidance").is_some());
}

#[sqlx::test]
async fn reading_the_profile_into_the_input_takes_under_200_milliseconds(pool: PgPool) {
    let kube = FakeKube::start().await;
    let w = world(pool, &kube, true).await;
    standard_facts(&w).await;
    start(&w).await;
    let launcher = KubeLauncher::new(kube.client(), w.signal.clone(), settings()).with_profiles(
        Profiles::new(w.store.clone(), w.signal.pool().clone(), w.clock.clone()),
    );
    let request = PrepRequest {
        target: w.target("AAA").await,
        run_id: 1,
        attempt: 1,
        notes: Vec::new(),
        started_at: now(),
        test: None,
    };
    launcher.input_for(&request).await.expect("warm-up");
    let mut took = Vec::new();
    for _ in 0..11 {
        let started = Instant::now();
        let input = launcher.input_for(&request).await.expect("input");
        took.push(started.elapsed());
        assert!(input.profile.is_some());
    }
    took.sort();
    let median = took[took.len() / 2];
    assert!(median < Duration::from_millis(200), "median {median:?}");
}
