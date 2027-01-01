//! Creating the `CI red on main` issue in Linear, as `LINEAR_API_KEY`.

use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::linear_api::{LinearApiError, LinearGraphql};

/// Label of the issue.
pub const LABEL: &str = "Bug";

const SETUP_QUERY: &str =
    "query MainCiSetup($team: String!, $state: String!, $assignee: String!, $label: String!) { \
teams(filter: { key: { eq: $team } }) { nodes { id \
states(filter: { name: { eq: $state } }) { nodes { id } } } } \
users(filter: { active: { eq: true }, or: [{ name: { eq: $assignee } }, { email: { eq: $assignee } }] }) { nodes { id } } \
issueLabels(first: 50, filter: { name: { eq: $label } }) { nodes { id team { key } } } }";

const CREATE_MUTATION: &str = "mutation CreateMainCiIssue($input: IssueCreateInput!) { \
issueCreate(input: $input) { success issue { identifier } } }";

/// The issue to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIssue {
    /// The issue's id, chosen by conductor so a retry cannot create a second.
    pub id: Uuid,
    /// Key of the team, for example `NEX`.
    pub team: String,
    /// Name or email of the assignee.
    pub assignee: String,
    /// Name of the workflow state it starts in.
    pub state: String,
    pub title: String,
    pub description: String,
}

/// Creates the issue.
#[async_trait::async_trait]
pub trait MainCiLinear: Send + Sync {
    /// Creates the issue and returns its identifier. An assignee or label
    /// Linear does not have is left out; a missing team or state is an error.
    async fn create_issue(&self, issue: &NewIssue) -> Result<String, LinearApiError>;
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[async_trait::async_trait]
impl MainCiLinear for LinearGraphql {
    async fn create_issue(&self, issue: &NewIssue) -> Result<String, LinearApiError> {
        #[derive(Deserialize)]
        struct Setup {
            teams: Nodes<Team>,
            users: Nodes<Id>,
            #[serde(rename = "issueLabels")]
            labels: Nodes<Label>,
        }
        #[derive(Deserialize)]
        struct Team {
            id: String,
            states: Nodes<Id>,
        }
        #[derive(Deserialize)]
        struct Label {
            id: String,
            team: Option<Key>,
        }
        #[derive(Deserialize)]
        struct Key {
            key: String,
        }
        let setup: Setup = self
            .ask(
                SETUP_QUERY,
                json!({ "team": issue.team, "state": issue.state,
                        "assignee": issue.assignee, "label": LABEL }),
            )
            .await?;
        let team = setup
            .teams
            .nodes
            .into_iter()
            .next()
            .ok_or_else(|| LinearApiError::Malformed(format!("no team {}", issue.team)))?;
        let state = team
            .states
            .nodes
            .first()
            .ok_or_else(|| LinearApiError::NoSuchState(issue.state.clone()))?;
        let mut input = json!({
            "id": issue.id,
            "teamId": team.id,
            "stateId": state.id,
            "title": issue.title,
            "description": issue.description,
        });
        match &setup.users.nodes[..] {
            [user] => input["assigneeId"] = json!(user.id),
            users => tracing::error!(
                assignee = %issue.assignee,
                found = users.len(),
                "CONDUCTOR_MAIN_CI_ASSIGNEE does not name exactly one active Linear user; the issue is created without an assignee"
            ),
        }
        match setup
            .labels
            .nodes
            .iter()
            .find(|l| l.team.as_ref().is_none_or(|t| t.key == issue.team))
        {
            Some(label) => input["labelIds"] = json!([label.id]),
            None => tracing::warn!(
                label = LABEL,
                "Linear has no such label; the issue is created without it"
            ),
        }
        let data: Value = self.ask(CREATE_MUTATION, json!({ "input": input })).await?;
        let created = &data["issueCreate"];
        if created["success"].as_bool() != Some(true) {
            return Err(LinearApiError::Unsuccessful);
        }
        created["issue"]["identifier"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| LinearApiError::Malformed("no issueCreate.issue.identifier".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn issue() -> NewIssue {
        NewIssue {
            id: Uuid::new_v4(),
            team: "NEX".into(),
            assignee: "Backend".into(),
            state: "Todo".into(),
            title: "CI red on main: x".into(),
            description: "body".into(),
        }
    }

    async fn server(setup: Value) -> (MockServer, LinearGraphql) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("MainCiSetup"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": setup })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("CreateMainCiIssue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data":
                { "issueCreate": { "success": true, "issue": { "identifier": "NEX-9" } } } })))
            .mount(&server)
            .await;
        let client = LinearGraphql::new("k", Some(server.uri())).unwrap();
        (server, client)
    }

    async fn input(server: &MockServer) -> Value {
        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        body["variables"]["input"].clone()
    }

    #[tokio::test]
    async fn the_issue_is_created_with_its_id_state_assignee_and_label() {
        let (server, client) = server(json!({
            "teams": { "nodes": [{ "id": "t", "states": { "nodes": [{ "id": "s" }] } }] },
            "users": { "nodes": [{ "id": "u" }] },
            "issueLabels": { "nodes": [
                { "id": "other", "team": { "key": "OTH" } }, { "id": "bug", "team": null }] }
        }))
        .await;
        let issue = issue();
        assert_eq!(client.create_issue(&issue).await.unwrap(), "NEX-9");
        let input = input(&server).await;
        assert_eq!(input["id"], json!(issue.id));
        assert_eq!(input["stateId"], "s");
        assert_eq!(input["assigneeId"], "u");
        assert_eq!(input["labelIds"], json!(["bug"]));
    }

    #[tokio::test]
    async fn an_unknown_assignee_or_label_does_not_stop_it_but_an_unknown_state_does() {
        let setup = |states: Value| {
            json!({
                "teams": { "nodes": [{ "id": "t", "states": { "nodes": states } }] },
                "users": { "nodes": [] }, "issueLabels": { "nodes": [] }
            })
        };
        let (asked, client) = server(setup(json!([{ "id": "s" }]))).await;
        client.create_issue(&issue()).await.unwrap();
        assert!(input(&asked).await.get("assigneeId").is_none());
        let (_server, client) = server(setup(json!([]))).await;
        assert!(matches!(
            client.create_issue(&issue()).await,
            Err(LinearApiError::NoSuchState(_))
        ));
    }
}
