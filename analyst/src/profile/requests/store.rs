//! The data request tables in the analyst database.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::Notify;

use super::parse::DataRequest;
use crate::profile::ProfileRun;
use crate::store::Store;

/// A stored data request.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredRequest {
    /// The request's id.
    pub id: i64,
    /// The profile run that asked.
    pub run_id: i64,
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// The source: a name and a domain.
    pub source: String,
    /// The domain requests for the source are filed under.
    pub source_domain: String,
    /// A link to the source.
    pub url: Option<String>,
    /// What access is needed.
    pub access_needed: String,
    /// The profile keys it would fill (a JSON array of strings).
    pub fields: Value,
    /// Why the information matters.
    pub why: String,
    /// A concrete case of what it would have found.
    pub example: String,
    /// What the profile does without it.
    pub without_it: String,
    /// `pending`, `filed`, `commented`, `skipped_recent` or `suppressed`.
    pub status: String,
    /// The Linear issue it was filed under or commented on.
    pub linear_issue_id: Option<String>,
    /// That issue's identifier.
    pub linear_issue_identifier: Option<String>,
    /// Filing attempts that failed.
    pub attempts: i32,
    /// The earliest the next attempt may be made.
    pub next_attempt_at: DateTime<Utc>,
    /// Why the last attempt failed.
    pub last_error: Option<String>,
    /// When the profile run's upload was stored.
    pub created_at: DateTime<Utc>,
    /// When it was handled (filed, commented, skipped or suppressed).
    pub handled_at: Option<DateTime<Utc>>,
}

impl StoredRequest {
    /// The profile keys it would fill.
    pub fn field_list(&self) -> Vec<String> {
        self.fields
            .as_array()
            .map(|fields| {
                fields
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

const REQUEST_COLUMNS: &str = "id, run_id, ticker, exchange_mic, source, source_domain, url, \
     access_needed, fields, why, example, without_it, status, linear_issue_id, \
     linear_issue_identifier, attempts, next_attempt_at, last_error, created_at, handled_at";

/// A Linear issue filed for a source domain.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RequestIssue {
    /// The row's id.
    pub id: i64,
    /// The source domain.
    pub source_domain: String,
    /// Linear's id.
    pub linear_issue_id: String,
    /// The identifier, like `NEX-123`.
    pub identifier: String,
    /// The issue's address.
    pub url: Option<String>,
    /// The title.
    pub title: String,
    /// `open`, `completed`, `canceled` or `gone`.
    pub state: String,
    /// When it was filed.
    pub created_at: DateTime<Utc>,
    /// When Linear closed it.
    pub closed_at: Option<DateTime<Utc>>,
    /// When its state was last read from Linear.
    pub checked_at: DateTime<Utc>,
}

const ISSUE_COLUMNS: &str =
    "id, source_domain, linear_issue_id, identifier, url, title, state, created_at, closed_at, checked_at";

impl Store {
    /// Wakes the filing worker; a stored request does it, so an issue is filed
    /// within moments of the upload.
    pub fn data_request_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.data_request_wake)
    }

    /// Stores the requests of an accepted upload of `run`, to be filed, and
    /// wakes the filing worker.
    pub async fn insert_data_requests(
        &self,
        run: &ProfileRun,
        requests: &[DataRequest],
        now: DateTime<Utc>,
    ) -> Result<usize, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for request in requests {
            sqlx::query(
                "INSERT INTO profile_data_requests (run_id, ticker, exchange_mic, source, source_domain,
                     url, access_needed, fields, why, example, without_it, next_attempt_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)",
            )
            .bind(run.id)
            .bind(&run.ticker)
            .bind(&run.exchange_mic)
            .bind(&request.source)
            .bind(&request.source_domain)
            .bind(&request.url)
            .bind(&request.access_needed)
            .bind(serde_json::json!(request.fields))
            .bind(&request.why)
            .bind(&request.example)
            .bind(&request.without_it)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if !requests.is_empty() {
            self.data_request_wake.notify_one();
        }
        Ok(requests.len())
    }

