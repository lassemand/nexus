//! nordic-live: the connection rules against a local WebSocket server, and the
//! poll's "already ingested" check against a real (signal-migrated) Postgres.
//! The database test is skipped unless `TEST_DATABASE_URL` is set.

mod common;

use chronicle_lib::nordic::live::{
    describe_metrics, handle_message, Companies, ConnEvent, Disposition, Listener, Received,
    Registered, SeenSet, SignalDb,
};
use chronicle_lib::nordic::live_catchup::run_coordinator;
use chrono::Utc;
use common::TestDb;
use futures_util::{SinkExt, StreamExt};
use metrics_exporter_prometheus::PrometheusBuilder;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const GOMSPACE: &str = include_str!("fixtures/mfn_ws_gomspace_report.json");

/// What the test server does on its n-th connection.
#[derive(Clone)]
enum Script {
    /// Send `text`, then close with `code`.
    SendThenClose { text: &'static str, code: u16 },
    /// Send `text`, then keep the connection open until the client leaves.
    SendThenHold { text: &'static str },
    /// Accept and say nothing.
    Silent,
    /// Ping every 50 ms for `for_ms`, then send `text` and hold.
    Pings { for_ms: u64, text: &'static str },
    /// Keep the socket open without ever reading it, so no ping is answered.
    Deaf,
    /// Send a numbered text every 20 ms and report when each ping arrives.
    Record {
        pings: mpsc::UnboundedSender<Duration>,
        texts: usize,
    },
}

async fn serve(scripts: Vec<Script>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((stream, _)) = listener.accept().await {
            let script = scripts.get(n).cloned().unwrap_or(Script::Silent);
            n += 1;
            tokio::spawn(async move {
                let accepting = tokio::time::Instant::now();
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                match script {
                    Script::SendThenClose { text, code } => {
                        ws.send(Message::Text(text.into())).await.unwrap();
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: "test".into(),
                        };
                        ws.send(Message::Close(Some(frame))).await.unwrap();
                        while ws.next().await.is_some() {}
                    }
                    Script::SendThenHold { text } => {
                        ws.send(Message::Text(text.into())).await.unwrap();
                        while ws.next().await.is_some() {}
                    }
                    Script::Silent => while ws.next().await.is_some() {},
                    Script::Deaf => std::future::pending::<()>().await,
                    Script::Record { pings, texts } => {
                        let mut every = tokio::time::interval(Duration::from_millis(20));
                        let mut sent = 0;
                        loop {
                            tokio::select! {
                                _ = every.tick(), if sent < texts => {
                                    ws.send(Message::Text(sent.to_string())).await.unwrap();
                                    sent += 1;
                                }
                                frame = ws.next() => match frame {
                                    Some(Ok(Message::Ping(_))) => {
                                        let _ = pings.send(accepting.elapsed());
                                    }
                                    Some(Ok(_)) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                    Script::Pings { for_ms, text } => {
                        let end = tokio::time::Instant::now() + Duration::from_millis(for_ms);
                        while tokio::time::Instant::now() < end {
                            ws.send(Message::Ping(vec![1])).await.unwrap();
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        ws.send(Message::Text(text.into())).await.unwrap();
                        while ws.next().await.is_some() {}
                    }
                }
            });
        }
    });
    format!("ws://{addr}")
}

struct Run {
    messages: mpsc::Receiver<Received>,
    events: mpsc::UnboundedReceiver<ConnEvent>,
    handle: tokio::task::JoinHandle<()>,
}

fn start(url: String, dead_after: Duration) -> Run {
    start_with(url, dead_after, Duration::from_secs(30))
}

fn start_with(url: String, dead_after: Duration, ping_interval: Duration) -> Run {
    let (tx, messages) = mpsc::channel(16);
    let (etx, events) = mpsc::unbounded_channel();
    let mut listener = Listener::new(url, "nordic-live-test");
    listener.dead_after = dead_after;
    listener.ping_interval = ping_interval;
    listener.events = Some(etx);
    let handle = tokio::spawn(async move { listener.run(tx).await });
    Run {
        messages,
        events,
        handle,
    }
}

async fn next_event(r: &mut Run) -> ConnEvent {
    tokio::time::timeout(Duration::from_secs(5), r.events.recv())
        .await
        .expect("timed out waiting for a connection event")
        .unwrap()
}

async fn next_text(r: &mut Run) -> String {
    tokio::time::timeout(Duration::from_secs(5), r.messages.recv())
        .await
        .expect("timed out waiting for a message")
        .unwrap()
        .text
}

#[tokio::test]
async fn code_3000_reconnects_at_once_and_other_closes_back_off() {
    let url = serve(vec![
        Script::SendThenClose {
            text: "A",
            code: 3000,
        },
        Script::SendThenClose {
            text: "B",
            code: 1011,
        },
        Script::SendThenHold { text: "C" },
    ])
    .await;
    let mut run = start(url, Duration::from_secs(60));

    assert_eq!(next_text(&mut run).await, "A");
    assert_eq!(next_text(&mut run).await, "B");
    assert_eq!(next_text(&mut run).await, "C");

    let mut events = vec![];
    while events.len() < 5 {
        match next_event(&mut run).await {
            ConnEvent::Uncovered(gap) => assert!(gap < Duration::from_secs(1), "{gap:?}"),
            event => events.push(event),
        }
    }
    assert_eq!(events[0], ConnEvent::Connected);
    assert_eq!(events[1], ConnEvent::FastReconnect); // 3000: no delay at all
    assert_eq!(events[2], ConnEvent::Connected);
    match &events[3] {
        ConnEvent::Backoff { reason, delay } => {
            assert!(
                *delay >= Duration::from_millis(10) && *delay < Duration::from_millis(20),
                "{delay:?}"
            );
            assert!(reason.contains("closed by server"), "{reason}");
        }
        other => panic!("expected a backoff after 1011, got {other:?}"),
    }
    assert_eq!(events[4], ConnEvent::Connected);
    run.handle.abort();
}

#[tokio::test]
async fn a_silent_connection_is_dropped_and_reconnected() {
    let url = serve(vec![Script::Silent, Script::SendThenHold { text: "alive" }]).await;
    let mut run = start(url, Duration::from_millis(200));
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_event(&mut run).await, ConnEvent::Dead);
    assert!(matches!(
        next_event(&mut run).await,
        ConnEvent::Backoff { .. }
    ));
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_text(&mut run).await, "alive");
    run.handle.abort();
}

#[tokio::test]
async fn pings_keep_a_quiet_connection_alive() {
    // 700 ms of pings only, with a 300 ms silence limit: never dead.
    let url = serve(vec![Script::Pings {
        for_ms: 700,
        text: "late",
    }])
    .await;
    let mut run = start(url, Duration::from_millis(300));
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_text(&mut run).await, "late");
    while let Ok(e) = run.events.try_recv() {
        assert_ne!(e, ConnEvent::Dead);
    }
    run.handle.abort();
}

const PING: Duration = Duration::from_millis(50);

#[tokio::test]
async fn pings_go_out_at_the_interval_without_disturbing_messages() {
    let (pings, mut arrived) = mpsc::unbounded_channel();
    let url = serve(vec![Script::Record { pings, texts: 30 }]).await;
    let mut run = start_with(url, Duration::from_secs(60), PING);

    for n in 0..30 {
        assert_eq!(next_text(&mut run).await, n.to_string());
    }
    let mut times = vec![];
    while times.len() < 6 {
        let at = tokio::time::timeout(Duration::from_secs(5), arrived.recv())
            .await
            .expect("timed out waiting for a ping");
        times.push(at.unwrap());
    }
    assert!(times[0] >= PING, "{times:?}");
    assert!(times[5] - times[0] >= PING * 4, "{times:?}");
    assert!(times[5] - times[0] < PING * 15, "{times:?}");
    run.handle.abort();
}

#[tokio::test]
async fn an_unanswered_ping_drops_the_connection() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let url = serve(vec![Script::Deaf, Script::SendThenHold { text: "back" }]).await;
    let mut run = start_with(url, Duration::from_secs(60), PING);

    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    let connected = tokio::time::Instant::now();
    match next_event(&mut run).await {
        ConnEvent::Backoff { reason, .. } => assert_eq!(reason, "no pong"),
        other => panic!("expected a pong timeout, got {other:?}"),
    }
    assert!(connected.elapsed() >= PING * 2, "{:?}", connected.elapsed());
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_text(&mut run).await, "back");

