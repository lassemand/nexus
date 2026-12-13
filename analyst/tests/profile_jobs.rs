//! The profile Job launcher and watcher against a fake Kubernetes API, with
//! the analyst's database and signal's real schema.

mod common;

use std::sync::Arc;
use std::time::Duration;

use analyst::launcher::{JOB_TTL, PREP_SECRET};
use analyst::profile::job::{
    KubeProfileLauncher, ProfileJobSettings, ProfileKindSettings, ProfileLauncher,
    PROFILE_RUN_ID_LABEL,
};
use analyst::profile::scheduler::ProfileScheduler;
use analyst::profile::triggers::{ProfileTriggers, RegistrationOutcome};
use analyst::profile::watch::ProfileWatcher;
use analyst::profile::{validate, ProfileKind, ProfileSchema};
use analyst::store::RunRecord;
use analyst::{Clock, JobSettings, PrepWatcher};
use common::kube::{End, FakeKube, NAMESPACE};
use common::{utc, World};
use model::generated::TickerRegistration;
use prost::Message;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Notify;

fn settings() -> JobSettings {
    JobSettings {
        image: "registry/nexus-analyst-prep:0.2.0".into(),
        namespace: NAMESPACE.into(),
        timeout: Duration::from_secs(1800),
        upload_url: "http://analyst.analyst.svc.cluster.local:8081/kernels".into(),
        secret_name: PREP_SECRET.into(),
        ttl: JOB_TTL,
        cpu_request: "1".into(),
        memory_request: "2Gi".into(),
        memory_limit: "4Gi".into(),
    }
}