    /// The pending requests whose next attempt is due, oldest first.
    pub async fn due_data_requests(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<StoredRequest>, sqlx::Error> {
        let sql = format!(
            "SELECT {REQUEST_COLUMNS} FROM profile_data_requests
             WHERE status = 'pending' AND next_attempt_at <= $1 ORDER BY id LIMIT $2"
        );
        sqlx::query_as(&sql)
            .bind(now)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
    }

    /// Every request of a profile run.
    pub async fn data_requests_of_run(
        &self,
        run_id: i64,
    ) -> Result<Vec<StoredRequest>, sqlx::Error> {
        let sql = format!(
            "SELECT {REQUEST_COLUMNS} FROM profile_data_requests WHERE run_id = $1 ORDER BY id"
        );
        sqlx::query_as(&sql)
            .bind(run_id)
            .fetch_all(&self.pool)
            .await
    }

    /// Every stored request, oldest first.
    pub async fn all_data_requests(&self) -> Result<Vec<StoredRequest>, sqlx::Error> {
        let sql = format!("SELECT {REQUEST_COLUMNS} FROM profile_data_requests ORDER BY id");
        sqlx::query_as(&sql).fetch_all(&self.pool).await
    }

    /// The newest issue filed for `domain`, open or closed.
    pub async fn latest_request_issue(
        &self,
        domain: &str,
    ) -> Result<Option<RequestIssue>, sqlx::Error> {
        let sql = format!(
            "SELECT {ISSUE_COLUMNS} FROM profile_data_request_issues
             WHERE source_domain = $1 ORDER BY created_at DESC, id DESC LIMIT 1"
        );
        sqlx::query_as(&sql)
            .bind(domain)
            .fetch_optional(&self.pool)
            .await
    }

    /// Every issue filed, oldest first.
    pub async fn all_request_issues(&self) -> Result<Vec<RequestIssue>, sqlx::Error> {
        let sql = format!("SELECT {ISSUE_COLUMNS} FROM profile_data_request_issues ORDER BY id");
        sqlx::query_as(&sql).fetch_all(&self.pool).await
    }

    /// Records the state Linear reports for an issue.
    pub async fn set_request_issue_state(
        &self,
        id: i64,
        state: &str,
        closed_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE profile_data_request_issues SET state = $2, closed_at = $3, checked_at = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(state)
        .bind(closed_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records an issue the analyst filed.
    pub async fn insert_request_issue(
        &self,
        domain: &str,
        linear_issue_id: &str,
        identifier: &str,
        url: Option<&str>,
        title: &str,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO profile_data_request_issues
                 (source_domain, linear_issue_id, identifier, url, title, created_at, checked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6)",
        )
        .bind(domain)
        .bind(linear_issue_id)
        .bind(identifier)
        .bind(url)
        .bind(title)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// How many issues were filed at or after `since`.
    pub async fn request_issues_filed_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM profile_data_request_issues WHERE created_at >= $1",
        )
        .bind(since)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// Whether the company filed or commented on the issue at or after `since`.
    pub async fn company_asked_since(
        &self,
        linear_issue_id: &str,
        ticker: &str,
        exchange_mic: &str,
        since: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let found: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM profile_data_requests
             WHERE linear_issue_id = $1 AND ticker = $2 AND exchange_mic = $3
               AND status IN ('filed', 'commented') AND handled_at >= $4 LIMIT 1",
        )
        .bind(linear_issue_id)
        .bind(ticker)
        .bind(exchange_mic)
        .bind(since)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// The profile runs whose requests were filed or commented on the issue
    /// (id and when the request was stored), oldest first.
    pub async fn runs_asking_for_issue(
        &self,
        linear_issue_id: &str,
    ) -> Result<Vec<(i64, DateTime<Utc>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT run_id, min(created_at) FROM profile_data_requests
             WHERE linear_issue_id = $1 GROUP BY run_id ORDER BY min(created_at), run_id",
        )
        .bind(linear_issue_id)
        .fetch_all(&self.pool)
        .await
    }

    /// Marks a request handled: `filed`, `commented`, `skipped_recent` or
    /// `suppressed`, with the issue it belongs to.
    pub async fn finish_data_request(
        &self,
        id: i64,
        status: &str,
        issue: Option<(&str, &str)>,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE profile_data_requests SET status = $2, linear_issue_id = $3,
                 linear_issue_identifier = $4, handled_at = $5, last_error = NULL
             WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(issue.map(|(id, _)| id))
        .bind(issue.map(|(_, identifier)| identifier))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Notes a failed attempt: the request stays pending and is tried again at
    /// `next_attempt_at`.
    pub async fn retry_data_request(
        &self,
        id: i64,
        error: &str,
        next_attempt_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE profile_data_requests SET attempts = attempts + 1, last_error = $2, next_attempt_at = $3
             WHERE id = $1",
        )
        .bind(id)
        .bind(error)
        .bind(next_attempt_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Notes why a request still waits (the daily cap) without counting a failure.
    pub async fn note_data_request_waiting(&self, id: i64, why: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE profile_data_requests SET last_error = $2 WHERE id = $1")
            .bind(id)
            .bind(why)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Requests still waiting to be filed.
    pub async fn pending_data_requests(&self) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM profile_data_requests WHERE status = 'pending'")
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }
}
