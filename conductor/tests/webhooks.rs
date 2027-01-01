//! Webhooks through Kafka: the relay, the consumer, and what is committed
//! when. Kafka is librdkafka's own mock cluster, so nothing external runs.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use conductor::consumer::{WebhookConsumer, CONSUMER_GROUP};
use conductor::dispatcher::Dispatcher;
use conductor::github_api::GithubApiError;
use conductor::intake::{Intake, Source, GITHUB_PATH, LINEAR_PATH};
use conductor::linear_api::LinearApiError;
use conductor::registry::GroupKey;
use conductor::relay::{self, Relay, DEFAULT_TOPIC, MAX_BODY_BYTES};
use conductor::review::ci_gate::CheckRun;
use conductor::review::{
    store, PostedReview, PullRequest, ReviewDeps, ReviewGithub, ReviewIssue, ReviewLinear,
};
use conductor::{Accepted, EventAcceptor, EventSink, InboundEvent};
use hmac::{Hmac, KeyInit, Mac};
use rdkafka::consumer::{BaseConsumer, Consumer, StreamConsumer};
use rdkafka::message::{Headers, Message, OwnedMessage};
use rdkafka::mocking::MockCluster;
use rdkafka::producer::DefaultProducerContext;
use rdkafka::{ClientConfig, Offset, TopicPartitionList};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use common::{Harness, PATIENCE_TTY as PATIENCE};

const REPO: &str = "lassemand/nexus";
const SECRET: &str = "s3cret";
const ISSUE_ID: &str = "uuid-nex-1";

type Cluster = MockCluster<'static, DefaultProducerContext>;

fn cluster() -> Cluster {
    let cluster = MockCluster::new(1).expect("mock cluster");
    cluster
        .create_topic(DEFAULT_TOPIC, 1, 1)
        .expect("create topic");
    cluster
}

fn relay_router(cluster: &Cluster, timeout: Duration) -> axum::Router {
    let relay = Relay::new(&cluster.bootstrap_servers(), DEFAULT_TOPIC, timeout).expect("relay");
    relay::router(Arc::new(relay))
}

/// One webhook as its sender posts it.
#[derive(Clone)]
struct Webhook {
    path: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Webhook {
    fn github(event: &str, delivery: &str, payload: serde_json::Value) -> Self {
        let body = payload.to_string().into_bytes();
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).expect("key");
        mac.update(&body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        Webhook {
            path: GITHUB_PATH,
            headers: vec![
                ("X-GitHub-Event", event.into()),
                ("X-GitHub-Delivery", delivery.into()),
                ("X-Hub-Signature-256", signature),
            ],
            body,
        }
    }

    fn linear(state: &str, state_type: &str, delivery: &str) -> Self {
        let payload = json!({
            "action": "update",
            "type": "Issue",
            "updatedFrom": { "stateId": "before" },
            "data": {
                "id": ISSUE_ID,
                "identifier": "NEX-1",
                "title": "t",
                "description": "d",
                "state": { "name": state, "type": state_type },
                "labels": [{ "name": "session:hooks" }],
                "updatedAt": chrono::Utc::now().to_rfc3339(),
            }
        });
        Webhook {
            path: LINEAR_PATH,
            headers: vec![
                ("Linear-Delivery", delivery.into()),
                ("Linear-Signature", "abc123".into()),
            ],
            body: payload.to_string().into_bytes(),
        }
    }

    fn comment(body: &str, delivery: &str) -> Self {
        Self::github(
            "issue_comment",
            delivery,
            json!({
                "action": "created",
                "issue": { "number": 316, "pull_request": { "url": "u" } },
                "comment": { "id": 7, "body": body, "user": { "login": "lassemand" } },
                "repository": { "full_name": REPO }
            }),
        )
    }

    fn request(&self) -> Request<Body> {
        let mut request = Request::post(self.path);
        for (name, value) in &self.headers {
            request = request.header(*name, value);
        }
        request
            .body(Body::from(self.body.clone()))
            .expect("request")
    }

    fn header_map(&self) -> HeaderMap {
        self.headers
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_bytes(name.as_bytes()).expect("name"),
                    HeaderValue::from_str(value).expect("value"),
                )
            })
            .collect()
    }
}

fn intake() -> Intake {
    Intake {
        github_webhook_secret: Some(SECRET.into()),
        watched_github_users: vec!["lassemand".into()],
        review_bot_login: Some("annette-review[bot]".into()),
        review_label: "review".into(),
    }
}