    let metrics = handle.render();
    assert!(
        metrics.contains("nordic_live_pong_timeouts_total 1\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("nordic_live_reconnects_total{reason=\"timeout\"} 1\n"),
        "{metrics}"
    );
    run.handle.abort();
}

#[tokio::test]
async fn answered_pings_keep_a_silent_connection_open() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let url = serve(vec![Script::Silent]).await;
    let mut run = start_with(url, Duration::from_secs(60), PING);

    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    tokio::time::sleep(PING * 12).await;
    assert!(run.events.try_recv().is_err());

    let metrics = handle.render();
    assert!(
        metrics.contains("nordic_live_pong_timeouts_total 0\n"),
        "{metrics}"
    );
    assert!(
        !metrics.contains("nordic_live_pings_sent_total 0\n"),
        "{metrics}"
    );
    assert!(
        !metrics.contains("nordic_live_pong_seconds_count 0\n"),
        "{metrics}"
    );
    run.handle.abort();
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// A server like MFN's: every open connection gets every published text, and
/// each connection ends without a close frame at its age limit. The n-th
/// connection also sends `new-n` when it opens and `old-n` when the next one
/// opens, on that connection only.
struct Feed {
    url: String,
    publish: broadcast::Sender<String>,
    /// While set, a connecting client is dropped before the upgrade.
    refuse: Arc<AtomicBool>,
    /// Most connections open at the same time.
    most_open: Arc<AtomicUsize>,
    /// The connections the client ended with a close frame.
    closed_by_client: Arc<Mutex<Vec<usize>>>,
}

async fn feed(age_limit: impl Fn(usize) -> Option<Duration> + Send + 'static) -> Feed {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (publish, _) = broadcast::channel(1024);
    let feed = Feed {
        url,
        publish: publish.clone(),
        refuse: Arc::default(),
        most_open: Arc::default(),
        closed_by_client: Arc::default(),
    };
    let refuse = feed.refuse.clone();
    let most_open = feed.most_open.clone();
    let closed = feed.closed_by_client.clone();
    tokio::spawn(async move {
        let open = Arc::new(AtomicUsize::new(0));
        let (opened, _) = watch::channel(0);
        let mut n = 0;
        while let Ok((stream, _)) = listener.accept().await {
            if refuse.load(Ordering::SeqCst) {
                continue;
            }
            let limit = age_limit(n).unwrap_or(ms(60_000));
            let mut texts = publish.subscribe();
            let mut newest = opened.subscribe();
            let (opened, closed, open, most_open) = (
                opened.clone(),
                closed.clone(),
                open.clone(),
                most_open.clone(),
            );
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                most_open.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let cut = tokio::time::sleep(limit);
                tokio::pin!(cut);
                ws.send(Message::Text(format!("new-{n}"))).await.unwrap();
                opened.send_replace(n);
                let mut said_old = false;
                loop {
                    let text = tokio::select! {
                        _ = &mut cut => break,
                        text = texts.recv() => text.unwrap(),
                        _ = newest.wait_for(|newest| *newest > n), if !said_old => {
                            said_old = true;
                            format!("old-{n}")
                        }
                        frame = ws.next() => match frame {
                            Some(Ok(Message::Close(_))) => {
                                closed.lock().unwrap().push(n);
                                break;
                            }
                            Some(Ok(_)) => continue,
                            _ => break,
                        }
                    };
                    if ws.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                open.fetch_sub(1, Ordering::SeqCst);
            });
            n += 1;
        }
    });
    feed
}

