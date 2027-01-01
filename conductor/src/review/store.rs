//! Review bookkeeping in conductor's database: `review_state` (send-backs per
//! issue) and `review_runs` (the review queued or running for an issue).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{types::Json, PgConnection, PgPool, Row};

use super::{PrUnderReview, Trigger};

/// One issue's review history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReviewState {
    pub issue_id: String,
    pub identifier: String,
    /// Reviewer verdicts that sent the issue back to Todo.
    pub send_backs: i32,
    /// Reviews that reached a verdict or failed.
    pub reviews_total: i32,
    pub last_trigger: Option<String>,
    pub last_verdict: Option<String>,
    pub last_review_at: Option<DateTime<Utc>>,
    /// When a review was last queued, by any trigger.
    pub last_queued_at: Option<DateTime<Utc>>,
    pub limit_notice_sent_at: Option<DateTime<Utc>>,
}

/// The review queued or running for an issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewRun {
    pub issue_id: String,
    pub identifier: String,
    pub issue_url: String,
    pub group_slug: String,
    pub trigger: Trigger,
    pub review_number: i32,
    /// The pull requests and head SHAs the prompt named.
    pub prs: Vec<PrUnderReview>,
    pub created_at: DateTime<Utc>,
    /// Set when the issue left the review state while this review ran.
    pub cancelled_at: Option<DateTime<Utc>>,
    /// The pull request a `/review` named, `(owner/name, number)`, which the
    /// issue may not list.
    pub extra: Option<(String, u64)>,
}

fn state_from_row(r: &sqlx::postgres::PgRow) -> Result<ReviewState, sqlx::Error> {
    Ok(ReviewState {
        issue_id: r.try_get("issue_id")?,
        identifier: r.try_get("identifier")?,
        send_backs: r.try_get("send_backs")?,
        reviews_total: r.try_get("reviews_total")?,
        last_trigger: r.try_get("last_trigger")?,
        last_verdict: r.try_get("last_verdict")?,
        last_review_at: r.try_get("last_review_at")?,
        last_queued_at: r.try_get("last_queued_at")?,
        limit_notice_sent_at: r.try_get("limit_notice_sent_at")?,
    })
}

fn run_from_row(r: &sqlx::postgres::PgRow) -> Result<ReviewRun, sqlx::Error> {
    let trigger: String = r.try_get("trigger")?;
    let extra_repo: Option<String> = r.try_get("extra_repo")?;
    let extra_pr: Option<i64> = r.try_get("extra_pr")?;
    Ok(ReviewRun {
        issue_id: r.try_get("issue_id")?,
        identifier: r.try_get("identifier")?,
        issue_url: r.try_get("issue_url")?,
        group_slug: r.try_get("group_slug")?,
        trigger: Trigger::parse(&trigger).unwrap_or(Trigger::Automatic),
        review_number: r.try_get("review_number")?,
        prs: r.try_get::<Json<Vec<PrUnderReview>>, _>("prs")?.0,
        created_at: r.try_get("created_at")?,
        cancelled_at: r.try_get("cancelled_at")?,
        extra: extra_repo.zip(extra_pr.and_then(|n| u64::try_from(n).ok())),
    })
}

