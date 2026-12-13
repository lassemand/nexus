//! Company profiles: versioned facts, point-in-time reads, the derived
//! sections from signal, schema validation through `POST /profiles`,
//! the append-only table and the transcript retention.

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use analyst::api::ApiState;
use analyst::profile::triggers::{ProfileTriggers, RegistrationOutcome};
use analyst::profile::{
    validate, ChangeKind, NewProfileRun, ProfileKind, ProfileRunEnd, ProfileSchema, Scope, Trigger,
    ValidFact,
};
use analyst::store::{RunRecord, Transcript};
use analyst::{
    Clock, KernelRegistry, KernelRuntime, Profiles, RuntimeConfig, Store, KERNEL_CODE_RETENTION,
};
use chrono::{DateTime, Utc};
use common::{utc, World};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const TICKER: &str = "AAA";
const MIC: &str = "XSTO";

fn facts(scope: &Scope, value: Value, now: DateTime<Utc>) -> Vec<ValidFact> {
    validate(ProfileSchema::bundled(), scope, &value, now).expect("valid facts")
}

async fn run(store: &Store, kind: ProfileKind, at: DateTime<Utc>, token: Option<&str>) -> i64 {
    store
        .start_profile_run(&NewProfileRun {
            ticker: TICKER.into(),
            exchange_mic: MIC.into(),
            kind,
            trigger: Trigger::Manual,
            job_name: None,
            upload_token_hash: token.map(|t| hex::encode(Sha256::digest(t.as_bytes()))),
            image: Some("registry/nexus-analyst-profile:0.1.0".into()),
            started_at: at,
        })
        .await
        .expect("run")
}

async fn upload(store: &Store, kind: ProfileKind, at: DateTime<Utc>, value: Value) {
    let scope = kind.scope();
    let id = run(store, kind, at, None).await;
    store
        .store_profile_upload(id, &facts(&scope, value, at), &RunRecord::default(), at)
        .await
        .expect("stored");
}

fn board(names: &[&str], as_of: &str) -> Value {
    json!([{
        "section": "board", "key": "members", "source_name": "annual report", "as_of": as_of,
        "value": names.iter().map(|n| json!({"person": n, "role": "Member"})).collect::<Vec<_>>()
    }])
}

fn members(profile: &analyst::Profile) -> Option<Value> {
    profile
        .sections
        .get("board")
        .and_then(|keys| keys.get("members"))
        .map(|fact| fact.value.clone())
}

async fn profiles(world: &World) -> Profiles {
    Profiles::new(
        world.store.clone(),
        world.signal.pool().clone(),
        world.clock.clone(),
    )
}

#[sqlx::test]
async fn a_newer_version_supersedes_and_the_history_is_kept(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let store = &world.store;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 3, 1, 12, 0),
        board(&["A", "B"], "2026-02-20"),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 4, 1, 12, 0),
        board(&["A", "C"], "2026-03-25"),
    )
    .await;

    let history = store
        .fact_history(TICKER, MIC, "board", "members")
        .await
        .expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].superseded_at, Some(utc(2026, 4, 1, 12, 0)));
    assert_eq!(history[1].superseded_at, None);
    let current = profiles(&world)
        .await
        .profile(TICKER, MIC, None)
        .await
        .expect("profile");
    assert_eq!(
        members(&current),
        Some(json!([{"person": "A", "role": "Member"}, {"person": "C", "role": "Member"}]))
    );

    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 5, 1, 12, 0),
        board(&["A", "C"], "2026-04-28"),
    )
    .await;
    let history = store
        .fact_history(TICKER, MIC, "board", "members")
        .await
        .expect("history");
    assert_eq!(history.len(), 2, "the same value is not stored again");
    let (stored, unchanged): (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT facts_stored, facts_unchanged FROM profile_runs ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&world.analyst)
    .await
    .expect("run");
    assert_eq!((stored, unchanged), (Some(0), Some(1)));

    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 5, 2, 12, 0),
        board(&["Z"], "2025-06-01"),
    )
    .await;
    let history = store
        .fact_history(TICKER, MIC, "board", "members")
        .await
        .expect("history");
    assert_eq!(history.len(), 3);
    assert_eq!(
        history[2].superseded_at,
        Some(utc(2026, 5, 2, 12, 0)),
        "an older version found later is history"
    );
    let current = profiles(&world)
        .await
        .profile(TICKER, MIC, None)
        .await
        .expect("profile");
    assert_eq!(current.sections["board"]["members"].id, history[1].id);
    let then = profiles(&world)
        .await
        .profile(TICKER, MIC, Some(utc(2025, 12, 1, 0, 0)))
        .await
        .expect("profile");
    assert_eq!(
        members(&then),
        Some(json!([{"person": "Z", "role": "Member"}]))
    );
}

