//! Test runs end to end: the admin API, the preparation Job of a fake
//! Kubernetes, the upload API with the test cutoff, the target text fetched
//! only after acceptance, the kernel on that text, and the trade simulated from
//! fake historical bars; against the analyst's database and signal's real
//! schema. The uploaded kernel is `verdict/kernels/test-kernel`.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use analyst::api::ApiState;
use analyst::kernel_input::KERNEL_INPUT_VERSION;
use analyst::launcher::{JOB_TTL, PREP_SECRET};
use analyst::testrun::bars::Bar;
use analyst::{
    BarSource, Bars, BarsError, JobSettings, KernelRegistry, KernelRuntime, KubeLauncher, NewNote,
    PrepInput, PrepWatcher, PriceKind, Profiles, ReportError, ReportSource, RequestError,
    RuntimeConfig, Scheduler, SchedulerConfig, SessionsCache, SimSettings, TestConfig, TestRuns,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use common::kube::{End, FakeKube, NAMESPACE};
use common::{utc, World};
use model::session::{Calendar, Exchange, Sessions};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const OWN_TEXT: &str = "AAA Group: Interim report\n\nalpha: 12.50 (10)\nbeta: -3 (n/a)\n";
const FOREIGN_TEXT: &str = "Other: Interim report\n\ngamma: 41.2 (38.0)\n";

fn published() -> DateTime<Utc> {
    utc(2026, 11, 10, 6, 0)
}

fn cutoff() -> DateTime<Utc> {
    published() - ChronoDuration::hours(12)
}

fn now() -> DateTime<Utc> {
    utc(2026, 12, 7, 9, 0)
}

fn dec(text: &str) -> Decimal {
    text.parse().expect("decimal")
}

/// The test kernel as wasm32: read from `VERDICT_TEST_KERNEL_WASM` when set (the
/// nextest setup script `build-test-kernel` in `.config/nextest.toml` builds it once
/// per run), else built here once per test process.
fn test_kernel_wasm() -> Vec<u8> {
    static WASM: OnceLock<Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| {
        if let Some(path) = std::env::var_os("VERDICT_TEST_KERNEL_WASM") {
            return std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"));
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .current_dir(&root)
            .args(["build", "-p", "verdict-test-kernel", "--release"])
            .args(["--target", "wasm32-unknown-unknown"])
            .status()
            .expect("cargo runs");
        assert!(
            status.success(),
            "building the test kernel for wasm32 failed"
        );
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let path = target.join("wasm32-unknown-unknown/release/verdict_test_kernel.wasm");
        std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"))
    })
    .clone()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let word = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((word >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn stored_gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff];
    let len = u16::try_from(data.len()).expect("small");
    out.push(0x01);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&[0; 8]);
    out
}

fn transcript() -> Value {
    let stream = [
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"WebFetch","input":{"url":"https://news.example/guidance"}},{"type":"tool_use","id":"t2","name":"WebFetch","input":{"url":"https://news.example/2026/11/12/aaa-beats"}}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Guided on 2026-10-30."},{"type":"tool_result","tool_use_id":"t2","content":"Written 2026-11-12."}]}}"#,
    ]
    .join("\n");
    json!({"gzip_base64": base64(&stored_gzip(stream.as_bytes())), "truncated": false})
}

fn kernel_json(source_date: &str) -> Value {
    json!({
        "lookup": "the key: value lines",
        "metrics": [
            {"key": "alpha", "label": "Alpha", "role": "primary",
             "why": "Alpha above its expectation lifts the earnings the share is priced on.",
             "expected": {"value": "10", "unit": "MSEK", "source": "the prior period", "source_date": source_date},
             "located_by": "line"},
            {"key": "beta", "label": "Beta", "role": "context", "why": "recorded only", "expected": null, "located_by": "line"}
        ],
        "decision_rule": "alpha up is buy, down is no_buy, missing abstains",
        "fixtures": [
            {"news_id": "n-1", "lang": "en", "foreign": false, "expected": [
                {"key": "alpha", "current": "12.5", "prior": "10.0"},
                {"key": "beta", "current": "-3", "prior": null}
            ]},
            {"news_id": "x-9", "lang": "en", "foreign": true, "expected": []}
        ],
        "decision_cases": [
            {"metrics": [{"key": "alpha", "current": "2", "prior": "1"}], "expected_decision": "buy", "why": "up"},
            {"metrics": [{"key": "alpha", "current": "1", "prior": "2"}], "expected_decision": "no_buy", "why": "down"},
            {"metrics": [], "expected_decision": "abstain", "why": "missing"}
        ]
    })
}

fn upload(kernel: Value) -> Value {
    json!({
        "stats": {"claude_code_version": "2.1.355", "model": "claude-opus-5-6", "cpu_seconds": 10.0},
        "transcript": transcript(),
        "source": "pub fn find() {}",
        "tests": {"kernel.rs": "#[test] fn t() {}"},
        "wasm": base64(&test_kernel_wasm()),
        "kernel": kernel,
        "fixtures": [
            {"news_id": "n-1", "lang": "en", "foreign": false, "text": OWN_TEXT},
            {"news_id": "x-9", "lang": "en", "foreign": true, "text": FOREIGN_TEXT}
        ]
    })
}

