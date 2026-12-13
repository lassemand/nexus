//! The profile Job: its input document, its Kubernetes spec and the launcher.
//!
//! A profile Job runs the preparation image with `PROFILE_MODE=static`, in the
//! same sandbox as a preparation Job ([`crate::launcher::assemble_job`]) and
//! under the same `analyst-prep` NetworkPolicy. It differs in its labels: it
//! carries [`PROFILE_RUN_ID_LABEL`] and not the preparation's run id label, so
//! the preparation watcher never mistakes it for a preparation.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use k8s_openapi::api::batch::v1::Job;
use kube::Api;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, info};

use super::runs::ProfileRun;
use super::Fact;
use crate::launcher::{
    assemble_job, create_job, delete_job, env, job_name_with, JobPlan, JobSettings, UploadToken,
};
use crate::metrics;
use crate::schedule::{Announcement, Company, LatestReport};
use crate::scheduler::{LaunchError, LaunchInfo};

/// The label that marks a Job as a profile Job.
pub const PROFILE_KIND_LABEL: &str = "analyst-prep/kind";
/// The value of [`PROFILE_KIND_LABEL`] on a profile Job.
pub const PROFILE_KIND: &str = "profile";
/// The label holding the `profile_runs` id a Job works for.
pub const PROFILE_RUN_ID_LABEL: &str = "analyst-prep/profile-run-id";
/// The selector of profile Jobs.
pub const PROFILE_JOB_SELECTOR: &str =
    "app.kubernetes.io/name=analyst-prep,analyst-prep/kind=profile";
/// The prefix of a profile Job's name.
pub const PROFILE_JOB_PREFIX: &str = "analyst-profile";

/// What a kind of profile Job is run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileKindSettings {
    /// The Job's `activeDeadlineSeconds`.
    pub timeout: Duration,
    /// The model Claude Code uses.
    pub model: String,
    /// The Claude Code budget in USD.
    pub budget_usd: String,
    /// Claude Code's turn limit.
    pub max_turns: u32,
}

/// How the profile Jobs differ from the preparation Jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileJobSettings {
    /// Where a profile Job uploads its facts (`PROFILE_UPLOAD_URL`).
    pub upload_url: String,
    /// The static profile Job (`PROFILE_STATIC_*`).
    pub static_run: ProfileKindSettings,
    /// The dynamic and section Jobs (`PROFILE_DYNAMIC_*`).
    pub dynamic_run: ProfileKindSettings,
}

impl ProfileJobSettings {
    /// The settings of a run of `kind` (`static`, `dynamic` or `section`).
    pub fn for_kind(&self, kind: &str) -> &ProfileKindSettings {
        if kind == "static" {
            &self.static_run
        } else {
            &self.dynamic_run
        }
    }
}

/// `PROFILE_INPUT`, as `verdict/prep/README.md` defines it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileInput {
    /// `static`.
    pub mode: String,
    /// The company.
    pub company: ProfileCompany,
    /// The languages the company's country publishes in.
    pub languages: Vec<String>,
    /// The newest annual and interim report releases, every language copy.
    pub reports: Vec<ProfileReport>,
    /// The current profile by section and key, when there is one, so a refresh
    /// updates it.
    pub current_profile: Option<Value>,
    /// The one section a `section` run refreshes.
    #[serde(default)]
    pub section: Option<String>,
    /// For a dynamic or section run: when the profile was last refreshed, the
    /// start of the `announcements` (RFC 3339).
    #[serde(default)]
    pub since: Option<String>,
    /// For a dynamic or section run: the company's announcements since `since`,
    /// newest first.
    #[serde(default)]
    pub announcements: Vec<ProfileAnnouncement>,
    /// When the run started (RFC 3339).
    pub started_at: String,
}

/// One of `PROFILE_INPUT.announcements`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileAnnouncement {
    /// MFN's news id.
    pub news_id: String,
    /// The language of the copy.
    pub lang: String,
    /// The title.
    pub title: String,
    /// When it was published (RFC 3339).
    pub published_at: String,
    /// The release's URL.
    pub url: String,
}

/// `PROFILE_INPUT.company`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCompany {
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The company's name, the ticker when none is registered.
    pub name: String,
    /// The ISIN, when registered.
    pub isin: Option<String>,
    /// The MFN slug, when the company has one.
    pub mfn_slug: Option<String>,
    /// The trading currency.
    pub currency: String,
    /// The company's MFN news page, when it has a slug.
    pub news_url: Option<String>,
}