#[sqlx::test]
async fn an_as_of_read_excludes_later_facts_and_keeps_timeless_ones(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let store = &world.store;
    upload(
        store,
        ProfileKind::Static,
        utc(2026, 5, 1, 12, 0),
        json!([
            {"section": "identity", "key": "reporting_currency", "value": "SEK", "source_name": "annual report"},
            {"section": "classification", "key": "description", "value": "later dated", "source_name": "site", "as_of": "2026-04-01"}
        ]),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 5, 1, 13, 0),
        board(&["A"], "2026-01-10"),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 5, 1, 14, 0),
        board(&["B"], "2026-03-10"),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 5, 1, 15, 0),
        json!([{"section": "guidance", "key": "in_force", "source_name": "Q1 report", "as_of": "2026-04-24T06:00:00Z",
                "value": [{"metric": "margin", "guidance": "above 10%", "issued_at": "2026-04-24"}]}]),
    )
    .await;
    let reader = profiles(&world).await;

    let feb = reader
        .profile(TICKER, MIC, Some(utc(2026, 2, 15, 0, 0)))
        .await
        .expect("profile");
    assert_eq!(
        feb.sections["identity"]["reporting_currency"].value,
        json!("SEK")
    );
    assert_eq!(
        members(&feb),
        Some(json!([{"person": "A", "role": "Member"}]))
    );
    assert!(
        !feb.sections.contains_key("classification"),
        "a dated static fact is not known before its day"
    );
    assert!(!feb.sections.contains_key("guidance"));

    let day_of = reader
        .profile(TICKER, MIC, Some(utc(2026, 3, 10, 23, 59)))
        .await
        .expect("profile");
    assert_eq!(
        members(&day_of),
        Some(json!([{"person": "A", "role": "Member"}])),
        "a day is known only from its end"
    );
    let next_day = reader
        .profile(TICKER, MIC, Some(utc(2026, 3, 11, 0, 0)))
        .await
        .expect("profile");
    assert_eq!(
        members(&next_day),
        Some(json!([{"person": "B", "role": "Member"}]))
    );

    let before_report = reader
        .profile(TICKER, MIC, Some(utc(2026, 4, 24, 5, 59)))
        .await
        .expect("profile");
    assert!(!before_report.sections.contains_key("guidance"));
    let at_report = reader
        .profile(TICKER, MIC, Some(utc(2026, 4, 24, 6, 0)))
        .await
        .expect("profile");
    assert!(at_report.sections.contains_key("guidance"));

    let long_ago = reader
        .profile(TICKER, MIC, Some(utc(2020, 1, 1, 0, 0)))
        .await
        .expect("profile");
    assert_eq!(long_ago.sections.len(), 1);
    assert!(long_ago.sections["identity"].contains_key("reporting_currency"));
}

#[sqlx::test]
async fn changes_list_added_and_superseded_facts(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let store = &world.store;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 3, 1, 12, 0),
        board(&["A"], "2026-02-20"),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 4, 1, 12, 0),
        board(&["B"], "2026-03-25"),
    )
    .await;
    let reader = profiles(&world).await;

    let changes = reader
        .changes(TICKER, MIC, utc(2026, 3, 15, 0, 0))
        .await
        .expect("changes");
    let seen: Vec<(ChangeKind, Value)> = changes
        .iter()
        .map(|c| (c.kind, c.fact.value[0]["person"].clone()))
        .collect();
    assert_eq!(
        seen,
        vec![
            (ChangeKind::Superseded, json!("A")),
            (ChangeKind::Added, json!("B"))
        ]
    );
    assert!(reader
        .changes(TICKER, MIC, utc(2026, 4, 1, 12, 0))
        .await
        .expect("changes")
        .is_empty());
    assert_eq!(
        reader
            .changes(TICKER, MIC, utc(2026, 1, 1, 0, 0))
            .await
            .expect("changes")
            .len(),
        3
    );
}