/// A running consumer and its own shutdown flag.
struct Consuming {
    task: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

fn consume(
    cluster: &Cluster,
    acceptor: Arc<dyn EventAcceptor>,
    stop: Arc<AtomicBool>,
) -> Consuming {
    let consumer = WebhookConsumer::new(
        &cluster.bootstrap_servers(),
        DEFAULT_TOPIC,
        intake(),
        acceptor,
        Arc::clone(&stop),
    )
    .expect("consumer");
    Consuming {
        task: tokio::spawn(consumer.run()),
        stop,
    }
}

impl Consuming {
    async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(PATIENCE, self.task)
            .await
            .expect("the consumer stops")
            .expect("the consumer does not panic");
    }

    /// Ends it as a crash does: nothing is finished, recorded or committed.
    async fn crash(self) {
        self.task.abort();
        let _ = self.task.await;
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The offset the group would go on from, `None` before the first commit.
async fn committed(cluster: &Cluster) -> Option<i64> {
    let brokers = cluster.bootstrap_servers();
    tokio::task::spawn_blocking(move || {
        let consumer: BaseConsumer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("group.id", CONSUMER_GROUP)
            .create()
            .expect("offset reader");
        let mut list = TopicPartitionList::new();
        list.add_partition(DEFAULT_TOPIC, 0);
        let offsets = consumer
            .committed_offsets(list, Duration::from_secs(10))
            .expect("committed offsets");
        match offsets.elements()[0].offset() {
            Offset::Offset(offset) => Some(offset),
            _ => None,
        }
    })
    .await
    .expect("offset reader")
}

async fn wait_committed(cluster: &Cluster, offset: i64) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let mut at = None;
    while tokio::time::Instant::now() < deadline {
        at = committed(cluster).await;
        if at == Some(offset) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("committed {at:?}, expected {offset}");
}

async fn wait_until(mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn send(router: &axum::Router, webhook: &Webhook) {
    let answer = router.clone().oneshot(webhook.request()).await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
}

/// Accepts everything and remembers it.
#[derive(Default)]
struct Recorder(Mutex<Vec<InboundEvent>>);

impl Recorder {
    fn events(&self) -> Vec<InboundEvent> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl EventAcceptor for Recorder {
    async fn accept(&self, event: InboundEvent) -> Accepted {
        self.0.lock().unwrap().push(event);
        Accepted::Done
    }
}

struct RecordingSink(Arc<Recorder>);

impl EventSink for RecordingSink {
    fn submit(&self, event: InboundEvent) {
        self.0 .0.lock().unwrap().push(event);
    }
}

// ── the relay ────────────────────────────────────────────────────────────────

async fn read_messages(cluster: &Cluster, n: usize) -> Vec<OwnedMessage> {
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", cluster.bootstrap_servers())
        .set("group.id", "test-reader")
        .set("auto.offset.reset", "earliest")
        .create()
        .expect("reader");
    consumer.subscribe(&[DEFAULT_TOPIC]).expect("subscribe");
    let mut out = Vec::new();
    while out.len() < n {
        let message = tokio::time::timeout(PATIENCE, consumer.recv())
            .await
            .expect("a message in time")
            .expect("readable");
        out.push(message.detach());
    }
    out
}

fn kafka_headers(message: &OwnedMessage) -> Vec<(String, String)> {
    message
        .headers()
        .expect("headers")
        .iter()
        .map(|h| {
            let value = String::from_utf8(h.value.expect("value").to_vec()).expect("text");
            (h.key.to_string(), value)
        })
        .collect()
}

#[tokio::test]
async fn a_request_becomes_one_message_with_its_bytes_and_headers() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));

    let mut github = Webhook::comment("hi", "gh-1");
    github.body = b"{ \"not\" : \"reformatted\",\n \xff\x00 }".to_vec();
    github.headers.push(("X-Unrelated", "dropped".into()));
    send(&router, &github).await;
    let linear = Webhook::linear("Todo", "unstarted", "li-1");
    send(&router, &linear).await;
    let mut anonymous = linear.clone();
    anonymous.headers.clear();
    send(&router, &anonymous).await;

    let messages = read_messages(&cluster, 3).await;
    assert_eq!(messages[0].payload(), Some(github.body.as_slice()));
    assert_eq!(messages[0].key(), Some(b"gh-1".as_slice()));
    let signature = github.headers[2].1.as_str();
    assert_eq!(
        kafka_headers(&messages[0]),
        [
            ("path", GITHUB_PATH),
            ("X-GitHub-Event", "issue_comment"),
            ("X-GitHub-Delivery", "gh-1"),
            ("X-Hub-Signature-256", signature),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
    );
    assert_eq!(messages[1].payload(), Some(linear.body.as_slice()));
    assert_eq!(messages[1].key(), Some(b"li-1".as_slice()));
    assert_eq!(
        kafka_headers(&messages[1]),
        [
            ("path", LINEAR_PATH),
            ("Linear-Delivery", "li-1"),
            ("Linear-Signature", "abc123"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
    );
    assert_eq!(messages[2].key(), None, "no delivery id, no key");
}

#[tokio::test]
async fn a_broker_that_does_not_answer_is_a_503() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(1));
    cluster.broker_down(1).expect("broker down");
    let answer = router
        .oneshot(Webhook::comment("hi", "gh-1").request())
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_body_up_to_two_mib_passes_end_to_end_and_a_larger_one_is_refused() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(20));
    let padded = |total: usize| {
        let empty = Webhook::comment("", "big").body.len();
        Webhook::comment(&"x".repeat(total - empty), "big")
    };

    let over = padded(MAX_BODY_BYTES + 1);
    assert_eq!(over.body.len(), MAX_BODY_BYTES + 1);
    let answer = router.clone().oneshot(over.request()).await.unwrap();
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let largest = padded(MAX_BODY_BYTES);
    send(&router, &largest).await;
    let recorder = Arc::new(Recorder::default());
    let consuming = consume(&cluster, recorder.clone(), Arc::default());
    wait_until(|| !recorder.events().is_empty()).await;
    let expected = intake()
        .events(Source::Github, &largest.header_map(), &largest.body)
        .expect("accepted");
    assert_eq!(recorder.events(), expected);
    wait_committed(&cluster, 1).await;
    consuming.stop().await;
}

// ── the same events as over HTTP ─────────────────────────────────────────────

fn every_kind() -> Vec<(Webhook, usize)> {
    let label = json!({
        "action": "labeled",
        "number": 316,
        "label": { "name": "review" },
        "sender": { "login": "lassemand" },
        "repository": { "full_name": REPO }
    });
    let suite = json!({
        "action": "completed",
        "check_suite": {
            "head_sha": "abc", "head_branch": "main", "pull_requests": [{ "number": 316 }]
        },
        "repository": { "full_name": REPO }
    });
    let mut forged = Webhook::comment("do it", "gh-5");
    forged.headers[2].1 = format!("sha256={}", "0".repeat(64));
    vec![
        (Webhook::comment("Please update from main", "gh-1"), 1),
        (Webhook::comment("/review", "gh-2"), 1),
        (Webhook::github("pull_request", "gh-3", label), 1),
        (Webhook::github("check_suite", "gh-4", suite), 2),
        (Webhook::linear("Todo", "unstarted", "li-1"), 2),
        (Webhook::linear("Done", "completed", "li-2"), 2),
        (forged, 0),
    ]
}

#[tokio::test]
async fn a_message_gives_the_same_events_as_the_request() {
    for (webhook, count) in every_kind() {
        let cluster = cluster();
        let by_http = Arc::new(Recorder::default());
        let http = conductor::http::router(conductor::http::AppState {
            sink: Arc::new(RecordingSink(by_http.clone())),
            intake: intake(),
            shutting_down: Arc::default(),
        });
        let status = http.oneshot(webhook.request()).await.unwrap().status();
        let refused = count == 0;
        assert_eq!(status == StatusCode::UNAUTHORIZED, refused);
        wait_until(|| by_http.events().len() == count).await;

        let by_kafka = Arc::new(Recorder::default());
        let router = relay_router(&cluster, Duration::from_secs(10));
        send(&router, &webhook).await;
        let consuming = consume(&cluster, by_kafka.clone(), Arc::default());
        wait_committed(&cluster, 1).await;
        consuming.stop().await;

        let sorted = |recorder: &Recorder| {
            let mut events: Vec<_> = recorder.events().iter().map(|e| format!("{e:?}")).collect();
            events.sort();
            events
        };
        assert_eq!(sorted(&by_kafka), sorted(&by_http));
    }
}

#[tokio::test]
async fn a_bad_message_is_skipped_and_the_next_one_handled() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut unreadable = Webhook::linear("Todo", "unstarted", "li-1");
    unreadable.body = b"not json".to_vec();
    send(&router, &unreadable).await;
    let mut forged = Webhook::comment("do it", "gh-1");
    forged.headers.pop();
    send(&router, &forged).await;
    send(&router, &Webhook::comment("do it", "gh-2")).await;

