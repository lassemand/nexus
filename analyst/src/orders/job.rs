//! The order-limit Job (NEX-350): its input document, its Kubernetes spec and
//! the launcher.
//!
//! It runs the preparation image with `ORDER_LIMITS_INPUT` set, in the same
//! sandbox and under the same `analyst-prep` NetworkPolicy as the preparation
//! and profile Jobs ([`crate::launcher::assemble_job`]). Its labels are its
//! own (`analyst-prep/kind=order-limits` and [`ORDER_RUN_ID_LABEL`]), so
//! neither the preparation watcher nor the profile watcher matches it.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use k8s_openapi::api::batch::v1::Job;
use kube::Api;
use serde::Serialize;
use serde_json::{json, Value};
use tracing::{debug, info};

use super::checks::CheckSettings;
use super::history::{History, HistoryRow};
use super::runs::{OrderRun, MAX_UPLOADS};
use crate::launcher::{
    assemble_job, create_job, delete_job, env, job_name_with, JobPlan, JobSettings, UploadToken,
};
use crate::schedule::{Company, LatestReport};
use crate::scheduler::{LaunchError, LaunchInfo};

/// The label that marks a Job's kind (shared with the profile Jobs).
pub const KIND_LABEL: &str = "analyst-prep/kind";
/// The value of [`KIND_LABEL`] on an order-limit Job.
pub const ORDER_LIMITS_KIND: &str = "order-limits";
/// The label holding the `order_limit_runs` id a Job works for.
pub const ORDER_RUN_ID_LABEL: &str = "analyst-prep/order-limits-run-id";
/// The selector of order-limit Jobs.
pub const ORDER_JOB_SELECTOR: &str =
    "app.kubernetes.io/name=analyst-prep,analyst-prep/kind=order-limits";
/// The prefix of an order-limit Job's name.
pub const ORDER_JOB_PREFIX: &str = "analyst-order-limits";
/// The most past order announcements the input carries, newest first.
pub const MAX_HISTORY_ROWS: usize = 300;
/// The most bytes `ORDER_LIMITS_INPUT` may have (NEX-366). Linux refuses one
/// environment string over 128 KiB (`MAX_ARG_STRLEN`), so a larger input
/// stops the Job before it starts; the bound of the preparation input
/// ([`crate::profile::input::MAX_PREP_INPUT_BYTES`]).
pub const MAX_ORDER_LIMITS_INPUT_BYTES: usize = 120_000;

/// What an order-limit Job is run with (`ORDER_LIMITS_*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderJobSettings {
    /// Where the Job uploads its proposal (`ORDER_LIMITS_UPLOAD_URL`).
    pub upload_url: String,
    /// The model Claude Code uses (default: the static profile's).
    pub model: String,
    /// The Claude Code budget in USD.
    pub budget_usd: String,
    /// Claude Code's turn limit.
    pub max_turns: u32,
    /// The Job's `activeDeadlineSeconds`.
    pub timeout: Duration,
}

/// `ORDER_LIMITS_INPUT`, as `verdict/prep/README.md` defines it. Announcement
/// texts are not in it: the titles and the parser's reading are data, and the
/// Job downloads the latest reports from MFN itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OrderLimitsInput {
    /// `order_limits`.
    pub mode: String,
    /// The run.
    pub run_id: i64,
    /// What triggered it.
    pub trigger: String,
    /// When the input was built.
    pub now: String,
    /// The company.
    pub company: Value,
    /// The company's past order announcements with their moves, as of `now`.
    pub history: Value,
    /// The active limits and the newest version's latest checks.
    pub current: Value,
    /// The check thresholds the service applies (fixed: the agent cannot
    /// change them).
    pub checks: Value,
    /// The company profile as of `now`, when there is one.
    pub profile: Option<Value>,
    /// The company's newest annual and interim reports.
    pub reports: Vec<Value>,
    /// How many uploads of limits one run may make.
    pub uploads_allowed: i32,
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The check thresholds as the agent reads them.
pub fn thresholds(checks: &CheckSettings) -> Value {
    json!({
        "min_past_orders": checks.min_past_orders,
        "min_bought": checks.min_bought,
        "min_mean_move_pct": checks.min_mean_move_pct.normalize().to_string(),
        "min_median_move_pct": checks.min_median_move_pct.normalize().to_string(),
        "hold_min_minutes": checks.hold_min_minutes,
        "hold_max_minutes": checks.hold_max_minutes,
        "default_hold_minutes": checks.default_hold_minutes,
        "min_bar_orders": checks.min_bar_orders,
        "fx_max_age_days": checks.fx_max_age_days,
        "min_post_entry_moves": checks.min_post_entry_moves,
        "in_sample": "the checks replay the limits over the same history they were chosen on; their numbers are no forecast",
    })
}