#[sqlx::test]
async fn facts_are_append_only(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    upload(
        &world.store,
        ProfileKind::Dynamic,
        utc(2026, 3, 1, 12, 0),
        board(&["A"], "2026-02-20"),
    )
    .await;
    for sql in [
        "DELETE FROM profile_facts",
        "UPDATE profile_facts SET value = '[]'",
        "UPDATE profile_facts SET as_of = now()",
    ] {
        assert!(
            sqlx::query(sql).execute(&world.analyst).await.is_err(),
            "{sql}"
        );
    }
    sqlx::query("UPDATE profile_facts SET superseded_at = now()")
        .execute(&world.analyst)
        .await
        .expect("superseding is allowed once");
    assert!(
        sqlx::query("UPDATE profile_facts SET superseded_at = now() + interval '1 day'")
            .execute(&world.analyst)
            .await
            .is_err()
    );
}

async fn calendar_row(world: &World, day: &str, fetched_at: DateTime<Utc>, source: &str) -> i64 {
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
             report_kind, expected_date, calendar_label, calendar_fetched_at)
         VALUES ($1, $2, 'quarterly_report', $3::date::timestamptz, 'scheduled', $4, 'interim', $3::date, $5, $6)
         RETURNING id",
    )
    .bind(TICKER)
    .bind(MIC)
    .bind(day)
    .bind(source)
    .bind(format!("{source} {day}"))
    .bind(fetched_at)
    .fetch_one(&world.signal_writer)
    .await
    .expect("calendar row");
    id
}

async fn insider_filing(world: &World, person: &str, filed: &str) {
    let (person_id,): (i64,) = sqlx::query_as(
        "INSERT INTO persons (filer_name) VALUES ($1)
         ON CONFLICT (filer_name) WHERE filer_cik IS NULL DO UPDATE SET filer_name = EXCLUDED.filer_name
         RETURNING id",
    )
    .bind(person)
    .fetch_one(&world.signal_writer)
    .await
    .expect("person");
    sqlx::query(
        "INSERT INTO insider_filings (person_id, ticker, issuer_cik, filer_role, transaction_date,
             filing_date, shares, price_per_share, transaction_code)
         VALUES ($1, $2, '', 'CEO', $3::date - 2, $3::date, 100, 50.5, 'P')",
    )
    .bind(person_id)
    .bind(TICKER)
    .bind(filed)
    .execute(&world.signal_writer)
    .await
    .expect("filing");
}

