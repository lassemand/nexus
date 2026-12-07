//! Files the data requests of profile Jobs in Linear.
//!
//! The Job only lists requests in its upload. This worker, which alone holds the
//! Linear key, files them:
//!
//! * **one open issue per source domain**. A request for a domain with an open
//!   issue adds a comment (the company, its fields, why and the example);
//!   otherwise a new issue is created in the team: title `Data request:
//!   <source>`, assigned to `PROFILE_REQUEST_ASSIGNEE`, label `data-request`,
//!   state Backlog, and no `session:` label, so conductor never dispatches it;
//! * at most `PROFILE_REQUEST_MAX_NEW_PER_DAY` new issues in any 24 hours; the
//!   other requests wait, still pending, with their next attempt set to when a
//!   slot frees (the oldest issue of the window leaves it), so they are not due,
//!   and do not crowd the batch, until then;
//! * at most one comment per issue and company in 30 days (a repeat is stored as
//!   `skipped_recent`);
//! * a domain whose issue was **canceled** (declined) is not filed again for 90
//!   days (stored as `suppressed`);
//! * a Linear error leaves the request pending and tries again with a growing
//!   pause. It never touches the profile run, which ended with the upload.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::linear::{IssueStatus, LinearApi, LinearError, NewIssue};
use super::store::{RequestIssue, StoredRequest};
use crate::clock::Clock;
use crate::metrics;
use crate::store::Store;

/// The label every data request issue gets.
pub const LABEL: &str = "data-request";
/// How often the worker looks for due requests, besides when one is stored.
pub const TICK: Duration = Duration::from_secs(30);
/// A company comments on an issue at most once in this long.
pub const COMMENT_EVERY: chrono::Duration = chrono::Duration::days(30);
/// A declined domain is not filed again for this long.
pub const DECLINED_FOR: chrono::Duration = chrono::Duration::days(90);
/// The window the daily cap counts new issues in.
pub const CAP_WINDOW: chrono::Duration = chrono::Duration::hours(24);
/// The longest pause between attempts after Linear errors.
pub const MAX_BACKOFF: Duration = Duration::from_secs(3600);
/// How many due requests one pass handles.
pub const BATCH: i64 = 50;

/// How requests are filed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilingSettings {
    /// The Linear team's name (`PROFILE_REQUEST_TEAM`).
    pub team: String,
    /// The assignee's display name or user id (`PROFILE_REQUEST_ASSIGNEE`).
    pub assignee: String,
    /// New issues in 24 hours (`PROFILE_REQUEST_MAX_NEW_PER_DAY`).
    pub max_new_per_day: u32,
}

/// What a pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FilingReport {
    /// Issues created.
    pub filed: u32,
    /// Comments added to an open issue.
    pub commented: u32,
    /// Requests from a company that asked for the issue in the last 30 days.
    pub skipped_recent: u32,
    /// Requests for a domain declined in the last 90 days.
    pub suppressed: u32,
    /// Requests that wait for the daily cap.
    pub deferred: u32,
    /// Requests whose filing failed and will be tried again.
    pub errors: u32,
}

#[derive(Debug, thiserror::Error)]
enum FilingError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Linear(#[from] LinearError),
}

#[derive(Debug, Clone)]
struct Resolved {
    team_id: String,
    assignee_id: String,
    state_id: String,
}

enum Outcome {
    Filed,
    Commented,
    SkippedRecent,
    Suppressed,
    Deferred,
}