/// One of `PROFILE_INPUT.reports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileReport {
    /// `annual` or `interim`.
    pub kind: String,
    /// MFN's news id.
    pub news_id: String,
    /// The language of the copy.
    pub lang: String,
    /// The title.
    pub title: String,
    /// When it was published (RFC 3339).
    pub published_at: String,
    /// The release's URL.
    pub url: String,
}

/// The current profile as `PROFILE_INPUT.current_profile`: `{section: {key:
/// {value, source_name, source_url, as_of}}}`, or `None` for no facts.
pub fn current_profile(facts: &[Fact]) -> Option<Value> {
    if facts.is_empty() {
        return None;
    }
    let mut sections: BTreeMap<&str, BTreeMap<&str, Value>> = BTreeMap::new();
    for fact in facts {
        sections.entry(&fact.section).or_default().insert(
            &fact.key,
            serde_json::json!({
                "value": fact.value,
                "source_name": fact.source_name,
                "source_url": fact.source_url,
                "as_of": fact.as_of.map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true)),
            }),
        );
    }
    serde_json::to_value(sections).ok()
}

/// Builds `PROFILE_INPUT` for a static run.
pub fn profile_input(
    company: &Company,
    reports: &[LatestReport],
    current: Option<Value>,
    started_at: DateTime<Utc>,
) -> ProfileInput {
    let slug = company.mfn_slug.clone().filter(|slug| !slug.is_empty());
    let languages = model::nordic::country_for_mic(&company.exchange_mic)
        .map(|country| {
            country
                .languages
                .iter()
                .map(|lang| lang.code().to_owned())
                .collect()
        })
        .unwrap_or_default();
    ProfileInput {
        mode: "static".to_owned(),
        company: ProfileCompany {
            ticker: company.ticker.clone(),
            exchange_mic: company.exchange_mic.clone(),
            name: company
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| company.ticker.clone()),
            isin: company.isin.clone().filter(|isin| !isin.is_empty()),
            news_url: slug
                .as_ref()
                .map(|slug| format!("https://mfn.se/all/a/{slug}")),
            mfn_slug: slug,
            currency: company.currency.clone(),
        },
        languages,
        reports: reports
            .iter()
            .map(|report| ProfileReport {
                kind: report.kind.clone(),
                news_id: report.news_id.clone(),
                lang: report.lang.clone(),
                title: report.title.clone(),
                published_at: report
                    .published_at
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
                url: report.url.clone(),
            })
            .collect(),
        current_profile: current,
        section: None,
        since: None,
        announcements: Vec::new(),
        started_at: started_at.to_rfc3339_opts(SecondsFormat::Secs, true),
    }
}

/// Builds `PROFILE_INPUT` for a dynamic run (`section` is `None`) or a section
/// run: the company, the current profile and the announcements since `since`.
pub fn dynamic_input(
    company: &Company,
    section: Option<&str>,
    announcements: &[Announcement],
    current: Option<Value>,
    since: DateTime<Utc>,
    started_at: DateTime<Utc>,
) -> ProfileInput {
    let mut input = profile_input(company, &[], current, started_at);
    input.mode = if section.is_some() {
        "section"
    } else {
        "dynamic"
    }
    .to_owned();
    input.section = section.map(str::to_owned);
    input.since = Some(since.to_rfc3339_opts(SecondsFormat::Secs, true));
    input.announcements = announcements
        .iter()
        .map(|announcement| ProfileAnnouncement {
            news_id: announcement.news_id.clone(),
            lang: announcement.lang.clone(),
            title: announcement.title.clone(),
            published_at: announcement
                .published_at
                .to_rfc3339_opts(SecondsFormat::Secs, true),
            url: announcement.url.clone(),
        })
        .collect();
    input
}