#[sqlx::test]
async fn derived_sections_respect_as_of(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let page_may = calendar_row(&world, "2026-07-15", utc(2026, 3, 1, 5, 30), "mfn").await;
    let release = calendar_row(&world, "2026-07-17", utc(2026, 5, 10, 8, 0), "mfn_release").await;
    sqlx::query("UPDATE special_events SET superseded_by = $1 WHERE id = $2")
        .bind(release)
        .bind(page_may)
        .execute(&world.signal_writer)
        .await
        .expect("superseded");
    calendar_row(&world, "2026-04-20", utc(2026, 1, 5, 5, 30), "mfn").await;
    let released = calendar_row(&world, "2026-04-25", utc(2026, 1, 5, 5, 30), "mfn").await;
    sqlx::query("UPDATE special_events SET status = 'occurred', occurred_at = $2 WHERE id = $1")
        .bind(released)
        .bind(utc(2026, 4, 25, 6, 0))
        .execute(&world.signal_writer)
        .await
        .expect("released in place, as signal does");
    insider_filing(&world, "Person A", "2026-02-10").await;
    insider_filing(&world, "Person B", "2026-04-02").await;
    let reader = profiles(&world).await;

    let march = reader
        .profile(TICKER, MIC, Some(utc(2026, 3, 15, 0, 0)))
        .await
        .expect("profile");
    let days: Vec<String> = march
        .derived
        .upcoming_events
        .iter()
        .map(|e| e.expected_date.to_string())
        .collect();
    assert_eq!(
        days,
        vec!["2026-04-20", "2026-04-25", "2026-07-15"],
        "the page row wins until the release is known, and a report released since is still upcoming"
    );
    let people: Vec<&str> = march
        .derived
        .insider_transactions
        .iter()
        .map(|t| t.person.as_str())
        .collect();
    assert_eq!(people, vec!["Person A"]);

    let filing_day = reader
        .profile(TICKER, MIC, Some(utc(2026, 4, 2, 15, 0)))
        .await
        .expect("profile");
    assert_eq!(
        filing_day.derived.insider_transactions.len(),
        1,
        "a filing day is known only from its end"
    );

    let may = reader
        .profile(TICKER, MIC, Some(utc(2026, 5, 20, 0, 0)))
        .await
        .expect("profile");
    let days: Vec<String> = may
        .derived
        .upcoming_events
        .iter()
        .map(|e| e.expected_date.to_string())
        .collect();
    assert_eq!(
        days,
        vec!["2026-07-17"],
        "reports whose day has passed, released or not, and the superseded row are gone"
    );
    assert_eq!(may.derived.insider_transactions.len(), 2);

    let before = reader
        .profile(TICKER, MIC, Some(utc(2026, 1, 1, 0, 0)))
        .await
        .expect("profile");
    assert!(before.derived.upcoming_events.is_empty());
    assert!(before.derived.insider_transactions.is_empty());

    let current = reader.profile(TICKER, MIC, None).await.expect("profile");
    assert_eq!(current.derived.upcoming_events.len(), 1);
    assert_eq!(current.derived.insider_transactions.len(), 2);
}

const TOKEN: &str = "profile-token";

struct Api {
    world: World,
    base: String,
    client: reqwest::Client,
}

