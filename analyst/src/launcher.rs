//! The Kubernetes launcher: starts one preparation Job per run, with the
//! report's `PREP_INPUT` and a fresh upload token, and returns the Job's name
//! and the token's hash.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, EmptyDirVolumeSource, EnvVar, EnvVarSource, PodSecurityContext,
    PodSpec, PodTemplateSpec, ResourceRequirements, SeccompProfile, SecretKeySelector,
    SecurityContext, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{DeleteParams, PostParams};
use kube::Api;
use rand::rngs::OsRng;
use rand::TryRngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::metrics;
use crate::profile::input::{fit, profile_input, MAX_PREP_INPUT_BYTES};
use crate::profile::Profiles;
use crate::schedule::{Company, PastReport, SignalSchedule};
use crate::scheduler::{LaunchError, LaunchInfo, PrepLauncher, PrepRequest};

/// The label every preparation Job and its pod carry; the NetworkPolicy
/// `analyst-prep` selects it.
pub const APP_LABEL: &str = "app.kubernetes.io/name";
/// The value of [`APP_LABEL`].
pub const APP_NAME: &str = "analyst-prep";
/// The label holding the run id a Job prepares for.
pub const RUN_ID_LABEL: &str = "analyst-prep/run-id";
/// The label selector of preparation Jobs.
pub const JOB_SELECTOR: &str = "app.kubernetes.io/name=analyst-prep";
/// The secret holding `CLAUDE_CODE_OAUTH_TOKEN`, the only secret a Job sees.
pub const PREP_SECRET: &str = "analyst-prep-secret";
/// The key of the Claude subscription token in [`PREP_SECRET`], and the
/// variable a Job gets it in. A Job never gets `ANTHROPIC_API_KEY`: Claude Code
/// prefers it over the token, so a leftover key would bill the API.
pub const OAUTH_TOKEN_KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// How long a finished Job is kept, so its logs can be read.
pub const JOB_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long reading the profile may take before the preparation goes ahead
/// without it.
pub const PROFILE_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How many previous reports `PREP_INPUT` lists.
pub const PREVIOUS_REPORTS: i64 = 8;
/// The uid and gid of the prep image's user.
pub const PREP_UID: i64 = 1000;
/// How long creating a Job may take before the launch fails.
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(10);
/// Random bytes in an upload token.
pub const TOKEN_BYTES: usize = 32;

const REDACTED: &str = "<redacted>";

/// How the preparation Jobs are made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSettings {
    /// The prep image (`PREP_IMAGE`).
    pub image: String,
    /// The namespace the Jobs run in (`PREP_NAMESPACE`).
    pub namespace: String,
    /// The Job's `activeDeadlineSeconds` (`PREP_TIMEOUT`).
    pub timeout: Duration,
    /// Where the Job uploads its kernel (`PREP_UPLOAD_URL`).
    pub upload_url: String,
    /// The secret with the Claude subscription token.
    pub secret_name: String,
    /// The Job's `ttlSecondsAfterFinished`.
    pub ttl: Duration,
    /// The container's CPU request (`PREP_CPU_REQUEST`).
    pub cpu_request: String,
    /// The container's memory request (`PREP_MEMORY_REQUEST`).
    pub memory_request: String,
    /// The container's memory limit (`PREP_MEMORY_LIMIT`).
    pub memory_limit: String,
}

/// The writable scratch volumes of a Job, on a read-only root filesystem.
pub const SCRATCH_MOUNTS: [(&str, &str); 2] = [("work", "/work"), ("tmp", "/tmp")];

/// The token a Job uploads its kernel with. Its `Debug` form never shows it.
pub struct UploadToken(String);

impl UploadToken {
    /// A fresh token: [`TOKEN_BYTES`] random bytes from the OS, hex encoded.
    pub fn generate() -> Result<UploadToken, LaunchError> {
        let mut bytes = [0u8; TOKEN_BYTES];
        OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| LaunchError("no randomness for the upload token".to_owned()))?;
        Ok(UploadToken(hex::encode(bytes)))
    }

    /// The SHA-256 of the token as sent in `Authorization: Bearer`, hex encoded.
    pub fn hash(&self) -> String {
        hex::encode(Sha256::digest(self.0.as_bytes()))
    }

    /// The token itself, for the Job's environment only.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub(crate) fn scrub(&self, text: &str) -> String {
        text.replace(&self.0, REDACTED)
    }
}

