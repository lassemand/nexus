//! A fake Kubernetes API for the preparation Jobs of one namespace: it keeps
//! the Jobs created through it, lists them, and serves queued watch events.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde_json::{json, Value};
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

pub const NAMESPACE: &str = "analyst";

#[derive(Default)]
struct State {
    jobs: BTreeMap<String, Job>,
    events: Vec<Value>,
    version: u64,
    posted: Vec<Value>,
    reject_create: Option<u16>,
}

#[derive(Clone, Default)]
struct Responder(Arc<Mutex<State>>);

impl Responder {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn status(code: u16, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(json!({
        "apiVersion": "v1", "kind": "Status", "status": "Failure",
        "message": message, "reason": "Invalid", "code": code
    }))
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.state();
        let query: BTreeMap<String, String> = request.url.query_pairs().into_owned().collect();
        let name = request
            .url
            .path()
            .rsplit_once("/jobs/")
            .map(|(_, name)| name.to_owned());
        match (request.method.as_str(), name) {
            ("POST", None) => {
                let body: Value = serde_json::from_slice(&request.body).expect("a JSON Job");
                state.posted.push(body.clone());
                if let Some(code) = state.reject_create {
                    return status(code, &format!("Job is invalid: {body}"));
                }
                let mut job: Job = serde_json::from_value(body).expect("a Job");
                state.version += 1;
                job.metadata.resource_version = Some(state.version.to_string());
                let name = job.metadata.name.clone().expect("a name");
                if state.jobs.contains_key(&name) {
                    return status(409, "already exists");
                }
                state.jobs.insert(name, job.clone());
                ResponseTemplate::new(201).set_body_json(&job)
            }
            ("GET", None) if query.get("watch").map(String::as_str) == Some("true") => {
                let lines: String = state
                    .events
                    .drain(..)
                    .map(|event| format!("{event}\n"))
                    .collect();
                ResponseTemplate::new(200).set_body_raw(lines, "application/json")
            }
            ("GET", None) => ResponseTemplate::new(200).set_body_json(json!({
                "apiVersion": "batch/v1", "kind": "JobList",
                "metadata": {"resourceVersion": state.version.to_string()},
                "items": state.jobs.values().collect::<Vec<_>>()
            })),
            ("GET", Some(name)) => match state.jobs.get(&name) {
                Some(job) => ResponseTemplate::new(200).set_body_json(job),
                None => status(404, "not found"),
            },
            ("DELETE", Some(name)) => match state.jobs.remove(&name) {
                Some(job) => ResponseTemplate::new(200).set_body_json(&job),
                None => status(404, "not found"),
            },
            _ => status(405, "not supported"),
        }
    }
}

/// How a fake Job ends.
#[derive(Debug, Clone, Copy)]
pub enum End {
    Failed,
    Deadline,
    Succeeded,
}

pub struct FakeKube {
    pub server: MockServer,
    responder: Responder,
}

impl FakeKube {
    pub async fn start() -> FakeKube {
        let server = MockServer::start().await;
        let responder = Responder::default();
        Mock::given(path_regex(format!(
            "^/apis/batch/v1/namespaces/{NAMESPACE}/jobs"
        )))
        .respond_with(responder.clone())
        .mount(&server)
        .await;
        FakeKube { server, responder }
    }

    pub fn client(&self) -> kube::Client {
        let mut config = kube::Config::new(self.server.uri().parse().expect("a URI"));
        config.default_namespace = NAMESPACE.to_owned();
        kube::Client::try_from(config).expect("a client")
    }

    /// The Job bodies POSTed so far.
    pub fn posted(&self) -> Vec<Value> {
        self.responder.state().posted.clone()
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.responder.state().jobs.values().cloned().collect()
    }

    /// Makes every create fail with `code`, echoing the Job in the message.
    pub fn reject_creates(&self, code: u16) {
        self.responder.state().reject_create = Some(code);
    }

    /// Adds a Job for `run_id` as if a launcher had created it.
    pub fn add_job(&self, name: &str, run_id: i64) {
        let job = Job {
            metadata: ObjectMeta {
                name: Some(name.to_owned()),
                namespace: Some(NAMESPACE.to_owned()),
                labels: Some(BTreeMap::from([
                    (
                        "app.kubernetes.io/name".to_owned(),
                        "analyst-prep".to_owned(),
                    ),
                    ("analyst-prep/run-id".to_owned(), run_id.to_string()),
                ])),
                ..ObjectMeta::default()
            },
            spec: None,
            status: Some(JobStatus {
                active: Some(1),
                ..JobStatus::default()
            }),
        };
        let mut state = self.responder.state();
        state.version += 1;
        state.jobs.insert(name.to_owned(), job);
    }

    /// Ends the Job `name` and queues a MODIFIED watch event for it.
    pub fn end_job(&self, name: &str, end: End) {
        let mut state = self.responder.state();
        state.version += 1;
        let version = state.version.to_string();
        let job = state.jobs.get_mut(name).expect("the Job exists");
        let (type_, reason, succeeded, failed) = match end {
            End::Failed => ("Failed", Some("BackoffLimitExceeded"), None, Some(1)),
            End::Deadline => ("Failed", Some("DeadlineExceeded"), None, Some(1)),
            End::Succeeded => ("Complete", None, Some(1), None),
        };
        job.metadata.resource_version = Some(version);
        job.status = Some(JobStatus {
            active: None,
            succeeded,
            failed,
            conditions: Some(vec![JobCondition {
                type_: type_.to_owned(),
                status: "True".to_owned(),
                reason: reason.map(str::to_owned),
                message: reason.map(|_| "Job has reached the specified backoff limit".to_owned()),
                ..JobCondition::default()
            }]),
            ..JobStatus::default()
        });
        let event = json!({"type": "MODIFIED", "object": job});
        state.events.push(event);
    }
}