impl Api {
    async fn start(pool: PgPool, kind: ProfileKind) -> (Api, i64) {
        let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
        let run_id = run(&world.store, kind, world.clock.now(), Some(TOKEN)).await;
        let state = ApiState {
            store: world.store.clone(),
            scheduler: world.scheduler.clone(),
            runtime: Arc::new(KernelRuntime::new(RuntimeConfig::default()).expect("engine")),
            registry: Arc::new(KernelRegistry::new()),
            clock: world.clock.clone(),
            ready: Arc::new(AtomicBool::new(true)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(analyst::api::serve(listener, state, std::future::pending()));
        (
            Api {
                world,
                base,
                client: reqwest::Client::new(),
            },
            run_id,
        )
    }

    async fn post(&self, token: &str, body: &Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}/profiles", self.base))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("the server answers");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

fn problems(body: &Value) -> Vec<(String, String)> {
    body["problems"]
        .as_array()
        .expect("problems")
        .iter()
        .map(|p| {
            (
                p["path"].as_str().unwrap_or("").to_owned(),
                p["problem"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

#[sqlx::test]
async fn an_invalid_upload_is_422_with_every_problem(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Dynamic).await;
    let body = json!({"facts": [
        {"section": "weather", "key": "today", "value": 1, "source_name": "s"},
        {"section": "board", "key": "chair", "value": "X", "source_name": "s", "as_of": "2026-05-01"},
        {"section": "board", "key": "members", "value": [{"person": "A"}], "source_name": "s", "as_of": "2026-05-01"},
        {"section": "shareholders", "key": "top_holders", "value": [{"holder": "H"}], "source_name": "s"},
        {"section": "upcoming_events", "key": "next", "value": {}, "source_name": "s"},
        {"section": "identity", "key": "reporting_currency", "value": "SEK", "source_name": "s"},
        {"section": "guidance", "key": "in_force", "value": [], "source_name": "s", "as_of": "2026-07-01"},
        {"section": "guidance", "key": "in_force", "value": [], "source_name": "s", "as_of": "May 1st"},
        {"section": "board", "key": "members", "value": "everyone", "source_name": " ", "as_of": "2026-05-01"},
        {"section": "board", "key": "members"}
    ]});
    let (status, response) = api.post(TOKEN, &body).await;
    assert_eq!(status, 422);
    let found = problems(&response);
    let paths: Vec<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "facts[0].section",
            "facts[1].key",
            "facts[2].value[0].role",
            "facts[3].as_of",
            "facts[4].section",
            "facts[5].section",
            "facts[6].as_of",
            "facts[7].as_of",
            "facts[8].value",
            "facts[8].source_name",
            "facts[9]",
        ]
    );
    assert!(found[0].1.contains("unknown section"));
    assert!(found[1].1.contains("unknown key"));
    assert!(found[3].1.contains("as_of is required"));
    assert!(found[4].1.contains("derived"));
    assert!(found[5]
        .1
        .contains("dynamic run cannot upload section identity"));
    assert!(found[6].1.contains("future"));

    let stored: (i64,) = sqlx::query_as("SELECT count(*) FROM profile_facts")
        .fetch_one(&api.world.analyst)
        .await
        .expect("count");
    assert_eq!(stored.0, 0, "nothing of a rejected upload is stored");
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        run.status, "running",
        "the Job may correct and upload again"
    );
    assert!(run.detail.expect("detail").contains("facts[0].section"));

    let (status, _) = api.post(TOKEN, &json!({"facts": []})).await;
    assert_eq!(status, 422);
    let (status, _) = api.post(TOKEN, &json!({"stats": {}})).await;
    assert_eq!(status, 422);
}

#[sqlx::test]
async fn a_valid_upload_is_stored_and_closes_the_run(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Section("guidance".into())).await;
    let (status, _) = api.post("wrong", &json!({"facts": []})).await;
    assert_eq!(status, 401);
    let body = json!({
        "facts": [{"section": "guidance", "key": "in_force", "source_name": "Q1 report",
                   "source_url": "https://example.com/q1", "as_of": "2026-04-24T06:00:00Z",
                   "value": [{"metric": "margin", "guidance": "above 10%", "issued_at": "2026-04-24"}]}],
        "stats": {"model": "claude-opus-5-5", "cpu_seconds": 12.5, "wall_seconds": 300.0, "turns": 14},
        "transcript": {"gzip_base64": "H4sIAAAAAAAA"}
    });
    let (status, response) = api.post(TOKEN, &body).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(
        response,
        json!({"status": "stored", "stored": 1, "unchanged": 0})
    );
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(run.turns, Some(14));
    assert_eq!(run.facts_stored, Some(1));
    let fact = &api
        .world
        .store
        .fact_history(TICKER, MIC, "guidance", "in_force")
        .await
        .expect("history")[0];
    assert_eq!(fact.source_url.as_deref(), Some("https://example.com/q1"));
    assert_eq!(fact.as_of_precision.as_deref(), Some("instant"));
    assert_eq!(fact.run_id, run_id);
    let (status, _) = api.post(TOKEN, &body).await;
    assert_eq!(status, 409);
}

#[sqlx::test]
async fn an_upload_after_the_company_was_unregistered_is_refused(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Static).await;
    let triggers = ProfileTriggers::new(
        api.world.store.clone(),
        api.world.signal.clone(),
        api.world.clock.clone(),
        Arc::new(tokio::sync::Notify::new()),
        std::time::Duration::from_secs(365 * 24 * 3600),
    );
    assert_eq!(
        triggers
            .unregister(TICKER, MIC)
            .await
            .expect("unregistered"),
        RegistrationOutcome::Unregistered {
            cancelled: 1,
            stopped: 0
        }
    );
    let body = json!({
        "facts": [{"section": "identity", "key": "reporting_currency", "value": "SEK",
                   "source_name": "annual report"}],
        "stats": {"model": "claude-opus-5-5"}
    });
    let (status, _) = api.post(TOKEN, &body).await;
    assert_eq!(status, 409, "the run is no longer running");
    let (stored,): (i64,) = sqlx::query_as("SELECT count(*) FROM profile_facts")
        .fetch_one(&api.world.analyst)
        .await
        .expect("count");
    assert_eq!(stored, 0, "nothing of the upload is stored");
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("cancelled", Some("company_unregistered"))
    );
}

#[sqlx::test]
async fn a_rate_limited_abort_fails_the_run_with_its_reason(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Static).await;
    let (status, _) = api
        .post(
            TOKEN,
            &json!({"abort": "Claude Code hit a usage limit", "failure_reason": "rate_limited"}),
        )
        .await;
    assert_eq!(status, 200);
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM profile_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&api.world.analyst)
            .await
            .expect("run");
    assert_eq!(status, "failed");
    assert_eq!(reason.as_deref(), Some("rate_limited"));
}