impl std::fmt::Debug for UploadToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UploadToken({REDACTED})")
    }
}

/// `PREP_INPUT`, as `verdict/prep/README.md` defines it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepInput {
    /// The company.
    pub company: InputCompany,
    /// The report to prepare for.
    pub report: InputReport,
    /// The languages the company's country publishes in.
    pub languages: Vec<String>,
    /// The company's latest report releases before `prep_started_at`, newest first.
    pub previous_reports: Vec<InputPreviousReport>,
    /// The notes for the report.
    pub notes: Vec<InputNote>,
    /// When the preparation started (RFC 3339); for a test run, its cutoff.
    pub prep_started_at: String,
    /// The company's profile as of `prep_started_at`, with each fact's value,
    /// source and `as_of` (`profile::input`). Absent when the company has no
    /// profile yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<serde_json::Value>,
}

/// `PREP_INPUT.company`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputCompany {
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The company's name, the ticker when none is registered.
    pub name: String,
    /// The MFN slug.
    pub mfn_slug: String,
    /// The trading currency.
    pub currency: String,
    /// The company's MFN news page.
    pub news_url: String,
}

/// `PREP_INPUT.report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputReport {
    /// `interim` or `annual`.
    pub kind: String,
    /// The fiscal period, when known.
    pub fiscal_period: Option<String>,
    /// When the report is expected (RFC 3339).
    pub expected_at: String,
    /// Whether the calendar gave a time of day.
    pub expected_time_known: bool,
}

/// One of `PREP_INPUT.previous_reports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPreviousReport {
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

/// One of `PREP_INPUT.notes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputNote {
    /// The note's id.
    pub note_id: String,
    /// Who wrote it.
    pub author: String,
    /// When it was written (RFC 3339).
    pub created_at: String,
    /// The fiscal period it is for, if any.
    pub fiscal_period: Option<String>,
    /// The note.
    pub text: String,
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Builds `PREP_INPUT` for a request. A company without an MFN slug is an
/// error: the Job cannot download its reports.
pub fn prep_input(
    request: &PrepRequest,
    company: &Company,
    previous: &[PastReport],
    prep_started_at: DateTime<Utc>,
) -> Result<PrepInput, LaunchError> {
    let target = &request.target;
    let slug = company
        .mfn_slug
        .as_deref()
        .filter(|slug| !slug.is_empty())
        .ok_or_else(|| {
            LaunchError(format!(
                "{}:{} has no mfn_slug",
                company.ticker, company.exchange_mic
            ))
        })?;
    let languages = model::nordic::country_for_mic(&target.exchange_mic)
        .map(|country| {
            country
                .languages
                .iter()
                .map(|lang| lang.code().to_owned())
                .collect()
        })
        .unwrap_or_default();
    Ok(PrepInput {
        company: InputCompany {
            ticker: company.ticker.clone(),
            exchange_mic: company.exchange_mic.clone(),
            name: company
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| company.ticker.clone()),
            mfn_slug: slug.to_owned(),
            currency: company.currency.clone(),
            news_url: format!("https://mfn.se/all/a/{slug}"),
        },
        report: InputReport {
            kind: target.report_kind.clone(),
            fiscal_period: target.fiscal_period.clone(),
            expected_at: rfc3339(target.expected_at),
            expected_time_known: target.expected_time_known,
        },
        languages,
        previous_reports: previous
            .iter()
            .map(|report| InputPreviousReport {
                news_id: report.news_id.clone(),
                lang: report.lang.clone(),
                title: report.title.clone(),
                published_at: rfc3339(report.published_at),
                url: report.url.clone(),
            })
            .collect(),
        notes: request
            .notes
            .iter()
            .map(|note| InputNote {
                note_id: note.id.to_string(),
                author: note.author.clone(),
                created_at: rfc3339(note.created_at),
                fiscal_period: note.fiscal_period.clone(),
                text: note.text.clone(),
            })
            .collect(),
        prep_started_at: rfc3339(prep_started_at),
        profile: None,
    })
}