/// The Job for a profile run.
pub fn build_profile_job(
    settings: &JobSettings,
    profile: &ProfileJobSettings,
    run: &ProfileRun,
    name: &str,
    input_json: &str,
    token: &UploadToken,
) -> Job {
    let labels = BTreeMap::from([
        (PROFILE_KIND_LABEL.to_owned(), PROFILE_KIND.to_owned()),
        (PROFILE_RUN_ID_LABEL.to_owned(), run.id.to_string()),
    ]);
    let annotations = BTreeMap::from([
        ("analyst-prep/ticker".to_owned(), run.ticker.clone()),
        (
            "analyst-prep/exchange-mic".to_owned(),
            run.exchange_mic.clone(),
        ),
        ("analyst-prep/profile-kind".to_owned(), run.kind.clone()),
        (
            "analyst-prep/profile-trigger".to_owned(),
            run.trigger.clone(),
        ),
    ]);
    let kind = profile.for_kind(&run.kind);
    let mut vars = vec![
        env("PREP_UPLOAD_URL", &profile.upload_url),
        env("PREP_UPLOAD_TOKEN", token.expose()),
        env("PROFILE_MODE", &run.kind),
        env("PROFILE_INPUT", input_json),
        env("PROFILE_MODEL", &kind.model),
        env("PROFILE_MAX_BUDGET_USD", &kind.budget_usd),
        env("PROFILE_MAX_TURNS", &kind.max_turns.to_string()),
    ];
    if let Some(section) = &run.section {
        vars.push(env("PROFILE_SECTION", section));
    }
    assemble_job(
        settings,
        name,
        JobPlan {
            labels,
            annotations,
            env: vars,
            timeout: kind.timeout,
        },
    )
}

/// The run id a profile Job works for, from its label.
pub fn profile_run_id_of(job: &Job) -> Option<i64> {
    job.metadata
        .labels
        .as_ref()?
        .get(PROFILE_RUN_ID_LABEL)?
        .parse()
        .ok()
}

/// Whether a Job is a profile Job.
pub fn is_profile_job(job: &Job) -> bool {
    job.metadata.labels.as_ref().is_some_and(|labels| {
        labels.get(PROFILE_KIND_LABEL).map(String::as_str) == Some(PROFILE_KIND)
    })
}

/// Starts the Job of a claimed profile run.
#[async_trait]
pub trait ProfileLauncher: Send + Sync {
    /// Starts a Job for `run` with `input_json` as its `PROFILE_INPUT`.
    async fn launch(&self, run: &ProfileRun, input_json: &str) -> Result<LaunchInfo, LaunchError>;

    /// Deletes the Job `name` and its pod. A Job that is already gone counts as
    /// deleted.
    async fn delete_profile_job(&self, name: &str) -> Result<(), LaunchError>;
}

/// Starts nothing; for a service without `PREP_IMAGE`.
pub struct NoopProfileLauncher;

#[async_trait]
impl ProfileLauncher for NoopProfileLauncher {
    async fn launch(&self, run: &ProfileRun, _input_json: &str) -> Result<LaunchInfo, LaunchError> {
        debug!(
            run_id = run.id,
            "no profile Job image is set: nothing started"
        );
        Err(LaunchError("no PREP_IMAGE is set".to_owned()))
    }

