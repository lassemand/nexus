//! `POST /kernels`, `/healthz` and `/readyz` against a real server on a free
//! port, the analyst's database and signal's real schema. The uploaded kernel
//! is `verdict/kernels/test-kernel`, built for wasm32 here, like any real one.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use analyst::api::{ApiState, MAX_UPLOAD_BYTES};
use analyst::{KernelRegistry, KernelRuntime, RunResult, RuntimeConfig, TargetStatus};
use common::{date, time, utc, World};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const TOKEN: &str = "an-upload-token-of-the-run-0123456789abcdef";
const OWN_TEXT: &str = "AAA Group: Interim report\n\nalpha: 12.50 (10)\nbeta: -3 (n/a)\n";
const FOREIGN_TEXT: &str = "Other: Interim report\n\ngamma: 41.2 (38.0)\n";

fn test_kernel_wasm() -> Vec<u8> {
    static WASM: OnceLock<Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| {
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

fn kernel_json(alpha_current: &str) -> Value {
    json!({
        "lookup": "the key: value lines",
        "metrics": [
            {"key": "alpha", "label": "Alpha", "why": "test", "expected": null, "located_by": "line"},
            {"key": "beta", "label": "Beta", "why": "test", "expected": null, "located_by": "line"}
        ],
        "decision_rule": "alpha up is buy, down is no_buy, missing abstains",
        "fixtures": [
            {"news_id": "n-1", "lang": "en", "foreign": false, "expected": [
                {"key": "alpha", "current": alpha_current, "prior": "10.0"},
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
        "source": "pub fn find() {}",
        "tests": {"kernel.rs": "#[test] fn t() {}"},
        "wasm": base64(&test_kernel_wasm()),
        "kernel": kernel,
        "fixtures": [
            {"news_id": "n-1", "lang": "en", "foreign": false, "text": OWN_TEXT},
            {"news_id": "x-9", "lang": "en", "foreign": true, "text": FOREIGN_TEXT}
        ],
        "transcript_summary": {"num_turns": 3}
    })
}

struct Api {
    world: World,
    base: String,
    client: reqwest::Client,
    registry: Arc<KernelRegistry>,
    ready: Arc<AtomicBool>,
    runtime: Arc<KernelRuntime>,
    run_id: i64,
    target_id: i64,
}

impl Api {
    async fn start(pool: PgPool) -> Api {
        let world = World::new(pool, utc(2026, 12, 9, 19, 0)).await;
        world.add_company("AAA", "XSTO").await;
        world
            .schedule("AAA", "XSTO", date(2026, 12, 10), Some(time(8, 0)))
            .await;
        assert_eq!(world.scheduler.pass().await.expect("pass").started, 1);
        let (run_id,): (i64,) = sqlx::query_as("SELECT id FROM prep_runs")
            .fetch_one(&world.analyst)
            .await
            .expect("a run");
        let hash = hex::encode(Sha256::digest(TOKEN.as_bytes()));
        world
            .store
            .set_run_launch(run_id, Some("analyst-prep-test"), Some(&hash))
            .await
            .expect("launch recorded");
        let target_id = world.target("AAA").await.id;
        let registry = Arc::new(KernelRegistry::new());
        let ready = Arc::new(AtomicBool::new(false));
        let runtime = Arc::new(KernelRuntime::new(RuntimeConfig::default()).expect("engine"));
        let state = ApiState {
            store: world.store.clone(),
            scheduler: world.scheduler.clone(),
            runtime: Arc::clone(&runtime),
            registry: Arc::clone(&registry),
            clock: world.clock.clone(),
            ready: Arc::clone(&ready),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(analyst::api::serve(listener, state, std::future::pending()));
        Api {
            world,
            base,
            client: reqwest::Client::new(),
            registry,
            ready,
            runtime,
            run_id,
            target_id,
        }
    }

    async fn post(&self, token: Option<&str>, body: Vec<u8>) -> (u16, Value) {
        let mut request = self
            .client
            .post(format!("{}/kernels", self.base))
            .header("content-type", "application/json")
            .body(body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("the server answers");
        let status = response.status().as_u16();
        let text = response.text().await.expect("a body");
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn post_json(&self, body: &Value) -> (u16, Value) {
        self.post(Some(TOKEN), serde_json::to_vec(body).expect("json"))
            .await
    }

    async fn get(&self, path: &str) -> u16 {
        self.client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("the server answers")
            .status()
            .as_u16()
    }

    async fn run_row(&self) -> (String, Option<String>) {
        sqlx::query_as("SELECT outcome, detail FROM prep_runs WHERE id = $1")
            .bind(self.run_id)
            .fetch_one(&self.world.analyst)
            .await
            .expect("the run")
    }

    async fn kernels(&self) -> Vec<(i64, i32, String, Option<String>, Value)> {
        sqlx::query_as(
            "SELECT id, version, status, rejection_reason, metadata FROM kernels ORDER BY id",
        )
        .fetch_all(&self.world.analyst)
        .await
        .expect("kernels")
    }

    async fn target_status(&self) -> TargetStatus {
        self.world.target("AAA").await.status().expect("status")
    }
}

#[sqlx::test]
async fn an_accepted_kernel_is_stored_loaded_and_supersedes_the_previous_one(pool: PgPool) {
    let api = Api::start(pool).await;
    sqlx::query(
        "INSERT INTO kernels (target_id, version, source, wasm, sha256, status, created_at, accepted_at) \
         VALUES ($1, 1, 'old', '\\x0061736d'::bytea, 'old', 'accepted', now(), now())",
    )
    .bind(api.target_id)
    .execute(&api.world.analyst)
    .await
    .expect("an earlier kernel");

    let (status, body) = api.post_json(&upload(kernel_json("12.5"))).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["version"], 2);

    let kernels = api.kernels().await;
    assert_eq!(kernels.len(), 2);
    assert_eq!(kernels[0].2, "superseded");
    let (id, version, status, reason, metadata) = &kernels[1];
    assert_eq!(
        (*version, status.as_str(), reason.as_deref()),
        (2, "accepted", None)
    );
    assert_eq!(body["kernel_id"], *id);
    assert_eq!(
        metadata["kernel"]["decision_rule"],
        "alpha up is buy, down is no_buy, missing abstains"
    );
    assert_eq!(metadata["tests"]["kernel.rs"], "#[test] fn t() {}");
    assert_eq!(
        metadata["fixtures"],
        json!([{"news_id": "n-1", "lang": "en", "foreign": false}, {"news_id": "x-9", "lang": "en", "foreign": true}])
    );
    let (sha256, source): (String, String) =
        sqlx::query_as("SELECT sha256, source FROM kernels WHERE id = $1")
            .bind(id)
            .fetch_one(&api.world.analyst)
            .await
            .expect("row");
    assert_eq!(sha256, hex::encode(Sha256::digest(test_kernel_wasm())));
    assert_eq!(source, "pub fn find() {}");

    let loaded = api.registry.get(api.target_id).expect("in the registry");
    assert_eq!(
        loaded.id(),
        u64::try_from(*id).expect("a positive id"),
        "the registry holds the kernel under its kernels.id, which the release path records"
    );
    match loaded.run(OWN_TEXT.as_bytes(), verdict_sdk::Lang::En) {
        analyst::RunOutcome::Ok { verdict, .. } => {
            assert_eq!(verdict.decision, verdict_sdk::Decision::Buy);
            assert_eq!(verdict.metrics[0].expected.as_deref(), Some("10"));
        }
        analyst::RunOutcome::Err(error) => panic!("{error}"),
    }
    assert_eq!(api.run_row().await, ("succeeded".to_owned(), None));
    assert_eq!(api.target_status().await, TargetStatus::Ready);

    let (status, _) = api.post_json(&upload(kernel_json("12.5"))).await;
    assert_eq!(status, 409, "a used token");
    assert_eq!(api.kernels().await.len(), 2);
}

#[sqlx::test]
async fn a_rejected_kernel_is_kept_with_its_failures_and_the_target_retries(pool: PgPool) {
    let api = Api::start(pool).await;
    let (status, body) = api.post_json(&upload(kernel_json("12.6"))).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["status"], "rejected");
    let failures = body["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{body}");
    assert_eq!(failures[0]["check"], "find");
    assert_eq!(failures[0]["subject"], "en:n-1");
    assert_eq!(failures[0]["key"], "alpha");
    assert_eq!(failures[0]["expected"], "12.6");
    assert_eq!(failures[0]["got"], "12.50");

    let kernels = api.kernels().await;
    assert_eq!(kernels.len(), 1);
    assert_eq!(kernels[0].2, "rejected");
    let reason = kernels[0].3.clone().expect("a rejection reason");
    assert!(
        reason.contains("find [en:n-1] alpha: wrong current value (expected 12.6, got 12.50)"),
        "{reason}"
    );
    assert!(api.registry.get(api.target_id).is_none());
    let (outcome, detail) = api.run_row().await;
    assert_eq!(outcome, "rejected");
    assert_eq!(detail.as_deref(), Some(reason.as_str()));
    assert_eq!(api.target_status().await, TargetStatus::Waiting);
}

#[sqlx::test]
async fn a_module_that_does_not_load_is_rejected_as_load(pool: PgPool) {
    let api = Api::start(pool).await;
    let mut body = upload(kernel_json("12.5"));
    body["wasm"] = json!(base64(b"\0asm not really"));
    let (status, answer) = api.post_json(&body).await;
    assert_eq!(status, 422, "{answer}");
    assert_eq!(answer["failures"][0]["check"], "load");
    assert_eq!(api.kernels().await[0].2, "rejected");
}

#[sqlx::test]
async fn a_wrong_or_missing_token_is_unauthorized_without_detail(pool: PgPool) {
    let api = Api::start(pool).await;
    let body = serde_json::to_vec(&upload(kernel_json("12.5"))).expect("json");
    let (status, answer) = api.post(Some("not-the-token"), body.clone()).await;
    assert_eq!((status, answer), (401, Value::Null));
    let (status, _) = api.post(None, body).await;
    assert_eq!(status, 401);
    assert!(api.kernels().await.is_empty());
    assert_eq!(api.run_row().await.0, "running");
}

#[sqlx::test]
async fn a_closed_run_is_a_conflict(pool: PgPool) {
    let api = Api::start(pool).await;
    api.world
        .scheduler
        .finish_run(api.run_id, RunResult::TimedOut, Some("DeadlineExceeded"))
        .await
        .expect("timed out");
    let (status, _) = api.post_json(&upload(kernel_json("12.5"))).await;
    assert_eq!(status, 409);
    assert!(api.kernels().await.is_empty());
}

#[sqlx::test]
async fn an_oversized_or_malformed_body_is_refused(pool: PgPool) {
    let api = Api::start(pool).await;
    let (status, _) = api
        .post(Some(TOKEN), vec![b' '; MAX_UPLOAD_BYTES + 1])
        .await;
    assert_eq!(status, 413);
    let (status, _) = api.post(Some(TOKEN), b"{not json".to_vec()).await;
    assert_eq!(status, 400);
    let (status, _) = api.post_json(&json!({"source": "x"})).await;
    assert_eq!(status, 400);
    let mut bad_wasm = upload(kernel_json("12.5"));
    bad_wasm["wasm"] = json!("not base64!");
    let (status, _) = api.post_json(&bad_wasm).await;
    assert_eq!(status, 400);
    assert_eq!(api.run_row().await.0, "running");
}

#[sqlx::test]
async fn an_abort_fails_the_run_and_the_target_retries(pool: PgPool) {
    let api = Api::start(pool).await;
    let (status, body) = api
        .post_json(&json!({"abort": "no_figures_in_previous_reports"}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        api.run_row().await,
        (
            "failed".to_owned(),
            Some("no_figures_in_previous_reports".to_owned())
        )
    );
    assert_eq!(api.target_status().await, TargetStatus::Waiting);
    let (status, _) = api.post_json(&json!({"abort": "again"})).await;
    assert_eq!(status, 409);
}

#[sqlx::test]
async fn an_already_released_abort_cancels_the_target(pool: PgPool) {
    let api = Api::start(pool).await;
    let (status, _) = api.post_json(&json!({"abort": "already_released"})).await;
    assert_eq!(status, 200);
    assert_eq!(
        api.run_row().await,
        ("failed".to_owned(), Some("already_released".to_owned()))
    );
    assert_eq!(api.target_status().await, TargetStatus::Cancelled);
}

#[sqlx::test]
async fn readyz_turns_ready_after_preload_and_healthz_always_answers(pool: PgPool) {
    let api = Api::start(pool).await;
    assert_eq!(api.get("/healthz").await, 200);
    assert_eq!(api.get("/readyz").await, 503);
    analyst::preload(&api.world.store, &api.runtime, &api.registry)
        .await
        .expect("preload");
    api.ready.store(true, Ordering::Release);
    assert_eq!(api.get("/readyz").await, 200);
    assert_eq!(api.get("/healthz").await, 200);
}