    let recorder = Arc::new(Recorder::default());
    let consuming = consume(&cluster, recorder.clone(), Arc::default());
    wait_committed(&cluster, 3).await;
    consuming.stop().await;
    assert_eq!(recorder.events().len(), 1);
}

#[tokio::test]
async fn the_consumer_outlives_kafka_being_down_at_start_and_later() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(30));
    cluster.broker_down(1).expect("broker down");
    let recorder = Arc::new(Recorder::default());
    let consuming = consume(&cluster, recorder.clone(), Arc::default());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!consuming.task.is_finished());

    cluster.broker_up(1).expect("broker up");
    send(&router, &Webhook::comment("one", "gh-1")).await;
    wait_until(|| recorder.events().len() == 1).await;

    cluster.broker_down(1).expect("broker down");
    tokio::time::sleep(Duration::from_secs(1)).await;
    cluster.broker_up(1).expect("broker up");
    send(&router, &Webhook::comment("two", "gh-2")).await;
    wait_until(|| recorder.events().len() >= 2).await;
    assert!(!consuming.task.is_finished());
    consuming.stop().await;
}

/// Panics on the first event.
#[derive(Default)]
struct PanicsOnce(AtomicUsize);

#[async_trait::async_trait]
impl EventAcceptor for PanicsOnce {
    async fn accept(&self, _: InboundEvent) -> Accepted {
        assert!(self.0.fetch_add(1, Ordering::SeqCst) > 0, "poisoned");
        Accepted::Done
    }
}