#[sqlx::test]
async fn an_abort_fails_the_run(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Static).await;
    let (status, _) = api
        .post(
            TOKEN,
            &json!({"abort": "no sources found", "stats": {"turns": 3}}),
        )
        .await;
    assert_eq!(status, 200);
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.status, "failed");
    assert_eq!(run.detail.as_deref(), Some("no sources found"));
    assert_eq!(run.turns, Some(3));
    assert!(run.finished_at.is_some());
}

#[sqlx::test]
async fn profile_transcripts_go_thirty_days_after_the_run(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let store = &world.store;
    let record = RunRecord {
        transcript: Some(Transcript {
            gzip: vec![0x1f, 0x8b, 0],
            truncated: false,
        }),
        ..RunRecord::default()
    };
    let old = run(store, ProfileKind::Static, utc(2026, 4, 1, 0, 0), None).await;
    store
        .finish_profile_run(
            old,
            ProfileRunEnd::Failed,
            None,
            &record,
            utc(2026, 4, 1, 1, 0),
        )
        .await
        .expect("finished");
    let recent = run(store, ProfileKind::Static, utc(2026, 5, 20, 0, 0), None).await;
    store
        .finish_profile_run(
            recent,
            ProfileRunEnd::TimedOut,
            None,
            &record,
            utc(2026, 5, 20, 1, 0),
        )
        .await
        .expect("finished");
    run(store, ProfileKind::Dynamic, utc(2026, 3, 1, 0, 0), None).await;

    let cleared = store
        .clear_expired_code(utc(2026, 6, 1, 12, 0), KERNEL_CODE_RETENTION)
        .await
        .expect("sweep");
    assert_eq!(cleared.profile_transcripts, 1);
    let left: Vec<(i64,)> =
        sqlx::query_as("SELECT run_id FROM profile_transcripts ORDER BY run_id")
            .fetch_all(&world.analyst)
            .await
            .expect("left");
    assert_eq!(left, vec![(recent,)]);
    let runs: (i64,) = sqlx::query_as("SELECT count(*) FROM profile_runs")
        .fetch_one(&world.analyst)
        .await
        .expect("runs");
    assert_eq!(runs.0, 3, "the runs are kept");
}

