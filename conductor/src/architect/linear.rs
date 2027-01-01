//! The Linear calls conductor itself makes for a ticket, as `LINEAR_API_KEY`:
//! finding it by its marker, the ids it is created with, putting its fields
//! right and commenting on it.

use serde::Deserialize;
use serde_json::{json, Value};

use super::prompt::LabelRef;
use crate::linear_api::{LinearApiError, LinearGraphql};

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

const COMMENT_MUTATION: &str = "mutation TicketNote($issue: String!, $body: String!) { \
commentCreate(input: { issueId: $issue, body: $body }) { success } }";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Id {
    id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct State {
    #[serde(rename = "type")]
    state_type: String,
    name: String,
}

/// An open ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub id: String,
    pub identifier: String,
    pub url: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub state_type: String,
    pub state_name: String,
    pub assignee_id: Option<String>,
    pub label_ids: Vec<String>,
}

/// The ids a ticket is created with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    pub team_id: String,
    pub state_id: String,
    pub assignee_id: String,
    pub labels: Vec<LabelRef>,
}

/// The Linear calls of an architect job.
#[async_trait::async_trait]
pub trait ArchitectLinear: Send + Sync {
    /// The open issues whose description carries the marker.
    async fn tickets(&self, marker: &str) -> Result<Vec<Ticket>, LinearApiError>;
    /// The team, state, assignee and labels of a new ticket. A label Linear
    /// does not have is left out.
    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError>;
    /// Changes fields of an issue (`IssueUpdateInput`).
    async fn update(&self, issue_id: &str, fields: Value) -> Result<(), LinearApiError>;
    /// Comments on an issue.
    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError>;
}

impl LinearGraphql {
    pub(crate) async fn ask<T: for<'de> Deserialize<'de>>(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<T, LinearApiError> {
        let envelope = self.post(query, variables).await?;
        if let Some(errors) = envelope.errors.filter(|e| !e.is_empty()) {
            return Err(LinearApiError::GraphQl(Value::Array(errors).to_string()));
        }
        envelope
            .data
            .ok_or_else(|| LinearApiError::Malformed("missing data".into()))
    }

    async fn write(
        &self,
        query: &str,
        variables: Value,
        field: &str,
    ) -> Result<(), LinearApiError> {
        let data: Value = self.ask(query, variables).await?;
        match data[field]["success"].as_bool() {
            Some(true) => Ok(()),
            Some(false) => Err(LinearApiError::Unsuccessful),
            None => Err(LinearApiError::Malformed(format!("no {field}.success"))),
        }
    }
}

/// The query and variables that find the open tickets carrying `marker`; read
/// the answer with [`tickets_from`].
pub(crate) fn tickets_request(marker: &str) -> (&'static str, Value) {
    (
        SEARCH_QUERY,
        json!({ "marker": marker, "team": TEAM_KEY,
                "closed": ["completed", "canceled", "duplicate"] }),
    )
}

/// The tickets in the `data` of a [`tickets_request`]'s answer.
pub(crate) fn tickets_from(data: Value) -> Result<Vec<Ticket>, LinearApiError> {
    #[derive(Deserialize)]
    struct Data {
        issues: Nodes<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
        identifier: String,
        url: String,
        #[serde(rename = "createdAt")]
        created_at: chrono::DateTime<chrono::Utc>,
        state: State,
        assignee: Option<Id>,
        labels: Nodes<Id>,
    }
    let data: Data =
        serde_json::from_value(data).map_err(|e| LinearApiError::Malformed(e.to_string()))?;
    Ok(data
        .issues
        .nodes
        .into_iter()
        .map(|n| Ticket {
            id: n.id,
            identifier: n.identifier,
            url: n.url,
            created_at: n.created_at,
            state_type: n.state.state_type,
            state_name: n.state.name,
            assignee_id: n.assignee.map(|a| a.id),
            label_ids: n.labels.nodes.into_iter().map(|l| l.id).collect(),
        })
        .collect())
}

#[async_trait::async_trait]
impl ArchitectLinear for LinearGraphql {
    async fn tickets(&self, marker: &str) -> Result<Vec<Ticket>, LinearApiError> {
        let (query, variables) = tickets_request(marker);
        tickets_from(self.ask(query, variables).await?)
    }

    async fn setup(&self, labels: &[&str]) -> Result<Setup, LinearApiError> {
        #[derive(Deserialize)]
        struct Data {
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
            name: String,
            team: Option<Key>,
        }
        #[derive(Deserialize)]
        struct Key {
            key: String,
        }
        let data: Data = self
            .ask(
                SETUP_QUERY,
                json!({ "team": TEAM_KEY, "state": STATE, "assignee": ASSIGNEE, "labels": labels }),
            )
            .await?;
        let team = data
            .teams
            .nodes
            .into_iter()
            .next()
            .ok_or_else(|| LinearApiError::Malformed(format!("no team {TEAM_KEY}")))?;
        let state = team
            .states
            .nodes
            .into_iter()
            .next()
            .ok_or_else(|| LinearApiError::NoSuchState(STATE.to_string()))?;
        let [assignee] = &data.users.nodes[..] else {
            return Err(LinearApiError::Malformed(format!(
                "{} active users are named {ASSIGNEE}, not one",
                data.users.nodes.len()
            )));
        };
        let mut found = Vec::new();
        for name in labels {
            let label = data.labels.nodes.iter().find(|l| {
                l.name == *name && l.team.as_ref().is_none_or(|team| team.key == TEAM_KEY)
            });
            match label {
                Some(label) => found.push(LabelRef {
                    id: label.id.clone(),
                    name: label.name.clone(),
                }),
                None => tracing::warn!(
                    label = name,
                    "Linear has no such label; the ticket is filed without it"
                ),
            }
        }
        Ok(Setup {
            team_id: team.id,
            state_id: state.id,
            assignee_id: assignee.id.clone(),
            labels: found,
        })
    }

    async fn update(&self, issue_id: &str, fields: Value) -> Result<(), LinearApiError> {
        self.write(
            UPDATE_MUTATION,
            json!({ "id": issue_id, "input": fields }),
            "issueUpdate",
        )
        .await
    }

    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError> {
        self.write(
            COMMENT_MUTATION,
            json!({ "issue": issue_id, "body": body }),
            "commentCreate",
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(data: Value) -> (MockServer, LinearGraphql) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
            .mount(&server)
            .await;
        let client = LinearGraphql::new("k", Some(server.uri())).unwrap();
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
        let ids: Vec<_> = setup.labels.iter().map(|l| l.id.as_str()).collect();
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
        assert_eq!(found[0].identifier, "NEX-1");
        assert_eq!(found[0].label_ids, ["l"]);
        let sent: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(sent["variables"]["marker"], "<!-- m -->");
        assert_eq!(sent["variables"]["team"], "NEX");
    }

    #[tokio::test]
    async fn a_refused_write_is_an_error() {
        let (_server, linear) = client(json!({"commentCreate": {"success": false}})).await;
        assert!(matches!(
            linear.comment("i", "x").await,
            Err(LinearApiError::Unsuccessful)
        ));
        let (_server, linear) = client(json!({"commentCreate": {"success": true}})).await;
        linear.comment("i", "x").await.unwrap();
    }
}