fn start_rotating(url: &str, rotate_after: Duration, overlap: Duration, capacity: usize) -> Run {
    let (tx, messages) = mpsc::channel(capacity);
    let (etx, events) = mpsc::unbounded_channel();
    let mut listener = Listener::new(url, "nordic-live-test");
    listener.rotate_after = rotate_after;
    listener.rotate_overlap = overlap;
    listener.events = Some(etx);
    let handle = tokio::spawn(async move { listener.run(tx).await });
    Run {
        messages,
        events,
        handle,
    }
}

/// Publishes a numbered text every 10 ms over at least three rotations and
/// checks that there was no gap and that every text arrived.
async fn rotates_without_a_gap(feed: &Feed, rotate_after: Duration, overlap: Duration) {
    let mut run = start_rotating(&feed.url, rotate_after, overlap, 4096);
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    let mut published = vec![];
    let mut rotations = 0;
    while rotations < 4 {
        let text = published.len().to_string();
        feed.publish.send(text.clone()).unwrap();
        published.push(text);
        tokio::time::sleep(ms(10)).await;
        while let Ok(event) = run.events.try_recv() {
            assert_eq!(event, ConnEvent::Rotated);
            published.push(format!("new-{rotations}"));
            published.push(format!("old-{rotations}"));
            rotations += 1;
        }
        assert!(published.len() < 1000, "only {rotations} rotations");
    }
    let mut missing: std::collections::HashSet<_> = published.into_iter().collect();
    while !missing.is_empty() {
        let text = tokio::time::timeout(ms(2000), run.messages.recv()).await;
        let Ok(Some(received)) = text else {
            panic!("never arrived: {missing:?}");
        };
        missing.remove(&received.text);
    }
    run.handle.abort();
}