/// The issue's review history, if it has any.
pub async fn state(pool: &PgPool, issue_id: &str) -> Result<Option<ReviewState>, sqlx::Error> {
    sqlx::query("SELECT * FROM review_state WHERE issue_id = $1")
        .bind(issue_id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(state_from_row)
        .transpose()
}

/// Every issue's review history, most recently reviewed first.
pub async fn states(pool: &PgPool) -> Result<Vec<ReviewState>, sqlx::Error> {
    sqlx::query(
        "SELECT * FROM review_state \
         ORDER BY GREATEST(last_review_at, limit_notice_sent_at) DESC NULLS LAST, identifier",
    )
    .fetch_all(pool)
    .await?
    .iter()
    .map(state_from_row)
    .collect()
}

/// Records a review's result. `counted` adds one to `reviews_total` (a
/// discarded review is not counted). Send-backs are counted by
/// [`add_send_back`], when the send-back comment is posted.
pub async fn record_review(
    pool: &PgPool,
    issue_id: &str,
    identifier: &str,
    trigger: Trigger,
    verdict: &str,
    counted: bool,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO review_state \
           (issue_id, identifier, reviews_total, last_trigger, last_verdict, last_review_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, \
           reviews_total = review_state.reviews_total + EXCLUDED.reviews_total, \
           last_trigger = EXCLUDED.last_trigger, \
           last_verdict = EXCLUDED.last_verdict, \
           last_review_at = EXCLUDED.last_review_at",
    )
    .bind(issue_id)
    .bind(identifier)
    .bind(i32::from(counted))
    .bind(trigger.as_str())
    .bind(verdict)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Counts one send-back and forgets the limit notice, so the notice is posted
/// again if the issue reaches the limit again.
pub async fn add_send_back(
    pool: &PgPool,
    issue_id: &str,
    identifier: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO review_state (issue_id, identifier, send_backs) VALUES ($1, $2, 1) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, \
           send_backs = review_state.send_backs + 1, \
           limit_notice_sent_at = NULL",
    )
    .bind(issue_id)
    .bind(identifier)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records that the limit notice was posted.
pub async fn mark_limit_notice(
    pool: &PgPool,
    issue_id: &str,
    identifier: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO review_state (issue_id, identifier, limit_notice_sent_at) VALUES ($1, $2, $3) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, limit_notice_sent_at = EXCLUDED.limit_notice_sent_at",
    )
    .bind(issue_id)
    .bind(identifier)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Sets an issue's send-backs to 0, by identifier (case-insensitive).
/// Returns how many rows matched.
pub async fn reset(pool: &PgPool, identifier: &str) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("UPDATE review_state SET send_backs = 0, limit_notice_sent_at = NULL WHERE lower(identifier) = lower($1)")
            .bind(identifier)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// Inserts a run, inside the transaction that queues it. Returns `false` when
/// the issue already has one, which is what deduplicates concurrent triggers.
pub async fn insert_run(conn: &mut PgConnection, run: &ReviewRun) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO review_runs \
           (issue_id, identifier, issue_url, group_slug, trigger, review_number, prs, created_at, \
            extra_repo, extra_pr) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (issue_id) DO NOTHING RETURNING issue_id",
    )
    .bind(&run.issue_id)
    .bind(&run.identifier)
    .bind(&run.issue_url)
    .bind(&run.group_slug)
    .bind(run.trigger.as_str())
    .bind(run.review_number)
    .bind(Json(&run.prs))
    .bind(run.created_at)
    .bind(run.extra.as_ref().map(|(repo, _)| repo))
    .bind(run.extra.as_ref().and_then(|(_, n)| i64::try_from(*n).ok()))
    .fetch_optional(conn)
    .await?
    .is_some())
}