#[tokio::test]
async fn a_message_that_panics_does_not_hold_up_the_rest() {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    send(&router, &Webhook::comment("one", "gh-1")).await;
    send(&router, &Webhook::comment("two", "gh-2")).await;
    let acceptor = Arc::new(PanicsOnce::default());
    let consuming = consume(&cluster, acceptor.clone(), Arc::default());
    wait_committed(&cluster, 2).await;
    assert_eq!(acceptor.0.load(Ordering::SeqCst), 2);
    consuming.stop().await;
}

// ── with the dispatcher, the reviews and a database ──────────────────────────

/// Where a Linear write of [`World`] waits until it is let go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    Move,
    Comment,
}

/// Linear and GitHub with one issue in review, NEX-1, whose pull request
/// #316 has unfinished or passed checks.
struct World {
    issue: Mutex<ReviewIssue>,
    green: AtomicBool,
    checks_done_at: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    /// How many more reads of a pull request GitHub answers with 502.
    failing: AtomicUsize,
    told_on_github: Mutex<Vec<String>>,
    hold: Mutex<Option<Hold>>,
    held: AtomicUsize,
    go: Notify,
    moves: Mutex<Vec<String>>,
    comments: Mutex<Vec<String>>,
}

impl World {
    fn new() -> Arc<Self> {
        Arc::new(World {
            issue: Mutex::new(ReviewIssue {
                id: ISSUE_ID.into(),
                identifier: "NEX-1".into(),
                url: "https://linear.app/nexusboard/issue/NEX-1".into(),
                state_name: "In Review".into(),
                team_id: "team-1".into(),
                updated_at: None,
                trashed: false,
                attachment_urls: vec![format!("https://github.com/{REPO}/pull/316")],
                labels: vec![],
            }),
            green: AtomicBool::new(false),
            checks_done_at: Mutex::default(),
            failing: AtomicUsize::new(0),
            told_on_github: Mutex::default(),
            hold: Mutex::new(None),
            held: AtomicUsize::new(0),
            go: Notify::new(),
            moves: Mutex::default(),
            comments: Mutex::default(),
        })
    }

    fn hold(&self, at: Option<Hold>) {
        *self.hold.lock().unwrap() = at;
    }

    fn release(&self) {
        self.hold(None);
        self.go.notify_waiters();
    }

    async fn pass(&self, at: Hold) {
        let go = self.go.notified();
        if *self.hold.lock().unwrap() == Some(at) {
            self.held.fetch_add(1, Ordering::SeqCst);
            go.await;
        }
    }

    fn moves(&self) -> Vec<String> {
        self.moves.lock().unwrap().clone()
    }