#[derive(Default)]
struct FakeReports {
    texts: Mutex<HashMap<String, String>>,
    calls: AtomicUsize,
}

impl FakeReports {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ReportSource for FakeReports {
    async fn text(
        &self,
        slug: &str,
        news_id: &str,
        published_at: DateTime<Utc>,
    ) -> Result<String, ReportError> {
        assert_eq!(
            published_at,
            published(),
            "asked for the replayed report's publish time"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(slug, "aaa-group");
        self.texts
            .lock()
            .expect("lock")
            .get(news_id)
            .cloned()
            .ok_or_else(|| ReportError::NotFound(news_id.to_owned()))
    }
}

struct FakeBars {
    answer: Mutex<Result<Bars, BarsError>>,
    asked: Mutex<Vec<(DateTime<Utc>, DateTime<Utc>)>>,
}

impl FakeBars {
    fn new(answer: Result<Bars, BarsError>) -> FakeBars {
        FakeBars {
            answer: Mutex::new(answer),
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> usize {
        self.asked.lock().expect("lock").len()
    }
}

#[async_trait]
impl BarSource for FakeBars {
    async fn bars(
        &self,
        ticker: &str,
        mic: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Bars, BarsError> {
        assert_eq!((ticker, mic), ("AAA", "XSTO"));
        self.asked.lock().expect("lock").push((from, to));
        self.answer.lock().expect("lock").clone()
    }
}

/// 90 flat minutes from the open of 2026-11-10 (09:00 in Stockholm), with a
/// high of 101.50 in the entry minute and a low of 102.25 in the exit minute.
fn good_bars() -> Bars {
    let open = utc(2026, 11, 10, 8, 0);
    let mut bars: Vec<Bar> = (0..90)
        .map(|i| Bar {
            time: open + ChronoDuration::minutes(i),
            entry: Some(dec("100")),
            exit: Some(dec("99")),
        })
        .collect();
    bars[0].entry = Some(dec("101.50"));
    bars[30].exit = Some(dec("102.25"));
    Bars {
        kind: PriceKind::Trade,
        bars,
    }
}

fn sessions() -> SessionsCache {
    let t = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).expect("time");
    SessionsCache::new(Sessions::new(vec![(
        Exchange {
            mic: "XSTO".into(),
            country: "SE".into(),
            timezone: chrono_tz::Europe::Stockholm,
            open: t(9, 0),
            close: t(17, 30),
            half_day_close: Some(t(13, 0)),
        },
        Calendar::from_holidays(
            [chrono::NaiveDate::from_ymd_opt(2026, 12, 25).expect("date")]
                .into_iter()
                .collect(),
            [chrono::NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")]
                .into_iter()
                .collect(),
        )
        .expect("calendar"),
    )]))
}

fn job_settings() -> JobSettings {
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

struct Lab {
    w: World,
    kube: FakeKube,
    tests: Arc<TestRuns>,
    scheduler: Arc<Scheduler>,
    pause: Arc<analyst::pause::ClaudePause>,
    reports: Arc<FakeReports>,
    bars: Arc<FakeBars>,
    registry: Arc<KernelRegistry>,
    api: String,
    admin: String,
    client: reqwest::Client,
}

impl Lab {
    async fn start(pool: PgPool, bars: Result<Bars, BarsError>, max: u32) -> Lab {
        let kube = FakeKube::start().await;
        let w = World::new(pool, now()).await;
        w.add_company("AAA", "XSTO").await;
        sqlx::query("UPDATE companies SET name = 'AAA Group AB', mfn_slug = 'aaa-group' WHERE ticker = 'AAA'")
            .execute(&w.signal_writer)
            .await
            .expect("company details");
        let launcher = Arc::new(
            KubeLauncher::new(kube.client(), w.signal.clone(), job_settings()).with_profiles(
                Profiles::new(w.store.clone(), w.signal.pool().clone(), w.clock.clone()),
            ),
        );
        let runtime = Arc::new(KernelRuntime::new(RuntimeConfig::default()).expect("engine"));
        let reports = Arc::new(FakeReports::default());
        reports
            .texts
            .lock()
            .expect("lock")
            .insert("target".into(), OWN_TEXT.into());
        let bars = Arc::new(FakeBars::new(bars));
        let pause = Arc::new(analyst::pause::ClaudePause::new(
            w.store.clone(),
            w.clock.clone(),
            analyst::pause::PauseSettings {
                pause: ChronoDuration::minutes(30),
                pause_max: ChronoDuration::hours(5),
                prep_min_lead: ChronoDuration::hours(1),
            },
        ));
        let tests = Arc::new(
            TestRuns::new(
                w.store.clone(),
                w.signal.clone(),
                launcher.clone(),
                Arc::clone(&runtime),
                reports.clone(),
                bars.clone(),
                sessions(),
                w.clock.clone(),
                TestConfig {
                    prep_lead: Duration::from_secs(12 * 3600),
                    max_concurrent: max,
                    sim: SimSettings {
                        hold: Duration::from_secs(30 * 60),
                        horizons: analyst::config::parse_horizons("1m,5m,15m,30m,60m,close")
                            .expect("horizons"),
                        close_buffer: Duration::from_secs(5 * 60),
                        retry_pause: Duration::ZERO,
                    },
                    retry_pause: Duration::ZERO,
                },
            )
            .with_pause(Arc::clone(&pause)),
        );
        let scheduler = Arc::new(
            Scheduler::new(
                w.store.clone(),
                w.signal.clone(),
                SchedulerConfig {
                    prep_lead: Duration::from_secs(12 * 3600),
                    prep_min_lead: Duration::from_secs(3600),
                    prep_max_concurrent: 2,
                    prep_max_attempts: 3,
                    tick: Duration::from_secs(60),
                },
                w.clock.clone(),
                launcher,
            )
            .with_test_runs(Arc::clone(&tests))
            .with_pause(Arc::clone(&pause)),
        );
        let registry = Arc::new(KernelRegistry::new());
        let state = ApiState {
            store: w.store.clone(),
            scheduler: Arc::clone(&scheduler),
            runtime,
            registry: Arc::clone(&registry),
            clock: w.clock.clone(),
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("port");
        let api = format!("http://{}", api_listener.local_addr().expect("address"));
        tokio::spawn(analyst::api::serve(
            api_listener,
            state,
            std::future::pending(),
        ));
        let admin_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("port");
        let admin = format!("http://{}", admin_listener.local_addr().expect("address"));
        tokio::spawn(analyst::testrun::admin::serve(
            admin_listener,
            Arc::clone(&tests),
            std::future::pending(),
        ));
        Lab {
            w,
            kube,
            tests,
            scheduler,
            pause,
            reports,
            bars,
            registry,
            api,
            admin,
            client: reqwest::Client::new(),
        }
    }

    async fn report(
        &self,
        news_id: &str,
        at: DateTime<Utc>,
        correction: bool,
        period: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, description, status, \
                 source, source_id, url, lang, report_kind, fiscal_period, is_correction) \
             VALUES ('AAA', 'XSTO', $1, $2, $3, 'occurred', 'mfn', $4, $5, 'en', 'interim', $6, $7)",
        )
        .bind(if correction { "report_correction" } else { "quarterly_report" })
        .bind(at)
        .bind(format!("Interim report {news_id}"))
        .bind(news_id)
        .bind(format!("https://mfn.se/a/x/{news_id}"))
        .bind(period)
        .bind(correction)
        .execute(&self.w.signal_writer)
        .await
        .expect("released report");
    }

    async fn history(&self) {
        for month in 1..=9u32 {
            self.report(
                &format!("r{month:02}"),
                utc(2026, month, 20, 6, 0),
                false,
                Some(&format!("2026-Q{}", month.div_ceil(3))),
            )
            .await;
        }
        self.report("target", published(), false, Some("2026-Q3"))
            .await;
        self.report("fix", utc(2026, 11, 12, 6, 0), true, None)
            .await;
    }

    async fn post_admin(&self, path: &str, body: &Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.admin))
            .json(body)
            .send()
            .await
            .expect("answer");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get_admin(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.admin))
            .send()
            .await
            .expect("answer");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn start_run(&self) -> i64 {
        let (status, body) = self
            .post_admin("/tests", &json!({"ticker": "AAA", "exchange_mic": "XSTO"}))
            .await;
        assert_eq!(status, 201, "{body}");
        body["test_id"].as_i64().expect("a test id")
    }

    fn job(&self) -> Value {
        self.kube
            .posted()
            .last()
            .expect("a Job was created")
            .clone()
    }

    fn token(&self) -> String {
        env(&self.job(), "PREP_UPLOAD_TOKEN").expect("a token")
    }

    async fn post_upload(&self, token: &str, body: &Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}/kernels", self.api))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("answer");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn status_of(&self, id: i64) -> String {
        let (_, body) = self.get_admin(&format!("/tests/{id}")).await;
        body["status"].as_str().expect("a status").to_owned()
    }