/// Builds the input of a run. With `since` (when the newest limit version was
/// made) the history holds only the announcements published after it: the
/// ones the earlier run has not seen.
#[allow(clippy::too_many_arguments)]
pub fn order_limits_input(
    run: &OrderRun,
    company: &Company,
    history: &History,
    current: Value,
    checks: &CheckSettings,
    profile: Option<Value>,
    reports: &[LatestReport],
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> OrderLimitsInput {
    let unseen: Vec<&HistoryRow> = history
        .rows
        .iter()
        .filter(|row| since.is_none_or(|since| row.published_at > since))
        .collect();
    let rows: Vec<Value> = unseen
        .iter()
        .take(MAX_HISTORY_ROWS)
        .filter_map(|row| serde_json::to_value(row).ok())
        .collect();
    OrderLimitsInput {
        mode: "order_limits".to_owned(),
        run_id: run.id,
        trigger: run.trigger.clone(),
        now: rfc3339(now),
        company: json!({
            "ticker": company.ticker,
            "exchange_mic": company.exchange_mic,
            "name": company.name,
            "mfn_slug": company.mfn_slug,
            "isin": company.isin,
            "currency": company.currency,
        }),
        history: json!({
            "as_of": rfc3339(history.as_of),
            "rows": rows,
            "since": since.map(rfc3339),
            "rows_left_out": unseen.len().saturating_sub(MAX_HISTORY_ROWS),
            "rows_seen_before": history.rows.len() - unseen.len(),
            "exclusions": history.exclusions,
            "not_orders": history.not_orders,
        }),
        current,
        checks: thresholds(checks),
        profile,
        reports: reports
            .iter()
            .map(|report| {
                json!({
                    "kind": report.kind,
                    "news_id": report.news_id,
                    "lang": report.lang,
                    "title": report.title,
                    "published_at": rfc3339(report.published_at),
                    "url": report.url,
                })
            })
            .collect(),
        uploads_allowed: MAX_UPLOADS,
    }
}

/// What [`fit`] left out of an input.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Trimmed {
    /// The parts dropped, in order: `profile.announcements_summary`,
    /// `profile.derived.insider_transactions`, `history.rows` and `profile`.
    pub dropped: Vec<&'static str>,
    /// How many of the oldest history rows were dropped.
    pub rows: usize,
}

impl Trimmed {
    /// Whether nothing was left out.
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty()
    }
}

/// The input's JSON size in bytes.
pub fn input_size(input: &OrderLimitsInput) -> usize {
    serde_json::to_vec(input).map_or(usize::MAX, |bytes| bytes.len())
}

/// Trims `input` until its JSON is at most `max_bytes`, and says what was
/// left out. In order: the profile's `announcements_summary`, its derived
/// insider transactions, then the oldest history rows (counted in
/// `history.rows_left_out`), and last the whole profile. The company, the
/// current limits, the checks and the reports are never touched. The result
/// can still be over `max_bytes` when nothing is left to drop.
pub fn fit(input: &mut OrderLimitsInput, max_bytes: usize) -> Trimmed {
    let mut trimmed = Trimmed::default();
    let mut size = input_size(input);
    if size <= max_bytes {
        return trimmed;
    }
    if let Some(sections) = input
        .profile
        .as_mut()
        .and_then(|profile| profile.get_mut("sections"))
        .and_then(Value::as_object_mut)
    {
        if sections.remove("announcements_summary").is_some() {
            trimmed.dropped.push("profile.announcements_summary");
            size = input_size(input);
        }
    }
    if size <= max_bytes {
        return trimmed;
    }
    if let Some(derived) = input
        .profile
        .as_mut()
        .and_then(|profile| profile.get_mut("derived"))
        .and_then(Value::as_object_mut)
    {
        let has_rows = derived
            .get("insider_transactions")
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty());
        if has_rows {
            derived.insert("insider_transactions".to_owned(), json!([]));
            trimmed.dropped.push("profile.derived.insider_transactions");
            size = input_size(input);
        }
    }
    if size <= max_bytes {
        return trimmed;
    }
    size = drop_oldest_rows(input, size, max_bytes, &mut trimmed);
    if size <= max_bytes {
        return trimmed;
    }
    if input.profile.take().is_some() {
        trimmed.dropped.push("profile");
    }
    trimmed
}