    fn comments(&self) -> Vec<String> {
        self.comments.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ReviewLinear for World {
    async fn issue(&self, _: &str) -> Result<Option<ReviewIssue>, LinearApiError> {
        Ok(Some(self.issue.lock().unwrap().clone()))
    }
    async fn comment(&self, _: &str, body: &str) -> Result<(), LinearApiError> {
        self.pass(Hold::Comment).await;
        self.comments.lock().unwrap().push(body.into());
        Ok(())
    }
    async fn move_to_todo(&self, issue: &ReviewIssue) -> Result<(), LinearApiError> {
        self.move_to_state(issue, "Todo").await
    }
    async fn move_to_state(&self, _: &ReviewIssue, state: &str) -> Result<(), LinearApiError> {
        self.pass(Hold::Move).await;
        self.moves.lock().unwrap().push(state.into());
        self.issue.lock().unwrap().state_name = state.into();
        Ok(())
    }
}

#[async_trait::async_trait]
impl ReviewGithub for World {
    async fn pull_request(&self, _: &str, number: u64) -> Result<PullRequest, GithubApiError> {
        let fails = |left: usize| left.checked_sub(1);
        if self
            .failing
            .try_update(Ordering::SeqCst, Ordering::SeqCst, fails)
            .is_ok()
        {
            return Err(GithubApiError::Status(502));
        }
        Ok(PullRequest {
            repo: REPO.into(),
            number,
            url: format!("https://github.com/{REPO}/pull/{number}"),
            open: true,
            head_sha: "abc".into(),
            head_ref: "feature/NEX-1-thing".into(),
            head_repo: Some(REPO.into()),
            base_repo: Some(REPO.into()),
            body: String::new(),
            author: "nexus-mcp[bot]".into(),
            draft: false,
        })
    }
    async fn add_label(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn remove_label(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn react(&self, _: &str, _: u64, _: &str) -> Result<(), GithubApiError> {
        Ok(())
    }
    async fn comment(&self, _: &str, _: u64, body: &str) -> Result<(), GithubApiError> {
        self.told_on_github.lock().unwrap().push(body.into());
        Ok(())
    }
    async fn check_runs(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        let green = self.green.load(Ordering::SeqCst);
        Ok(vec![CheckRun {
            name: "build".into(),
            status: if green { "completed" } else { "in_progress" }.into(),
            conclusion: green.then(|| "success".into()),
            url: "https://github.com/run/1".into(),
            completed_at: *self.checks_done_at.lock().unwrap(),
        }])
    }
    async fn pull_request_review(
        &self,
        _: &str,
        _: u64,
        _: u64,
    ) -> Result<PostedReview, GithubApiError> {
        Err(GithubApiError::Status(404))
    }
}

/// A conductor whose polls never act, so only the webhooks do. No scheduler
/// runs: what is queued stays in the database, where the tests count it.
fn conductor(h: &mut Harness, world: &Arc<World>) -> Arc<Dispatcher> {
    h.shutting_down = Arc::default();
    h.config.review.linear_write_budget = PATIENCE;
    let (dispatcher, _sink, _rx) = Dispatcher::new_with_reviews(
        h.registry.clone(),
        h.config.clone(),
        Arc::new(conductor::dispatcher::PerPullRequestResolver),
        Arc::clone(&h.shutting_down),
        None,
        h.fake.clone(),
        Some(ReviewDeps {
            config: h.config.review.clone(),
            linear: world.clone(),
            github: world.clone(),
            reviewer_labels: None,
            threads: None,
            notices: None,
            architect: None,
            main_ci: None,
        }),
    );
    dispatcher
}

async fn queued(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM pending_events")
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn wait_queued(pool: &PgPool, n: i64) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while queued(pool).await != n {
        assert!(tokio::time::Instant::now() < deadline, "never {n} queued");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn the_same_message_twice_gives_one_event(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.hold(Some(Hold::Move));
    let dispatcher = conductor(&mut h, &world);

    for _ in 0..2 {
        send(&router, &Webhook::comment("do it", "gh-1")).await;
        send(&router, &Webhook::linear("In Review", "started", "li-1")).await;
    }
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_until(|| world.held.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        world.held.load(Ordering::SeqCst),
        1,
        "the second copy waits for the first"
    );
    world.release();
    wait_committed(&cluster, 4).await;
    consuming.stop().await;

    assert_eq!(queued(&pool).await, 1);
    assert_eq!(world.moves(), ["In Progress"]);
    assert_eq!(world.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn two_copies_handed_over_at_once_queue_one_event(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.green.store(true, Ordering::SeqCst);
    let dispatcher = conductor(&mut h, &world);
    let webhook = Webhook::linear("Todo", "unstarted", "li-1");
    let review = Webhook::comment("/review", "gh-1");
    let todo = intake()
        .events(Source::Linear, &webhook.header_map(), &webhook.body)
        .unwrap()
        .pop()
        .unwrap();
    let review = intake()
        .events(Source::Github, &review.header_map(), &review.body)
        .unwrap()
        .pop()
        .unwrap();
    let all = tokio::join!(
        dispatcher.accept(todo.clone()),
        dispatcher.accept(todo),
        dispatcher.accept(review.clone()),
        dispatcher.accept(review),
    );
    assert_eq!(
        all,
        (
            Accepted::Done,
            Accepted::Done,
            Accepted::Done,
            Accepted::Done
        )
    );
    assert_eq!(queued(&pool).await, 2, "one task and one review");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_database_error_is_retried_and_handled_once(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    let dispatcher = conductor(&mut h, &world);
    sqlx::query("ALTER TABLE seen_deliveries RENAME TO gone")
        .execute(&pool)
        .await
        .unwrap();
    send(&router, &Webhook::linear("In Review", "started", "li-1")).await;
    send(&router, &Webhook::comment("do it", "gh-1")).await;
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(matches!(committed(&cluster).await, None | Some(0)));
    assert!(world.moves().is_empty());

    sqlx::query("ALTER TABLE gone RENAME TO seen_deliveries")
        .execute(&pool)
        .await
        .unwrap();
    wait_committed(&cluster, 2).await;
    consuming.stop().await;
    assert_eq!(queued(&pool).await, 1);
    assert_eq!(world.moves(), ["In Progress"]);
    assert_eq!(world.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn data_the_database_refuses_does_not_block_the_webhooks_behind_it(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    let dispatcher = conductor(&mut h, &world);
    send(&router, &Webhook::comment("a NUL: \u{0}", "gh-1")).await;
    send(&router, &Webhook::comment("do it", "gh-2")).await;
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_committed(&cluster, 2).await;
    consuming.stop().await;
    assert_eq!(queued(&pool).await, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_event_cut_short_by_a_crash_is_completed_without_repeats(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();

    world.hold(Some(Hold::Move));
    let dispatcher = conductor(&mut h, &world);
    send(&router, &Webhook::linear("In Review", "started", "li-1")).await;
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_until(|| world.held.load(Ordering::SeqCst) == 1).await;
    consuming.crash().await;
    assert!(matches!(committed(&cluster).await, None | Some(0)));
    assert!(world.moves().is_empty());

    world.hold(Some(Hold::Comment));
    let dispatcher = conductor(&mut h, &world);
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_until(|| world.held.load(Ordering::SeqCst) == 2).await;
    assert_eq!(world.moves(), ["In Progress"]);
    consuming.crash().await;

    world.release();
    let dispatcher = conductor(&mut h, &world);
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_committed(&cluster, 1).await;
    consuming.stop().await;
    assert_eq!(world.moves(), ["In Progress"], "no second move");
    assert!(world.comments().len() <= 1, "no second comment");
    assert!(store::watch(&pool, ISSUE_ID).await.unwrap().is_some());
}

/// NEX-1 In Progress since a minute, its set owning #316's branch, and the
/// pull request's checks green since.
async fn ready_to_promote(h: &Harness, world: &World) {
    let set = GroupKey::Named("hooks".into());
    let mut txn = h.registry.begin().await.expect("begin");
    txn.session_for_dispatch(&set).await.expect("the set");
    txn.commit().await.expect("commit");
    sqlx::query("UPDATE session_groups SET branches = ARRAY['feature/NEX-1-thing']")
        .execute(&h.pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    world.issue.lock().unwrap().state_name = "In Progress".into();
    store::record_state_entered(
        &h.pool,
        ISSUE_ID,
        "In Progress",
        now - chrono::Duration::minutes(1),
    )
    .await
    .unwrap();
    *world.checks_done_at.lock().unwrap() = Some(now);
    world.green.store(true, Ordering::SeqCst);
}

fn suite(delivery: &str) -> Webhook {
    Webhook::github(
        "check_suite",
        delivery,
        json!({
            "action": "completed",
            "check_suite": {
                "head_sha": "abc",
                "head_branch": "feature/NEX-1-thing",
                "pull_requests": [{ "number": 316 }]
            },
            "repository": { "full_name": REPO }
        }),
    )
}

async fn recorded_action(pool: &PgPool) -> Option<String> {
    store::head_action(pool, REPO, 316, "abc").await.unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn a_promotion_cut_short_by_a_crash_is_made_by_the_next_process(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    ready_to_promote(&h, &world).await;

    world.hold(Some(Hold::Move));
    let dispatcher = conductor(&mut h, &world);
    send(&router, &suite("gh-1")).await;
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_until(|| world.held.load(Ordering::SeqCst) == 1).await;
    consuming.crash().await;
    assert!(world.moves().is_empty());
    assert_eq!(recorded_action(&pool).await.as_deref(), Some("promoting"));

    world.release();
    let dispatcher = conductor(&mut h, &world);
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    wait_committed(&cluster, 1).await;
    assert_eq!(world.moves(), ["In Review"]);
    assert_eq!(recorded_action(&pool).await.as_deref(), Some("promoted"));

    send(&router, &suite("gh-2")).await;
    wait_committed(&cluster, 2).await;
    consuming.stop().await;
    assert_eq!(world.moves(), ["In Review"], "promoted once");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_promotion_whose_move_was_made_before_the_crash_is_not_repeated(pool: PgPool) {
    for state in ["In Review", "In Progress"] {
        let mut h = Harness::new(pool.clone());
        let world = World::new();
        sqlx::query("TRUNCATE pr_checks_actions, issue_state_entered, session_groups CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        ready_to_promote(&h, &world).await;
        let now = chrono::Utc::now();
        store::claim_head(&pool, REPO, 316, "abc", "promoting", now)
            .await
            .unwrap();
        world.issue.lock().unwrap().state_name = state.into();
        store::record_state_entered(&pool, ISSUE_ID, state, now)
            .await
            .unwrap();

        let webhook = suite(state);
        let events = intake()
            .events(Source::Github, &webhook.header_map(), &webhook.body)
            .unwrap();
        let dispatcher = conductor(&mut h, &world);
        for event in events {
            assert_eq!(dispatcher.accept(event).await, Accepted::Done);
        }
        assert!(world.moves().is_empty(), "{state}");
        assert_eq!(recorded_action(&pool).await.as_deref(), Some("promoted"));
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_promotion_the_database_cannot_judge_is_retried_not_given_up(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    ready_to_promote(&h, &world).await;
    let dispatcher = conductor(&mut h, &world);
    let event = intake()
        .events(
            Source::Github,
            &suite("gh-1").header_map(),
            &suite("gh-1").body,
        )
        .unwrap()
        .remove(0);
    let rename = |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        let pool = pool.clone();
        async move { sqlx::query(&sql).execute(&pool).await.unwrap() }
    };
    rename("issue_state_entered", "gone").await;
    assert_eq!(dispatcher.accept(event.clone()).await, Accepted::Retry);
    assert_eq!(recorded_action(&pool).await, None);
    rename("gone", "issue_state_entered").await;
    assert_eq!(dispatcher.accept(event).await, Accepted::Done);
    assert_eq!(world.moves(), ["In Review"]);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_command_outlives_a_github_error_or_says_it_failed(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    let dispatcher = conductor(&mut h, &world);
    let command = |delivery| {
        let webhook = Webhook::comment("/review", delivery);
        intake()
            .events(Source::Github, &webhook.header_map(), &webhook.body)
            .unwrap()
            .remove(0)
    };
    let told = || world.told_on_github.lock().unwrap().clone();

    world.failing.store(3, Ordering::SeqCst);
    assert_eq!(dispatcher.accept(command("gh-1")).await, Accepted::Done);
    assert_eq!(queued(&pool).await, 0);
    assert_eq!(told().len(), 1);
    assert!(told()[0].contains("could not be started"), "{:?}", told());

    world.failing.store(1, Ordering::SeqCst);
    assert_eq!(dispatcher.accept(command("gh-2")).await, Accepted::Done);
    assert_eq!(queued(&pool).await, 1);
    assert_eq!(told().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn leaving_review_cancels_a_run_queued_just_after(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.green.store(true, Ordering::SeqCst);
    let dispatcher = conductor(&mut h, &world);
    let event = |state: &str| {
        let webhook = Webhook::linear(state, "started", state);
        intake()
            .events(Source::Linear, &webhook.header_map(), &webhook.body)
            .unwrap()
            .remove(0)
    };
    let entered = event("In Review");
    let left = event("In Progress");
    assert_eq!(dispatcher.accept(entered).await, Accepted::Done);
    assert_eq!(dispatcher.accept(left).await, Accepted::Done);
    let run = store::run(&pool, ISSUE_ID).await.unwrap().expect("a run");
    assert!(
        run.cancelled_at.is_some(),
        "queued after the issue had left"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_review_queued_just_before_a_crash_is_not_queued_again(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.green.store(true, Ordering::SeqCst);
    let webhook = Webhook::linear("In Review", "started", "li-1");
    let entered = intake()
        .events(Source::Linear, &webhook.header_map(), &webhook.body)
        .unwrap()
        .remove(0);
    let forget = || sqlx::query("DELETE FROM seen_deliveries").execute(&pool);

    let first = conductor(&mut h, &world);
    assert_eq!(first.accept(entered.clone()).await, Accepted::Done);
    assert_eq!(queued(&pool).await, 1);

    forget().await.unwrap();
    let second = conductor(&mut h, &world);
    assert_eq!(second.accept(entered.clone()).await, Accepted::Done);
    assert_eq!(queued(&pool).await, 1, "its review is still to run");

    store::delete_run(&pool, ISSUE_ID).await.unwrap();
    sqlx::query("DELETE FROM pending_events")
        .execute(&pool)
        .await
        .unwrap();
    forget().await.unwrap();
    assert_eq!(second.accept(entered).await, Accepted::Done);
    assert_eq!(queued(&pool).await, 0, "its review is over");
    assert!(world.comments().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_late_webhook_changes_nothing_a_newer_one_did(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.green.store(true, Ordering::SeqCst);
    let dispatcher = conductor(&mut h, &world);
    let events: Vec<InboundEvent> = ["In Progress", "In Review"]
        .iter()
        .map(|state| {
            let webhook = Webhook::linear(state, "started", state);
            intake()
                .events(Source::Linear, &webhook.header_map(), &webhook.body)
                .unwrap()
                .remove(0)
        })
        .collect();
    assert_eq!(dispatcher.accept(events[1].clone()).await, Accepted::Done);
    assert_eq!(dispatcher.accept(events[0].clone()).await, Accepted::Done);

    let run = store::run(&pool, ISSUE_ID).await.unwrap().expect("a run");
    assert_eq!(run.cancelled_at, None, "the review of the later entry runs");
    let (state, _) = store::state_entered(&pool, ISSUE_ID)
        .await
        .unwrap()
        .expect("recorded");
    assert_eq!(state, "In Review");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_slow_review_event_holds_back_the_offsets_but_not_a_later_todo(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    world.hold(Some(Hold::Move));
    let dispatcher = conductor(&mut h, &world);
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));

    send(&router, &Webhook::comment("first", "gh-1")).await;
    send(&router, &Webhook::linear("In Review", "started", "li-1")).await;
    send(&router, &Webhook::linear("Todo", "unstarted", "li-2")).await;
    wait_queued(&pool, 2).await;
    assert!(h.group(&GroupKey::Named("hooks".into())).await.is_some());
    wait_committed(&cluster, 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(committed(&cluster).await, Some(1));

    world.release();
    wait_committed(&cluster, 3).await;
    consuming.stop().await;
}

#[sqlx::test(migrations = "./migrations")]
async fn a_shutdown_reads_nothing_more_and_leaves_unfinished_work_to_the_next(pool: PgPool) {
    let cluster = cluster();
    let router = relay_router(&cluster, Duration::from_secs(10));
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    let dispatcher = conductor(&mut h, &world);
    let consuming = consume(&cluster, dispatcher, Arc::clone(&h.shutting_down));
    send(&router, &Webhook::comment("before", "gh-1")).await;
    wait_committed(&cluster, 1).await;

    sqlx::query("ALTER TABLE ci_watch RENAME TO gone")
        .execute(&pool)
        .await
        .unwrap();
    send(&router, &Webhook::linear("In Review", "started", "li-1")).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    consuming.stop.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    send(&router, &Webhook::comment("during", "gh-2")).await;
    consuming.stop().await;
    sqlx::query("ALTER TABLE gone RENAME TO ci_watch")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(committed(&cluster).await, Some(1));
    assert_eq!(queued(&pool).await, 1, "nothing read after the flag");
    assert!(world.moves().is_empty());

    let next = conductor(&mut h, &world);
    let consuming = consume(&cluster, next, Arc::clone(&h.shutting_down));
    wait_committed(&cluster, 3).await;
    consuming.stop().await;
    assert_eq!(queued(&pool).await, 2);
    assert_eq!(world.moves(), ["In Progress"]);
    assert_eq!(world.comments().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_ci_result_during_a_shutdown_is_deferred_and_not_recorded(pool: PgPool) {
    let mut h = Harness::new(pool.clone());
    let world = World::new();
    let dispatcher = conductor(&mut h, &world);
    h.shutting_down.store(true, Ordering::SeqCst);
    let delivery_id = || Some("d".to_string());
    for event in [
        InboundEvent::GithubChecksCompleted {
            repo: REPO.into(),
            head_sha: "abc".into(),
            pr_numbers: vec![316],
            delivery_id: delivery_id(),
        },
        InboundEvent::GithubPrReady {
            repo: REPO.into(),
            pr_number: 316,
            head_sha: "abc".into(),
            delivery_id: delivery_id(),
        },
    ] {
        assert_eq!(dispatcher.accept(event).await, Accepted::Deferred);
    }
    let webhook = Webhook::linear("In Review", "started", "li-1");
    let entered = intake()
        .events(Source::Linear, &webhook.header_map(), &webhook.body)
        .unwrap()
        .remove(0);
    assert_eq!(dispatcher.accept(entered).await, Accepted::Deferred);
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM seen_deliveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    assert!(world.moves().is_empty() && world.comments().is_empty());
}