    async fn count(&self, table: &str) -> i64 {
        let row: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&self.w.analyst)
            .await
            .expect("count");
        row.0
    }
}

fn env(job: &Value, name: &str) -> Option<String> {
    job["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .expect("env")
        .iter()
        .find(|v| v["name"] == name)
        .and_then(|v| v["value"].as_str().map(str::to_owned))
}

#[sqlx::test]
async fn the_latest_released_report_is_chosen_not_a_correction_or_a_schedule(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.w
        .schedule(
            "AAA",
            "XSTO",
            chrono::NaiveDate::from_ymd_opt(2026, 12, 20).expect("date"),
            None,
        )
        .await;
    let id = lab.start_run().await;
    let (status, body) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "queued");
    assert_eq!(
        body["report"]["news_id"], "target",
        "the newest released report, though a later correction and a schedule exist"
    );
    assert_eq!(body["report"]["kind"], "interim");
    assert_eq!(body["report"]["fiscal_period"], "2026-Q3");
    assert_eq!(body["report"]["published_at"], "2026-11-10T06:00:00Z");
    assert_eq!(
        body["cutoff"], "2026-11-09T18:00:00Z",
        "published minus PREP_LEAD"
    );
    assert_eq!(body["web_allowed"], true);
    assert_eq!(body["company"]["ticker"], "AAA");
    let (_, listed) = lab.get_admin("/tests?limit=5").await;
    assert_eq!(listed["tests"][0]["test_id"], id);
    assert_eq!(listed["tests"][0]["status"], "queued");
    assert_eq!(lab.get_admin("/tests/9999").await.0, 404);
}

#[sqlx::test]
async fn a_company_without_a_released_report_or_unregistered_is_422(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    let (status, body) = lab
        .post_admin("/tests", &json!({"ticker": "AAA", "exchange_mic": "XSTO"}))
        .await;
    assert_eq!(status, 422);
    assert!(
        body["reason"]
            .as_str()
            .expect("reason")
            .contains("no released"),
        "{body}"
    );
    let (status, body) = lab
        .post_admin("/tests", &json!({"ticker": "ZZZ", "exchange_mic": "XSTO"}))
        .await;
    assert_eq!(status, 422);
    assert!(
        body["reason"]
            .as_str()
            .expect("reason")
            .contains("not a registered company"),
        "{body}"
    );
    lab.report("only-a-correction", published(), true, None)
        .await;
    assert!(matches!(
        lab.tests.request("AAA", "XSTO").await,
        Err(RequestError::NoReleasedReport(_))
    ));
    let (status, _) = lab.post_admin("/tests", &json!({"ticker": "AAA"})).await;
    assert_eq!(status, 400);
    assert_eq!(lab.count("test_runs").await, 0);
}

/// A company registered with a slug can be tested at once: the mappings of a
/// `TickerRegistration` go into signal's `companies` row through the same
/// `model::registry::store_mappings` signal's consumer calls (NEX-346).
#[sqlx::test]
async fn a_registration_with_a_slug_makes_a_company_testable(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    sqlx::query("UPDATE companies SET name = NULL, mfn_slug = NULL WHERE ticker = 'AAA'")
        .execute(&lab.w.signal_writer)
        .await
        .expect("clear the mappings");
    match lab.tests.request("AAA", "XSTO").await {
        Err(RequestError::Unprocessable(reason)) => {
            assert!(reason.contains("has no mfn_slug"), "{reason}")
        }
        other => panic!("expected no mfn_slug, got {other:?}"),
    }

    let registration = model::generated::TickerRegistration {
        ticker: "aaa".into(),
        exchange_mic: "XSTO".into(),
        name: "AAA Group AB".into(),
        mfn_slug: "aaa-group".into(),
        isin: "SE0000000001".into(),
        ..Default::default()
    };
    let outcome = model::registry::store_mappings(
        &lab.w.signal_writer,
        "AAA",
        "XSTO",
        &model::registry::Mappings::from_registration(&registration),
    )
    .await
    .expect("store mappings");
    assert_eq!(outcome, model::registry::MappingOutcome::Updated);

    let id = lab.tests.request("AAA", "XSTO").await.expect("test run");
    assert_eq!(lab.status_of(id).await, "queued");
}

#[sqlx::test]
async fn a_test_run_started_during_a_pause_fails_at_once_and_starts_no_job(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let until = lab
        .pause
        .rate_limited(analyst::pause::JobKind::Profile, 1, now(), None)
        .await
        .expect("paused");
    let id = lab.start_run().await;
    lab.tests.tick().await;
    assert_eq!(lab.status_of(id).await, "failed");
    let (_, body) = lab.get_admin(&format!("/tests/{id}")).await;
    assert!(
        body.to_string()
            .contains(&format!("Claude paused until {until}")),
        "{body}"
    );
    assert!(lab.kube.posted().is_empty(), "no Job was created");
}

#[sqlx::test]
async fn only_test_max_concurrent_runs_are_active_at_once(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let first = lab.start_run().await;
    let (status, body) = lab
        .post_admin("/tests", &json!({"ticker": "AAA", "exchange_mic": "XSTO"}))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["test_id"], first);
    assert_eq!(lab.count("test_runs").await, 1);
    lab.tests.tick().await;
    assert_eq!(lab.status_of(first).await, "preparing");
    assert_eq!(
        lab.post_admin("/tests", &json!({"ticker": "AAA", "exchange_mic": "XSTO"}))
            .await
            .0,
        409,
        "a preparing run still counts"
    );
    lab.tests
        .finish_run(
            first,
            lab.running_prep_run().await,
            analyst::RunResult::Failed,
            Some("boom"),
        )
        .await
        .expect("finished");
    assert_eq!(lab.status_of(first).await, "failed");
    let second = lab.start_run().await;
    assert!(second > first, "an ended run frees the slot");
}

