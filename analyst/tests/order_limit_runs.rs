//! The order-limit runs (NEX-350) against a real database: each trigger, the
//! order between Job kinds, the shared Claude pause, the upload's checks, the
//! retry loop, "no limits", cancellation and transcript retention.

mod common;

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use analyst::orders::checks::CheckSettings;
use analyst::orders::job::OrderJobLauncher;
use analyst::orders::limits::{CompanyState, OrderLimits, OrderSettings, ProposedLimits, RunHooks};
use analyst::orders::runs::{OrderRun, OrderRuns, Queued, RunTrigger, MAX_ATTEMPTS, RETRY_AFTER};
use analyst::orders::setup::OrderLimitScheduler;
use analyst::orders::triggers::{on_report, ReportTrigger, TriggerOutcome};
use analyst::orders::upload::UploadState;
use analyst::orders::Currency;
use analyst::pause::{Admission, ClaudePause, JobKind, PauseSettings};
use analyst::scheduler::{LaunchError, LaunchInfo};
use analyst::testrun::bars::{BarSource, Bars, BarsError};
use analyst::{Clock, SessionsCache};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use common::{date, time, utc, World};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Notify;

const EMPTY_GZIP: &str = "H4sIAAAAAAAA/wMAAAAAAAAAAAA=";

fn now() -> DateTime<Utc> {
    utc(2026, 3, 20, 12, 0)
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

fn token(run_id: i64) -> String {
    format!("token-{run_id}")
}

#[derive(Default)]
struct FakeOrderLauncher {
    launched: Mutex<Vec<(OrderRun, Value)>>,
    deleted: Mutex<Vec<String>>,
}

impl FakeOrderLauncher {
    fn launched(&self) -> Vec<(OrderRun, Value)> {
        self.launched.lock().expect("lock").clone()
    }

    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().expect("lock").clone()
    }
}

#[async_trait]
impl OrderJobLauncher for FakeOrderLauncher {
    async fn launch(&self, run: &OrderRun, input_json: &str) -> Result<LaunchInfo, LaunchError> {
        let input: Value = serde_json::from_str(input_json).expect("input is JSON");
        self.launched
            .lock()
            .expect("lock")
            .push((run.clone(), input));
        Ok(LaunchInfo {
            job_name: Some(format!("analyst-order-limits-{}-abc", run.id)),
            upload_token_hash: Some(hex::encode(Sha256::digest(token(run.id).as_bytes()))),
            image: Some("prep:test".to_owned()),
        })
    }

    async fn delete(&self, name: &str) -> Result<(), LaunchError> {
        self.deleted.lock().expect("lock").push(name.to_owned());
        Ok(())
    }
}

/// A bar source as slow as a saxo-stream without a token: each call takes
/// three minutes (on the manual clock, past the watcher's grace) and fails, so
/// nothing is cached. It records the status of the company's runs while the
/// history is being built.
struct SlowBars {
    pool: PgPool,
    clock: Arc<analyst::ManualClock>,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl BarSource for SlowBars {
    async fn bars(
        &self,
        _ticker: &str,
        _mic: &str,
        _from: DateTime<Utc>,
        _to: DateTime<Utc>,
    ) -> Result<Bars, BarsError> {
        let statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM order_limit_runs WHERE ticker = 'AAA'")
                .fetch_all(&self.pool)
                .await
                .expect("statuses");
        self.seen.lock().expect("lock").extend(statuses);
        self.clock.advance(ChronoDuration::minutes(3));
        Err(BarsError::Unavailable("503 no token".into()))
    }
}

struct Rig {
    w: World,
    orders: OrderLimits,
    runs: OrderRuns,
    launcher: Arc<FakeOrderLauncher>,
    pause: Arc<ClaudePause>,
    scheduler: OrderLimitScheduler,
    base: String,
    client: reqwest::Client,
}

impl Rig {
    async fn new(pool: PgPool) -> Rig {
        Rig::with_bars(pool, |_| None).await
    }