/// A Job name for a run: unique even when run ids start over.
pub fn job_name(run_id: i64) -> Result<String, LaunchError> {
    job_name_with(APP_NAME, run_id)
}

/// A Job name `<prefix>-<run id>-<random>`.
pub(crate) fn job_name_with(prefix: &str, run_id: i64) -> Result<String, LaunchError> {
    let mut suffix = [0u8; 3];
    OsRng
        .try_fill_bytes(&mut suffix)
        .map_err(|_| LaunchError("no randomness for the Job name".to_owned()))?;
    Ok(format!("{prefix}-{run_id}-{}", hex::encode(suffix)))
}

pub(crate) fn env(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        value_from: None,
    }
}

/// What differs between the Jobs of the preparation and of a profile: labels,
/// annotations, the environment (without the Claude token) and the deadline.
pub(crate) struct JobPlan {
    /// Labels on the Job and its pod, besides [`APP_LABEL`].
    pub labels: BTreeMap<String, String>,
    /// Annotations on the Job.
    pub annotations: BTreeMap<String, String>,
    /// The container's environment, besides the Claude token.
    pub env: Vec<EnvVar>,
    /// The Job's `activeDeadlineSeconds`.
    pub timeout: Duration,
}

/// The Job for a plan: one pod, never retried by Kubernetes, killed after the
/// timeout, no service account token, a read-only root filesystem, and no
/// secret but the Claude subscription token. Preparation and profile Jobs are both built here, so
/// they share one sandbox and the `analyst-prep` NetworkPolicy.
pub(crate) fn assemble_job(settings: &JobSettings, name: &str, plan: JobPlan) -> Job {
    let mut labels = plan.labels;
    labels.insert(APP_LABEL.to_owned(), APP_NAME.to_owned());
    let annotations = plan.annotations;
    let oauth_token = EnvVar {
        name: OAUTH_TOKEN_KEY.to_owned(),
        value: None,
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: settings.secret_name.clone(),
                key: OAUTH_TOKEN_KEY.to_owned(),
                optional: Some(false),
            }),
            ..EnvVarSource::default()
        }),
    };
    let mut env = plan.env;
    env.push(oauth_token);
    let container = Container {
        name: "prep".to_owned(),
        image: Some(settings.image.clone()),
        env: Some(env),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_owned(), Quantity(settings.cpu_request.clone())),
                (
                    "memory".to_owned(),
                    Quantity(settings.memory_request.clone()),
                ),
            ])),
            limits: Some(BTreeMap::from([(
                "memory".to_owned(),
                Quantity(settings.memory_limit.clone()),
            )])),
            ..ResourceRequirements::default()
        }),
        volume_mounts: Some(
            SCRATCH_MOUNTS
                .iter()
                .map(|(name, path)| VolumeMount {
                    name: (*name).to_owned(),
                    mount_path: (*path).to_owned(),
                    ..VolumeMount::default()
                })
                .collect(),
        ),
        security_context: Some(SecurityContext {
            read_only_root_filesystem: Some(true),
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                add: None,
            }),
            ..SecurityContext::default()
        }),
        ..Container::default()
    };
    Job {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(settings.namespace.clone()),
            labels: Some(labels.clone()),
            annotations: Some(annotations),
            ..ObjectMeta::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(0),
            active_deadline_seconds: Some(
                i64::try_from(plan.timeout.as_secs()).unwrap_or(i64::MAX),
            ),
            ttl_seconds_after_finished: Some(
                i32::try_from(settings.ttl.as_secs()).unwrap_or(i32::MAX),
            ),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..ObjectMeta::default()
                }),
                spec: Some(PodSpec {
                    restart_policy: Some("Never".to_owned()),
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(PREP_UID),
                        run_as_group: Some(PREP_UID),
                        fs_group: Some(PREP_UID),
                        seccomp_profile: Some(SeccompProfile {
                            type_: "RuntimeDefault".to_owned(),
                            localhost_profile: None,
                        }),
                        ..PodSecurityContext::default()
                    }),
                    volumes: Some(
                        SCRATCH_MOUNTS
                            .iter()
                            .map(|(name, _)| Volume {
                                name: (*name).to_owned(),
                                empty_dir: Some(EmptyDirVolumeSource::default()),
                                ..Volume::default()
                            })
                            .collect(),
                    ),
                    containers: vec![container],
                    ..PodSpec::default()
                }),
            },
            ..JobSpec::default()
        }),
        status: None,
    }
}