/// Drops the oldest history rows until the input is at most `max_bytes` or
/// no row is left, and returns the input's size. Each row's size is
/// subtracted (with its comma) instead of encoding the whole input again per
/// row; the exact size is measured after each batch.
fn drop_oldest_rows(
    input: &mut OrderLimitsInput,
    mut size: usize,
    max_bytes: usize,
    trimmed: &mut Trimmed,
) -> usize {
    let left_out = input
        .history
        .get("rows_left_out")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    while size > max_bytes {
        let Some(rows) = input.history.get_mut("rows").and_then(Value::as_array_mut) else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        while size > max_bytes {
            let Some(row) = rows.pop() else { break };
            let row_bytes = serde_json::to_vec(&row).map_or(0, |bytes| bytes.len());
            size = size.saturating_sub(row_bytes + 1);
            trimmed.rows += 1;
        }
        if let Some(history) = input.history.as_object_mut() {
            history.insert(
                "rows_left_out".to_owned(),
                json!(left_out + trimmed.rows as u64),
            );
        }
        size = input_size(input);
    }
    if trimmed.rows > 0 {
        trimmed.dropped.push("history.rows");
    }
    size
}

/// The Job of an order-limit run.
pub fn build_order_job(
    settings: &JobSettings,
    order: &OrderJobSettings,
    run: &OrderRun,
    name: &str,
    input_json: &str,
    token: &UploadToken,
) -> Job {
    let labels = BTreeMap::from([
        (KIND_LABEL.to_owned(), ORDER_LIMITS_KIND.to_owned()),
        (ORDER_RUN_ID_LABEL.to_owned(), run.id.to_string()),
    ]);
    let annotations = BTreeMap::from([
        ("analyst-prep/ticker".to_owned(), run.ticker.clone()),
        (
            "analyst-prep/exchange-mic".to_owned(),
            run.exchange_mic.clone(),
        ),
        (
            "analyst-prep/order-limits-trigger".to_owned(),
            run.trigger.clone(),
        ),
    ]);
    assemble_job(
        settings,
        name,
        JobPlan {
            labels,
            annotations,
            env: vec![
                env("PREP_UPLOAD_URL", &order.upload_url),
                env("PREP_UPLOAD_TOKEN", token.expose()),
                env("ORDER_LIMITS_INPUT", input_json),
                env("ORDER_LIMITS_MODEL", &order.model),
                env("ORDER_LIMITS_MAX_BUDGET_USD", &order.budget_usd),
                env("ORDER_LIMITS_MAX_TURNS", &order.max_turns.to_string()),
            ],
            timeout: order.timeout,
        },
    )
}

/// The run id an order-limit Job works for, from its label.
pub fn order_run_id_of(job: &Job) -> Option<i64> {
    job.metadata
        .labels
        .as_ref()?
        .get(ORDER_RUN_ID_LABEL)?
        .parse()
        .ok()
}

/// Whether a Job is an order-limit Job.
pub fn is_order_job(job: &Job) -> bool {
    job.metadata
        .labels
        .as_ref()
        .is_some_and(|labels| labels.get(KIND_LABEL).map(String::as_str) == Some(ORDER_LIMITS_KIND))
}

/// Starts and deletes the Jobs of order-limit runs.
#[async_trait]
pub trait OrderJobLauncher: Send + Sync {
    /// Starts a Job for `run` with `input_json` as its `ORDER_LIMITS_INPUT`.
    async fn launch(&self, run: &OrderRun, input_json: &str) -> Result<LaunchInfo, LaunchError>;
    /// Deletes the Job `name`; one already gone counts as deleted.
    async fn delete(&self, name: &str) -> Result<(), LaunchError>;
}

/// Starts nothing; for a service without `PREP_IMAGE`.
pub struct NoopOrderJobLauncher;

