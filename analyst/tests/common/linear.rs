//! A fake Linear GraphQL API: it keeps the issues, labels and comments it is
//! asked to create, answers by the operation name of the request, and records
//! every call.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use analyst::config::Secret;
use analyst::profile::requests::LinearClient;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

pub const OWNER_ID: &str = "6a0d0d0f-18b2-419e-a28a-7cb46cf94c64";
pub const AGENT_ID: &str = "76d7bde0-712d-4b59-81fc-212cca6a773b";

#[derive(Debug, Clone)]
pub struct FakeIssue {
    pub id: String,
    pub identifier: String,
    pub state_type: String,
    pub canceled_at: Option<String>,
    pub completed_at: Option<String>,
    pub input: Value,
}

#[derive(Default)]
struct State {
    labels: Vec<(String, String)>,
    issues: BTreeMap<String, FakeIssue>,
    comments: Vec<(String, String)>,
    operations: Vec<String>,
    authorizations: Vec<String>,
    fail_next: u32,
    deny_label_create: bool,
    forget_issues: bool,
    next: u32,
}

#[derive(Clone, Default)]
struct Responder(Arc<Mutex<State>>);

impl Responder {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn data(value: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": value }))
}

fn graphql_error(message: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "errors": [{ "message": message }] }))
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.state();
        let body: Value = serde_json::from_slice(&request.body).expect("a JSON body");
        let operation = body["operationName"].as_str().unwrap_or("").to_owned();
        let variables = body["variables"].clone();
        state.operations.push(operation.clone());
        state.authorizations.push(
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned(),
        );
        if state.fail_next > 0 {
            state.fail_next -= 1;
            return ResponseTemplate::new(500).set_body_string("upstream error");
        }
        match operation.as_str() {
            "TeamByName" => {
                if variables["name"] == "NexusBoard" {
                    data(json!({"teams": {"nodes": [{"id": "team-1"}]}}))
                } else {
                    data(json!({"teams": {"nodes": []}}))
                }
            }
            "UserByName" => {
                let name = variables["name"].as_str().unwrap_or("").to_lowercase();
                let id = match name.as_str() {
                    "lasse alm" => Some(OWNER_ID),
                    "backend" => Some(AGENT_ID),
                    _ => None,
                };
                data(
                    json!({"users": {"nodes": id.map(|id| json!({"id": id})).into_iter().collect::<Vec<_>>()}}),
                )
            }
            "LabelByName" => {
                let name = variables["name"].as_str().unwrap_or("");
                let nodes: Vec<Value> = state
                    .labels
                    .iter()
                    .filter(|(label, _)| label == name)
                    .map(|(_, id)| json!({"id": id}))
                    .collect();
                data(json!({"issueLabels": {"nodes": nodes}}))
            }
            "LabelCreate" => {
                if state.deny_label_create {
                    return graphql_error("You do not have permission to create labels");
                }
                state.next += 1;
                let id = format!("label-{}", state.next);
                let name = variables["input"]["name"].as_str().unwrap_or("").to_owned();
                state.labels.push((name, id.clone()));
                data(json!({"issueLabelCreate": {"success": true, "issueLabel": {"id": id}}}))
            }
            "BacklogState" => data(json!({"workflowStates": {"nodes": [{"id": "state-backlog"}]}})),
            "IssueCreate" => {
                state.next += 1;
                let n = state.next;
                let issue = FakeIssue {
                    id: format!("issue-{n}"),
                    identifier: format!("NEX-{}", 100 + n),
                    state_type: "backlog".to_owned(),
                    canceled_at: None,
                    completed_at: None,
                    input: variables["input"].clone(),
                };
                let created = json!({"id": issue.id, "identifier": issue.identifier,
                                     "url": format!("https://linear.app/x/issue/{}", issue.identifier)});
                state.issues.insert(issue.id.clone(), issue);
                data(json!({"issueCreate": {"success": true, "issue": created}}))
            }
            "CommentCreate" => {
                let issue = variables["input"]["issueId"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                let text = variables["input"]["body"].as_str().unwrap_or("").to_owned();
                state.comments.push((issue, text));
                data(json!({"commentCreate": {"success": true}}))
            }
            "IssueState" => {
                let id = variables["id"].as_str().unwrap_or("");
                if state.forget_issues {
                    return graphql_error("Entity not found: Issue");
                }
                match state.issues.get(id) {
                    Some(issue) => data(json!({"issue": {
                        "id": issue.id,
                        "state": {"type": issue.state_type},
                        "canceledAt": issue.canceled_at,
                        "completedAt": issue.completed_at,
                    }})),
                    None => data(json!({"issue": null})),
                }
            }
            other => graphql_error(&format!("unknown operation {other}")),
        }
    }
}

pub struct FakeLinear {
    pub server: MockServer,
    responder: Responder,
}

impl FakeLinear {
    pub async fn start() -> FakeLinear {
        let server = MockServer::start().await;
        let responder = Responder::default();
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(responder.clone())
            .mount(&server)
            .await;
        FakeLinear { server, responder }
    }

    pub fn url(&self) -> String {
        format!("{}/graphql", self.server.uri())
    }

    pub fn client(&self, key: &str) -> LinearClient {
        LinearClient::new(&self.url(), &Secret::new(key)).expect("a client")
    }

    /// Adds a label that already exists in the team.
    pub fn add_label(&self, name: &str, id: &str) {
        self.responder
            .state()
            .labels
            .push((name.to_owned(), id.to_owned()));
    }

    /// Makes creating a label fail as if the key had no permission to.
    pub fn deny_label_create(&self) {
        self.responder.state().deny_label_create = true;
    }

    /// The next `n` calls answer HTTP 500.
    pub fn fail_next(&self, n: u32) {
        self.responder.state().fail_next = n;
    }

    /// Makes every issue unknown to Linear, as if they were deleted.
    pub fn forget_issues(&self) {
        self.responder.state().forget_issues = true;
    }

    /// Moves an issue to a state type (`canceled`, `completed`, `started` ...).
    pub fn set_state(&self, issue_id: &str, state_type: &str, at: &str) {
        let mut state = self.responder.state();
        let issue = state.issues.get_mut(issue_id).expect("the issue exists");
        issue.state_type = state_type.to_owned();
        match state_type {
            "canceled" => issue.canceled_at = Some(at.to_owned()),
            "completed" => issue.completed_at = Some(at.to_owned()),
            _ => {}
        }
    }

    pub fn issues(&self) -> Vec<FakeIssue> {
        self.responder.state().issues.values().cloned().collect()
    }

    pub fn comments(&self) -> Vec<(String, String)> {
        self.responder.state().comments.clone()
    }

    pub fn labels(&self) -> Vec<(String, String)> {
        self.responder.state().labels.clone()
    }

    pub fn operations(&self) -> Vec<String> {
        self.responder.state().operations.clone()
    }

    pub fn authorizations(&self) -> Vec<String> {
        self.responder.state().authorizations.clone()
    }
}