/// The Job for a preparation run.
pub fn build_job(
    settings: &JobSettings,
    request: &PrepRequest,
    name: &str,
    input_json: &str,
    token: &UploadToken,
) -> Job {
    let labels = BTreeMap::from([(RUN_ID_LABEL.to_owned(), request.run_id.to_string())]);
    let mut annotations = BTreeMap::from([
        (
            "analyst-prep/ticker".to_owned(),
            request.target.ticker.clone(),
        ),
        (
            "analyst-prep/exchange-mic".to_owned(),
            request.target.exchange_mic.clone(),
        ),
        (
            "analyst-prep/target-id".to_owned(),
            request.target.id.to_string(),
        ),
        (
            "analyst-prep/attempt".to_owned(),
            request.attempt.to_string(),
        ),
    ]);
    let mut variables = vec![
        env("PREP_UPLOAD_URL", &settings.upload_url),
        env("PREP_UPLOAD_TOKEN", token.expose()),
        env("PREP_INPUT", input_json),
    ];
    if let Some(test) = &request.test {
        annotations.insert(
            "analyst-prep/test-run-id".to_owned(),
            test.test_run_id.to_string(),
        );
        variables.push(env("PREP_TEST_CUTOFF", &rfc3339(test.cutoff)));
    }
    assemble_job(
        settings,
        name,
        JobPlan {
            labels,
            annotations,
            env: variables,
            timeout: settings.timeout,
        },
    )
}

/// A copy of the Job with the upload token replaced, for logs.
pub fn redacted(job: &Job) -> Job {
    let mut job = job.clone();
    let containers = job
        .spec
        .iter_mut()
        .filter_map(|spec| spec.template.spec.as_mut())
        .flat_map(|pod| pod.containers.iter_mut());
    for container in containers {
        for var in container.env.iter_mut().flatten() {
            if var.name == "PREP_UPLOAD_TOKEN" {
                var.value = Some(REDACTED.to_owned());
            }
        }
    }
    job
}

/// Creates `job`, giving up after [`CREATE_TIMEOUT`] and then deleting it, so a
/// Job that was created too late does not run unrecorded. The token is scrubbed
/// from every error.
pub(crate) async fn create_job(
    jobs: &Api<Job>,
    name: &str,
    job: &Job,
    token: &UploadToken,
) -> Result<(), LaunchError> {
    let created =
        tokio::time::timeout(CREATE_TIMEOUT, jobs.create(&PostParams::default(), job)).await;
    match created {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(LaunchError(
            token.scrub(&format!("cannot create Job {name}: {error}")),
        )),
        Err(_) => {
            let deleted = tokio::time::timeout(
                CREATE_TIMEOUT,
                jobs.delete(name, &DeleteParams::background()),
            )
            .await;
            match deleted {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    warn!(job_name = %name, error = %token.scrub(&error.to_string()), "cannot delete a Job whose creation timed out");
                }
                Err(_) => {
                    warn!(job_name = %name, "deleting a Job whose creation timed out timed out too");
                }
            }
            Err(LaunchError(format!(
                "creating Job {name} took longer than {CREATE_TIMEOUT:?}"
            )))
        }
    }
}

/// Deletes the Job `name` with background propagation, so its pod goes too. A
/// Job that is already gone counts as deleted.
pub(crate) async fn delete_job(jobs: &Api<Job>, name: &str) -> Result<(), LaunchError> {
    match tokio::time::timeout(
        CREATE_TIMEOUT,
        jobs.delete(name, &DeleteParams::background()),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(kube::Error::Api(response))) if response.code == 404 => Ok(()),
        Ok(Err(error)) => Err(LaunchError(format!("cannot delete Job {name}: {error}"))),
        Err(_) => Err(LaunchError(format!(
            "deleting Job {name} took longer than {CREATE_TIMEOUT:?}"
        ))),
    }
}

/// Starts each preparation as a Kubernetes Job in `PREP_NAMESPACE`.
pub struct KubeLauncher {
    jobs: Api<Job>,
    signal: SignalSchedule,
    profiles: Option<Profiles>,
    settings: JobSettings,
}