#[tokio::test]
async fn a_rotation_before_the_cut_leaves_no_gap() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let feed = feed(|_| Some(ms(600))).await;
    rotates_without_a_gap(&feed, ms(300), ms(100)).await;

    assert!(feed
        .closed_by_client
        .lock()
        .unwrap()
        .starts_with(&[0, 1, 2]));
    let metrics = handle.render();
    for line in [
        "nordic_live_rotations_total{outcome=\"open_failed\"} 0\n",
        "nordic_live_reconnects_total{reason=\"error\"} 0\n",
        "nordic_live_uncovered_seconds_total 0\n",
    ] {
        assert!(metrics.contains(line), "{line}{metrics}");
    }
    for line in [
        "nordic_live_rotations_total{outcome=\"handed_over\"} 0\n",
        "nordic_live_reconnects_total{reason=\"rotated\"} 0\n",
    ] {
        assert!(!metrics.contains(line), "{line}{metrics}");
    }
}

#[tokio::test]
async fn an_overlap_ended_by_the_cut_leaves_no_gap_and_no_third_connection() {
    let feed = feed(|_| Some(ms(600))).await;
    rotates_without_a_gap(&feed, ms(200), ms(5000)).await;
    assert_eq!(feed.most_open.load(Ordering::SeqCst), 2);
    assert!(feed.closed_by_client.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_item_on_both_connections_is_published_once() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let feed = feed(|_| None).await;
    let mut run = start_rotating(&feed.url, ms(200), ms(5000), 16);
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_event(&mut run).await, ConnEvent::Rotated);
    feed.publish.send(GOMSPACE.to_string()).unwrap();

    let companies = Companies::new(vec![Registered {
        ticker: "GOMX".into(),
        exchange_mic: "FNSE".into(),
        mfn_slug: "gomspace-group".into(),
        name: None,
    }]);
    let mut seen = SeenSet::new(10);
    let mut published = 0;
    let mut copies = 0;
    while copies < 2 {
        let text = next_text(&mut run).await;
        if text != GOMSPACE {
            continue;
        }
        copies += 1;
        let (_, out) = handle_message(&text, Utc::now(), &companies, &mut seen, None).await;
        published += out.len();
    }
    assert_eq!(published, 1);
    let metrics = handle.render();
    for line in [
        "nordic_live_duplicate_items_total{path=\"socket\"} 1\n",
        "nordic_live_duplicate_items_total{path=\"catch_up\"} 0\n",
    ] {
        assert!(metrics.contains(line), "{line}{metrics}");
    }
    run.handle.abort();
}