fn profile_settings() -> ProfileJobSettings {
    ProfileJobSettings {
        upload_url: "http://analyst.analyst.svc.cluster.local:8081/profiles".into(),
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

struct Rig {
    world: World,
    kube: FakeKube,
    triggers: ProfileTriggers,
    scheduler: ProfileScheduler,
    watcher: ProfileWatcher,
}

impl Rig {
    async fn new(pool: PgPool) -> Rig {
        let world = World::new(pool, utc(2026, 12, 7, 8, 0)).await;
        let kube = FakeKube::start().await;
        let launcher = Arc::new(KubeProfileLauncher::new(
            kube.client(),
            settings(),
            profile_settings(),
        )) as Arc<dyn ProfileLauncher>;
        let triggers = ProfileTriggers::new(
            world.store.clone(),
            world.signal.clone(),
            world.clock.clone(),
            Arc::new(Notify::new()),
            Duration::from_secs(365 * 24 * 3600),
        );
        let scheduler = ProfileScheduler::new(
            world.store.clone(),
            world.signal.clone(),
            launcher,
            world.clock.clone(),
            4,
            Duration::from_secs(10),
        );
        let watcher = ProfileWatcher::new(
            kube.client(),
            NAMESPACE,
            world.store.clone(),
            world.clock.clone(),
        );
        Rig {
            world,
            kube,
            triggers,
            scheduler,
            watcher,
        }
    }

    async fn launch(&self, ticker: &str) -> i64 {
        self.world.add_company(ticker, "XSTO").await;
        let payload = TickerRegistration {
            ticker: ticker.to_owned(),
            exchange_mic: "XSTO".to_owned(),
            currency: "SEK".to_owned(),
            ..TickerRegistration::default()
        }
        .encode_to_vec();
        let RegistrationOutcome::Queued(id) = self
            .triggers
            .on_registration(&payload)
            .await
            .expect("handled")
        else {
            panic!("queued")
        };
        assert_eq!(self.scheduler.pass().await.expect("pass").started, 1);
        id
    }

    async fn run(&self, id: i64) -> analyst::profile::ProfileRun {
        self.world
            .store
            .profile_run(id)
            .await
            .expect("run")
            .expect("exists")
    }
}

fn env_of(job: &Value, name: &str) -> Option<String> {
    job["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()?
        .iter()
        .find(|var| var["name"] == name)
        .and_then(|var| var["value"].as_str().map(str::to_owned))
}

#[sqlx::test]
async fn the_launcher_creates_a_sandboxed_job_labelled_as_a_profile_job(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let id = rig.launch("ACM").await;
    let posted = rig.kube.posted();
    assert_eq!(posted.len(), 1);
    let job = &posted[0];
    let name = job["metadata"]["name"].as_str().expect("a name");
    assert!(
        name.starts_with(&format!("analyst-profile-{id}-")),
        "{name}"
    );
    let labels = &job["metadata"]["labels"];
    assert_eq!(
        labels["app.kubernetes.io/name"], "analyst-prep",
        "the NetworkPolicy selects it"
    );
    assert_eq!(labels["analyst-prep/kind"], "profile");
    assert_eq!(labels[PROFILE_RUN_ID_LABEL], id.to_string());
    assert!(
        labels.get("analyst-prep/run-id").is_none(),
        "the preparation watcher must never see a profile Job as a preparation"
    );
    assert_eq!(
        job["metadata"]["annotations"]["analyst-prep/profile-trigger"],
        "registered"
    );
    assert_eq!(job["spec"]["activeDeadlineSeconds"], 2700);
    assert_eq!(job["spec"]["backoffLimit"], 0);
    let pod = &job["spec"]["template"]["spec"];
    assert_eq!(pod["automountServiceAccountToken"], false);
    let container = &pod["containers"][0];
    assert_eq!(container["image"], "registry/nexus-analyst-prep:0.2.0");
    assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);

    assert_eq!(
        env_of(job, "PREP_UPLOAD_URL").as_deref(),
        Some("http://analyst.analyst.svc.cluster.local:8081/profiles")
    );
    assert_eq!(env_of(job, "PROFILE_MODE").as_deref(), Some("static"));
    assert_eq!(env_of(job, "PROFILE_MODEL").as_deref(), Some("opus"));
    assert_eq!(env_of(job, "PROFILE_MAX_BUDGET_USD").as_deref(), Some("10"));
    assert_eq!(env_of(job, "PROFILE_MAX_TURNS").as_deref(), Some("80"));
    let input: Value =
        serde_json::from_str(&env_of(job, "PROFILE_INPUT").expect("input")).expect("JSON");
    assert_eq!(input["company"]["ticker"], "ACM");
    assert_eq!(input["mode"], "static");
    let secrets: Vec<&str> = container["env"]
        .as_array()
        .expect("env")
        .iter()
        .filter_map(|var| var["valueFrom"]["secretKeyRef"]["name"].as_str())
        .collect();
    assert_eq!(
        secrets,
        [PREP_SECRET],
        "the API key is the only secret a Job sees"
    );

    let posted_text = serde_json::to_string(job).expect("json").to_lowercase();
    assert!(
        !posted_text.contains("linear"),
        "the Job the launcher posts holds no Linear key or setting"
    );
    let token = env_of(job, "PREP_UPLOAD_TOKEN").expect("a token");
    let run = rig.run(id).await;
    assert_eq!(run.job_name.as_deref(), Some(name));
    assert_eq!(
        run.upload_token_hash.as_deref(),
        Some(hex::encode(Sha256::digest(token.as_bytes())).as_str()),
        "only the hash of the token is stored"
    );
    assert_eq!(
        run.image.as_deref(),
        Some("registry/nexus-analyst-prep:0.2.0")
    );
    assert_eq!(run.status, "running");
}

#[sqlx::test]
async fn a_refused_job_fails_the_run_without_leaking_the_token(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.kube.reject_creates(422);
    rig.world.add_company("ACM", "XSTO").await;
    let id = match rig
        .triggers
        .request_static("ACM", "XSTO")
        .await
        .expect("queued")
    {
        analyst::profile::triggers::ManualOutcome::Queued(id) => id,
        other => panic!("{other:?}"),
    };
    let pass = rig.scheduler.pass().await.expect("pass");
    assert_eq!(pass.failed, 1);
    let run = rig.run(id).await;
    assert_eq!(run.status, "failed");
    let detail = run.detail.expect("detail");
    assert!(
        detail.starts_with("launch: cannot create Job analyst-profile-"),
        "{detail}"
    );
    let token = env_of(&rig.kube.posted()[0], "PREP_UPLOAD_TOKEN").expect("the posted token");
    assert!(
        !detail.contains(&token),
        "the token is scrubbed from the error"
    );
    assert!(run.job_name.is_none());
}

#[sqlx::test]
async fn a_job_that_ends_without_an_upload_closes_its_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let failed = rig.launch("AAA").await;
    let timed_out = rig.launch("BBB").await;
    let silent = rig.launch("CCC").await;
    let names: Vec<String> = rig
        .kube
        .jobs()
        .iter()
        .map(|job| job.metadata.name.clone().expect("a name"))
        .collect();
    assert_eq!(names.len(), 3);
    let name_of = |id: i64| {
        names
            .iter()
            .find(|name| name.starts_with(&format!("analyst-profile-{id}-")))
            .expect("a Job for the run")
            .clone()
    };
    rig.kube.end_job(&name_of(failed), End::Failed);
    rig.kube.end_job(&name_of(timed_out), End::Deadline);
    rig.kube.end_job(&name_of(silent), End::Succeeded);

    assert_eq!(rig.watcher.reconcile().await.expect("reconciled"), 3);
    let run = rig.run(failed).await;
    assert_eq!(run.status, "failed");
    assert!(run
        .detail
        .expect("detail")
        .starts_with("BackoffLimitExceeded"));
    assert!(run.finished_at.is_some());
    let run = rig.run(timed_out).await;
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("timed_out", Some("DeadlineExceeded"))
    );
    let run = rig.run(silent).await;
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("failed", Some("no_upload")),
        "a Job that completed without uploading facts is a failed run"
    );
    assert_eq!(
        rig.watcher.reconcile().await.expect("reconciled"),
        0,
        "closed once"
    );
}