impl KubeLauncher {
    /// A launcher creating Jobs through `client`, reading companies and
    /// previous reports from signal's read-only database.
    pub fn new(
        client: kube::Client,
        signal: SignalSchedule,
        settings: JobSettings,
    ) -> KubeLauncher {
        KubeLauncher {
            jobs: Api::namespaced(client, &settings.namespace),
            signal,
            profiles: None,
            settings,
        }
    }

    /// Gives every preparation the company's profile as of its start (a test
    /// run's cutoff), as `PREP_INPUT.profile`.
    pub fn with_profiles(mut self, profiles: Profiles) -> KubeLauncher {
        self.profiles = Some(profiles);
        self
    }

    /// `PREP_INPUT` for `request`, as of its `started_at`: the previous
    /// reports, the notes and the profile, with the profile trimmed if the
    /// input would not fit one environment variable.
    pub async fn input_for(&self, request: &PrepRequest) -> Result<PrepInput, LaunchError> {
        let started = std::time::Instant::now();
        let mut input = self.base_input(request, request.started_at).await?;
        input.profile = self.profile_of(request).await;
        let dropped = fit(&mut input, MAX_PREP_INPUT_BYTES);
        if !dropped.is_empty() {
            warn!(
                ticker = %request.target.ticker,
                exchange_mic = %request.target.exchange_mic,
                run_id = request.run_id,
                ?dropped,
                limit = MAX_PREP_INPUT_BYTES,
                "PREP_INPUT is too large for an environment variable: trimmed the profile"
            );
        }
        debug!(run_id = request.run_id, took = ?started.elapsed(), "PREP_INPUT built");
        Ok(input)
    }

    async fn profile_of(&self, request: &PrepRequest) -> Option<serde_json::Value> {
        let profiles = self.profiles.as_ref()?;
        let target = &request.target;
        let read = tokio::time::timeout(
            PROFILE_READ_TIMEOUT,
            profiles.profile(
                &target.ticker,
                &target.exchange_mic,
                Some(request.started_at),
            ),
        )
        .await;
        match read {
            Ok(Ok(profile)) => {
                let value = profile_input(&profile);
                if value.is_none() {
                    info!(
                        ticker = %target.ticker,
                        exchange_mic = %target.exchange_mic,
                        run_id = request.run_id,
                        "the company has no profile yet: the preparation proceeds without one"
                    );
                }
                value
            }
            Ok(Err(error)) => {
                warn!(
                    ticker = %target.ticker,
                    exchange_mic = %target.exchange_mic,
                    run_id = request.run_id,
                    %error,
                    "cannot read the company profile: the preparation proceeds without one"
                );
                None
            }
            Err(_) => {
                warn!(
                    ticker = %target.ticker,
                    exchange_mic = %target.exchange_mic,
                    run_id = request.run_id,
                    "reading the company profile timed out: the preparation proceeds without one"
                );
                None
            }
        }
    }

    async fn base_input(
        &self,
        request: &PrepRequest,
        now: DateTime<Utc>,
    ) -> Result<PrepInput, LaunchError> {
        let target = &request.target;
        let company = self
            .signal
            .company(&target.ticker, &target.exchange_mic)
            .await
            .map_err(|error| LaunchError(format!("cannot read the company: {error}")))?
            .ok_or_else(|| {
                LaunchError(format!(
                    "{}:{} is not a registered company",
                    target.ticker, target.exchange_mic
                ))
            })?;
        if company.mfn_slug.as_deref().is_none_or(str::is_empty) {
            return prep_input(request, &company, &[], now);
        }
        let previous = self
            .signal
            .previous_reports(&target.ticker, &target.exchange_mic, now, PREVIOUS_REPORTS)
            .await
            .map_err(|error| LaunchError(format!("cannot read the previous reports: {error}")))?;
        prep_input(request, &company, &previous, now)
    }
}

