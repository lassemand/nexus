//! Kernel code retention: the migration's constraints and trigger, and the
//! sweep that clears code 30 days after a kernel is finished.

use std::sync::Arc;
use std::time::Duration;

use analyst::{retention, Store, SystemClock, KERNEL_CODE_RETENTION};
use chrono::{DateTime, Duration as Span, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 3, 1, 12, 0, 0)
        .single()
        .expect("valid instant")
}

fn days(n: i64) -> Span {
    Span::days(n)
}

struct Fixture {
    pool: PgPool,
    store: Store,
    next: i64,
}

impl Fixture {
    fn new(pool: PgPool) -> Fixture {
        Fixture {
            store: Store::new(pool.clone()),
            pool,
            next: 0,
        }
    }

    async fn target(&mut self) -> i64 {
        self.next += 1;
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO report_targets (ticker, exchange_mic, report_kind, expected_date,
                 expected_time_known, expected_at, signal_event_id, status, prep_due_at, created_at, updated_at)
             VALUES ($1, 'XSTO', 'interim', '2027-04-01', true, '2027-04-01T07:00:00Z', $2, 'waiting', now(), now(), now())
             RETURNING id",
        )
        .bind(format!("T{}", self.next))
        .bind(self.next)
        .fetch_one(&self.pool)
        .await
        .expect("target");
        id
    }

    async fn kernel(&mut self, status: &str, closed_at: Option<DateTime<Utc>>) -> (i64, i64) {
        let target = self.target().await;
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO kernels (target_id, version, source, wasm, sha256, metadata, status, created_at, closed_at)
             VALUES ($1, 1, 'fn find() {}', '\\x0061736d'::bytea, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(target)
        .bind(format!("sha-{target}"))
        .bind(json!({
            "kernel": {"decision_rule": "the rule", "metrics": [{"key": "a"}]},
            "tests": {"kernel.rs": "#[test] fn t() {}"},
            "fixtures": [{"news_id": "n1", "lang": "en", "foreign": false}]
        }))
        .bind(status)
        .bind(now() - days(90))
        .bind(closed_at)
        .fetch_one(&self.pool)
        .await
        .expect("kernel");
        (target, id)
    }

    async fn run(
        &self,
        target: i64,
        kernel: Option<i64>,
        finished_at: DateTime<Utc>,
        transcript: bool,
    ) -> i64 {
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO prep_runs (target_id, started_at, attempt, prepared_for_at, outcome, finished_at,
                 kernel_id, image, cpu_seconds, memory_peak_bytes, turns, checks)
             VALUES ($1, $2, 1, $2, 'succeeded', $3, $4, 'img:1', 812.5, 2147483648, 61, $5) RETURNING id",
        )
        .bind(target)
        .bind(finished_at - Span::hours(1))
        .bind(finished_at)
        .bind(kernel)
        .bind(json!({"failures": [], "ran": {"find": 2}}))
        .fetch_one(&self.pool)
        .await
        .expect("run");
        if transcript {
            sqlx::query(
                "INSERT INTO prep_transcripts (run_id, transcript, truncated, created_at) VALUES ($1, '\\x1f8b', false, $2)",
            )
            .bind(id)
            .bind(finished_at)
            .execute(&self.pool)
            .await
            .expect("transcript");
        }
        id
    }

    async fn cleared(&self, kernel: i64) -> bool {
        let (cleared, source, wasm): (Option<DateTime<Utc>>, Option<String>, Option<Vec<u8>>) =
            sqlx::query_as("SELECT code_cleared_at, source, wasm FROM kernels WHERE id = $1")
                .bind(kernel)
                .fetch_one(&self.pool)
                .await
                .expect("kernel");
        assert_eq!(cleared.is_some(), source.is_none() && wasm.is_none());
        cleared.is_some()
    }

    async fn has_transcript(&self, run: i64) -> bool {
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM prep_transcripts WHERE run_id = $1")
                .bind(run)
                .fetch_one(&self.pool)
                .await
                .expect("count");
        count == 1
    }

    async fn sweep(&self) -> analyst::Cleared {
        self.store
            .clear_expired_code(now(), KERNEL_CODE_RETENTION)
            .await
            .expect("sweep")
    }
}

#[sqlx::test]
async fn an_accepted_kernel_is_never_cleared_however_old(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (target, kernel) = f.kernel("accepted", None).await;
    let run = f.run(target, Some(kernel), now() - days(400), true).await;
    assert_eq!(f.sweep().await, analyst::Cleared::default());
    assert!(!f.cleared(kernel).await);
    assert!(f.has_transcript(run).await);
}

#[sqlx::test]
async fn a_finished_kernel_is_cleared_after_thirty_days_and_not_before(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let mut old = Vec::new();
    let mut young = Vec::new();
    for status in ["spent", "superseded", "rejected"] {
        old.push(
            f.kernel(status, Some(now() - days(30) - Span::seconds(1)))
                .await
                .1,
        );
        young.push(
            f.kernel(status, Some(now() - days(30) + Span::seconds(1)))
                .await
                .1,
        );
    }
    let cleared = f.sweep().await;
    assert_eq!(cleared.kernels, 3);
    for kernel in &old {
        assert!(f.cleared(*kernel).await, "kernel {kernel}");
    }
    for kernel in &young {
        assert!(!f.cleared(*kernel).await, "kernel {kernel}");
    }
    assert_eq!(f.sweep().await, analyst::Cleared::default());
}