#[sqlx::test]
async fn a_run_whose_upload_was_accepted_is_not_closed_again_when_its_job_ends(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let id = rig.launch("ACM").await;
    let facts = validate(
        ProfileSchema::bundled(),
        &ProfileKind::Static.scope(),
        &serde_json::json!([{"section": "identity", "key": "reporting_currency", "value": "SEK",
                             "source_name": "annual report"}]),
        rig.world.clock.now(),
    )
    .expect("valid");
    rig.world
        .store
        .store_profile_upload(id, &facts, &RunRecord::default(), rig.world.clock.now())
        .await
        .expect("stored");
    let name = rig.kube.jobs()[0].metadata.name.clone().expect("a name");
    rig.kube.end_job(&name, End::Succeeded);
    assert_eq!(rig.watcher.reconcile().await.expect("reconciled"), 0);
    assert_eq!(rig.run(id).await.status, "succeeded");
}

#[sqlx::test]
async fn a_running_run_with_no_job_is_closed_after_the_grace(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let lost = rig.launch("AAA").await;
    rig.world
        .store
        .enqueue_profile_run(
            "BBB",
            "XSTO",
            &ProfileKind::Static,
            analyst::profile::Trigger::Manual,
            None,
            rig.world.clock.now(),
        )
        .await
        .expect("queued");
    let unlaunched = rig
        .world
        .store
        .claim_profile_run(rig.world.clock.now(), &[])
        .await
        .expect("claim")
        .expect("a run")
        .id;
    let name = rig.kube.jobs()[0].metadata.name.clone().expect("a name");
    let _ = name;

    let (closed, _) = rig
        .watcher
        .sweep(Duration::from_secs(120))
        .await
        .expect("sweep");
    assert_eq!(
        closed, 0,
        "a launch in progress is never mistaken for a lost Job"
    );
    rig.world.clock.advance(chrono::Duration::minutes(5));
    assert_eq!(rig.kube.jobs().len(), 1);
    let (closed, _) = rig
        .watcher
        .sweep(Duration::from_secs(120))
        .await
        .expect("sweep");
    assert_eq!(
        closed, 1,
        "the run that never got a Job is closed, the one with a live Job is not"
    );
    let run = rig.run(unlaunched).await;
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("failed", Some("launch_lost"))
    );
    assert_eq!(rig.run(lost).await.status, "running");

    sqlx::query("UPDATE profile_runs SET job_name = 'analyst-profile-gone-abc' WHERE id = $1")
        .bind(lost)
        .execute(&rig.world.analyst)
        .await
        .expect("renamed");
    let (closed, _) = rig
        .watcher
        .sweep(Duration::from_secs(120))
        .await
        .expect("sweep");
    assert_eq!(closed, 1);
    let run = rig.run(lost).await;
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("failed", Some("job_missing"))
    );
}