#[async_trait]
impl PrepLauncher for KubeLauncher {
    async fn launch(&self, request: &PrepRequest) -> Result<LaunchInfo, LaunchError> {
        let input = self.input_for(request).await?;
        let input_json = serde_json::to_string(&input)
            .map_err(|error| LaunchError(format!("cannot encode PREP_INPUT: {error}")))?;
        let token = UploadToken::generate()?;
        let name = job_name(request.run_id)?;
        let job = build_job(&self.settings, request, &name, &input_json, &token);
        debug!(job = ?redacted(&job), "creating the preparation Job");
        create_job(&self.jobs, &name, &job, &token).await?;
        metrics::prep_job_started();
        info!(
            job_name = %name,
            run_id = request.run_id,
            ticker = %request.target.ticker,
            exchange_mic = %request.target.exchange_mic,
            previous_reports = input.previous_reports.len(),
            notes = input.notes.len(),
            "preparation Job created"
        );
        Ok(LaunchInfo {
            job_name: Some(name),
            upload_token_hash: Some(token.hash()),
            image: Some(self.settings.image.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Note, Target};

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("valid instant")
            .with_timezone(&Utc)
    }

    fn request() -> PrepRequest {
        let created = at("2026-12-01T10:00:00Z");
        PrepRequest {
            target: Target {
                id: 7,
                ticker: "VOLV B".into(),
                exchange_mic: "XSTO".into(),
                report_kind: "interim".into(),
                fiscal_period: Some("Q4 2026".into()),
                expected_date: chrono::NaiveDate::from_ymd_opt(2027, 1, 28).expect("date"),
                expected_time_known: true,
                expected_at: at("2027-01-28T06:30:00Z"),
                signal_event_id: 99,
                status: "preparing".into(),
                prep_due_at: at("2027-01-27T18:30:00Z"),
                prep_attempts: 1,
                retry_after: None,
                prepared_for_at: None,
                created_at: created,
                updated_at: created,
            },
            run_id: 42,
            attempt: 2,
            started_at: at("2027-01-27T18:30:05Z"),
            test: None,
            notes: vec![Note {
                id: 5,
                ticker: "VOLV B".into(),
                exchange_mic: "XSTO".into(),
                fiscal_period: None,
                text: "watch the order intake".into(),
                author: "tester".into(),
                created_at: at("2027-01-20T08:00:00Z"),
                received_at: at("2027-01-20T08:00:01Z"),
            }],
        }
    }

    fn company(slug: Option<&str>) -> Company {
        Company {
            ticker: "VOLV B".into(),
            exchange_mic: "XSTO".into(),
            name: Some("AB Volvo".into()),
            mfn_slug: slug.map(str::to_owned),
            isin: None,
            currency: "SEK".into(),
        }
    }

    fn settings() -> JobSettings {
        JobSettings {
            image: "registry/nexus-analyst-prep:0.1.0".into(),
            namespace: "analyst".into(),
            timeout: Duration::from_secs(1800),
            upload_url: "http://analyst.analyst.svc.cluster.local:8081/kernels".into(),
            secret_name: PREP_SECRET.into(),
            ttl: JOB_TTL,
            cpu_request: "1".into(),
            memory_request: "2Gi".into(),
            memory_limit: "4Gi".into(),
        }
    }

    #[test]
    fn the_input_follows_the_prep_readme_schema() {
        let previous = vec![PastReport {
            news_id: "abc-123".into(),
            lang: "en".into(),
            title: "Interim report Q3".into(),
            published_at: at("2026-10-23T05:30:00Z"),
            url: "https://mfn.se/a/volvo/interim-q3".into(),
        }];
        let input = prep_input(
            &request(),
            &company(Some("volvo")),
            &previous,
            at("2027-01-27T18:30:05Z"),
        )
        .expect("input");
        let json = serde_json::to_value(&input).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "company": {"ticker": "VOLV B", "exchange_mic": "XSTO", "name": "AB Volvo",
                            "mfn_slug": "volvo", "currency": "SEK",
                            "news_url": "https://mfn.se/all/a/volvo"},
                "report": {"kind": "interim", "fiscal_period": "Q4 2026",
                           "expected_at": "2027-01-28T06:30:00Z", "expected_time_known": true},
                "languages": ["sv", "en"],
                "previous_reports": [{"news_id": "abc-123", "lang": "en", "title": "Interim report Q3",
                                      "published_at": "2026-10-23T05:30:00Z",
                                      "url": "https://mfn.se/a/volvo/interim-q3"}],
                "notes": [{"note_id": "5", "author": "tester", "created_at": "2027-01-20T08:00:00Z",
                           "fiscal_period": null, "text": "watch the order intake"}],
                "prep_started_at": "2027-01-27T18:30:05Z"
            })
        );
    }

    #[test]
    fn a_company_without_a_slug_cannot_be_prepared() {
        for slug in [None, Some("")] {
            let error = prep_input(&request(), &company(slug), &[], at("2027-01-27T18:30:00Z"))
                .expect_err("no slug");
            assert_eq!(error.0, "VOLV B:XSTO has no mfn_slug");
        }
    }

    #[test]
    fn a_company_without_a_name_is_named_by_its_ticker() {
        let mut nameless = company(Some("volvo"));
        nameless.name = None;
        let input =
            prep_input(&request(), &nameless, &[], at("2027-01-27T18:30:00Z")).expect("input");
        assert_eq!(input.company.name, "VOLV B");
    }

    #[test]
    fn a_token_is_32_random_bytes_and_only_its_hash_leaves() {
        let token = UploadToken::generate().expect("token");
        let other = UploadToken::generate().expect("token");
        assert_eq!(token.expose().len(), TOKEN_BYTES * 2);
        assert_ne!(token.expose(), other.expose());
        assert_eq!(
            token.hash(),
            hex::encode(Sha256::digest(token.expose().as_bytes()))
        );
        assert_eq!(token.hash().len(), 64);
        assert_eq!(format!("{token:?}"), "UploadToken(<redacted>)");
        assert_eq!(
            token.scrub(&format!("error near {}", token.expose())),
            "error near <redacted>"
        );
    }

    #[test]
    fn the_job_spec() {
        let token = UploadToken::generate().expect("token");
        let job = build_job(
            &settings(),
            &request(),
            "analyst-prep-42-abcdef",
            "{\"x\":1}",
            &token,
        );
        let meta = &job.metadata;
        assert_eq!(meta.name.as_deref(), Some("analyst-prep-42-abcdef"));
        assert_eq!(meta.namespace.as_deref(), Some("analyst"));
        let labels = meta.labels.as_ref().expect("labels");
        assert_eq!(labels[APP_LABEL], APP_NAME);
        assert_eq!(labels[RUN_ID_LABEL], "42");
        let spec = job.spec.as_ref().expect("spec");
        assert_eq!(spec.backoff_limit, Some(0));
        assert_eq!(spec.active_deadline_seconds, Some(1800));
        assert_eq!(spec.ttl_seconds_after_finished, Some(86_400));
        let pod_labels = spec
            .template
            .metadata
            .as_ref()
            .and_then(|m| m.labels.as_ref())
            .expect("pod labels");
        assert_eq!(pod_labels[APP_LABEL], APP_NAME);
        let pod = spec.template.spec.as_ref().expect("pod");
        assert_eq!(pod.restart_policy.as_deref(), Some("Never"));
        assert_eq!(pod.automount_service_account_token, Some(false));
        let volumes: Vec<_> = pod
            .volumes
            .iter()
            .flatten()
            .map(|v| (v.name.as_str(), v.empty_dir.is_some(), v.secret.is_some()))
            .collect();
        assert_eq!(volumes, [("work", true, false), ("tmp", true, false)]);
        assert!(pod.image_pull_secrets.is_none());
        assert_eq!(pod.containers.len(), 1);
        let container = &pod.containers[0];
        assert_eq!(
            container.image.as_deref(),
            Some("registry/nexus-analyst-prep:0.1.0")
        );
        assert!(container.env_from.is_none());
        let mounts: Vec<_> = container
            .volume_mounts
            .iter()
            .flatten()
            .map(|m| (m.name.as_str(), m.mount_path.as_str()))
            .collect();
        assert_eq!(mounts, [("work", "/work"), ("tmp", "/tmp")]);
        let security = container.security_context.as_ref().expect("security");
        assert_eq!(security.read_only_root_filesystem, Some(true));
        assert_eq!(security.allow_privilege_escalation, Some(false));
        let resources = container.resources.as_ref().expect("resources");
        let requests = resources.requests.as_ref().expect("requests");
        assert_eq!(requests["cpu"].0, "1");
        assert_eq!(requests["memory"].0, "2Gi");
        assert_eq!(
            resources.limits.as_ref().expect("limits")["memory"].0,
            "4Gi"
        );
        let env = container.env.as_ref().expect("env");
        let value = |name: &str| {
            env.iter()
                .find(|v| v.name == name)
                .and_then(|v| v.value.clone())
        };
        assert_eq!(
            value("PREP_UPLOAD_URL").as_deref(),
            Some("http://analyst.analyst.svc.cluster.local:8081/kernels")
        );
        assert_eq!(value("PREP_UPLOAD_TOKEN").as_deref(), Some(token.expose()));
        assert_eq!(value("PREP_INPUT").as_deref(), Some("{\"x\":1}"));
        let secrets: Vec<_> = env
            .iter()
            .filter_map(|v| v.value_from.as_ref())
            .filter_map(|from| from.secret_key_ref.as_ref())
            .map(|r| (r.name.as_str(), r.key.as_str()))
            .collect();
        assert_eq!(secrets, [(PREP_SECRET, OAUTH_TOKEN_KEY)]);
        assert_eq!(env.len(), 4);
    }

    /// A live preparation and a test run's preparation: the exact environment,
    /// the Claude subscription token from the secret, never `ANTHROPIC_API_KEY`
    /// (Claude Code would prefer it and bill the API), no Linear key or setting,
    /// and no whole secret mounted as environment.
    #[test]
    fn every_preparation_job_gets_the_subscription_token_and_never_an_api_key() {
        let token = UploadToken::generate().expect("token");
        let mut test_request = request();
        test_request.test = Some(crate::scheduler::TestMode {
            test_run_id: 3,
            cutoff: at("2027-01-27T18:30:00Z"),
        });
        let live = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "PREP_INPUT",
            "PREP_UPLOAD_TOKEN",
            "PREP_UPLOAD_URL",
        ];
        let test = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "PREP_INPUT",
            "PREP_TEST_CUTOFF",
            "PREP_UPLOAD_TOKEN",
            "PREP_UPLOAD_URL",
        ];
        let cases: [(&str, PrepRequest, &[&str]); 2] =
            [("live", request(), &live), ("test", test_request, &test)];
        for (kind, request, expected) in cases {
            let job = build_job(
                &settings(),
                &request,
                "analyst-prep-42-abcdef",
                "{}",
                &token,
            );
            let json = serde_json::to_string(&job).expect("json").to_lowercase();
            assert!(!json.contains("linear"), "{kind}: {json}");
            assert!(!json.contains("anthropic_api_key"), "{kind}: {json}");
            let container = &job
                .spec
                .as_ref()
                .expect("spec")
                .template
                .spec
                .as_ref()
                .expect("pod")
                .containers[0];
            assert!(container.env_from.is_none(), "{kind}");
            let mut names: Vec<&str> = container
                .env
                .iter()
                .flatten()
                .map(|var| var.name.as_str())
                .collect();
            names.sort_unstable();
            assert_eq!(names, expected, "{kind}");
            let oauth = container
                .env
                .iter()
                .flatten()
                .find(|var| var.name == OAUTH_TOKEN_KEY)
                .expect("the token variable");
            assert_eq!(
                oauth.value, None,
                "{kind}: the token never sits in the spec"
            );
            let secret = oauth
                .value_from
                .as_ref()
                .and_then(|from| from.secret_key_ref.as_ref())
                .expect("a secretKeyRef");
            assert_eq!(
                (secret.name.as_str(), secret.key.as_str()),
                (PREP_SECRET, OAUTH_TOKEN_KEY),
                "{kind}"
            );
        }
    }

    #[test]
    fn the_logged_job_has_no_token() {
        let token = UploadToken::generate().expect("token");
        let job = build_job(
            &settings(),
            &request(),
            "analyst-prep-42-abcdef",
            "{}",
            &token,
        );
        let logged = format!("{:?}", redacted(&job));
        assert!(!logged.contains(token.expose()));
        assert!(logged.contains("<redacted>"));
        let json = serde_json::to_string(&redacted(&job)).expect("json");
        assert!(!json.contains(token.expose()));
        assert!(format!("{job:?}").contains(token.expose()));
    }
}