#[sqlx::test]
async fn the_exact_boundary_is_cleared(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (_, kernel) = f.kernel("spent", Some(now() - days(30))).await;
    assert_eq!(f.sweep().await.kernels, 1);
    assert!(f.cleared(kernel).await);
}

#[sqlx::test]
async fn the_transcript_goes_with_the_code_and_a_runs_without_a_kernel_go_after_thirty_days(
    pool: PgPool,
) {
    let mut f = Fixture::new(pool);
    let (t_old, old) = f.kernel("superseded", Some(now() - days(40))).await;
    let run_old = f.run(t_old, Some(old), now() - days(41), true).await;
    let (t_young, young) = f.kernel("rejected", Some(now() - days(5))).await;
    let run_young = f.run(t_young, Some(young), now() - days(5), true).await;
    let (t_accepted, accepted) = f.kernel("accepted", None).await;
    let run_accepted = f
        .run(t_accepted, Some(accepted), now() - days(90), true)
        .await;
    let t_abort_old = f.target().await;
    let run_abort_old = f.run(t_abort_old, None, now() - days(31), true).await;
    let t_abort_young = f.target().await;
    let run_abort_young = f.run(t_abort_young, None, now() - days(2), true).await;

    let cleared = f.sweep().await;
    assert_eq!((cleared.kernels, cleared.transcripts), (1, 2));
    assert!(!f.has_transcript(run_old).await);
    assert!(f.has_transcript(run_young).await);
    assert!(f.has_transcript(run_accepted).await);
    assert!(!f.has_transcript(run_abort_old).await);
    assert!(f.has_transcript(run_abort_young).await);
}

#[sqlx::test]
async fn everything_but_the_code_is_kept(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (target, kernel) = f.kernel("spent", Some(now() - days(60))).await;
    let run = f.run(target, Some(kernel), now() - days(61), true).await;
    f.sweep().await;

    let (sha, metadata, status, closed, reason): (
        String,
        Value,
        String,
        Option<DateTime<Utc>>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT sha256, metadata, status, closed_at, rejection_reason FROM kernels WHERE id = $1",
    )
    .bind(kernel)
    .fetch_one(&f.pool)
    .await
    .expect("kernel");
    assert_eq!(sha, format!("sha-{target}"));
    assert_eq!(status, "spent");
    assert_eq!(closed, Some(now() - days(60)));
    assert_eq!(reason, None);
    assert_eq!(metadata["kernel"]["decision_rule"], "the rule");
    assert_eq!(metadata["fixtures"][0]["news_id"], "n1");
    assert!(metadata.get("tests").is_none(), "{metadata}");

    let (image, cpu, memory, turns, checks, kernel_id): (String, f64, i64, i32, Value, Option<i64>) =
        sqlx::query_as("SELECT image, cpu_seconds, memory_peak_bytes, turns, checks, kernel_id FROM prep_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&f.pool)
            .await
            .expect("run");
    assert_eq!(
        (image.as_str(), cpu, memory, turns),
        ("img:1", 812.5, 2_147_483_648, 61)
    );
    assert_eq!(checks, json!({"failures": [], "ran": {"find": 2}}));
    assert_eq!(kernel_id, Some(kernel));
}

#[sqlx::test]
async fn the_database_refuses_to_clear_an_accepted_kernel_or_to_lose_code_early(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (_, accepted) = f.kernel("accepted", None).await;
    let cleared = sqlx::query(
        "UPDATE kernels SET source = NULL, wasm = NULL, code_cleared_at = now() WHERE id = $1",
    )
    .bind(accepted)
    .execute(&f.pool)
    .await;
    assert!(
        cleared.is_err(),
        "an accepted kernel's code cannot be cleared"
    );
    let lost = sqlx::query("UPDATE kernels SET source = NULL WHERE id = $1")
        .bind(accepted)
        .execute(&f.pool)
        .await;
    assert!(
        lost.is_err(),
        "code cannot be missing unless it was cleared"
    );
}

#[sqlx::test]
async fn a_kernel_gets_its_closing_time_when_it_becomes_finished(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (_, accepted) = f.kernel("accepted", None).await;
    let pool = f.pool.clone();
    let closed = |id| {
        let pool = pool.clone();
        async move {
            let (closed,): (Option<DateTime<Utc>>,) =
                sqlx::query_as("SELECT closed_at FROM kernels WHERE id = $1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .expect("kernel");
            closed
        }
    };
    assert_eq!(closed(accepted).await, None);
    sqlx::query("UPDATE kernels SET status = 'spent' WHERE id = $1")
        .bind(accepted)
        .execute(&f.pool)
        .await
        .expect("spent");
    let at = closed(accepted).await.expect("closed_at is set");
    assert!(Utc::now() - at < Span::minutes(1));
    let (_, rejected) = f.kernel("rejected", None).await;
    assert_eq!(
        closed(rejected).await,
        Some(now() - days(90)),
        "a rejected kernel closes at its creation"
    );
}

#[sqlx::test]
async fn the_hourly_task_sweeps_at_once_and_stops_on_shutdown(pool: PgPool) {
    let mut f = Fixture::new(pool);
    let (_, kernel) = f.kernel("spent", Some(Utc::now() - days(31))).await;
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(retention::run(
        f.store.clone(),
        Arc::new(SystemClock),
        KERNEL_CODE_RETENTION,
        Duration::from_millis(20),
        async move {
            let _ = stopped.wait_for(|s| *s).await;
        },
    ));
    for _ in 0..100 {
        if f.cleared(kernel).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(f.cleared(kernel).await);
    stop.send(true).expect("running");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the task stops")
        .expect("no panic");
}