fn unregistration(ticker: &str) -> Vec<u8> {
    TickerRegistration {
        ticker: ticker.to_owned(),
        exchange_mic: "XSTO".to_owned(),
        unregister: true,
        ..TickerRegistration::default()
    }
    .encode_to_vec()
}

#[sqlx::test]
async fn an_unregistration_deletes_the_running_job_through_the_api(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let id = rig.launch("ACM").await;
    let launcher = Arc::new(KubeProfileLauncher::new(
        rig.kube.client(),
        settings(),
        profile_settings(),
    )) as Arc<dyn ProfileLauncher>;
    let triggers = rig.triggers.clone().with_launcher(launcher.clone());
    let outcome = triggers
        .on_registration(&unregistration("ACM"))
        .await
        .expect("handled");
    assert_eq!(
        outcome,
        RegistrationOutcome::Unregistered {
            cancelled: 1,
            stopped: 1
        }
    );
    assert!(rig.kube.jobs().is_empty(), "the Job is deleted");
    assert_eq!(rig.run(id).await.status, "cancelled");
    let name = rig.run(id).await.job_name.expect("a Job name");
    launcher
        .delete_profile_job(&name)
        .await
        .expect("a Job that is already gone counts as deleted");
}

#[sqlx::test]
async fn the_watcher_deletes_a_job_left_behind_by_a_cancelled_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let cancelled = rig.launch("ACM").await;
    let live = rig.launch("LIVE").await;
    let outcome = rig
        .triggers
        .on_registration(&unregistration("ACM"))
        .await
        .expect("handled");
    assert_eq!(
        outcome,
        RegistrationOutcome::Unregistered {
            cancelled: 1,
            stopped: 1
        },
        "without a launcher (as after a failed delete) the Job is left behind"
    );
    let name = rig.run(cancelled).await.job_name.expect("a Job name");
    assert_eq!(rig.kube.jobs().len(), 2);

    rig.kube.end_job(&name, End::Failed);
    let job = rig
        .kube
        .jobs()
        .into_iter()
        .find(|job| job.metadata.name.as_deref() == Some(name.as_str()))
        .expect("the Job");
    assert!(!rig.watcher.handle(&job).await.expect("handled"));
    let run = rig.run(cancelled).await;
    assert_eq!(
        (run.status.as_str(), run.detail.as_deref()),
        ("cancelled", Some("company_unregistered")),
        "the cancelled run is not turned into failed when its Job ends"
    );

    assert_eq!(rig.watcher.reconcile().await.expect("reconciled"), 0);
    let left: Vec<String> = rig
        .kube
        .jobs()
        .iter()
        .filter_map(|job| job.metadata.name.clone())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_ne!(left[0], name, "the cancelled run's Job is deleted");
    assert_eq!(rig.run(cancelled).await.status, "cancelled");
    assert_eq!(
        rig.run(live).await.status,
        "running",
        "another company's Job is untouched"
    );
    assert_eq!(rig.watcher.reconcile().await.expect("reconciled"), 0);
    assert_eq!(rig.kube.jobs().len(), 1);
}

