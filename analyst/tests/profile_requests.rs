//! Data requests from profile Jobs: the lenient upload, and the filing of
//! de-duplicated, rate-limited Linear issues, against a fake Linear API.

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use analyst::api::ApiState;
use analyst::profile::requests::{
    parse_data_requests, FilingSettings, FilingWorker, LinearApi, StoredRequest,
};
use analyst::profile::{NewProfileRun, ProfileKind, ProfileRun, Trigger};
use analyst::{Clock, KernelRegistry, KernelRuntime, RuntimeConfig};
use chrono::{DateTime, Duration as Span, Utc};
use common::linear::{FakeLinear, AGENT_ID, OWNER_ID};
use common::{utc, World};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

fn request(source: &str, why: &str) -> Value {
    json!({
        "source": source,
        "access_needed": "account",
        "fields": ["shareholders/top_holders", "announcements_summary/items"],
        "why": why,
        "example": "A thread before the last report flagged the margin risk.",
        "without_it": "The profile has the reports and the news only."
    })
}

fn reddit() -> Value {
    request(
        "Reddit r/aktier (reddit.com)",
        "Retail sentiment moves small caps in the days after a report.",
    )
}

struct Rig {
    world: World,
    linear: FakeLinear,
    worker: Arc<FilingWorker>,
}

async fn rig(pool: PgPool, max_new_per_day: u32) -> Rig {
    let world = World::new(pool, utc(2026, 12, 7, 8, 0)).await;
    let linear = FakeLinear::start().await;
    let worker = Arc::new(FilingWorker::new(
        world.store.clone(),
        Arc::new(linear.client("lin_api_test_key")) as Arc<dyn LinearApi>,
        world.clock.clone(),
        FilingSettings {
            team: "NexusBoard".to_owned(),
            assignee: "Lasse Alm".to_owned(),
            max_new_per_day,
        },
    ));
    Rig {
        world,
        linear,
        worker,
    }
}

impl Rig {
    fn now(&self) -> DateTime<Utc> {
        self.world.clock.now()
    }

    async fn run(&self, ticker: &str) -> ProfileRun {
        let id = self
            .world
            .store
            .start_profile_run(&NewProfileRun {
                ticker: ticker.to_owned(),
                exchange_mic: "XSTO".to_owned(),
                kind: ProfileKind::Dynamic,
                trigger: Trigger::Manual,
                job_name: None,
                upload_token_hash: None,
                image: None,
                started_at: self.now(),
            })
            .await
            .expect("run");
        sqlx::query(
            "UPDATE profile_runs SET status = 'succeeded', finished_at = started_at WHERE id = $1",
        )
        .bind(id)
        .execute(&self.world.analyst)
        .await
        .expect("the run is over: a company has at most one active dynamic run");
        self.world
            .store
            .profile_run(id)
            .await
            .expect("run")
            .expect("exists")
    }

    async fn ask(&self, ticker: &str, requests: Value) -> ProfileRun {
        let run = self.run(ticker).await;
        let parsed = parse_data_requests(Some(&requests));
        assert!(parsed.dropped.is_empty(), "{:?}", parsed.dropped);
        self.world
            .store
            .insert_data_requests(&run, &parsed.requests, self.now())
            .await
            .expect("stored");
        run
    }

    async fn requests(&self) -> Vec<StoredRequest> {
        self.world
            .store
            .all_data_requests()
            .await
            .expect("requests")
    }

    async fn statuses(&self) -> Vec<(String, String)> {
        self.requests()
            .await
            .into_iter()
            .map(|r| (r.ticker, r.status))
            .collect()
    }
}