    async fn with_bars(
        pool: PgPool,
        bars: impl FnOnce(&World) -> Option<Arc<dyn BarSource>>,
    ) -> Rig {
        let w = World::new(pool, now()).await;
        let bars = bars(&w);
        let runs = OrderRuns::new(w.analyst.clone());
        let launcher = Arc::new(FakeOrderLauncher::default());
        let orders = OrderLimits::new(
            w.analyst.clone(),
            w.signal.clone(),
            SessionsCache::new(common::trading::sessions()),
            bars,
            w.clock.clone(),
            OrderSettings {
                checks: CheckSettings::default(),
                refresh: Duration::from_secs(1),
                close_buffer: Duration::from_secs(5 * 60),
            },
        )
        .with_runs(RunHooks {
            runs: runs.clone(),
            wake: Arc::new(Notify::new()),
            launcher: launcher.clone() as Arc<dyn OrderJobLauncher>,
        });
        let pause = Arc::new(ClaudePause::new(
            w.store.clone(),
            w.clock.clone(),
            PauseSettings {
                pause: ChronoDuration::minutes(30),
                pause_max: ChronoDuration::hours(5),
                prep_min_lead: ChronoDuration::hours(1),
            },
        ));
        let scheduler = OrderLimitScheduler::new(
            runs.clone(),
            orders.clone(),
            w.signal.clone(),
            None,
            launcher.clone() as Arc<dyn OrderJobLauncher>,
            w.clock.clone(),
            1,
            Duration::from_secs(10),
        )
        .with_pause(Arc::clone(&pause));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let app = analyst::orders::upload::router(UploadState {
            runs: runs.clone(),
            limits: orders.clone(),
            pause: Some(Arc::clone(&pause)),
            clock: w.clock.clone(),
        });
        tokio::spawn(async move {
            analyst::testrun::admin::serve_router(listener, app, std::future::pending())
                .await
                .expect("serve");
        });
        Rig {
            w,
            orders,
            runs,
            launcher,
            pause,
            scheduler,
            base,
            client: reqwest::Client::new(),
        }
    }

    async fn enabled(pool: PgPool, tickers: &[&str]) -> Rig {
        let rig = Rig::new(pool).await;
        for ticker in tickers {
            rig.w.add_company(ticker, "XSTO").await;
            assert!(rig.orders.enable(ticker, "XSTO").await.expect("enable"));
        }
        rig
    }

    async fn runs_of(&self, ticker: &str) -> Vec<OrderRun> {
        self.runs
            .company_runs(ticker, "XSTO", 50)
            .await
            .expect("runs")
    }

    async fn started(&self) -> OrderRun {
        assert_eq!(self.scheduler.pass().await.expect("pass").started, 1);
        self.launcher.launched().last().expect("launched").0.clone()
    }

    async fn upload(&self, run_id: i64, body: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}/order-limits", self.base))
            .bearer_auth(token(run_id))
            .json(&body)
            .send()
            .await
            .expect("answers");
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn status(&self, run_id: i64) -> OrderRun {
        self.runs.run(run_id).await.expect("run").expect("exists")
    }

    async fn order(&self, id: &str, day: u32, msek: u32, pct: &str) {
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
                 source_id, lang, description, body_text, release_session, reaction_date, base_date,
                 move_pct, data_status, needs_review)
             VALUES ('AAA', 'XSTO', 'company_announcement', $1, 'occurred', 'mfn', $2, 'sv', $3, $4,
                     'pre_open', $5, $5 - 1, $6, 'ok', FALSE)",
        )
        .bind(utc(2026, 3, day, 7, 0))
        .bind(id)
        .bind(format!("AAA erhåller order värd {msek} MSEK"))
        .bind(format!(
            "AAA har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."
        ))
        .bind(date(2026, 3, day))
        .bind(dec(pct))
        .execute(&self.w.signal_writer)
        .await
        .expect("order");
    }

    async fn six_orders(&self) {
        for (day, msek, pct) in [
            (2, 10, "-1"),
            (3, 20, "2"),
            (4, 30, "3"),
            (5, 40, "4"),
            (6, 50, "-2"),
            (9, 60, "6"),
        ] {
            self.order(&format!("n{day}"), day, msek, pct).await;
        }
    }
}