impl Lab {
    async fn running_prep_run(&self) -> i64 {
        let row: (i64,) = sqlx::query_as(
            "SELECT id FROM prep_runs WHERE outcome = 'running' AND test_run_id IS NOT NULL",
        )
        .fetch_one(&self.w.analyst)
        .await
        .expect("a running test preparation");
        row.0
    }
}

async fn into_deciding(lab: &Lab, id: i64, source_date: &str) -> (u16, Value) {
    lab.tests.tick().await;
    assert_eq!(lab.status_of(id).await, "preparing");
    let (status, body) = lab
        .post_upload(&lab.token(), &upload(kernel_json(source_date)))
        .await;
    (status, body)
}

#[sqlx::test]
async fn the_input_has_only_information_from_before_the_cutoff(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.report("between", utc(2026, 11, 10, 1, 0), false, None)
        .await;
    let note = |id: u128, period: Option<&str>, received: DateTime<Utc>| NewNote {
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        fiscal_period: period.map(str::to_owned),
        text: format!("note {id}"),
        author: "tester".into(),
        created_at: received,
        received_at: received,
        source_event_id: uuid::Uuid::from_u128(id),
    };
    for n in [
        note(1, None, utc(2026, 11, 1, 12, 0)),
        note(2, None, utc(2026, 11, 9, 20, 0)),
        note(3, Some("2026-Q3"), utc(2026, 11, 5, 12, 0)),
        note(4, Some("2026-Q3"), utc(2026, 11, 11, 12, 0)),
        note(5, None, utc(2026, 8, 1, 12, 0)),
    ] {
        lab.w.store.insert_note(&n).await.expect("note");
    }
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let job = lab.job();
    assert_eq!(
        env(&job, "PREP_TEST_CUTOFF").as_deref(),
        Some("2026-11-09T18:00:00Z")
    );
    let input: PrepInput =
        serde_json::from_str(&env(&job, "PREP_INPUT").expect("input")).expect("json");
    assert_eq!(input.prep_started_at, "2026-11-09T18:00:00Z", "the cutoff");
    assert_eq!(
        input.report.expected_at, "2026-11-10T06:00:00Z",
        "due at the publish time"
    );
    assert_eq!(input.report.fiscal_period.as_deref(), Some("2026-Q3"));
    let ids: Vec<&str> = input
        .previous_reports
        .iter()
        .map(|r| r.news_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["r09", "r08", "r07", "r06", "r05", "r04", "r03", "r02"],
        "the 8 latest before the cutoff: not the target, not the later report, not a correction"
    );
    let notes: Vec<&str> = input.notes.iter().map(|n| n.text.as_str()).collect();
    assert_eq!(
        notes,
        ["note 1", "note 3"],
        "only notes received before the cutoff, for the period or since the previous report"
    );
    assert_eq!(
        job["metadata"]["annotations"]["analyst-prep/test-run-id"],
        id.to_string()
    );
    let (run_cutoff, started): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT t.cutoff, p.started_at FROM test_runs t JOIN prep_runs p ON p.test_run_id = t.id",
    )
    .fetch_one(&lab.w.analyst)
    .await
    .expect("run");
    assert_eq!(run_cutoff, cutoff());
    assert_eq!(
        started,
        now(),
        "the run itself started now, and its input as of the cutoff"
    );
}