#[sqlx::test]
async fn a_new_request_files_an_issue_for_the_owner_in_backlog(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let run = rig.ask("ACM", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(report.filed, 1);

    let issues = rig.linear.issues();
    assert_eq!(issues.len(), 1);
    let input = &issues[0].input;
    assert_eq!(input["title"], "Data request: Reddit r/aktier (reddit.com)");
    assert_eq!(input["teamId"], "team-1");
    assert_eq!(
        input["assigneeId"], OWNER_ID,
        "the owner, not the backend agent"
    );
    assert_ne!(input["assigneeId"], AGENT_ID);
    assert_eq!(input["stateId"], "state-backlog");
    assert!(input.get("delegateId").is_none() && input.get("parentId").is_none());
    let labels = rig.linear.labels();
    assert_eq!(labels.len(), 1, "the data-request label was created once");
    assert_eq!(labels[0].0, "data-request");
    assert_eq!(
        input["labelIds"],
        json!([labels[0].1]),
        "only the data-request label: no session: label, so conductor never dispatches it"
    );
    let body = input["description"].as_str().expect("a description");
    for expected in [
        "reddit.com",
        "Access needed: account",
        "ACM:XSTO",
        "`shareholders/top_holders`",
        "`announcements_summary/items`",
        "Retail sentiment moves small caps",
        "A thread before the last report flagged the margin risk.",
        "The profile has the reports and the news only.",
        &format!("profile run {}, 2026-12-07", run.id),
    ] {
        assert!(
            body.contains(expected),
            "the issue body lacks {expected:?}:\n{body}"
        );
    }
    assert!(!body.contains('@'), "no mention or address: {body}");
    assert!(!body.to_lowercase().contains("session:"));

    let stored = rig.requests().await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, "filed");
    assert_eq!(stored[0].linear_issue_id.as_deref(), Some("issue-2"));
    assert_eq!(
        stored[0].linear_issue_identifier.as_deref(),
        Some("NEX-102")
    );
    assert_eq!(stored[0].source_domain, "reddit.com");
    assert_eq!(stored[0].run_id, run.id);
    let issue_rows = rig.world.store.all_request_issues().await.expect("issues");
    assert_eq!(
        (issue_rows.len(), issue_rows[0].state.as_str()),
        (1, "open")
    );
    assert_eq!(
        rig.linear.authorizations()[0],
        "lin_api_test_key",
        "a personal key is sent as it is"
    );
}

#[sqlx::test]
async fn a_second_company_comments_on_the_open_issue(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    let other = request(
        "Reddit r/investing (reddit.com)",
        "Retail sentiment is a leading signal for this company's reports.",
    );
    let mut other = other;
    other["fields"] = json!(["management/recent_changes"]);
    other["example"] = json!("Chatter about a CFO exit came two days before the filing.");
    let run = rig.ask("OTH", json!([other])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!((report.commented, report.filed), (1, 0));

    assert_eq!(rig.linear.issues().len(), 1, "one open issue per domain");
    let comments = rig.linear.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].0, "issue-2");
    for expected in [
        "OTH:XSTO",
        "`management/recent_changes`",
        "Retail sentiment is a leading signal",
        "Chatter about a CFO exit",
        &format!("profile run {}", run.id),
    ] {
        assert!(
            comments[0].1.contains(expected),
            "{expected:?} missing:\n{}",
            comments[0].1
        );
    }
    assert_eq!(
        rig.statuses().await,
        vec![
            ("ACM".into(), "filed".into()),
            ("OTH".into(), "commented".into())
        ]
    );
    let ours = rig.requests().await;
    assert_eq!(ours[1].linear_issue_id, ours[0].linear_issue_id);
}

#[sqlx::test]
async fn the_same_domain_in_one_upload_makes_one_issue_and_a_comment_for_another_company(
    pool: PgPool,
) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.ask("OTH", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!((report.filed, report.commented), (1, 1));
    assert_eq!(rig.linear.issues().len(), 1);
}