fn limits_body(min_msek: u32) -> Value {
    json!({
        "limits": {
            "currency": "SEK",
            "min_firm_value": (Decimal::from(min_msek) * Decimal::from(1_000_000)).to_string(),
            "min_framework_value": null,
            "hold_minutes": 120,
            "fx_rates": [],
            "rationale": "an order of 5 % of revenue; the check numbers are in-sample",
            "sources": ["https://example.com/annual-report-2025"]
        },
        "stats": {"turns": 4, "model": "claude-opus-5-5"},
        "transcript": {"gzip_base64": EMPTY_GZIP, "truncated": false}
    })
}

fn proposed(min_msek: u32) -> ProposedLimits {
    ProposedLimits {
        limits: analyst::orders::decide::Limits {
            currency: Currency::SEK,
            min_firm_value: Decimal::from(min_msek) * Decimal::from(1_000_000),
            min_framework_value: None,
            hold_minutes: 120,
            fx_rates: Vec::new(),
        },
        rationale: "test".into(),
        sources: vec!["https://example.com".into()],
        proposed_by: Some("test".into()),
    }
}

async fn finish_by_hand(rig: &Rig, run_id: i64) {
    sqlx::query("UPDATE order_limit_runs SET status = 'succeeded', finished_at = $2 WHERE id = $1")
        .bind(run_id)
        .bind(rig.w.clock.now())
        .execute(&rig.w.analyst)
        .await
        .expect("finish");
}

#[sqlx::test]
async fn enabling_queues_one_run_and_one_job_runs_at_a_time(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA", "BBB"]).await;
    assert!(!rig.orders.enable("AAA", "XSTO").await.expect("enable"));
    for ticker in ["AAA", "BBB"] {
        let runs = rig.runs_of(ticker).await;
        assert_eq!(runs.len(), 1, "{ticker}: one run");
        assert_eq!(
            (runs[0].trigger.as_str(), runs[0].status.as_str()),
            ("enabled", "queued")
        );
    }
    let run = rig.started().await;
    let (_, input) = rig.launcher.launched()[0].clone();
    assert_eq!(input["mode"], "order_limits");
    assert_eq!(input["run_id"], run.id);
    assert_eq!(input["company"]["exchange_mic"], "XSTO");
    assert_eq!(input["uploads_allowed"], 3);
    assert!(input["checks"]["min_past_orders"].is_number());
    assert!(input["history"]["rows"].is_array());
    assert!(input["current"].is_object());
    assert_eq!(
        rig.status(run.id).await.job_name.as_deref(),
        Some(format!("analyst-order-limits-{}-abc", run.id).as_str())
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        0,
        "ORDER_LIMITS_MAX_CONCURRENT is 1"
    );
}

#[sqlx::test]
async fn reports_and_the_owner_queue_runs_once(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let first = rig.runs_of("AAA").await[0].id;
    let report = ReportTrigger {
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        key: "period:2026-Q1".into(),
    };
    assert_eq!(
        on_report(&rig.orders, &report).await.expect("report"),
        TriggerOutcome::AlreadyActive,
        "the run of the enabling is still queued"
    );
    finish_by_hand(&rig, first).await;
    let TriggerOutcome::Queued(by_report) = on_report(&rig.orders, &report).await.expect("report")
    else {
        panic!("the report should queue a run");
    };
    finish_by_hand(&rig, by_report).await;
    assert_eq!(
        on_report(&rig.orders, &report).await.expect("report"),
        TriggerOutcome::AlreadyFired,
        "another language version of the same report"
    );
    let stored = rig.status(by_report).await;
    assert_eq!(
        (stored.trigger.as_str(), stored.trigger_key.as_deref()),
        ("report", Some("period:2026-Q1"))
    );

    let other = ReportTrigger {
        ticker: "ZZZ".into(),
        exchange_mic: "XSTO".into(),
        key: "day:2026-03-20".into(),
    };
    assert_eq!(
        on_report(&rig.orders, &other).await.expect("report"),
        TriggerOutcome::NotEnabled
    );

    let manual = rig
        .orders
        .request_run("AAA", "XSTO", RunTrigger::Manual, None)
        .await
        .expect("manual");
    assert!(matches!(manual, Some(Queued::Queued(_))));
    assert_eq!(
        rig.orders
            .request_run("AAA", "XSTO", RunTrigger::Manual, None)
            .await
            .expect("manual"),
        Some(Queued::AlreadyActive),
        "one queued or running run per company"
    );
    rig.w.add_company("OFF", "XSTO").await;
    assert!(rig
        .orders
        .request_run("OFF", "XSTO", RunTrigger::Manual, None)
        .await
        .is_err());
}