#[tokio::test]
async fn a_failed_rotation_keeps_the_old_connection_until_it_is_cut() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let feed = feed(|n| (n == 0).then_some(ms(600))).await;
    let mut run = start_rotating(&feed.url, ms(200), ms(100), 16);
    let (to_coordinator, coordinator_events) = mpsc::unbounded_channel();
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let coordinator = tokio::spawn(run_coordinator(coordinator_events, move || {
        counted.fetch_add(1, Ordering::SeqCst);
        std::future::ready(())
    }));

    let first = next_event(&mut run).await;
    assert_eq!(first, ConnEvent::Connected);
    to_coordinator.send(first).unwrap();
    let connected = tokio::time::Instant::now();
    feed.refuse.store(true, Ordering::SeqCst);
    let lost = next_event(&mut run).await;
    assert!(matches!(lost, ConnEvent::Backoff { .. }), "{lost:?}");
    assert!(connected.elapsed() >= ms(500), "{:?}", connected.elapsed());
    to_coordinator.send(lost).unwrap();
    tokio::time::sleep(ms(50)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    feed.refuse.store(false, Ordering::SeqCst);

    loop {
        let event = next_event(&mut run).await;
        to_coordinator.send(event.clone()).unwrap();
        match event {
            ConnEvent::Backoff { .. } => {}
            ConnEvent::Connected => break,
            other => panic!("{other:?}"),
        }
    }
    let ConnEvent::Uncovered(gap) = next_event(&mut run).await else {
        panic!("expected the length of the gap");
    };
    assert!(gap >= ms(50) && gap < ms(3000), "{gap:?}");
    drop(to_coordinator);
    coordinator.await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    let metrics = handle.render();
    for line in [
        "nordic_live_rotations_total{outcome=\"open_failed\"} 0\n",
        "nordic_live_uncovered_seconds_total 0\n",
    ] {
        assert!(!metrics.contains(line), "{line}{metrics}");
    }
    run.handle.abort();
}

#[tokio::test]
async fn the_old_connection_is_kept_when_the_new_one_is_lost() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    describe_metrics();
    let feed = feed(|n| (n == 1).then_some(ms(30))).await;
    let mut run = start_rotating(&feed.url, ms(300), ms(100), 16);
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    assert_eq!(next_event(&mut run).await, ConnEvent::Rotated);
    assert!(feed.closed_by_client.lock().unwrap().is_empty());
    assert_eq!(next_event(&mut run).await, ConnEvent::Rotated);
    tokio::time::sleep(ms(200)).await;
    assert_eq!(*feed.closed_by_client.lock().unwrap(), [0]);

    let metrics = handle.render();
    for line in [
        "nordic_live_reconnects_total{reason=\"error\"} 1\n",
        "nordic_live_reconnects_total{reason=\"rotated\"} 1\n",
        "nordic_live_uncovered_seconds_total 0\n",
        "nordic_live_connected 1\n",
    ] {
        assert!(metrics.contains(line), "{line}{metrics}");
    }
    run.handle.abort();
}

#[tokio::test]
async fn new_connections_closed_with_3000_in_the_overlap_back_off() {
    let mut scripts = vec![Script::Silent];
    scripts.resize(
        200,
        Script::SendThenClose {
            text: "bye",
            code: 3000,
        },
    );
    let url = serve(scripts).await;
    let mut run = start_rotating(&url, ms(100), ms(5000), 1024);
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    tokio::time::sleep(ms(500)).await;
    let mut attempts = 0;
    while let Ok(event) = run.events.try_recv() {
        assert_eq!(event, ConnEvent::Rotated);
        attempts += 1;
    }
    assert!((2..10).contains(&attempts), "{attempts} attempts");
    run.handle.abort();
}

#[tokio::test]
async fn a_message_waiting_for_room_survives_the_end_of_the_overlap() {
    let feed = feed(|_| None).await;
    let mut run = start_rotating(&feed.url, ms(200), ms(50), 1);
    assert_eq!(next_event(&mut run).await, ConnEvent::Connected);
    feed.publish.send("waiting".to_string()).unwrap();
    assert_eq!(next_event(&mut run).await, ConnEvent::Rotated);
    tokio::time::sleep(ms(150)).await;
    let mut texts = vec![];
    while texts.len() < 4 {
        texts.push(next_text(&mut run).await);
    }
    texts.sort();
    assert_eq!(texts, ["new-0", "new-1", "old-0", "waiting"]);
    run.handle.abort();
}

#[derive(Clone, Default)]
struct LogLines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogLines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn cuts_at_the_same_early_age_are_logged_once() {
    let lines = LogLines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let feed = feed(|_| Some(ms(50))).await;
    let mut run = start_rotating(&feed.url, ms(400), ms(100), 64);
    let mut cuts = 0;
    while cuts < 6 {
        if matches!(next_event(&mut run).await, ConnEvent::Backoff { .. }) {
            cuts += 1;
        }
    }
    run.handle.abort();
    let log = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let early: Vec<_> = log
        .lines()
        .filter(|l| l.contains("MFN_ROTATE_AFTER"))
        .collect();
    assert_eq!(early.len(), 1, "{log}");
    assert!(
        early[0].contains("WARN") && early[0].contains("age="),
        "{log}"
    );
}