#[sqlx::test]
async fn a_company_comments_on_an_issue_at_most_once_in_thirty_days(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    rig.ask("OTH", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    assert_eq!(rig.linear.comments().len(), 1);

    rig.world.clock.advance(Span::days(10));
    rig.ask("OTH", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (report.skipped_recent, report.commented),
        (1, 0),
        "OTH asked 10 days ago"
    );
    rig.ask("ACM", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        report.skipped_recent, 1,
        "the company that filed the issue counts as having asked"
    );
    assert_eq!(rig.linear.comments().len(), 1, "no new comment");

    rig.world.clock.advance(Span::days(21));
    rig.ask("OTH", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        report.commented, 1,
        "31 days after OTH's comment it may comment again"
    );
    assert_eq!(rig.linear.comments().len(), 2);
    let statuses: Vec<String> = rig.requests().await.into_iter().map(|r| r.status).collect();
    assert_eq!(
        statuses,
        [
            "filed",
            "commented",
            "skipped_recent",
            "skipped_recent",
            "commented"
        ],
        "every request is recorded"
    );
}

fn sources(count: usize) -> Value {
    json!((0..count)
        .map(|n| request(
            &format!("Forum {n} (forum{n}.com)"),
            "Posts there lead the reports."
        ))
        .collect::<Vec<_>>())
}

#[sqlx::test]
async fn at_most_three_new_issues_a_day_the_rest_wait_for_the_next(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", sources(5)).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!((report.filed, report.deferred), (3, 2));
    assert_eq!(rig.linear.issues().len(), 3);
    let pending: Vec<StoredRequest> = rig
        .requests()
        .await
        .into_iter()
        .filter(|r| r.status == "pending")
        .collect();
    let pending_ids = pending.clone();
    assert_eq!(pending.len(), 2, "queued, not lost");
    assert!(
        pending.iter().all(|r| r.attempts == 0),
        "waiting is not a failure"
    );
    assert_eq!(
        pending[0].last_error.as_deref(),
        Some("waiting for the daily cap of new issues")
    );

    let again = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (again.filed, again.deferred),
        (0, 0),
        "the two are held back until a slot frees: not due, not looked at, not counted again"
    );
    let first_issue = rig.world.store.all_request_issues().await.expect("issues")[0].created_at;
    for request in pending_ids {
        assert_eq!(
            rig.world
                .store
                .all_data_requests()
                .await
                .expect("requests")
                .into_iter()
                .find(|r| r.id == request.id)
                .expect("the request")
                .next_attempt_at,
            first_issue + Span::hours(24) + Span::seconds(1),
            "due when the oldest issue of the window leaves it"
        );
    }
    rig.world.clock.advance(Span::hours(23));
    assert_eq!(
        rig.worker.pass().await.expect("pass").filed,
        0,
        "23 hours is not a day"
    );

    rig.world.clock.advance(Span::hours(2));
    let next = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (next.filed, next.deferred),
        (2, 0),
        "the next day files the rest"
    );
    assert_eq!(rig.linear.issues().len(), 5);
    assert!(rig.requests().await.iter().all(|r| r.status == "filed"));
}

#[sqlx::test]
async fn the_cap_stops_new_issues_not_comments_on_open_ones(pool: PgPool) {
    let rig = rig(pool, 1).await;
    rig.ask("ACM", sources(2)).await;
    rig.worker.pass().await.expect("pass");
    rig.ask(
        "OTH",
        json!([request(
            "Forum 0 (forum0.com)",
            "Posts there lead the reports."
        )]),
    )
    .await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(report.commented, 1, "a comment is not a new issue");
    assert_eq!(rig.linear.issues().len(), 1);
}

#[sqlx::test]
async fn a_declined_source_is_not_filed_again_for_ninety_days(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    rig.linear
        .set_state("issue-2", "canceled", "2026-12-08T09:00:00Z");

    rig.world.clock.advance(Span::days(2));
    rig.ask("OTH", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (report.suppressed, report.filed, report.commented),
        (1, 0, 0)
    );
    assert_eq!(rig.linear.issues().len(), 1, "no new issue");
    assert!(rig.linear.comments().is_empty());
    let suppressed = rig
        .requests()
        .await
        .into_iter()
        .find(|r| r.ticker == "OTH")
        .expect("recorded");
    assert_eq!(
        suppressed.status, "suppressed",
        "recorded in the database all the same"
    );
    assert_eq!(suppressed.linear_issue_id.as_deref(), Some("issue-2"));
    let issues = rig.world.store.all_request_issues().await.expect("issues");
    assert_eq!(issues[0].state, "canceled");
    assert_eq!(
        issues[0].closed_at,
        Some(utc(2026, 12, 8, 9, 0)),
        "counted from Linear's canceledAt"
    );

    rig.world.clock.set(utc(2027, 3, 7, 8, 0));
    rig.ask("OTH", json!([reddit()])).await;
    assert_eq!(
        rig.worker.pass().await.expect("pass").suppressed,
        1,
        "89 days after the cancel"
    );
    rig.world.clock.set(utc(2027, 3, 9, 8, 0));
    rig.ask("OTH", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (report.filed, report.suppressed),
        (1, 0),
        "after 90 days it is asked for again"
    );
    assert_eq!(rig.linear.issues().len(), 2);
    let issues = rig.world.store.all_request_issues().await.expect("issues");
    assert_eq!(
        issues.iter().map(|i| i.state.as_str()).collect::<Vec<_>>(),
        ["canceled", "open"]
    );
}

