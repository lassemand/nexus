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
use super::history::History;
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
/// The most past order announcements the input carries, newest first. With
/// their minute-bar moves a row is about 430 bytes, so this keeps the input
/// far below the 128 KiB Linux allows one environment string (NEX-366).
pub const MAX_HISTORY_ROWS: usize = 100;
/// The most bytes `ORDER_LIMITS_INPUT` may have: Linux refuses one environment
/// string over 128 KiB, so a larger input fails the run instead of a Job that
/// cannot start.
pub const MAX_ORDER_LIMITS_INPUT_BYTES: usize = 120_000;

/// Encodes the input for `ORDER_LIMITS_INPUT`, or says why it cannot be used:
/// it does not encode, or it is over [`MAX_ORDER_LIMITS_INPUT_BYTES`].
pub fn encode_input(input: &OrderLimitsInput) -> Result<String, String> {
    let json = serde_json::to_string(input)
        .map_err(|error| format!("cannot encode ORDER_LIMITS_INPUT: {error}"))?;
    if json.len() > MAX_ORDER_LIMITS_INPUT_BYTES {
        return Err(format!(
            "ORDER_LIMITS_INPUT is {} bytes, over the {MAX_ORDER_LIMITS_INPUT_BYTES} one environment variable can hold",
            json.len()
        ));
    }
    Ok(json)
}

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

/// Builds the input of a run.
#[allow(clippy::too_many_arguments)]
pub fn order_limits_input(
    run: &OrderRun,
    company: &Company,
    history: &History,
    current: Value,
    checks: &CheckSettings,
    profile: Option<Value>,
    reports: &[LatestReport],
    now: DateTime<Utc>,
) -> OrderLimitsInput {
    let rows: Vec<Value> = history
        .rows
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
            "rows_left_out": history.rows.len().saturating_sub(MAX_HISTORY_ROWS),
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

    fn vestas_like_row(i: usize) -> crate::orders::history::HistoryRow {
        use crate::orders::history::{HistoryRow, PostMove};
        use crate::orders::parse::{OrderKind, Parsed};
        let published_at = at() - chrono::Duration::days(i64::try_from(i).unwrap_or(0));
        HistoryRow {
            news_id: format!("news-{i:05}"),
            published_at,
            title: "Company announces a 100 MW order with a long title to give the row some weight"
                .to_owned(),
            kind: OrderKind::Firm,
            value: None,
            parsed: Parsed::NotAnOrder,
            move_pct: Some("0.5".parse().expect("decimal")),
            release_session: Some("intraday".to_owned()),
            reaction_date: Some(published_at.date_naive()),
            moves: ["5m", "15m", "30m", "60m", "120m", "close"]
                .iter()
                .map(|horizon| PostMove {
                    horizon: (*horizon).to_owned(),
                    at: published_at,
                    pct: "0.1797".parse().expect("decimal"),
                })
                .collect(),
            excluded: None,
            only_several: false,
        }
    }

    fn company() -> Company {
        Company {
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            name: None,
            mfn_slug: None,
            isin: None,
            currency: "SEK".into(),
        }
    }

    #[test]
    fn a_full_history_with_a_large_profile_fits_one_environment_variable() {
        let history = History {
            as_of: at(),
            rows: (0..MAX_HISTORY_ROWS + 200).map(vestas_like_row).collect(),
            exclusions: BTreeMap::new(),
            not_orders: 0,
        };
        let profile = json!({
            "sections": {"announcements_summary": {"text": "y".repeat(20_000)}},
            "derived": {"insider_transactions": [{"note": "z".repeat(20_000)}]},
        });
        let input = order_limits_input(
            &run(),
            &company(),
            &history,
            json!({}),
            &CheckSettings::default(),
            Some(profile),
            &[],
            at(),
        );
        assert_eq!(
            input.history["rows"].as_array().map(Vec::len),
            Some(MAX_HISTORY_ROWS)
        );
        assert_eq!(input.history["rows_left_out"], 200);
        let json = encode_input(&input).expect("fits");
        assert!(
            json.len() <= MAX_ORDER_LIMITS_INPUT_BYTES,
            "the rows and a 40 KB profile fit: {} bytes",
            json.len()
        );
    }

    #[test]
    fn an_input_over_the_limit_is_refused_with_its_size() {
        let empty = History {
            as_of: at(),
            rows: Vec::new(),
            exclusions: BTreeMap::new(),
            not_orders: 0,
        };
        let mut input = order_limits_input(
            &run(),
            &company(),
            &empty,
            json!({}),
            &CheckSettings::default(),
            None,
            &[],
            at(),
        );
        input.profile = Some(json!({"text": "x".repeat(MAX_ORDER_LIMITS_INPUT_BYTES)}));
        let detail = encode_input(&input).expect_err("too large");
        assert!(detail.contains("bytes, over the 120000"), "{detail}");
        input.profile = None;
        assert!(encode_input(&input).is_ok());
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