/// Records when a review was queued, inside the transaction that queues it.
pub async fn mark_queued(conn: &mut PgConnection, run: &ReviewRun) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO review_state (issue_id, identifier, last_queued_at) VALUES ($1, $2, $3) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, last_queued_at = EXCLUDED.last_queued_at",
    )
    .bind(&run.issue_id)
    .bind(&run.identifier)
    .bind(run.created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Points a review set's worktree at the commit under review, replacing any
/// earlier value: each review starts from a freshly created set.
pub async fn set_worktree_ref(
    conn: &mut PgConnection,
    slug: &str,
    worktree_ref: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE session_groups SET worktree_ref = $2 WHERE slug = $1")
        .bind(slug)
        .bind(worktree_ref)
        .execute(conn)
        .await?;
    Ok(())
}

/// The run for an issue, if one is queued or running.
pub async fn run(pool: &PgPool, issue_id: &str) -> Result<Option<ReviewRun>, sqlx::Error> {
    sqlx::query("SELECT * FROM review_runs WHERE issue_id = $1")
        .bind(issue_id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(run_from_row)
        .transpose()
}

/// Every queued or running review, oldest first.
pub async fn runs(pool: &PgPool) -> Result<Vec<ReviewRun>, sqlx::Error> {
    sqlx::query("SELECT * FROM review_runs ORDER BY created_at, issue_id")
        .fetch_all(pool)
        .await?
        .iter()
        .map(run_from_row)
        .collect()
}

/// Marks an issue's run as cancelled because the issue left review at
/// `left_at`, unless it is recorded as back in `review_state` since: then the
/// run belongs to that later entry. Returns whether there was one.
pub async fn cancel_run(
    pool: &PgPool,
    issue_id: &str,
    review_state: &str,
    left_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE review_runs SET cancelled_at = $2 \
         WHERE issue_id = $1 AND cancelled_at IS NULL AND NOT EXISTS ( \
           SELECT 1 FROM issue_state_entered s \
           WHERE s.issue_id = $1 AND s.entered_at > $3 AND LOWER(s.state_name) = LOWER($4))",
    )
    .bind(issue_id)
    .bind(now)
    .bind(left_at)
    .bind(review_state)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Forgets an issue's run once its verdict is handled.
pub async fn delete_run(pool: &PgPool, issue_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM review_runs WHERE issue_id = $1")
        .bind(issue_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// An issue whose pull request checks are being waited for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CiWatch {
    pub issue_id: String,
    pub identifier: String,
    pub prs: Vec<PrUnderReview>,
    /// When the wait started or was last reset by a push.
    pub created_at: DateTime<Utc>,
}

fn watch_from_row(r: &sqlx::postgres::PgRow) -> Result<CiWatch, sqlx::Error> {
    Ok(CiWatch {
        issue_id: r.try_get("issue_id")?,
        identifier: r.try_get("identifier")?,
        prs: r.try_get::<Json<Vec<PrUnderReview>>, _>("prs")?.0,
        created_at: r.try_get("created_at")?,
    })
}

/// Starts (or restarts, with a fresh timer) watching an issue.
pub async fn upsert_watch(pool: &PgPool, watch: &CiWatch) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO ci_watch (issue_id, identifier, prs, created_at) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, prs = EXCLUDED.prs, created_at = EXCLUDED.created_at",
    )
    .bind(&watch.issue_id)
    .bind(&watch.identifier)
    .bind(Json(&watch.prs))
    .bind(watch.created_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Replaces the watched pull requests; with `reset_timer` the wait starts over.
pub async fn update_watch_prs(
    pool: &PgPool,
    issue_id: &str,
    prs: &[PrUnderReview],
    reset_timer: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE ci_watch SET prs = $2, created_at = COALESCE($3, created_at) WHERE issue_id = $1",
    )
    .bind(issue_id)
    .bind(Json(prs))
    .bind(reset_timer)
    .execute(pool)
    .await?;
    Ok(())
}

/// The watch for an issue, if there is one.
pub async fn watch(pool: &PgPool, issue_id: &str) -> Result<Option<CiWatch>, sqlx::Error> {
    sqlx::query("SELECT * FROM ci_watch WHERE issue_id = $1")
        .bind(issue_id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(watch_from_row)
        .transpose()
}

/// Every watch, oldest first.
pub async fn watches(pool: &PgPool) -> Result<Vec<CiWatch>, sqlx::Error> {
    sqlx::query("SELECT * FROM ci_watch ORDER BY created_at, issue_id")
        .fetch_all(pool)
        .await?
        .iter()
        .map(watch_from_row)
        .collect()
}

/// Stops watching an issue. Returns whether there was a watch.
pub async fn delete_watch(pool: &PgPool, issue_id: &str) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query("DELETE FROM ci_watch WHERE issue_id = $1")
        .bind(issue_id)
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

/// Records that conductor acted on this head of a pull request. Returns
/// `false` when the head already has a record, which is what makes every
/// action happen once per head. Takes a pool or a transaction's connection.
pub async fn claim_head<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    action: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO pr_checks_actions (repo, pr_number, head_sha, action, at) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING repo",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(head_sha.to_ascii_lowercase())
    .bind(action)
    .bind(now)
    .fetch_optional(executor)
    .await?
    .is_some())
}

/// Records that this posted review was queued for the author. Returns `false`
/// when it already was, which is what makes the event once per review. Takes a
/// pool or a transaction's connection.
pub async fn claim_feedback<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    repo: &str,
    pr_number: u64,
    review_id: u64,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO review_feedback_sent (repo, pr_number, review_id, at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING RETURNING repo",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(i64::try_from(review_id).unwrap_or(i64::MAX))
    .bind(now)
    .fetch_optional(executor)
    .await?
    .is_some())
}