    async fn delete_profile_job(&self, _name: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

/// Starts each profile run as a Kubernetes Job.
pub struct KubeProfileLauncher {
    jobs: Api<Job>,
    settings: JobSettings,
    profile: ProfileJobSettings,
}

impl KubeProfileLauncher {
    /// A launcher creating Jobs through `client`.
    pub fn new(
        client: kube::Client,
        settings: JobSettings,
        profile: ProfileJobSettings,
    ) -> KubeProfileLauncher {
        KubeProfileLauncher {
            jobs: Api::namespaced(client, &settings.namespace),
            settings,
            profile,
        }
    }
}

#[async_trait]
impl ProfileLauncher for KubeProfileLauncher {
    async fn launch(&self, run: &ProfileRun, input_json: &str) -> Result<LaunchInfo, LaunchError> {
        let token = UploadToken::generate()?;
        let name = job_name_with(PROFILE_JOB_PREFIX, run.id)?;
        let job = build_profile_job(
            &self.settings,
            &self.profile,
            run,
            &name,
            input_json,
            &token,
        );
        create_job(&self.jobs, &name, &job, &token).await?;
        metrics::profile_job_started();
        info!(
            job_name = %name,
            run_id = run.id,
            ticker = %run.ticker,
            exchange_mic = %run.exchange_mic,
            kind = %run.kind,
            trigger = %run.trigger,
            "profile Job created"
        );
        Ok(LaunchInfo {
            job_name: Some(name),
            upload_token_hash: Some(token.hash()),
            image: Some(self.settings.image.clone()),
        })
    }

    async fn delete_profile_job(&self, name: &str) -> Result<(), LaunchError> {
        delete_job(&self.jobs, name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::JOB_TTL;
    use chrono::TimeZone;
    use serde_json::json;

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, 8, 0, 0)
            .single()
            .expect("valid instant")
    }

    fn run() -> ProfileRun {
        ProfileRun {
            id: 7,
            ticker: "VOLV B".into(),
            exchange_mic: "XSTO".into(),
            kind: "static".into(),
            section: None,
            trigger: "backfill".into(),
            status: "running".into(),
            detail: None,
            job_name: None,
            upload_token_hash: None,
            image: None,
            claude_code_version: None,
            model: None,
            cpu_seconds: None,
            memory_peak_bytes: None,
            wall_seconds: None,
            claude_seconds: None,
            turns: None,
            input_tokens: None,
            output_tokens: None,
            facts_stored: None,
            facts_unchanged: None,
            queued_at: at(7),
            started_at: at(7),
            finished_at: None,
            trigger_key: None,
        }
    }

    fn job_settings() -> JobSettings {
        JobSettings {
            image: "registry/nexus-analyst-prep:0.2.0".into(),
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

    fn profile_settings() -> ProfileJobSettings {
        ProfileJobSettings {
            upload_url: "http://analyst/profiles".into(),
            static_run: ProfileKindSettings {
                timeout: Duration::from_secs(2700),
                model: "opus".into(),
                budget_usd: "10".into(),
                max_turns: 80,
            },
            dynamic_run: ProfileKindSettings {
                timeout: Duration::from_secs(1800),
                model: "sonnet".into(),
                budget_usd: "3".into(),
                max_turns: 60,
            },
        }
    }

    #[test]
    fn a_profile_job_is_marked_and_a_preparation_job_is_not() {
        let token = UploadToken::generate().expect("token");
        let job = build_profile_job(
            &job_settings(),
            &profile_settings(),
            &run(),
            "analyst-profile-7-abcdef",
            "{}",
            &token,
        );
        assert!(is_profile_job(&job));
        assert_eq!(profile_run_id_of(&job), Some(7));
        assert_eq!(crate::prep_watch::run_id_of(&job), None);
        let spec = job.spec.as_ref().expect("spec");
        assert_eq!(spec.active_deadline_seconds, Some(2700));
        let mut prep = job.clone();
        prep.metadata.labels = Some(BTreeMap::from([(
            crate::launcher::RUN_ID_LABEL.to_owned(),
            "7".to_owned(),
        )]));
        assert!(!is_profile_job(&prep));
        assert_eq!(profile_run_id_of(&prep), None);
    }

    fn env_names(job: &Job) -> Vec<String> {
        let mut names: Vec<String> = job
            .spec
            .iter()
            .filter_map(|spec| spec.template.spec.as_ref())
            .flat_map(|pod| pod.containers.iter())
            .flat_map(|container| container.env.iter().flatten())
            .map(|var| var.name.clone())
            .collect();
        names.sort();
        names
    }

    fn value_of(job: &Job, name: &str) -> Option<String> {
        job.spec
            .iter()
            .filter_map(|spec| spec.template.spec.as_ref())
            .flat_map(|pod| pod.containers.iter())
            .flat_map(|container| container.env.iter().flatten())
            .find(|var| var.name == name)
            .and_then(|var| var.value.clone())
    }

    /// Every kind of profile Job: its exact environment (what differs is the
    /// mode, the model, the budget, the turns and, for a section, the section),
    /// its deadline, that it gets the Claude subscription token from the secret
    /// and never `ANTHROPIC_API_KEY`, and that no Linear key or setting and no
    /// whole secret reaches it.
    #[test]
    fn every_profile_job_gets_only_its_own_environment_and_never_a_linear_key() {
        let token = UploadToken::generate().expect("token");
        let mut dynamic = run();
        dynamic.kind = "dynamic".into();
        dynamic.trigger = "schedule".into();
        let mut section = run();
        section.kind = "section".into();
        section.section = Some("board".into());
        section.trigger = "event".into();
        let always = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "PREP_UPLOAD_TOKEN",
            "PREP_UPLOAD_URL",
            "PROFILE_INPUT",
            "PROFILE_MAX_BUDGET_USD",
            "PROFILE_MAX_TURNS",
            "PROFILE_MODE",
            "PROFILE_MODEL",
        ];
        let cases = [
            (run(), None, "static", "opus", "10", "80", 2700),
            (dynamic, None, "dynamic", "sonnet", "3", "60", 1800),
            (section, Some("board"), "section", "sonnet", "3", "60", 1800),
        ];
        for (run, section, mode, model, budget, turns, deadline) in cases {
            let job = build_profile_job(
                &job_settings(),
                &profile_settings(),
                &run,
                "analyst-profile-7-abcdef",
                "{}",
                &token,
            );
            let mut expected: Vec<&str> = always.to_vec();
            expected.extend(section.map(|_| "PROFILE_SECTION"));
            expected.sort_unstable();
            assert_eq!(
                env_names(&job),
                expected,
                "{mode}: the whole environment, nothing the analyst itself holds"
            );
            assert_eq!(value_of(&job, "PROFILE_MODE").as_deref(), Some(mode));
            assert_eq!(value_of(&job, "PROFILE_MODEL").as_deref(), Some(model));
            assert_eq!(
                value_of(&job, "PROFILE_MAX_BUDGET_USD").as_deref(),
                Some(budget)
            );
            assert_eq!(value_of(&job, "PROFILE_MAX_TURNS").as_deref(), Some(turns));
            assert_eq!(value_of(&job, "PROFILE_SECTION").as_deref(), section);
            assert_eq!(
                job.spec
                    .as_ref()
                    .and_then(|spec| spec.active_deadline_seconds),
                Some(deadline),
                "{mode}"
            );
            let json = serde_json::to_string(&job).expect("json").to_lowercase();
            assert!(!json.contains("linear"), "{mode}: {json}");
            assert!(!json.contains("anthropic_api_key"), "{mode}: {json}");
            let container = &job
                .spec
                .as_ref()
                .expect("spec")
                .template
                .spec
                .as_ref()
                .expect("pod")
                .containers[0];
            assert!(
                container.env_from.is_none(),
                "{mode}: no whole secret or config map is mounted as environment"
            );
            let secrets: Vec<_> = container
                .env
                .iter()
                .flatten()
                .filter_map(|var| var.value_from.as_ref()?.secret_key_ref.as_ref())
                .map(|secret| (secret.name.as_str(), secret.key.as_str()))
                .collect();
            assert_eq!(
                secrets,
                [(
                    crate::launcher::PREP_SECRET,
                    crate::launcher::OAUTH_TOKEN_KEY
                )],
                "{mode}"
            );
        }
    }

    #[test]
    fn the_logged_profile_job_has_no_token() {
        let token = UploadToken::generate().expect("token");
        let job = build_profile_job(
            &job_settings(),
            &profile_settings(),
            &run(),
            "analyst-profile-7-abcdef",
            "{}",
            &token,
        );
        let json = serde_json::to_string(&crate::launcher::redacted(&job)).expect("json");
        assert!(!json.contains(token.expose()));
        assert!(json.contains("<redacted>"));
    }

    #[test]
    fn the_current_profile_is_keyed_by_section_and_key() {
        assert_eq!(current_profile(&[]), None);
        let fact = |section: &str, key: &str, as_of: Option<DateTime<Utc>>| Fact {
            id: 1,
            section: section.into(),
            key: key.into(),
            value: json!("v"),
            source_name: "annual report".into(),
            source_url: None,
            as_of,
            as_of_precision: None,
            known_from: None,
            timeless: true,
            observed_at: at(1),
            run_id: 1,
            superseded_at: None,
        };
        let profile = current_profile(&[
            fact("identity", "reporting_currency", None),
            fact("business", "description", Some(at(2))),
        ])
        .expect("a profile");
        assert_eq!(
            profile,
            json!({
                "business": {"description": {"value": "v", "source_name": "annual report",
                                              "source_url": null, "as_of": "2026-12-02T08:00:00Z"}},
                "identity": {"reporting_currency": {"value": "v", "source_name": "annual report",
                                                     "source_url": null, "as_of": null}}
            })
        );
    }
}
