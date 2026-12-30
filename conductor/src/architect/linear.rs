//! The Linear calls conductor itself makes for a ticket, as `LINEAR_API_KEY`:
//! finding it by its marker, the ids it is created with, putting its fields
//! right and commenting on it.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::github::text;
use crate::linear_api::{LinearApiError, LinearReviewApi};

/// Key of the team tickets are created in.
pub const TEAM_KEY: &str = "NEX";

/// The state tickets are created in; never Todo, which dispatches them.
pub const STATE: &str = "Backlog";

/// The Linear user tickets are assigned to.
pub const ASSIGNEE: &str = "Backend";

const SEARCH_QUERY: &str =
    "query Tickets($marker: String!, $team: String!, $closed: [String!]!) { \
issues(first: 10, filter: { team: { key: { eq: $team } }, description: { contains: $marker }, \
state: { type: { nin: $closed } } }) { nodes { id identifier url createdAt state { type name } \
assignee { id } labels { nodes { id } } } } }";

const SETUP_QUERY: &str =
    "query Setup($team: String!, $state: String!, $assignee: String!, $labels: [String!]!) { \
teams(filter: { key: { eq: $team } }) { nodes { id \
states(filter: { name: { eq: $state }, type: { eq: \"backlog\" } }) { nodes { id } } } } \
users(filter: { name: { eq: $assignee }, active: { eq: true } }) { nodes { id } } \
issueLabels(first: 50, filter: { name: { in: $labels } }) { nodes { id name team { key } } } }";

const UPDATE_MUTATION: &str = "mutation FixTicket($id: String!, $input: IssueUpdateInput!) { \
issueUpdate(id: $id, input: $input) { success } }";

/// The ids a ticket is created with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    pub team_id: String,
    pub state_id: String,
    pub assignee_id: String,
    /// Each label as `{"id", "name"}`.
    pub labels: Vec<Value>,
}

/// The Linear calls of an architect job. A ticket is Linear's issue node:
/// `id identifier createdAt state { type name } assignee { id } labels`.
#[async_trait::async_trait]
pub trait ArchitectLinear: Send + Sync {
    /// The open issues whose description carries the marker.
    async fn tickets(&self, marker: &str) -> Result<Vec<Value>, LinearApiError>;
    /// The team, state, assignee and labels of a new ticket. A label Linear
    /// does not have is left out.
    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError>;
    /// Changes fields of an issue (`IssueUpdateInput`).
    async fn update(&self, issue_id: &str, fields: Value) -> Result<(), LinearApiError>;
    /// Comments on an issue.
    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError>;
}