#[sqlx::test]
async fn a_point_in_time_read_stays_within_fifty_milliseconds(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    for company in 0..20 {
        for version in 0..40 {
            sqlx::query(
                "INSERT INTO profile_runs (id, ticker, exchange_mic, kind, trigger, status, started_at, finished_at)
                 OVERRIDING SYSTEM VALUE VALUES ($1, $2, 'XSTO', 'dynamic', 'backfill', 'succeeded', now(), now())
                 ON CONFLICT DO NOTHING",
            )
            .bind(i64::from(company * 1000 + version))
            .bind(format!("C{company}"))
            .execute(&world.analyst)
            .await
            .expect("run");
        }
    }
    sqlx::query(
        "INSERT INTO profile_facts (ticker, exchange_mic, section, key, value, source_name, as_of,
             as_of_precision, known_from, timeless, observed_at, run_id, superseded_at)
         SELECT 'C' || c, 'XSTO', 's' || s, 'k', jsonb_build_object('v', v), 'register',
                day, 'day', day + interval '1 day', false, now(), c * 1000 + v,
                CASE WHEN v < 39 THEN now() END
         FROM generate_series(0, 19) c, generate_series(0, 11) s, generate_series(0, 39) v,
              LATERAL (SELECT timestamptz '2023-01-01' + v * interval '21 days' AS day) d",
    )
    .execute(&world.analyst)
    .await
    .expect("facts");
    sqlx::query("ANALYZE profile_facts")
        .execute(&world.analyst)
        .await
        .expect("analyze");
    let reader = profiles(&world).await;
    let mut took = Vec::new();
    for _ in 0..21 {
        let started = std::time::Instant::now();
        let profile = reader
            .profile("C7", "XSTO", Some(utc(2024, 6, 1, 0, 0)))
            .await
            .expect("profile");
        took.push(started.elapsed());
        assert_eq!(profile.sections.len(), 12);
    }
    took.sort();
    let median = took[took.len() / 2];
    assert!(
        median < std::time::Duration::from_millis(50),
        "median {median:?}"
    );
}

#[sqlx::test]
async fn a_backfilled_fact_is_added_before_it_is_superseded(pool: PgPool) {
    let world = World::new(pool, utc(2026, 6, 1, 12, 0)).await;
    let store = &world.store;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 3, 1, 12, 0),
        board(&["A"], "2026-02-20"),
    )
    .await;
    upload(
        store,
        ProfileKind::Dynamic,
        utc(2026, 4, 1, 12, 0),
        board(&["Z"], "2025-06-01"),
    )
    .await;
    let changes = profiles(&world)
        .await
        .changes(TICKER, MIC, utc(2026, 3, 15, 0, 0))
        .await
        .expect("changes");
    let kinds: Vec<ChangeKind> = changes.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, vec![ChangeKind::Added, ChangeKind::Superseded]);
    assert_eq!(changes[0].fact.id, changes[1].fact.id);
}

#[sqlx::test]
async fn a_rejected_upload_can_be_corrected_and_accepted_on_the_same_run(pool: PgPool) {
    let (api, run_id) = Api::start(pool, ProfileKind::Static).await;
    let bad = json!({"facts": [
        {"section": "competitors", "key": "competitors", "source_name": "site",
         "value": [{"name": "C"}]},
        {"section": "board", "key": "members", "source_name": "site", "as_of": "2026-05-01", "value": []}
    ]});
    let (status, response) = api.post(TOKEN, &bad).await;
    assert_eq!(status, 422);
    let found = problems(&response);
    let paths: Vec<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, vec!["facts[0].value[0].why", "facts[1].section"]);
    assert!(found[1]
        .1
        .contains("static run cannot upload section board"));
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        run.status, "running",
        "the Job may send the corrected facts"
    );

    let good = json!({"facts": [
        {"section": "competitors", "key": "competitors", "source_name": "site", "as_of": "2026-05-01",
         "value": [{"name": "C", "why": "same market"}]}
    ]});
    let (status, response) = api.post(TOKEN, &good).await;
    assert_eq!(status, 201, "{response}");
    let run = api
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.status.as_str(), run.facts_stored),
        ("succeeded", Some(1))
    );
    let stored: (i64,) = sqlx::query_as("SELECT count(*) FROM profile_facts")
        .fetch_one(&api.world.analyst)
        .await
        .expect("count");
    assert_eq!(stored.0, 1, "the rejected upload stored nothing");
    let (status, _) = api.post(TOKEN, &good).await;
    assert_eq!(status, 409, "one accepted upload per run");
}

fn board_facts(person: &str, as_of: &str) -> Value {
    json!({"facts": [{"section": "board", "key": "members", "source_name": "Company website",
                      "as_of": as_of, "value": [{"person": person, "role": "Chair"}]}]})
}