#[sqlx::test]
async fn a_source_closed_as_done_or_deleted_gets_a_new_issue(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    rig.linear
        .set_state("issue-2", "completed", "2026-12-08T09:00:00Z");
    rig.world.clock.advance(Span::days(1));
    rig.ask("OTH", json!([reddit()])).await;
    assert_eq!(
        rig.worker.pass().await.expect("pass").filed,
        1,
        "done is not declined"
    );

    rig.linear.forget_issues();
    rig.world.clock.advance(Span::days(1));
    rig.ask("THIRD", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        report.filed, 1,
        "an issue Linear no longer knows is replaced"
    );
    let states: Vec<String> = rig
        .world
        .store
        .all_request_issues()
        .await
        .expect("issues")
        .into_iter()
        .map(|i| i.state)
        .collect();
    assert_eq!(states, ["completed", "gone", "open"]);
}

#[sqlx::test]
async fn an_issue_in_progress_still_collects_comments(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    rig.linear.set_state("issue-2", "started", "");
    rig.ask("OTH", json!([reddit()])).await;
    assert_eq!(rig.worker.pass().await.expect("pass").commented, 1);
}

struct Api {
    base: String,
    client: reqwest::Client,
}

async fn api(rig: &Rig, token: &str, ticker: &str) -> (Api, i64) {
    let run_id = rig
        .world
        .store
        .start_profile_run(&NewProfileRun {
            ticker: ticker.to_owned(),
            exchange_mic: "XSTO".to_owned(),
            kind: ProfileKind::Static,
            trigger: Trigger::Manual,
            job_name: None,
            upload_token_hash: Some(hex::encode(Sha256::digest(token.as_bytes()))),
            image: None,
            started_at: rig.now(),
        })
        .await
        .expect("run");
    let state = ApiState {
        store: rig.world.store.clone(),
        scheduler: rig.world.scheduler.clone(),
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
    (
        Api {
            base,
            client: reqwest::Client::new(),
        },
        run_id,
    )
}

impl Api {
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

fn facts() -> Value {
    json!([{"section": "identity", "key": "reporting_currency", "value": "SEK", "source_name": "annual report"}])
}

#[sqlx::test]
async fn a_request_without_a_why_or_fields_is_dropped_and_the_upload_is_not_rejected(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, run_id) = api(&rig, "token", "ACM").await;
    let mut no_why = reddit();
    no_why["why"] = json!("  ");
    let mut no_fields = reddit();
    no_fields["fields"] = json!([]);
    let body = json!({"facts": facts(), "data_requests": [no_why, reddit(), no_fields]});
    let (status, response) = api.post("token", &body).await;
    assert_eq!(status, 201, "{response}");
    assert_eq!(response["status"], "stored");
    assert_eq!(
        response["data_requests"],
        json!({"recorded": 1, "dropped": 2})
    );
    let stored = rig.requests().await;
    assert_eq!(stored.len(), 1, "only the complete request is kept");
    assert_eq!(stored[0].run_id, run_id);
    assert_eq!(stored[0].status, "pending");
    let run = rig
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(run.status, "succeeded");
}

#[sqlx::test]
async fn an_upload_without_requests_answers_as_before(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, _) = api(&rig, "token", "ACM").await;
    let (status, response) = api.post("token", &json!({"facts": facts()})).await;
    assert_eq!(status, 201);
    assert!(response.get("data_requests").is_none());
    assert!(rig.requests().await.is_empty());
}

#[sqlx::test]
async fn a_rejected_upload_stores_no_requests_and_an_abort_may_carry_them(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, _) = api(&rig, "token", "ACM").await;
    let bad = json!({"facts": [{"section": "weather", "key": "x", "value": 1, "source_name": "s"}],
                     "data_requests": [reddit()]});
    let (status, _) = api.post("token", &bad).await;
    assert_eq!(status, 422);
    assert!(
        rig.requests().await.is_empty(),
        "a rejected upload is sent again; nothing is stored twice"
    );

    let abort = json!({"abort": "no public sources", "data_requests": [reddit()]});
    let (status, response) = api.post("token", &abort).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(
        response["data_requests"],
        json!({"recorded": 1, "dropped": 0})
    );
    assert_eq!(rig.requests().await.len(), 1);
}