#[async_trait]
impl OrderJobLauncher for NoopOrderJobLauncher {
    async fn launch(&self, run: &OrderRun, _input_json: &str) -> Result<LaunchInfo, LaunchError> {
        debug!(
            run_id = run.id,
            "no PREP_IMAGE is set: no order-limit Job started"
        );
        Err(LaunchError("no PREP_IMAGE is set".to_owned()))
    }

    async fn delete(&self, _name: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

/// Starts each order-limit run as a Kubernetes Job.
pub struct KubeOrderJobLauncher {
    jobs: Api<Job>,
    settings: JobSettings,
    order: OrderJobSettings,
}

impl KubeOrderJobLauncher {
    /// A launcher creating Jobs through `client`.
    pub fn new(
        client: kube::Client,
        settings: JobSettings,
        order: OrderJobSettings,
    ) -> KubeOrderJobLauncher {
        KubeOrderJobLauncher {
            jobs: Api::namespaced(client, &settings.namespace),
            settings,
            order,
        }
    }
}

#[async_trait]
impl OrderJobLauncher for KubeOrderJobLauncher {
    async fn launch(&self, run: &OrderRun, input_json: &str) -> Result<LaunchInfo, LaunchError> {
        let token = UploadToken::generate()?;
        let name = job_name_with(ORDER_JOB_PREFIX, run.id)?;
        let job = build_order_job(&self.settings, &self.order, run, &name, input_json, &token);
        create_job(&self.jobs, &name, &job, &token).await?;
        crate::metrics::order_limit_job_started();
        info!(job_name = %name, run_id = run.id, ticker = %run.ticker,
              exchange_mic = %run.exchange_mic, trigger = %run.trigger, "order-limit Job created");
        Ok(LaunchInfo {
            job_name: Some(name),
            upload_token_hash: Some(token.hash()),
            image: Some(self.settings.image.clone()),
        })
    }

    async fn delete(&self, name: &str) -> Result<(), LaunchError> {
        delete_job(&self.jobs, name).await
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::launcher::JOB_TTL;

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 8, 0, 0)
            .single()
            .expect("instant")
    }

    pub(crate) fn run() -> OrderRun {
        OrderRun {
            id: 9,
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            trigger: "enabled".into(),
            trigger_key: None,
            attempt: 1,
            retry_of: None,
            status: "running".into(),
            detail: None,
            uploads: 0,
            limit_version_id: None,
            job_name: None,
            upload_token_hash: None,
            image: None,
            queued_at: at(),
            started_at: at(),
            run_after: at(),
            finished_at: None,
        }
    }

    fn settings() -> JobSettings {
        JobSettings {
            image: "registry/nexus-analyst-prep:0.3.0".into(),
            namespace: "analyst".into(),
            timeout: Duration::from_secs(1800),
            upload_url: "http://analyst/kernels".into(),
            secret_name: crate::launcher::PREP_SECRET.into(),
            ttl: JOB_TTL,
            cpu_request: "1".into(),
            memory_request: "2Gi".into(),
            memory_limit: "4Gi".into(),
        }
    }

    fn order_settings() -> OrderJobSettings {
        OrderJobSettings {
            upload_url: "http://analyst/order-limits".into(),
            model: "opus".into(),
            budget_usd: "5".into(),
            max_turns: 60,
            timeout: Duration::from_secs(2400),
        }
    }

    fn job() -> Job {
        let token = UploadToken::generate().expect("token");
        build_order_job(
            &settings(),
            &order_settings(),
            &run(),
            "analyst-order-limits-9-abc",
            "{}",
            &token,
        )
    }

    fn history_row(i: usize) -> Value {
        let moves: Vec<Value> = ["5m", "15m", "30m", "60m", "120m", "close"]
            .iter()
            .map(|horizon| json!({"horizon": horizon, "at": "2026-01-01T09:05:00Z", "pct": "0.1797"}))
            .collect();
        json!({
            "news_id": format!("news-{i:04}"),
            "published_at": "2026-01-01T09:00:00Z",
            "title": "Company announces a 100 MW order with a long title to give the row some weight",
            "kind": "firm",
            "value": {"amount": "100", "unit": "MW"},
            "move_pct": "0.5",
            "release_session": "intraday",
            "reaction_date": "2026-01-01",
            "moves": moves,
            "excluded": null,
        })
    }

    /// An input with `rows` history rows (`news-0000` the newest) of which
    /// `left_out` were already left out, and a profile with every part
    /// [`fit`] can drop.
    fn sized_input(rows: usize, left_out: usize) -> OrderLimitsInput {
        OrderLimitsInput {
            mode: "order_limits".into(),
            run_id: 9,
            trigger: "manual".into(),
            now: "2026-12-07T08:00:00Z".into(),
            company: json!({"ticker": "AAA", "exchange_mic": "XSTO"}),
            history: json!({
                "as_of": "2026-12-07T08:00:00Z",
                "rows": (0..rows).map(history_row).collect::<Vec<_>>(),
                "rows_left_out": left_out,
                "exclusions": {},
                "not_orders": 0,
            }),
            current: json!({"state": "declined"}),
            checks: json!({"min_past_orders": 5}),
            profile: Some(json!({
                "sections": {
                    "business": {"summary": "x".repeat(2_000)},
                    "announcements_summary": {"text": "y".repeat(5_000)},
                },
                "derived": {"insider_transactions": [{"note": "z".repeat(3_000)}]},
            })),
            reports: vec![json!({"kind": "annual", "news_id": "r1"})],
            uploads_allowed: 3,
        }
    }

    fn rows_of(input: &OrderLimitsInput) -> Vec<String> {
        input.history["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["news_id"].as_str().expect("id").to_owned())
            .collect()
    }

    #[test]
    fn an_input_under_the_limit_is_left_alone() {
        let mut input = sized_input(10, 0);
        let before = input.clone();
        assert!(fit(&mut input, MAX_ORDER_LIMITS_INPUT_BYTES).is_empty());
        assert_eq!(input, before);
    }

    /// The Vestas case (NEX-366): 300 rows with their moves were over the
    /// limit on their own. The profile's long parts go first, then the
    /// oldest rows, and the newest rows and the rest of the profile stay.
    #[test]
    fn a_long_history_loses_its_oldest_rows_and_fits() {
        let mut input = sized_input(MAX_HISTORY_ROWS, 646);
        assert!(input_size(&input) > MAX_ORDER_LIMITS_INPUT_BYTES);
        let trimmed = fit(&mut input, MAX_ORDER_LIMITS_INPUT_BYTES);

        assert!(input_size(&input) <= MAX_ORDER_LIMITS_INPUT_BYTES);
        assert_eq!(
            trimmed.dropped,
            [
                "profile.announcements_summary",
                "profile.derived.insider_transactions",
                "history.rows"
            ]
        );
        let kept = rows_of(&input);
        assert_eq!(kept.len(), MAX_HISTORY_ROWS - trimmed.rows);
        assert!(trimmed.rows > 0);
        assert_eq!(kept[0], "news-0000", "the newest row is kept");
        assert_eq!(
            kept.last().map(String::as_str),
            Some(format!("news-{:04}", kept.len() - 1).as_str()),
            "only the oldest rows are dropped"
        );
        assert_eq!(
            input.history["rows_left_out"].as_u64(),
            Some(646 + trimmed.rows as u64)
        );
        let profile = input.profile.as_ref().expect("the profile stays");
        assert!(profile["sections"].get("business").is_some());
        assert_eq!(profile["derived"]["insider_transactions"], json!([]));
        // Not one row more than needed: the next row would not have fitted.
        let mut one_more = input.clone();
        one_more.history["rows"]
            .as_array_mut()
            .expect("rows")
            .push(history_row(kept.len()));
        assert!(input_size(&one_more) > MAX_ORDER_LIMITS_INPUT_BYTES);
    }

    #[test]
    fn trimming_the_profile_alone_keeps_every_row() {
        let mut input = sized_input(20, 0);
        let limit = input_size(&input) - 1_000;
        let trimmed = fit(&mut input, limit);
        assert_eq!(trimmed.dropped, ["profile.announcements_summary"]);
        assert_eq!(trimmed.rows, 0);
        assert_eq!(rows_of(&input).len(), 20);
        assert_eq!(input.history["rows_left_out"].as_u64(), Some(0));
    }

    #[test]
    fn the_profile_goes_last_and_the_rest_is_never_touched() {
        let mut input = sized_input(5, 0);
        input.reports = vec![json!({"title": "r".repeat(5_000)})];
        let trimmed = fit(&mut input, 4_000);
        assert_eq!(
            trimmed.dropped,
            [
                "profile.announcements_summary",
                "profile.derived.insider_transactions",
                "history.rows",
                "profile"
            ]
        );
        assert!(rows_of(&input).is_empty());
        assert_eq!(input.history["rows_left_out"].as_u64(), Some(5));
        assert!(input.profile.is_none());
        assert_eq!(input.company["ticker"], "AAA");
        assert_eq!(input.reports.len(), 1);
        assert!(input_size(&input) > 4_000, "nothing is left to drop");
    }

    #[test]
    fn only_announcements_after_the_newest_version_are_served() {
        use crate::orders::parse::{OrderKind, Parsed};
        let row = |id: &str, day: u32| HistoryRow {
            news_id: id.to_owned(),
            published_at: Utc
                .with_ymd_and_hms(2026, 12, day, 9, 0, 0)
                .single()
                .expect("instant"),
            title: "t".to_owned(),
            kind: OrderKind::Firm,
            value: None,
            parsed: Parsed::NotAnOrder,
            move_pct: None,
            release_session: None,
            reaction_date: None,
            moves: Vec::new(),
            excluded: None,
        };
        let history = History {
            as_of: at(),
            rows: vec![row("new", 6), row("edge", 3), row("old", 1)],
            exclusions: BTreeMap::new(),
            not_orders: 0,
        };
        let company = Company {
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            name: None,
            mfn_slug: None,
            isin: None,
            currency: "SEK".into(),
        };
        let since = Utc.with_ymd_and_hms(2026, 12, 3, 9, 0, 0).single();
        let input = order_limits_input(
            &run(),
            &company,
            &history,
            json!({}),
            &CheckSettings::default(),
            None,
            &[],
            since,
            at(),
        );
        assert_eq!(rows_of(&input), ["new"]);
        assert_eq!(input.history["rows_seen_before"], 2);
        assert_eq!(input.history["since"], "2026-12-03T09:00:00Z");
        let all = order_limits_input(
            &run(),
            &company,
            &history,
            json!({}),
            &CheckSettings::default(),
            None,
            &[],
            None,
            at(),
        );
        assert_eq!(rows_of(&all).len(), 3);
        assert!(all.history["since"].is_null());
    }

    #[test]
    fn an_order_limit_job_is_matched_by_no_other_watcher() {
        let job = job();
        assert!(is_order_job(&job));
        assert_eq!(order_run_id_of(&job), Some(9));
        assert!(!crate::profile::job::is_profile_job(&job));
        assert_eq!(crate::profile::job::profile_run_id_of(&job), None);
        assert_eq!(crate::prep_watch::run_id_of(&job), None);
        assert_eq!(
            job.spec.as_ref().and_then(|s| s.active_deadline_seconds),
            Some(2400)
        );
    }

    /// The exact environment of an order-limit Job, extending the profile
    /// Jobs' test: the Claude subscription token from the secret, never
    /// `ANTHROPIC_API_KEY`, no Linear key, no whole secret.
    #[test]
    fn the_environment_holds_only_what_the_job_needs() {
        let job = job();
        let container = &job
            .spec
            .as_ref()
            .expect("spec")
            .template
            .spec
            .as_ref()
            .expect("pod")
            .containers[0];
        let mut names: Vec<&str> = container
            .env
            .as_ref()
            .expect("env")
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ORDER_LIMITS_INPUT",
                "ORDER_LIMITS_MAX_BUDGET_USD",
                "ORDER_LIMITS_MAX_TURNS",
                "ORDER_LIMITS_MODEL",
                "PREP_UPLOAD_TOKEN",
                "PREP_UPLOAD_URL",
            ]
        );
        assert!(container.env_from.is_none());
        let value = |name: &str| {
            container
                .env
                .iter()
                .flatten()
                .find(|e| e.name == name)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            value("PREP_UPLOAD_URL").as_deref(),
            Some("http://analyst/order-limits")
        );
        assert_eq!(value("ORDER_LIMITS_MODEL").as_deref(), Some("opus"));
        assert_eq!(value("ORDER_LIMITS_MAX_BUDGET_USD").as_deref(), Some("5"));
        assert_eq!(value("ORDER_LIMITS_MAX_TURNS").as_deref(), Some("60"));
        let json = serde_json::to_string(&job).expect("json").to_lowercase();
        assert!(!json.contains("linear"), "{json}");
        assert!(!json.contains("anthropic_api_key"), "{json}");
    }
}