#[tokio::test]
async fn connect_failures_back_off_and_dropping_the_receiver_stops_the_listener() {
    // Nothing listens on this port.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let mut run = start(format!("ws://127.0.0.1:{port}"), Duration::from_secs(60));
    match next_event(&mut run).await {
        ConnEvent::Backoff { reason, delay } => {
            assert!(reason.contains("connect failed"), "{reason}");
            assert!(
                delay >= Duration::from_millis(10) && delay < Duration::from_millis(20),
                "{delay:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    match next_event(&mut run).await {
        ConnEvent::Backoff { delay, .. } => assert!(
            delay >= Duration::from_millis(20) && delay < Duration::from_millis(40),
            "{delay:?}"
        ),
        other => panic!("{other:?}"),
    }
    drop(run.messages);
    // The listener notices at its next attempt and ends by itself.
    tokio::time::timeout(Duration::from_secs(5), run.handle)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_listener_hands_over_messages_that_process_end_to_end() {
    let url = serve(vec![Script::SendThenHold { text: GOMSPACE }]).await;
    let mut run = start(url, Duration::from_secs(60));
    let msg = tokio::time::timeout(Duration::from_secs(5), run.messages.recv())
        .await
        .unwrap()
        .unwrap();
    let companies = Companies::new(vec![Registered {
        ticker: "GOMX".into(),
        exchange_mic: "FNSE".into(),
        mfn_slug: "gomspace-group".into(),
        name: None,
    }]);
    let (counters, out) = handle_message(
        &msg.text,
        msg.received_at,
        &companies,
        &mut SeenSet::new(10),
        None,
    )
    .await;
    assert_eq!((counters.seen, counters.relevant), (1, 1));
    assert!(matches!(&out[0], Disposition::New(i) if i.event() == "report_released"));
    run.handle.abort();
}

#[tokio::test]
async fn an_item_the_poll_already_stored_is_not_logged_as_new() {
    let Some(db) = TestDb::create_empty().await else {
        return;
    };
    // The poll's table is signal's special_events; companies has mfn_slug there too.
    sqlx::migrate!("../signal/migrations")
        .run(&db.pool)
        .await
        .unwrap();
    let doc: serde_json::Value = serde_json::from_str(GOMSPACE).unwrap();
    let news_id = doc["items"][0]["news_id"].as_str().unwrap().to_string();
    let companies = Companies::new(vec![Registered {
        ticker: "GOMX".into(),
        exchange_mic: "FNSE".into(),
        mfn_slug: "gomspace-group".into(),
        name: None,
    }]);
    let check = SignalDb(db.pool.clone());

    // Not stored yet: new.
    let (_, out) = handle_message(
        GOMSPACE,
        Utc::now(),
        &companies,
        &mut SeenSet::new(10),
        Some(&check),
    )
    .await;
    assert!(matches!(out.as_slice(), [Disposition::New(i)] if i.event() == "report_released"));

    // The poll stores it (as signal does: source = 'mfn', source_id = the MFN news id).
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source, source_id) \
         VALUES ('GOMX','FNSE','quarterly_report','2026-08-26T06:00:00Z','occurred','mfn',$1)",
    )
    .bind(&news_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, out) = handle_message(
        GOMSPACE,
        Utc::now(),
        &companies,
        &mut SeenSet::new(10),
        Some(&check),
    )
    .await;
    assert!(
        matches!(out.as_slice(), [Disposition::AlreadyIngested(id)] if id.to_string() == news_id),
        "{out:?}"
    );

    // A failing lookup (database gone) still logs the item.
    db.pool.close().await;
    let (_, out) = handle_message(
        GOMSPACE,
        Utc::now(),
        &companies,
        &mut SeenSet::new(10),
        Some(&check),
    )
    .await;
    assert!(matches!(out.as_slice(), [Disposition::New(_)]), "{out:?}");
    db.drop_db().await;
}