#[sqlx::test]
async fn data_requests_that_are_not_an_array_are_dropped(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, _) = api(&rig, "token", "ACM").await;
    let (status, response) = api
        .post(
            "token",
            &json!({"facts": facts(), "data_requests": "reddit"}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(
        response["data_requests"],
        json!({"recorded": 0, "dropped": 1})
    );
}

#[sqlx::test]
async fn a_linear_error_is_retried_with_a_backoff_and_never_fails_the_run(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, run_id) = api(&rig, "token", "ACM").await;
    let (status, _) = api
        .post(
            "token",
            &json!({"facts": facts(), "data_requests": [reddit()]}),
        )
        .await;
    assert_eq!(status, 201);

    rig.linear.fail_next(2);
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!((report.errors, report.filed), (1, 0));
    let first = rig.requests().await.remove(0);
    assert_eq!((first.status.as_str(), first.attempts), ("pending", 1));
    assert!(first.last_error.expect("an error").contains("HTTP 500"));
    assert_eq!(first.next_attempt_at, rig.now() + Span::seconds(60));
    let run = rig
        .world
        .store
        .profile_run(run_id)
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        run.status, "succeeded",
        "the profile run is not touched by a Linear error"
    );

    let idle = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (idle.errors, idle.filed),
        (0, 0),
        "nothing is due before the backoff ends"
    );
    rig.world.clock.advance(Span::seconds(61));
    assert_eq!(rig.worker.pass().await.expect("pass").errors, 1);
    let second = rig.requests().await.remove(0);
    assert_eq!(second.attempts, 2);
    assert_eq!(
        second.next_attempt_at,
        rig.now() + Span::seconds(120),
        "the pause doubles"
    );

    rig.world.clock.advance(Span::seconds(121));
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(report.filed, 1, "filed once Linear answers");
    assert_eq!(rig.requests().await[0].status, "filed");
}

#[sqlx::test]
async fn an_error_stops_the_pass_so_an_outage_is_not_hammered(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.ask("ACM", sources(4)).await;
    rig.linear.fail_next(100);
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(report.errors, 1);
    assert_eq!(
        rig.linear.operations().len(),
        1,
        "one call, then the pass stops"
    );
    let attempts: Vec<i32> = rig
        .requests()
        .await
        .into_iter()
        .map(|r| r.attempts)
        .collect();
    assert_eq!(attempts, [1, 0, 0, 0]);
}