async fn full_run(pool: PgPool, bars: Result<Bars, BarsError>, text: &str) -> (Lab, i64, Value) {
    let lab = Lab::start(pool, bars, 1).await;
    lab.history().await;
    lab.reports
        .texts
        .lock()
        .expect("lock")
        .insert("target".into(), text.to_owned());
    let id = lab.start_run().await;
    let (status, body) = into_deciding(&lab, id, "2026-11-01").await;
    assert_eq!(status, 201, "{body}");
    lab.tests.tick().await;
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    (lab, id, run)
}

#[sqlx::test]
async fn a_run_goes_from_a_request_to_a_stored_trade_and_nothing_is_live(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    assert_eq!(lab.status_of(id).await, "preparing");
    assert_eq!(
        lab.reports.calls(),
        0,
        "the target text is not fetched while the kernel is prepared"
    );
    let (status, body) = lab
        .post_upload(&lab.token(), &upload(kernel_json("2026-11-01")))
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(lab.status_of(id).await, "deciding");
    assert_eq!(lab.reports.calls(), 0, "nor when the kernel is accepted");
    assert_eq!(lab.bars.asked(), 0);

    lab.tests.tick().await;
    assert_eq!(lab.reports.calls(), 1, "fetched once, after acceptance");
    assert_eq!(lab.bars.asked(), 1, "one range of minute bars");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "done", "{run}");
    assert_eq!(run["decision"]["decision"], "buy");
    assert_eq!(run["decision"]["reason"], "alpha rose");
    assert_eq!(run["decision"]["drivers"][0]["key"], "alpha");
    assert_eq!(run["decision"]["drivers"][0]["effect"], "supports_buy");
    assert_eq!(run["decision"]["metrics"][0]["key"], "alpha");
    assert!(run["decision"]["kernel_micros"].is_number());
    let trade = &run["trade"];
    assert_eq!(trade["status"], "closed");
    assert_eq!(trade["decision"], "buy");
    assert_eq!(trade["price_kind"], "trade");
    assert_eq!(
        trade["entry_at"], "2026-11-10T08:00:00Z",
        "the open, 09:00 in Stockholm"
    );
    assert_eq!(
        trade["entry_price"], "101.50",
        "the high of the entry minute"
    );
    assert_eq!(trade["exit_at"], "2026-11-10T08:30:00Z");
    assert_eq!(trade["exit_price"], "102.25", "the low of the exit minute");
    assert_eq!(trade["pnl_per_share"], "0.75");
    assert_eq!(trade["pnl_pct"], "0.7389");
    let horizons: Vec<&str> = trade["observations"]
        .as_array()
        .expect("observations")
        .iter()
        .map(|o| o["horizon"].as_str().expect("horizon"))
        .collect();
    assert_eq!(horizons, ["1m", "5m", "15m", "30m", "60m", "close"]);
    assert_eq!(trade["observations"][3]["price"], "102.25");
    for step in [
        "created_at",
        "preparing_at",
        "deciding_at",
        "simulating_at",
        "finished_at",
    ] {
        assert!(run["times"][step].is_string(), "{step} is recorded: {run}");
    }
    assert_eq!(run["web_allowed"], true);
    assert_eq!(run["web_urls"].as_array().expect("urls").len(), 2);
    let flagged = run["lookahead_flags"].as_array().expect("flags");
    assert_eq!(flagged.len(), 1);
    assert_eq!(
        flagged[0]["url"],
        "https://news.example/2026/11/12/aaa-beats"
    );
    assert_eq!(flagged[0]["flagged"], true);

    for table in [
        "decisions",
        "sim_trades",
        "sim_observations",
        "report_targets",
    ] {
        assert_eq!(
            lab.count(table).await,
            0,
            "{table} holds nothing of a test run"
        );
    }
    let kernels: Vec<(String, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT status, test_run_id, target_id FROM kernels")
            .fetch_all(&lab.w.analyst)
            .await
            .expect("kernels");
    assert_eq!(
        kernels,
        [("spent".to_owned(), Some(id), None)],
        "never a target's accepted kernel"
    );
    assert!(lab
        .w
        .store
        .accepted_kernels_to_load()
        .await
        .expect("query")
        .is_empty());
    assert!(
        lab.registry.get(1).is_none(),
        "nothing in the live registry"
    );
    let outcome: (String, Option<i64>) =
        sqlx::query_as("SELECT outcome, test_run_id FROM prep_runs")
            .fetch_one(&lab.w.analyst)
            .await
            .expect("run");
    assert_eq!(outcome, ("succeeded".to_owned(), Some(id)));
    assert_eq!(
        (
            lab.count("test_decisions").await,
            lab.count("test_trades").await,
            lab.count("test_observations").await
        ),
        (1, 1, 6)
    );
}