#[sqlx::test]
async fn the_preparation_watcher_ignores_profile_jobs(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let id = rig.launch("ACM").await;
    let name = rig.kube.jobs()[0].metadata.name.clone().expect("a name");
    rig.kube.end_job(&name, End::Failed);
    let job = rig.kube.jobs().remove(0);
    let prep = PrepWatcher::new(
        rig.kube.client(),
        NAMESPACE,
        rig.world.store.clone(),
        rig.world.scheduler.clone(),
        rig.world.clock.clone(),
    );
    assert!(!prep.handle(&job, true).await.expect("handled"));
    let report = prep.reconcile().await.expect("reconciled");
    assert_eq!((report.finished, report.missing), (0, 0));
    assert_eq!(
        rig.run(id).await.status,
        "running",
        "only the profile watcher closes a profile run"
    );
}

#[sqlx::test]
async fn dynamic_and_section_jobs_use_the_dynamic_settings_and_name_their_section(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for ticker in ["DYN", "SEC"] {
        rig.world.add_company(ticker, "XSTO").await;
    }
    let now = rig.world.clock.now();
    let schedule = analyst::profile::Trigger::Schedule;
    rig.world
        .store
        .enqueue_profile_run("DYN", "XSTO", &ProfileKind::Dynamic, schedule, None, now)
        .await
        .expect("queued");
    rig.world
        .store
        .enqueue_profile_run(
            "SEC",
            "XSTO",
            &ProfileKind::Section("management".into()),
            analyst::profile::Trigger::Event,
            Some("2026-12-07"),
            now,
        )
        .await
        .expect("queued");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 2);
    let posted = rig.kube.posted();
    assert_eq!(posted.len(), 2);
    for job in &posted {
        let text = serde_json::to_string(job).expect("json").to_lowercase();
        assert!(
            !text.contains("linear"),
            "no Linear key or setting reaches a Job: {text}"
        );
    }
    let job_for = |ticker: &str| {
        posted
            .iter()
            .find(|job| job["metadata"]["annotations"]["analyst-prep/ticker"] == ticker)
            .expect("a Job")
    };
    let dynamic = job_for("DYN");
    assert_eq!(env_of(dynamic, "PROFILE_MODE").as_deref(), Some("dynamic"));
    assert_eq!(env_of(dynamic, "PROFILE_SECTION"), None);
    assert_eq!(env_of(dynamic, "PROFILE_MODEL").as_deref(), Some("sonnet"));
    assert_eq!(
        env_of(dynamic, "PROFILE_MAX_BUDGET_USD").as_deref(),
        Some("3")
    );
    assert_eq!(env_of(dynamic, "PROFILE_MAX_TURNS").as_deref(), Some("60"));
    assert_eq!(dynamic["spec"]["activeDeadlineSeconds"], 1800);
    assert_eq!(
        dynamic["metadata"]["annotations"]["analyst-prep/profile-kind"],
        "dynamic"
    );
    assert_eq!(
        dynamic["metadata"]["annotations"]["analyst-prep/profile-trigger"],
        "schedule"
    );
    assert_eq!(
        dynamic["metadata"]["labels"]["app.kubernetes.io/name"], "analyst-prep",
        "the same sandbox and NetworkPolicy"
    );
    let section = job_for("SEC");
    assert_eq!(env_of(section, "PROFILE_MODE").as_deref(), Some("section"));
    assert_eq!(
        env_of(section, "PROFILE_SECTION").as_deref(),
        Some("management")
    );
    assert_eq!(env_of(section, "PROFILE_MODEL").as_deref(), Some("sonnet"));
    let input: Value =
        serde_json::from_str(&env_of(section, "PROFILE_INPUT").expect("input")).expect("JSON");
    assert_eq!(input["section"], "management");
}