#[sqlx::test]
async fn an_upload_wakes_the_worker_so_the_issue_is_filed_within_moments(pool: PgPool) {
    let rig = rig(pool, 3).await;
    let (api, _) = api(&rig, "token", "ACM").await;
    let worker = Arc::clone(&rig.worker);
    let task = tokio::spawn(async move { worker.run(std::future::pending()).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, _) = api
        .post(
            "token",
            &json!({"facts": facts(), "data_requests": [reddit()]}),
        )
        .await;
    assert_eq!(status, 201);
    let started = std::time::Instant::now();
    loop {
        if rig
            .requests()
            .await
            .first()
            .is_some_and(|r| r.status == "filed")
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "not filed: the worker was not woken"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    task.abort();
}

#[sqlx::test]
async fn an_existing_label_is_used(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.linear.add_label("data-request", "label-existing");
    rig.ask("ACM", json!([reddit()])).await;
    rig.worker.pass().await.expect("pass");
    assert_eq!(
        rig.linear.issues()[0].input["labelIds"],
        json!(["label-existing"])
    );
    assert!(!rig.linear.operations().iter().any(|op| op == "LabelCreate"));
}

#[sqlx::test]
async fn a_label_that_cannot_be_created_does_not_block_filing(pool: PgPool) {
    let rig = rig(pool, 3).await;
    rig.linear.deny_label_create();
    rig.ask("ACM", json!([reddit()])).await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(report.filed, 1);
    assert_eq!(
        rig.linear.issues()[0].input["labelIds"],
        json!([]),
        "filed without the label, still in Backlog"
    );
    assert_eq!(rig.linear.issues()[0].input["assigneeId"], OWNER_ID);

    rig.linear.add_label("data-request", "label-late");
    rig.ask(
        "OTH",
        json!([request(
            "Forum (forum9.com)",
            "Posts there lead the reports."
        )]),
    )
    .await;
    assert_eq!(rig.worker.pass().await.expect("pass").filed, 1);
    assert_eq!(
        rig.linear.issues()[1].input["labelIds"],
        json!(["label-late"]),
        "a label created later is picked up without a restart"
    );
}

#[sqlx::test]
async fn deferred_requests_do_not_crowd_out_newer_ones(pool: PgPool) {
    let rig = rig(pool, 1).await;
    let total = analyst::profile::requests::filing::BATCH as usize + 20;
    for company in 0..total / 10 {
        let requests: Vec<Value> = (company * 10..company * 10 + 10)
            .map(|n| {
                request(
                    &format!("Forum {n} (forum{n}.com)"),
                    "Posts there lead the reports.",
                )
            })
            .collect();
        rig.ask(&format!("B{company}"), json!(requests)).await;
    }
    let first = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (first.filed, first.deferred),
        (1, analyst::profile::requests::filing::BATCH as u32 - 1)
    );
    let second = rig.worker.pass().await.expect("pass");
    assert_eq!(
        second.deferred as usize,
        total - analyst::profile::requests::filing::BATCH as usize,
        "the rest of the backlog is looked at once"
    );
    let third = rig.worker.pass().await.expect("pass");
    assert_eq!(
        (third.filed, third.deferred),
        (0, 0),
        "then the whole backlog waits, not due"
    );

    rig.ask(
        "OTH",
        json!([request(
            "Forum 0 (forum0.com)",
            "Posts there lead the reports."
        )]),
    )
    .await;
    let report = rig.worker.pass().await.expect("pass");
    assert_eq!(
        report.commented, 1,
        "a request for an open issue is handled at once, behind {total} deferred ones"
    );
    assert_eq!(rig.linear.comments().len(), 1);

    let due = rig
        .world
        .store
        .due_data_requests(rig.now(), 1000)
        .await
        .expect("due");
    assert!(
        due.is_empty(),
        "nothing is due while the cap is full: {}",
        due.len()
    );
    rig.world.clock.advance(Span::hours(25));
    let next_day = rig.worker.pass().await.expect("pass");
    assert_eq!(
        next_day.filed, 1,
        "a slot freed: the oldest waiting request is filed"
    );
    let pending = rig
        .requests()
        .await
        .into_iter()
        .filter(|r| r.status == "pending")
        .count();
    assert_eq!(pending, total - 2);
}

#[sqlx::test]
async fn the_assignee_can_be_a_user_id_and_an_oauth_token_is_a_bearer(pool: PgPool) {
    let world = World::new(pool, utc(2026, 12, 7, 8, 0)).await;
    let linear = FakeLinear::start().await;
    let worker = FilingWorker::new(
        world.store.clone(),
        Arc::new(linear.client("lin_oauth_token")) as Arc<dyn LinearApi>,
        world.clock.clone(),
        FilingSettings {
            team: "NexusBoard".to_owned(),
            assignee: AGENT_ID.to_owned(),
            max_new_per_day: 3,
        },
    );
    let run = world
        .store
        .start_profile_run(&NewProfileRun {
            ticker: "ACM".into(),
            exchange_mic: "XSTO".into(),
            kind: ProfileKind::Dynamic,
            trigger: Trigger::Manual,
            job_name: None,
            upload_token_hash: None,
            image: None,
            started_at: world.clock.now(),
        })
        .await
        .expect("run");
    let run = world
        .store
        .profile_run(run)
        .await
        .expect("run")
        .expect("exists");
    let parsed = parse_data_requests(Some(&json!([reddit()])));
    world
        .store
        .insert_data_requests(&run, &parsed.requests, world.clock.now())
        .await
        .expect("stored");
    assert_eq!(worker.pass().await.expect("pass").filed, 1);
    assert!(
        !linear.operations().iter().any(|op| op == "UserByName"),
        "a user id is used as it is"
    );
    assert_eq!(linear.issues()[0].input["assigneeId"], AGENT_ID);
    assert!(linear
        .authorizations()
        .iter()
        .all(|a| a == "Bearer lin_oauth_token"));
}

#[test]
fn the_client_never_shows_its_key() {
    let client = LinearClientForDebug::build();
    assert!(!client.contains("lin_api_super_secret"), "{client}");
}

struct LinearClientForDebug;

impl LinearClientForDebug {
    fn build() -> String {
        let client = analyst::profile::requests::LinearClient::new(
            "https://api.linear.app/graphql",
            &analyst::config::Secret::new("lin_api_super_secret"),
        )
        .expect("client");
        format!("{client:?}")
    }
}