#[sqlx::test]
async fn a_test_run_records_its_model_version_and_the_list_filters_by_it(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.reports
        .texts
        .lock()
        .expect("lock")
        .insert("target".into(), OWN_TEXT.to_owned());
    let id = lab.start_run().await;
    let (_, queued) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(queued["input_version"], KERNEL_INPUT_VERSION);
    lab.tests.tick().await;
    let mut body = upload(kernel_json("2026-11-01"));
    body["agent_version"] = json!("2026-12-20.a1b2c3d");
    let (status, answer) = lab.post_upload(&lab.token(), &body).await;
    assert_eq!(status, 201, "{answer}");
    lab.tests.tick().await;

    let version = format!("2026-12-20.a1b2c3d/i{KERNEL_INPUT_VERSION}");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "done", "{run}");
    assert_eq!(run["model_version"], version.as_str());
    assert_eq!(run["agent_version"], "2026-12-20.a1b2c3d");
    let stored: Option<i32> =
        sqlx::query_scalar("SELECT input_version FROM test_decisions WHERE test_run_id = $1")
            .bind(id)
            .fetch_one(&lab.w.analyst)
            .await
            .expect("decision");
    assert_eq!(stored, Some(KERNEL_INPUT_VERSION));

    sqlx::query(
        "INSERT INTO test_runs (ticker, exchange_mic, news_id, lang, report_kind, published_at, \
                                cutoff, created_at, status) \
         VALUES ('BBB', 'XSTO', 'old', 'en', 'interim', now(), now(), now(), 'done')",
    )
    .execute(&lab.w.analyst)
    .await
    .expect("a run from before model versions");

    let (_, all) = lab.get_admin("/tests").await;
    let versions: Vec<&str> = all["tests"]
        .as_array()
        .expect("tests")
        .iter()
        .map(|t| t["model_version"].as_str().expect("a model version"))
        .collect();
    assert_eq!(versions, ["unknown", version.as_str()]);

    let path = format!("/tests?model_version={}", version.replace('/', "%2F"));
    let (_, only) = lab.get_admin(&path).await;
    let ids: Vec<i64> = only["tests"]
        .as_array()
        .expect("tests")
        .iter()
        .map(|t| t["test_id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, [id]);
    let (_, unknown) = lab.get_admin("/tests?model_version=unknown").await;
    assert_eq!(unknown["tests"].as_array().map(Vec::len), Some(1));
    assert_eq!(unknown["tests"][0]["ticker"], "BBB");
}

#[sqlx::test]
async fn a_shadow_decision_is_simulated_too(pool: PgPool) {
    let (_, _, run) = full_run(
        pool,
        Ok(good_bars()),
        "AAA Group: Interim report\n\nnothing to find here\n",
    )
    .await;
    assert_eq!(run["status"], "done", "{run}");
    assert_eq!(run["decision"]["decision"], "abstain");
    assert_eq!(run["trade"]["decision"], "abstain");
    assert_eq!(run["trade"]["status"], "closed");
    assert_eq!(run["trade"]["pnl_pct"], "0.7389");
}

#[sqlx::test]
async fn missing_history_and_missing_bars_are_recorded_not_guessed(pool: PgPool) {
    let (_, _, run) = full_run(
        pool,
        Err(BarsError::BeforeHistory {
            earliest_available: None,
        }),
        OWN_TEXT,
    )
    .await;
    assert_eq!(run["status"], "done", "{run}");
    assert_eq!(run["decision"]["decision"], "buy");
    assert_eq!(run["trade"]["status"], "no_history");
    assert!(run["trade"]["pnl_pct"].is_null());
}

#[sqlx::test]
async fn no_bars_in_the_window_is_no_bar(pool: PgPool) {
    let (_, _, run) = full_run(
        pool,
        Ok(Bars {
            kind: PriceKind::BidAsk,
            bars: Vec::new(),
        }),
        OWN_TEXT,
    )
    .await;
    assert_eq!(run["trade"]["status"], "no_bar");
    assert_eq!(run["trade"]["price_kind"], "bid_ask");
    assert!(run["trade"]["entry_price"].is_null());
}

#[sqlx::test]
async fn bars_that_cannot_be_read_are_a_bars_error_after_three_tries(pool: PgPool) {
    let (lab, _, run) = full_run(
        pool,
        Err(BarsError::Unavailable(
            "Saxo chart API 404 Not Found".into(),
        )),
        OWN_TEXT,
    )
    .await;
    assert_eq!(run["trade"]["status"], "bars_error");
    assert_eq!(
        run["trade"]["detail"], "no bars: Saxo chart API 404 Not Found",
        "the run names the Saxo failure"
    );
    assert_eq!(lab.bars.asked(), 3);
}

#[sqlx::test]
async fn a_report_text_that_is_not_on_mfn_fails_the_run(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.reports.texts.lock().expect("lock").clear();
    let id = lab.start_run().await;
    let (status, _) = into_deciding(&lab, id, "2026-11-01").await;
    assert_eq!(status, 201);
    lab.tests.tick().await;
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed");
    assert!(
        run["error"]
            .as_str()
            .expect("error")
            .contains("MFN has no release target"),
        "{run}"
    );
    assert_eq!(lab.bars.asked(), 0);
    assert!(run["decision"].is_null());
}

#[sqlx::test]
async fn an_expectation_dated_after_the_cutoff_is_rejected_as_lookahead(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    let (status, body) = into_deciding(&lab, id, "2026-11-10").await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["failures"][0]["check"], "lookahead");
    assert_eq!(body["failures"][0]["expected"], "on or before 2026-11-09");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "rejected");
    assert!(
        run["error"].as_str().expect("error").contains("lookahead"),
        "{run}"
    );
    assert_eq!(
        lab.reports.calls(),
        0,
        "a rejected kernel never sees the report"
    );
    let kernel: (String, Option<i64>) = sqlx::query_as("SELECT status, test_run_id FROM kernels")
        .fetch_one(&lab.w.analyst)
        .await
        .expect("kernel");
    assert_eq!(kernel, ("rejected".to_owned(), Some(id)));
    assert_eq!(lab.count("decisions").await, 0);
}