/// The action recorded for this head, if any.
pub async fn head_action(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT action FROM pr_checks_actions WHERE repo = $1 AND pr_number = $2 AND head_sha = $3",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(head_sha.to_ascii_lowercase())
    .fetch_optional(pool)
    .await
}

/// What [`note_unowned`] found about an unowned pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnownedNote {
    /// The head was not the one last noted, so it is logged and counted.
    pub new_head: bool,
    /// When the pull request was first seen without an owner.
    pub first_seen_at: DateTime<Utc>,
    /// When its one Linear comment was posted.
    pub commented_at: Option<DateTime<Utc>>,
}

/// Notes that this head of a pull request with finished checks has no owning
/// set, found by a lookup through Linear at `now`: creates the pull request's
/// row or moves it to this head.
pub async fn note_unowned(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    now: DateTime<Utc>,
) -> Result<UnownedNote, sqlx::Error> {
    let head = head_sha.to_ascii_lowercase();
    let row = sqlx::query(
        "WITH prev AS (SELECT last_head_sha FROM pr_unowned WHERE repo = $1 AND pr_number = $2) \
         INSERT INTO pr_unowned (repo, pr_number, first_seen_at, last_head_sha, issue_checked_at) \
         VALUES ($1, $2, $4, $3, $4) \
         ON CONFLICT (repo, pr_number) DO UPDATE \
         SET last_head_sha = EXCLUDED.last_head_sha, issue_checked_at = EXCLUDED.issue_checked_at \
         RETURNING first_seen_at, commented_at, (SELECT last_head_sha FROM prev) AS prev_head",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(&head)
    .bind(now)
    .fetch_one(pool)
    .await?;
    let prev: Option<String> = row.try_get("prev_head")?;
    Ok(UnownedNote {
        new_head: prev.as_deref() != Some(head.as_str()),
        first_seen_at: row.try_get("first_seen_at")?,
        commented_at: row.try_get("commented_at")?,
    })
}

/// Whether this head was found unowned by a Linear lookup after `since`, so
/// the lookup is not repeated yet.
pub async fn unowned_checked_since(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    since: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "SELECT 1 FROM pr_unowned WHERE repo = $1 AND pr_number = $2 \
         AND last_head_sha = $3 AND issue_checked_at > $4",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(head_sha.to_ascii_lowercase())
    .bind(since)
    .fetch_optional(pool)
    .await?
    .is_some())
}

/// Claims the pull request's one unowned comment, if it has none yet and was
/// first seen unowned at or before `seen_before`.
pub async fn claim_unowned_comment(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
    seen_before: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE pr_unowned SET commented_at = $4 \
         WHERE repo = $1 AND pr_number = $2 AND commented_at IS NULL AND first_seen_at <= $3 \
         RETURNING repo",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(seen_before)
    .bind(now)
    .fetch_optional(pool)
    .await?
    .is_some())
}