#[sqlx::test]
async fn the_upload_needs_the_run_token_known_fields_and_a_running_run(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let run = rig.started().await;

    let anonymous = rig
        .client
        .post(format!("{}/order-limits", rig.base))
        .json(&limits_body(20))
        .send()
        .await
        .expect("answers");
    assert_eq!(anonymous.status().as_u16(), 401);
    let (status, _) = rig.upload(run.id + 1000, limits_body(20)).await;
    assert_eq!(status, 401, "another run's token");

    let mut unknown = limits_body(20);
    unknown["limits"]["colour"] = json!("red");
    unknown["bonus"] = json!(1);
    let (status, body) = rig.upload(run.id, unknown).await;
    assert_eq!(status, 400);
    let fields: Vec<&str> = body["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        fields.contains(&"bonus") && fields.contains(&"limits.colour"),
        "{body}"
    );
    let response = rig
        .client
        .post(format!("{}/order-limits", rig.base))
        .bearer_auth(token(run.id))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .expect("answers");
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        rig.status(run.id).await.uploads,
        0,
        "a 400 is not an upload"
    );

    let (status, _) = rig.upload(run.id, json!({"no_limits": "no link"})).await;
    assert_eq!(status, 201);
    let (status, _) = rig.upload(run.id, limits_body(20)).await;
    assert_eq!(status, 409, "the run is not running any more");
}

#[sqlx::test]
async fn accepted_limits_succeed_the_run_and_keep_its_transcript_thirty_days(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    rig.six_orders().await;
    let run = rig.started().await;
    let (status, body) = rig.upload(run.id, limits_body(20)).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["status"], "active");
    let stored = rig.status(run.id).await;
    assert_eq!(stored.status, "succeeded");
    assert_eq!(stored.uploads, 1);
    assert!(stored.limit_version_id.is_some());
    assert!(rig.orders.book().get("AAA", "XSTO").is_some());
    let turns: Option<i32> = sqlx::query_scalar("SELECT turns FROM order_limit_runs WHERE id = $1")
        .bind(run.id)
        .fetch_one(&rig.w.analyst)
        .await
        .expect("turns");
    assert_eq!(turns, Some(4));

    rig.w.clock.set(now() + ChronoDuration::days(29));
    let kept = rig
        .w
        .store
        .clear_expired_code(rig.w.clock.now(), Duration::from_secs(30 * 24 * 3600))
        .await
        .expect("sweep");
    assert_eq!(kept.order_limit_transcripts, 0);
    rig.w.clock.set(now() + ChronoDuration::days(31));
    let cleared = rig
        .w
        .store
        .clear_expired_code(rig.w.clock.now(), Duration::from_secs(30 * 24 * 3600))
        .await
        .expect("sweep");
    assert_eq!(cleared.order_limit_transcripts, 1);
    assert_eq!(
        rig.status(run.id).await.status,
        "succeeded",
        "the run's numbers stay"
    );
}