/// The `nodes` of a connection.
pub(super) fn nodes(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

impl LinearReviewApi {
    async fn data(&self, query: &str, variables: Value) -> Result<Value, LinearApiError> {
        let envelope = self.reader.post::<Value>(query, variables).await?;
        if let Some(errors) = envelope.errors.filter(|e| !e.is_empty()) {
            return Err(LinearApiError::GraphQl(Value::Array(errors).to_string()));
        }
        envelope
            .data
            .ok_or_else(|| LinearApiError::Malformed("missing data".into()))
    }
}

#[async_trait::async_trait]
impl ArchitectLinear for LinearReviewApi {
    async fn tickets(&self, marker: &str) -> Result<Vec<Value>, LinearApiError> {
        let variables = json!({ "marker": marker, "team": TEAM_KEY,
                                "closed": ["completed", "canceled", "duplicate"] });
        let data = self.data(SEARCH_QUERY, variables).await?;
        data["issues"]["nodes"]
            .as_array()
            .cloned()
            .ok_or_else(|| LinearApiError::Malformed("no issues".into()))
    }

    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError> {
        let variables =
            json!({ "team": TEAM_KEY, "state": STATE, "assignee": ASSIGNEE, "labels": labels });
        let data = self.data(SETUP_QUERY, variables).await?;
        let team = nodes(&data["teams"])
            .first()
            .ok_or_else(|| LinearApiError::Malformed(format!("no team {TEAM_KEY}")))?;
        let state = nodes(&team["states"])
            .first()
            .ok_or_else(|| LinearApiError::NoSuchState(STATE.to_string()))?;
        let [assignee] = nodes(&data["users"]) else {
            return Err(LinearApiError::Malformed(format!(
                "{} active users are named {ASSIGNEE}, not one",
                nodes(&data["users"]).len()
            )));
        };
        let mut found = Vec::new();
        for name in labels {
            let label = nodes(&data["issueLabels"]).iter().find(|l| {
                l["name"] == *name && (l["team"].is_null() || l["team"]["key"] == TEAM_KEY)
            });
            match label {
                Some(label) => found.push(json!({ "id": label["id"], "name": label["name"] })),
                None => tracing::warn!(
                    label = name,
                    "Linear has no such label; the ticket is filed without it"
                ),
            }
        }
        Ok(Setup {
            team_id: text(&team["id"]).into(),
            state_id: text(&state["id"]).into(),
            assignee_id: text(&assignee["id"]).into(),
            labels: found,
        })
    }

    async fn update(&self, issue_id: &str, fields: Value) -> Result<(), LinearApiError> {
        self.writer
            .mutate(
                UPDATE_MUTATION,
                json!({ "id": issue_id, "input": fields }),
                "issueUpdate",
            )
            .await
    }

    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError> {
        self.writer.comment(issue_id, body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linear_api::{LinearGraphql, LinearIdentity, LinearWriter};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(data: Value) -> (MockServer, LinearReviewApi) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
            .mount(&server)
            .await;
        let url = Some(server.uri());
        let client = LinearReviewApi::new(
            LinearGraphql::new("k", url.clone()).unwrap(),
            LinearWriter::new(LinearIdentity::ApiKey("k".into()), url).unwrap(),
        );
        (server, client)
    }

    fn setup_answer(users: Value) -> Value {
        json!({
            "teams": {"nodes": [{"id": "t", "states": {"nodes": [{"id": "s"}]}}]},
            "users": {"nodes": users},
            "issueLabels": {"nodes": [
                {"id": "l-other", "name": "dependabot", "team": {"key": "OTH"}},
                {"id": "l-dep", "name": "dependabot", "team": {"key": "NEX"}},
                {"id": "l-all", "name": "shared", "team": null}]},
        })
    }

    #[tokio::test]
    async fn labels_come_from_the_team_or_the_workspace_and_a_missing_one_is_left_out() {
        let (_server, linear) = client(setup_answer(json!([{"id": "u"}]))).await;
        let setup = linear
            .setup(&["dependabot", "shared", "nope"])
            .await
            .unwrap();
        let ids: Vec<_> = setup.labels.iter().map(|l| text(&l["id"])).collect();
        assert_eq!(ids, ["l-dep", "l-all"]);
        assert_eq!(
            (setup.team_id.as_str(), setup.state_id.as_str()),
            ("t", "s")
        );
    }

    #[tokio::test]
    async fn the_assignee_must_be_exactly_one_user() {
        for users in [json!([]), json!([{"id": "a"}, {"id": "b"}])] {
            let (_server, linear) = client(setup_answer(users)).await;
            assert!(linear.setup(&[]).await.is_err());
        }
    }

    #[tokio::test]
    async fn tickets_are_searched_by_marker_among_open_issues_of_the_team() {
        let (server, linear) = client(json!({"issues": {"nodes": [{
            "id": "i", "identifier": "NEX-1", "url": "u", "createdAt": "2026-01-01T00:00:00Z",
            "state": {"type": "backlog", "name": "Backlog"}, "assignee": null, "labels": {"nodes": [{"id": "l"}]}}]}}))
        .await;
        let found = linear.tickets("<!-- m -->").await.unwrap();
        assert_eq!(found[0]["identifier"], "NEX-1");
        let sent: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(sent["variables"]["marker"], "<!-- m -->");
        assert_eq!(sent["variables"]["team"], "NEX");
    }
}