/// Gives back a claimed comment that could not be posted.
pub async fn release_unowned_comment(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pr_unowned SET commented_at = NULL WHERE repo = $1 AND pr_number = $2")
        .bind(repo.to_ascii_lowercase())
        .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
        .execute(pool)
        .await?;
    Ok(())
}

/// Forgets an unowned spell once the pull request has an owner, unless its
/// comment was posted: that row stays, so a pull request is commented on once.
pub async fn clear_unowned(pool: &PgPool, repo: &str, pr_number: u64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM pr_unowned WHERE repo = $1 AND pr_number = $2 AND commented_at IS NULL",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .execute(pool)
    .await?;
    Ok(())
}

/// Changes a head's recorded action to `to` unless it is already `to`.
/// Returns whether a row changed. Takes a pool or a transaction's connection.
pub async fn retarget_head<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    to: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE pr_checks_actions SET action = $4, at = $5 \
         WHERE repo = $1 AND pr_number = $2 AND head_sha = $3 AND action <> $4",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(head_sha.to_ascii_lowercase())
    .bind(to)
    .bind(now)
    .execute(executor)
    .await?
    .rows_affected()
        > 0)
}

/// Forgets a head's record, so the action can be tried again.
pub async fn release_head(
    pool: &PgPool,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM pr_checks_actions WHERE repo = $1 AND pr_number = $2 AND head_sha = $3",
    )
    .bind(repo.to_ascii_lowercase())
    .bind(i64::try_from(pr_number).unwrap_or(i64::MAX))
    .bind(head_sha.to_ascii_lowercase())
    .execute(pool)
    .await?;
    Ok(())
}

/// Records that an issue entered `state_name` at `at`.
pub async fn record_state_entered(
    pool: &PgPool,
    issue_id: &str,
    state_name: &str,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO issue_state_entered (issue_id, state_name, entered_at) VALUES ($1, $2, $3) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           state_name = EXCLUDED.state_name, entered_at = EXCLUDED.entered_at \
         WHERE issue_state_entered.entered_at <= EXCLUDED.entered_at",
    )
    .bind(issue_id)
    .bind(state_name)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(())
}

/// The state conductor last saw the issue enter, and when.
pub async fn state_entered(
    pool: &PgPool,
    issue_id: &str,
) -> Result<Option<(String, DateTime<Utc>)>, sqlx::Error> {
    sqlx::query("SELECT state_name, entered_at FROM issue_state_entered WHERE issue_id = $1")
        .bind(issue_id)
        .fetch_optional(pool)
        .await?
        .map(|r| Ok((r.try_get("state_name")?, r.try_get("entered_at")?)))
        .transpose()
}

/// Remembers the heads a review sent back.
pub async fn add_sent_back_heads(
    pool: &PgPool,
    issue_id: &str,
    identifier: &str,
    heads: &[String],
) -> Result<(), sqlx::Error> {
    let heads: Vec<String> = heads.iter().map(|h| h.to_ascii_lowercase()).collect();
    sqlx::query(
        "INSERT INTO review_state (issue_id, identifier, sent_back_heads) VALUES ($1, $2, $3) \
         ON CONFLICT (issue_id) DO UPDATE SET \
           identifier = EXCLUDED.identifier, \
           sent_back_heads = review_state.sent_back_heads || EXCLUDED.sent_back_heads",
    )
    .bind(issue_id)
    .bind(identifier)
    .bind(&heads)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether a review sent this head of the issue back.
pub async fn head_sent_back(
    pool: &PgPool,
    issue_id: &str,
    head_sha: &str,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT $2 = ANY(sent_back_heads) FROM review_state WHERE issue_id = $1",
    )
    .bind(issue_id)
    .bind(head_sha.to_ascii_lowercase())
    .fetch_optional(pool)
    .await?
    .unwrap_or(false))
}