#[sqlx::test]
async fn failed_checks_are_listed_and_the_third_failed_upload_rejects_the_run(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    rig.six_orders().await;
    let active = rig
        .orders
        .propose("AAA", "XSTO", proposed(20))
        .await
        .expect("propose");
    assert_eq!(active.version.status, "active");
    let first = rig.runs_of("AAA").await[0].id;
    let run = rig.started().await;
    assert_eq!(run.id, first);
    for left in [2, 1] {
        let (status, body) = rig.upload(run.id, limits_body(70)).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["status"], "failed_checks");
        assert_eq!(body["uploads_left"], left);
        let failed = body["failed"].as_array().expect("failed");
        assert!(!failed.is_empty());
        for check in failed {
            assert!(
                check["check"].is_string()
                    && check.get("expected").is_some()
                    && check.get("actual").is_some(),
                "{check}"
            );
        }
        assert_eq!(rig.status(run.id).await.status, "running");
    }
    let (status, body) = rig.upload(run.id, limits_body(70)).await;
    assert_eq!(status, 422);
    assert_eq!(body["status"], "rejected");
    let stored = rig.status(run.id).await;
    assert_eq!((stored.status.as_str(), stored.uploads), ("rejected", 3));
    assert!(stored.detail.as_deref().is_some_and(|d| !d.is_empty()));
    assert_eq!(
        rig.orders.book().get("AAA", "XSTO").map(|a| a.version),
        Some(active.version.version),
        "a rejected run leaves the active limits"
    );
    assert_eq!(
        rig.runs_of("AAA").await.len(),
        1,
        "a rejected run is not retried"
    );
}

#[sqlx::test]
async fn no_limits_switches_agent_limits_off_but_never_an_override(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA", "BBB"]).await;
    rig.six_orders().await;
    rig.orders
        .propose("AAA", "XSTO", proposed(20))
        .await
        .expect("propose");
    assert!(rig.orders.book().get("AAA", "XSTO").is_some());
    let run = rig.started().await;
    assert_eq!(run.ticker, "AAA");
    let (status, _) = rig
        .upload(
            run.id,
            json!({"no_limits": "orders of every size moved both ways"}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(rig.status(run.id).await.status, "no_limits");
    assert!(
        rig.orders.book().get("AAA", "XSTO").is_none(),
        "agent limits off"
    );
    let view = rig
        .orders
        .company("AAA", "XSTO")
        .await
        .expect("view")
        .expect("enabled");
    assert_eq!(view.summary.state, CompanyState::Declined);
    assert_eq!(
        view.declined_reason.as_deref(),
        Some("orders of every size moved both ways")
    );

    rig.orders
        .set_override("BBB", "XSTO", proposed(30))
        .await
        .expect("override");
    let run = rig.started().await;
    assert_eq!(run.ticker, "BBB");
    let (status, _) = rig.upload(run.id, json!({"no_limits": "no link"})).await;
    assert_eq!(status, 201);
    let view = rig
        .orders
        .company("BBB", "XSTO")
        .await
        .expect("view")
        .expect("enabled");
    assert_eq!(
        view.summary.state,
        CompanyState::Override,
        "the owner's override stays"
    );
    assert!(rig.orders.book().get("BBB", "XSTO").is_some());
}

#[sqlx::test]
async fn a_failed_run_is_retried_at_most_twice(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let mut ids = Vec::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let run = rig.started().await;
        assert_eq!(run.attempt, attempt);
        ids.push(run.id);
        let (status, body) = rig
            .upload(
                run.id,
                json!({"abort": "the feed was down", "stats": {"turns": 1}}),
            )
            .await;
        assert_eq!(status, 200);
        assert_eq!(rig.status(run.id).await.status, "failed");
        if attempt < MAX_ATTEMPTS {
            let retry = body["retry"].as_i64().expect("a retry");
            let queued = rig.status(retry).await;
            assert_eq!(
                (queued.trigger.as_str(), queued.retry_of),
                ("retry", Some(run.id))
            );
            assert_eq!(
                rig.scheduler.pass().await.expect("pass").started,
                0,
                "the retry waits RETRY_AFTER"
            );
            rig.w.clock.advance(RETRY_AFTER);
        } else {
            assert!(body["retry"].is_null(), "no fourth attempt: {body}");
        }
    }
    assert_eq!(rig.runs_of("AAA").await.len(), 3);
    assert!(rig.orders.book().get("AAA", "XSTO").is_none());
}

#[sqlx::test]
async fn a_rate_limited_run_returns_to_the_queue_and_may_be_the_probe(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let run = rig.started().await;
    let (status, _) = rig
        .upload(
            run.id,
            json!({"abort": "usage limit", "failure_reason": "rate_limited"}),
        )
        .await;
    assert_eq!(status, 200);
    let until = rig
        .pause
        .state()
        .await
        .expect("state")
        .paused_until
        .expect("paused");
    let queued = rig.status(run.id).await;
    assert_eq!(
        (
            queued.status.as_str(),
            queued.attempt,
            queued.run_after,
            queued.job_name
        ),
        ("queued", 1, until, None),
        "back in the queue without using an attempt"
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        0,
        "paused"
    );
    rig.w.clock.set(until + ChronoDuration::minutes(1));
    assert_eq!(
        rig.pause.admit(JobKind::OrderLimits).await.expect("admit"),
        Admission::Admitted,
        "the probe after the pause can be an order-limit run"
    );
    rig.pause.release().await.expect("release");
    let probe = rig.started().await;
    assert_eq!(probe.id, run.id);
    assert_eq!(
        rig.pause.admit(JobKind::Profile).await.expect("admit"),
        Admission::ProbeInFlight
    );
    let (status, _) = rig.upload(probe.id, json!({"no_limits": "no link"})).await;
    assert_eq!(status, 201);
    assert_eq!(
        rig.pause.state().await.expect("state").step,
        0,
        "the probe ended the pause"
    );
}

#[sqlx::test]
async fn disabling_cancels_queued_and_running_runs_and_deletes_the_job(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA", "BBB"]).await;
    let running = rig.started().await;
    let queued = rig
        .runs_of(if running.ticker == "AAA" {
            "BBB"
        } else {
            "AAA"
        })
        .await[0]
        .clone();
    assert!(rig
        .orders
        .disable(&running.ticker, "XSTO", "owner")
        .await
        .expect("disable"));
    let cancelled = rig.status(running.id).await;
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(
        rig.launcher.deleted(),
        [format!("analyst-order-limits-{}-abc", running.id)]
    );
    let (status, _) = rig.upload(running.id, limits_body(20)).await;
    assert_eq!(status, 409, "a cancelled run's Job cannot upload");

    assert!(rig
        .orders
        .disable(&queued.ticker, "XSTO", "unregistered")
        .await
        .expect("disable"));
    assert_eq!(rig.status(queued.id).await.status, "cancelled");
    assert_eq!(rig.launcher.deleted().len(), 1, "a queued run has no Job");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 0);
}