#[sqlx::test]
async fn an_abort_fails_the_run_and_cancels_nothing(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let (status, body) = lab
        .post_upload(&lab.token(), &json!({"abort": "already_released"}))
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed");
    assert!(
        run["error"]
            .as_str()
            .expect("error")
            .contains("already_released"),
        "{run}"
    );
    assert_eq!(lab.count("report_targets").await, 0);
}

#[sqlx::test]
async fn a_rate_limited_preparation_fails_the_run_with_its_reason(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let (status, body) = lab
        .post_upload(
            &lab.token(),
            &json!({"abort": "Claude Code hit a usage limit", "failure_reason": "rate_limited"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed");
    let (outcome, reason): (String, Option<String>) =
        sqlx::query_as("SELECT outcome, failure_reason FROM prep_runs WHERE test_run_id = $1")
            .bind(id)
            .fetch_one(&lab.w.analyst)
            .await
            .expect("the test run's preparation");
    assert_eq!(outcome, "failed");
    assert_eq!(reason.as_deref(), Some("rate_limited"));
}

#[sqlx::test]
async fn a_preparation_job_that_fails_fails_the_run(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let name = lab.job()["metadata"]["name"]
        .as_str()
        .expect("name")
        .to_owned();
    lab.kube.end_job(&name, End::Failed);
    let watcher = PrepWatcher::new(
        lab.kube.client(),
        NAMESPACE,
        lab.w.store.clone(),
        Arc::clone(&lab.scheduler),
        lab.w.clock.clone(),
    );
    watcher.reconcile().await.expect("reconciled");
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["error"].as_str().expect("error").contains("failed"),
        "{run}"
    );
    assert_eq!(lab.count("report_targets").await, 0);
}

#[sqlx::test]
async fn a_launch_that_fails_fails_the_run(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.kube.reject_creates(500);
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["error"]
            .as_str()
            .expect("error")
            .contains("could not be started"),
        "{run}"
    );
}

#[sqlx::test]
async fn a_test_run_does_not_hold_up_a_live_preparation_and_the_live_queries_do_not_see_it(
    pool: PgPool,
) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let test_token = lab.token();
    let test_prep: i64 = lab.running_prep_run().await;
    assert!(
        lab.w.store.run(test_prep).await.expect("query").is_none(),
        "the live run lookup does not return it"
    );
    assert_eq!(lab.w.store.preparing_count().await.expect("count"), 0);
    lab.w
        .schedule(
            "AAA",
            "XSTO",
            chrono::NaiveDate::from_ymd_opt(2026, 12, 7).expect("date"),
            Some(chrono::NaiveTime::from_hms_opt(20, 0, 0).expect("time")),
        )
        .await;
    let report = lab.scheduler.pass().await.expect("pass");
    assert_eq!(
        report.started, 1,
        "a live preparation starts while a test run is active"
    );
    assert_eq!(lab.w.store.preparing_count().await.expect("count"), 1);
    assert_eq!(lab.status_of(id).await, "preparing");
    let live: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT target_id, test_run_id FROM prep_runs WHERE test_run_id IS NULL")
            .fetch_one(&lab.w.analyst)
            .await
            .expect("the live run");
    assert!(live.0.is_some() && live.1.is_none());
    let (hash,): (Option<String>,) =
        sqlx::query_as("SELECT upload_token_hash FROM prep_runs WHERE test_run_id = $1")
            .bind(id)
            .fetch_one(&lab.w.analyst)
            .await
            .expect("test run hash");
    assert_eq!(
        hash.as_deref(),
        Some(hex::encode(Sha256::digest(test_token.as_bytes())).as_str()),
        "the test run keeps its own upload token"
    );
}