fn date(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

fn code(list: &[String]) -> String {
    list.iter()
        .map(|item| format!("`{}`", item.replace('`', "'")))
        .collect::<Vec<_>>()
        .join(", ")
}

fn or_none(text: &str) -> &str {
    if text.trim().is_empty() {
        "(not given)"
    } else {
        text
    }
}

/// The description of a new issue.
pub fn issue_body(request: &StoredRequest, runs: &[(i64, DateTime<Utc>)]) -> String {
    let url = request
        .url
        .as_deref()
        .map(|url| format!("\n- Link: {url}"))
        .unwrap_or_default();
    let runs: Vec<String> = runs
        .iter()
        .map(|(id, at)| format!("- profile run {id}, {}", date(*at)))
        .collect();
    format!(
        "A company profile Job could not reach this source and asks for access. The analyst service filed this issue; later requests for the same domain are added as comments.\n\n\
         ## The source\n- {source}\n- Domain: {domain}{url}\n- Access needed: {access}\n\n\
         ## Asked by\n- {ticker}:{mic}, to fill {fields}\n\n\
         ## Why it matters\n{why}\n\n\
         ## An example\n{example}\n\n\
         ## Without it\n{without}\n\n\
         ## Profile runs that asked\n{runs}\n",
        source = request.source,
        domain = request.source_domain,
        access = request.access_needed,
        ticker = request.ticker,
        mic = request.exchange_mic,
        fields = code(&request.field_list()),
        why = request.why,
        example = or_none(&request.example),
        without = or_none(&request.without_it),
        runs = runs.join("\n"),
    )
}

/// The comment added to an open issue for another company's request.
pub fn comment_body(request: &StoredRequest) -> String {
    format!(
        "**{ticker}:{mic}** also asks for this source (profile run {run}, {when}).\n\n\
         - Fields: {fields}\n\
         - Access needed: {access}\n\n\
         **Why it matters:** {why}\n\n\
         **Example:** {example}\n\n\
         **Without it:** {without}\n",
        ticker = request.ticker,
        mic = request.exchange_mic,
        run = request.run_id,
        when = date(request.created_at),
        fields = code(&request.field_list()),
        access = request.access_needed,
        why = request.why,
        example = or_none(&request.example),
        without = or_none(&request.without_it),
    )
}

fn backoff(attempts: i32) -> chrono::Duration {
    let seconds = 60u64.saturating_mul(1u64 << attempts.clamp(0, 16) as u32);
    chrono::Duration::from_std(Duration::from_secs(seconds).min(MAX_BACKOFF)).unwrap_or_default()
}

/// Files stored data requests in Linear.
pub struct FilingWorker {
    store: Store,
    linear: Arc<dyn LinearApi>,
    clock: Arc<dyn Clock>,
    settings: FilingSettings,
    resolved: Mutex<Option<Resolved>>,
    label: Mutex<Option<String>>,
}

impl FilingWorker {
    /// A worker filing through `linear`.
    pub fn new(
        store: Store,
        linear: Arc<dyn LinearApi>,
        clock: Arc<dyn Clock>,
        settings: FilingSettings,
    ) -> FilingWorker {
        FilingWorker {
            store,
            linear,
            clock,
            settings,
            resolved: Mutex::new(None),
            label: Mutex::new(None),
        }
    }

    async fn resolve(&self) -> Result<Resolved, LinearError> {
        let mut cached = self.resolved.lock().await;
        if let Some(resolved) = cached.as_ref() {
            return Ok(resolved.clone());
        }
        let team_id = self.linear.team_id(&self.settings.team).await?;
        let assignee_id = self.linear.user_id(&self.settings.assignee).await?;
        let state_id = self.linear.backlog_state_id(&team_id).await?;
        let resolved = Resolved {
            team_id,
            assignee_id,
            state_id,
        };
        *cached = Some(resolved.clone());
        Ok(resolved)
    }

    /// The id of the `data-request` label, created if it is missing. Only a label
    /// that exists is remembered: if Linear refuses to create it, issues are
    /// filed without it and the next one looks again, so a label the operator
    /// creates later is picked up without a restart.
    async fn label_for(&self, team_id: &str) -> Result<Option<String>, LinearError> {
        let mut cached = self.label.lock().await;
        if let Some(id) = cached.as_ref() {
            return Ok(Some(id.clone()));
        }
        let id = match self.linear.label_id(team_id, LABEL).await? {
            Some(id) => Some(id),
            None => match self.linear.create_label(team_id, LABEL).await {
                Ok(id) => Some(id),
                Err(error) => {
                    warn!(%error, label = LABEL, "cannot create the label; this issue is filed without it, and the next one looks again");
                    None
                }
            },
        };
        cached.clone_from(&id);
        Ok(id)
    }

    async fn current_issue(
        &self,
        domain: &str,
        now: DateTime<Utc>,
        refreshed: &mut HashSet<String>,
    ) -> Result<Option<RequestIssue>, FilingError> {
        let Some(mut issue) = self.store.latest_request_issue(domain).await? else {
            return Ok(None);
        };
        if issue.state == "open" && refreshed.insert(domain.to_owned()) {
            let (state, closed_at) = match self.linear.issue_status(&issue.linear_issue_id).await? {
                IssueStatus::Open => ("open", None),
                IssueStatus::Completed(at) => ("completed", Some(at.unwrap_or(now))),
                IssueStatus::Canceled(at) => ("canceled", Some(at.unwrap_or(now))),
                IssueStatus::Gone => ("gone", Some(now)),
            };
            self.store
                .set_request_issue_state(issue.id, state, closed_at, now)
                .await?;
            issue.state = state.to_owned();
            issue.closed_at = closed_at;
            issue.checked_at = now;
        }
        Ok(Some(issue))
    }

    async fn file(
        &self,
        request: &StoredRequest,
        now: DateTime<Utc>,
        refreshed: &mut HashSet<String>,
    ) -> Result<Outcome, FilingError> {
        let domain = request.source_domain.as_str();
        let issue = self.current_issue(domain, now, refreshed).await?;
        if let Some(issue) = &issue {
            if issue.state == "canceled"
                && issue.closed_at.is_some_and(|at| now - at < DECLINED_FOR)
            {
                self.store
                    .finish_data_request(
                        request.id,
                        "suppressed",
                        Some((&issue.linear_issue_id, &issue.identifier)),
                        now,
                    )
                    .await?;
                return Ok(Outcome::Suppressed);
            }
        }
        if let Some(issue) = issue.filter(|issue| issue.state == "open") {
            let asked = self
                .store
                .company_asked_since(
                    &issue.linear_issue_id,
                    &request.ticker,
                    &request.exchange_mic,
                    now - COMMENT_EVERY,
                )
                .await?;
            if asked {
                self.store
                    .finish_data_request(
                        request.id,
                        "skipped_recent",
                        Some((&issue.linear_issue_id, &issue.identifier)),
                        now,
                    )
                    .await?;
                return Ok(Outcome::SkippedRecent);
            }
            self.linear
                .comment(&issue.linear_issue_id, &comment_body(request))
                .await?;
            self.store
                .finish_data_request(
                    request.id,
                    "commented",
                    Some((&issue.linear_issue_id, &issue.identifier)),
                    now,
                )
                .await?;
            return Ok(Outcome::Commented);
        }
        let times = self
            .store
            .request_issue_times_since(now - CAP_WINDOW)
            .await?;
        let max = self.settings.max_new_per_day as usize;
        if times.len() >= max {
            let frees_at = times[times.len() - max] + CAP_WINDOW + chrono::Duration::seconds(1);
            self.store
                .defer_data_request(
                    request.id,
                    "waiting for the daily cap of new issues",
                    frees_at,
                )
                .await?;
            return Ok(Outcome::Deferred);
        }
        let resolved = self.resolve().await?;
        let label_id = self.label_for(&resolved.team_id).await?;
        let runs = vec![(request.run_id, request.created_at)];
        let title = format!("Data request: {}", request.source);
        let created = self
            .linear
            .create_issue(&NewIssue {
                team_id: resolved.team_id,
                title: title.clone(),
                description: issue_body(request, &runs),
                assignee_id: resolved.assignee_id,
                label_ids: label_id.into_iter().collect(),
                state_id: resolved.state_id,
            })
            .await?;
        self.store
            .insert_request_issue(
                domain,
                &created.id,
                &created.identifier,
                created.url.as_deref(),
                &title,
                now,
            )
            .await?;
        self.store
            .finish_data_request(
                request.id,
                "filed",
                Some((&created.id, &created.identifier)),
                now,
            )
            .await?;
        info!(request_id = request.id, ticker = %request.ticker, issue = %created.identifier, %domain, "data request issue filed");
        Ok(Outcome::Filed)
    }

    /// Files what is due. A Linear error stops the pass (the request is tried
    /// again after a pause), so a Linear outage is not hammered.
    pub async fn pass(&self) -> Result<FilingReport, sqlx::Error> {
        let now = self.clock.now();
        let mut report = FilingReport::default();
        let mut refreshed = HashSet::new();
        for request in self.store.due_data_requests(now, BATCH).await? {
            match self.file(&request, now, &mut refreshed).await {
                Ok(Outcome::Filed) => {
                    report.filed += 1;
                    metrics::profile_data_request("filed");
                }
                Ok(Outcome::Commented) => {
                    report.commented += 1;
                    metrics::profile_data_request("commented");
                }
                Ok(Outcome::SkippedRecent) => {
                    report.skipped_recent += 1;
                    metrics::profile_data_request("skipped_recent");
                }
                Ok(Outcome::Suppressed) => {
                    report.suppressed += 1;
                    metrics::profile_data_request("suppressed");
                }
                Ok(Outcome::Deferred) => {
                    report.deferred += 1;
                    metrics::profile_data_request("deferred_daily_cap");
                }
                Err(FilingError::Db(error)) => return Err(error),
                Err(FilingError::Linear(error)) => {
                    warn!(request_id = request.id, ticker = %request.ticker, %error, attempts = request.attempts + 1, "cannot file a data request; will retry");
                    self.store
                        .retry_data_request(
                            request.id,
                            &error.to_string(),
                            now + backoff(request.attempts),
                        )
                        .await?;
                    metrics::profile_data_request("error");
                    report.errors += 1;
                    break;
                }
            }
        }
        debug!(?report, "data request filing pass");
        Ok(report)
    }

    /// Files requests when one is stored and every [`TICK`] (for retries and
    /// requests waiting for the cap) until `shutdown` completes.
    pub async fn run(&self, shutdown: impl std::future::Future<Output = ()>) {
        let wake = self.store.data_request_wake();
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            if let Err(error) = self.pass().await {
                warn!(%error, "data request filing failed");
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_after_errors_doubles_to_an_hour() {
        let secs = |attempts| backoff(attempts).num_seconds();
        assert_eq!((secs(0), secs(1), secs(2), secs(3)), (60, 120, 240, 480));
        assert_eq!(secs(6), 3600);
        assert_eq!(secs(100), 3600);
        assert_eq!(secs(-3), 60);
    }
}