#[sqlx::test]
async fn a_dynamic_refresh_stores_only_what_changed(pool: PgPool) {
    let (api, first) = Api::start(pool, ProfileKind::Dynamic).await;
    let (status, response) = api.post(TOKEN, &board_facts("A", "2026-03-01")).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(response["stored"], 1);

    api.world.clock.set(utc(2026, 6, 21, 12, 0));
    let second = run(
        &api.world.store,
        ProfileKind::Dynamic,
        utc(2026, 6, 21, 12, 0),
        Some("token-2"),
    )
    .await;
    let (status, response) = api.post("token-2", &board_facts("A", "2026-03-01")).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(
        (response["stored"].as_u64(), response["unchanged"].as_u64()),
        (Some(0), Some(1)),
        "an unchanged fact re-sent with its original as_of stores nothing"
    );

    api.world.clock.set(utc(2026, 7, 12, 12, 0));
    let third = run(
        &api.world.store,
        ProfileKind::Dynamic,
        utc(2026, 7, 12, 12, 0),
        Some("token-3"),
    )
    .await;
    let (status, response) = api.post("token-3", &board_facts("A", "2026-06-25")).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(
        response["unchanged"], 1,
        "the same value with a later date is still the same fact"
    );

    api.world.clock.set(utc(2026, 8, 2, 12, 0));
    let fourth = run(
        &api.world.store,
        ProfileKind::Dynamic,
        utc(2026, 8, 2, 12, 0),
        Some("token-4"),
    )
    .await;
    let (status, response) = api.post("token-4", &board_facts("B", "2026-07-30")).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(response["stored"], 1, "a changed fact is a new version");

    let history = api
        .world
        .store
        .fact_history(TICKER, MIC, "board", "members")
        .await
        .expect("history");
    assert_eq!(history.len(), 2, "two versions in all, the old one kept");
    assert_eq!(
        history[0]
            .superseded_at
            .map(|at| at > history[0].observed_at),
        Some(true)
    );
    assert!(history[1].superseded_at.is_none());
    assert_eq!(history[0].run_id, first);
    assert_eq!(history[1].run_id, fourth);
    for run_id in [second, third] {
        let run = api
            .world
            .store
            .profile_run(run_id)
            .await
            .expect("run")
            .expect("exists");
        assert_eq!(
            (run.status.as_str(), run.facts_stored),
            ("succeeded", Some(0))
        );
    }
    let at_july = profiles(&api.world)
        .await
        .profile(TICKER, MIC, Some(utc(2026, 7, 15, 0, 0)))
        .await
        .expect("profile");
    assert_eq!(
        members(&at_july),
        Some(json!([{"person": "A", "role": "Chair"}])),
        "point in time still sees the old board"
    );
}

#[sqlx::test]
async fn a_section_run_may_upload_only_its_section(pool: PgPool) {
    let (api, _) = Api::start(pool, ProfileKind::Section("management".into())).await;
    let (status, response) = api.post(TOKEN, &board_facts("A", "2026-03-01")).await;
    assert_eq!(status, 422, "{response}");
    assert!(problems(&response)[0]
        .1
        .contains("management section run cannot upload section board"));
    let management = json!({"facts": [{"section": "management", "key": "members", "source_name": "site",
        "as_of": "2026-03-01", "value": [{"person": "A", "role": "CEO"}]}]});
    let (status, response) = api.post(TOKEN, &management).await;
    assert_eq!(status, 201, "{response}");
}

#[sqlx::test]
async fn a_dynamic_run_may_upload_dynamic_sections_only_and_each_needs_an_as_of(pool: PgPool) {
    let (api, _) = Api::start(pool, ProfileKind::Dynamic).await;
    let bad = json!({"facts": [
        {"section": "competitors", "key": "competitors", "source_name": "site",
         "value": [{"name": "C", "why": "same market"}]},
        {"section": "guidance", "key": "in_force", "source_name": "Q3 report", "value": []}
    ]});
    let (status, response) = api.post(TOKEN, &bad).await;
    assert_eq!(status, 422);
    let found = problems(&response);
    let paths: Vec<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, vec!["facts[0].section", "facts[1].as_of"]);
    assert!(found[0]
        .1
        .contains("dynamic run cannot upload section competitors"));
    assert!(found[1].1.contains("as_of is required"));
}