#[sqlx::test]
async fn preparations_and_test_runs_go_first_and_profiles_after(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    rig.w.clock.set(utc(2026, 12, 9, 18, 0));
    rig.w.add_company("PRE", "XSTO").await;
    rig.w
        .schedule("PRE", "XSTO", date(2026, 12, 10), Some(time(8, 0)))
        .await;
    rig.w.scheduler.pass().await.expect("targets");
    rig.w.clock.set(utc(2026, 12, 9, 19, 0));
    assert_eq!(
        rig.pause.admit(JobKind::OrderLimits).await.expect("admit"),
        Admission::PreparationFirst
    );
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 0);
    sqlx::query("UPDATE report_targets SET status = 'ready'")
        .execute(&rig.w.analyst)
        .await
        .expect("prepared");

    sqlx::query(
        "INSERT INTO test_runs (ticker, exchange_mic, status, news_id, lang, report_kind, published_at,
                                cutoff, created_at)
         VALUES ('TST', 'XSTO', 'queued', 'n1', 'en', 'interim', now(), now() - interval '12 hours', now())",
    )
    .execute(&rig.w.analyst)
    .await
    .expect("test run");
    assert_eq!(
        rig.pause.admit(JobKind::OrderLimits).await.expect("admit"),
        Admission::TestFirst
    );
    sqlx::query("DELETE FROM test_runs")
        .execute(&rig.w.analyst)
        .await
        .expect("test run done");

    assert_eq!(
        rig.pause.admit(JobKind::Profile).await.expect("admit"),
        Admission::OrderLimitsFirst,
        "a queued order-limit run goes before a profile"
    );
    assert_eq!(
        rig.pause.admit(JobKind::OrderLimits).await.expect("admit"),
        Admission::Admitted
    );
    rig.started().await;
    assert_eq!(
        rig.pause.admit(JobKind::Profile).await.expect("admit"),
        Admission::Admitted,
        "nothing is queued any more"
    );
}