#[sqlx::test]
async fn the_admin_api_refuses_a_listener_that_is_not_loopback(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("port");
    let error =
        analyst::testrun::admin::serve(listener, Arc::clone(&lab.tests), std::future::pending())
            .await
            .expect_err("refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[sqlx::test]
async fn a_test_kernels_code_follows_the_retention_period(pool: PgPool) {
    let (lab, id, run) = full_run(pool, Ok(good_bars()), OWN_TEXT).await;
    assert_eq!(run["status"], "done", "{run}");
    let retention = Duration::from_secs(30 * 24 * 3600);
    let early = lab
        .w
        .store
        .clear_expired_code(now() + ChronoDuration::days(29), retention)
        .await
        .expect("sweep");
    assert_eq!(early.kernels, 0, "not before the retention period");
    let cleared = lab
        .w
        .store
        .clear_expired_code(now() + ChronoDuration::days(31), retention)
        .await
        .expect("sweep");
    assert_eq!(cleared.kernels, 1, "after it, like any finished kernel");
    assert_eq!(cleared.transcripts, 1);
    let row: (Option<Vec<u8>>, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT wasm, code_cleared_at FROM kernels WHERE test_run_id = $1")
            .bind(id)
            .fetch_one(&lab.w.analyst)
            .await
            .expect("kernel");
    assert!(row.0.is_none() && row.1.is_some());
    assert_eq!(lab.count("prep_transcripts").await, 0);
    let (_, after) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(after["decision"]["decision"], "buy", "the results stay");
}

#[sqlx::test]
async fn a_kernel_that_cannot_be_loaded_ends_the_run_without_calling_mfn(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    let id = lab.start_run().await;
    let (status, body) = into_deciding(&lab, id, "2026-11-01").await;
    assert_eq!(status, 201, "{body}");
    sqlx::query("UPDATE kernels SET wasm = '\\x0001'::bytea WHERE test_run_id = $1")
        .bind(id)
        .execute(&lab.w.analyst)
        .await
        .expect("a kernel that is not a module");
    lab.tests.tick().await;
    let (_, run) = lab.get_admin(&format!("/tests/{id}")).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["error"]
            .as_str()
            .expect("error")
            .contains("does not load"),
        "{run}"
    );
    assert_eq!(
        lab.reports.calls(),
        0,
        "the report is fetched only for a kernel that loads"
    );
    assert_eq!(lab.bars.asked(), 0);
    lab.tests.tick().await;
    assert_eq!(lab.reports.calls(), 0, "and the run does not come back");
}

#[sqlx::test]
async fn a_test_run_gets_the_profile_as_of_its_cutoff_not_as_of_now(pool: PgPool) {
    let lab = Lab::start(pool, Ok(good_bars()), 1).await;
    lab.history().await;
    lab.w
        .profile_fact(
            "AAA",
            "watched_kpis",
            "kpis",
            json!([{"name": "order intake"}]),
            utc(2026, 9, 1, 0, 0),
            utc(2026, 10, 1, 0, 0),
        )
        .await;
    lab.w
        .profile_fact(
            "AAA",
            "guidance",
            "in_force",
            json!({"text": "given at the report itself"}),
            utc(2026, 11, 10, 6, 0),
            utc(2026, 11, 20, 0, 0),
        )
        .await;
    let id = lab.start_run().await;
    lab.tests.tick().await;
    let input: PrepInput =
        serde_json::from_str(&env(&lab.job(), "PREP_INPUT").expect("input")).expect("json");
    let profile = input.profile.expect("a profile");
    assert_eq!(
        profile["as_of"], "2026-11-09T18:00:00Z",
        "the cutoff of run {id}, not the instant it was started"
    );
    let sections: Vec<&str> = profile["sections"]
        .as_object()
        .expect("sections")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sections,
        ["watched_kpis"],
        "a fact known only after the cutoff is absent"
    );
    let now_facts = lab
        .w
        .store
        .profile_facts("AAA", "XSTO", Some(now()))
        .await
        .expect("facts");
    assert_eq!(
        now_facts.len(),
        2,
        "the same facts read as of now include the late one: it is the cutoff that hides it"
    );
}