#[sqlx::test]
async fn a_run_stays_queued_while_its_slow_input_is_built(pool: PgPool) {
    let slow = Mutex::new(None::<Arc<SlowBars>>);
    let rig = Rig::with_bars(pool, |w| {
        let bars = Arc::new(SlowBars {
            pool: w.analyst.clone(),
            clock: w.clock.clone(),
            seen: Mutex::new(Vec::new()),
        });
        *slow.lock().expect("lock") = Some(Arc::clone(&bars));
        Some(bars as Arc<dyn BarSource>)
    })
    .await;
    let slow = slow.lock().expect("lock").clone().expect("bars");
    rig.w.add_company("AAA", "XSTO").await;
    for (day, msek) in [(2, 10), (3, 20), (4, 30)] {
        rig.order(&format!("n{day}"), day, msek, "1").await;
    }
    assert!(rig.orders.enable("AAA", "XSTO").await.expect("enable"));
    let run = rig.started().await;
    let seen = slow.seen.lock().expect("lock").clone();
    assert!(!seen.is_empty(), "the history fetched minute bars");
    assert!(
        seen.iter().all(|status| status == "queued"),
        "the run must not be running without a Job while its input is built: {seen:?}"
    );
    let stored = rig.status(run.id).await;
    assert_eq!(stored.status, "running");
    assert!(stored.job_name.is_some(), "claimed and launched together");
    assert!(
        rig.w.clock.now() - stored.started_at < ChronoDuration::seconds(120),
        "its start is the claim, after the slow input"
    );
}

#[sqlx::test]
async fn a_report_during_a_running_run_is_queued_when_that_run_ends(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let run = rig.started().await;
    let report = ReportTrigger {
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        key: "period:2026-Q1".into(),
    };
    assert_eq!(
        on_report(&rig.orders, &report).await.expect("report"),
        TriggerOutcome::FollowUp
    );
    assert_eq!(
        on_report(&rig.orders, &report).await.expect("report"),
        TriggerOutcome::FollowUp,
        "another language version while it still runs"
    );
    assert_eq!(
        rig.runs_of("AAA").await.len(),
        1,
        "still one queued or running run"
    );
    let (status, _) = rig.upload(run.id, json!({"no_limits": "no link"})).await;
    assert_eq!(status, 201);
    let runs = rig.runs_of("AAA").await;
    assert_eq!(runs.len(), 2);
    assert_eq!(
        (
            runs[0].trigger.as_str(),
            runs[0].trigger_key.as_deref(),
            runs[0].status.as_str()
        ),
        ("report", Some("period:2026-Q1"), "queued")
    );
    assert_eq!(
        on_report(&rig.orders, &report).await.expect("report"),
        TriggerOutcome::AlreadyFired,
        "the report fired once"
    );
}

#[sqlx::test]
async fn re_enabling_restarts_the_staleness_clock(pool: PgPool) {
    let rig = Rig::enabled(pool, &["AAA"]).await;
    let run = rig.started().await;
    let (status, _) = rig.upload(run.id, json!({"no_limits": "no link"})).await;
    assert_eq!(status, 201);
    let success = rig.w.clock.now();
    assert!(rig
        .orders
        .disable("AAA", "XSTO", "owner")
        .await
        .expect("disable"));
    rig.w.clock.set(success + ChronoDuration::days(250));
    assert!(rig.orders.enable("AAA", "XSTO").await.expect("enable"));
    let rows = rig.runs.last_success_per_company().await.expect("rows");
    assert_eq!(
        rows,
        [(
            "AAA".to_owned(),
            "XSTO".to_owned(),
            success + ChronoDuration::days(250)
        )],
        "the re-enable, not the old success"
    );
}
