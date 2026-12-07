//! The part of Linear's GraphQL API the analyst uses to file data requests,
//! behind a trait so tests run against a fake.
//!
//! Only the analyst service holds the key; a profile Job never sees it.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use thiserror::Error;

use crate::config::Secret;

/// How long one Linear request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a Linear call failed.
#[derive(Debug, Error)]
pub enum LinearError {
    /// The request did not complete.
    #[error("linear: {0}")]
    Http(String),
    /// Linear answered with a status other than 2xx.
    #[error("linear answered HTTP {status}: {body}")]
    Status {
        /// The status.
        status: u16,
        /// The start of the body.
        body: String,
    },
    /// Linear answered with GraphQL errors.
    #[error("linear: {0}")]
    Graphql(String),
    /// The answer is not what was asked for (a team that does not exist, a
    /// missing field).
    #[error("linear: {0}")]
    Shape(String),
}

/// An issue to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIssue {
    /// The team's id.
    pub team_id: String,
    /// The title.
    pub title: String,
    /// The Markdown description.
    pub description: String,
    /// The assignee's user id.
    pub assignee_id: String,
    /// The labels' ids.
    pub label_ids: Vec<String>,
    /// The workflow state's id.
    pub state_id: String,
}

/// An issue Linear created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedIssue {
    /// Linear's id.
    pub id: String,
    /// The identifier, like `NEX-123`.
    pub identifier: String,
    /// The issue's address.
    pub url: Option<String>,
}

/// Where an issue is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatus {
    /// Not closed (triage, backlog, unstarted, started).
    Open,
    /// Closed as done, at the instant Linear gives (when it gives one).
    Completed(Option<DateTime<Utc>>),
    /// Closed as canceled (declined), at the instant Linear gives.
    Canceled(Option<DateTime<Utc>>),
    /// Linear no longer knows the issue.
    Gone,
}

/// The calls the filing worker makes.
#[async_trait]
pub trait LinearApi: Send + Sync {
    /// The id of the team named `name`.
    async fn team_id(&self, name: &str) -> Result<String, LinearError>;
    /// The id of a user, by display name or name; a UUID is its own id.
    async fn user_id(&self, name_or_id: &str) -> Result<String, LinearError>;
    /// The id of the label `name` of the team (or of the workspace), when it exists.
    async fn label_id(&self, team_id: &str, name: &str) -> Result<Option<String>, LinearError>;
    /// Creates the label `name` in the team.
    async fn create_label(&self, team_id: &str, name: &str) -> Result<String, LinearError>;
    /// The id of the team's Backlog state.
    async fn backlog_state_id(&self, team_id: &str) -> Result<String, LinearError>;
    /// Creates an issue.
    async fn create_issue(&self, issue: &NewIssue) -> Result<CreatedIssue, LinearError>;
    /// Adds a comment to an issue.
    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearError>;
    /// Where an issue is.
    async fn issue_status(&self, issue_id: &str) -> Result<IssueStatus, LinearError>;
}

/// Linear's GraphQL API over HTTP.
pub struct LinearClient {
    http: reqwest::Client,
    url: String,
    authorization: String,
}

impl std::fmt::Debug for LinearClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinearClient")
            .field("url", &self.url)
            .field("authorization", &"<redacted>")
            .finish()
    }
}

impl LinearClient {
    /// A client of the GraphQL API at `url`. An OAuth access token
    /// (`lin_oauth_...`) is sent as a bearer token, a personal API key as it is.
    pub fn new(url: &str, key: &Secret) -> Result<LinearClient, LinearError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| LinearError::Http(error.to_string()))?;
        let key = key.expose();
        let authorization = if key.starts_with("lin_oauth_") {
            format!("Bearer {key}")
        } else {
            key.to_owned()
        };
        Ok(LinearClient {
            http,
            url: url.to_owned(),
            authorization,
        })
    }

    async fn call(
        &self,
        operation: &str,
        query: &str,
        variables: Value,
    ) -> Result<Value, LinearError> {
        let response = self
            .http
            .post(&self.url)
            .header("Authorization", &self.authorization)
            .json(&json!({"operationName": operation, "query": query, "variables": variables}))
            .send()
            .await
            .map_err(|error| LinearError::Http(error.without_url().to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| LinearError::Http(error.without_url().to_string()))?;
        if !status.is_success() {
            return Err(LinearError::Status {
                status: status.as_u16(),
                body: text.chars().take(200).collect(),
            });
        }
        let body: Value = serde_json::from_str(&text)
            .map_err(|error| LinearError::Shape(format!("not JSON: {error}")))?;
        if let Some(errors) = body
            .get("errors")
            .and_then(Value::as_array)
            .filter(|e| !e.is_empty())
        {
            let messages: Vec<&str> = errors
                .iter()
                .filter_map(|error| error.get("message").and_then(Value::as_str))
                .collect();
            return Err(LinearError::Graphql(messages.join("; ")));
        }
        body.get("data")
            .cloned()
            .ok_or_else(|| LinearError::Shape("no data".to_owned()))
    }
}

fn first_id(data: &Value, path: &[&str]) -> Option<String> {
    let mut node = data;
    for key in path {
        node = node.get(key)?;
    }
    node.as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

fn looks_like_uuid(text: &str) -> bool {
    text.len() == 36
        && text.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

fn instant(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

#[async_trait]
impl LinearApi for LinearClient {
    async fn team_id(&self, name: &str) -> Result<String, LinearError> {
        let data = self
            .call(
                "TeamByName",
                "query TeamByName($name: String!) { teams(filter: {name: {eq: $name}}) { nodes { id } } }",
                json!({"name": name}),
            )
            .await?;
        first_id(&data, &["teams", "nodes"])
            .ok_or_else(|| LinearError::Shape(format!("no team named {name}")))
    }

    async fn user_id(&self, name_or_id: &str) -> Result<String, LinearError> {
        if looks_like_uuid(name_or_id) {
            return Ok(name_or_id.to_owned());
        }
        let data = self
            .call(
                "UserByName",
                "query UserByName($name: String!) { users(filter: {or: [{displayName: {eqIgnoreCase: $name}}, {name: {eqIgnoreCase: $name}}]}) { nodes { id } } }",
                json!({"name": name_or_id}),
            )
            .await?;
        first_id(&data, &["users", "nodes"])
            .ok_or_else(|| LinearError::Shape(format!("no user named {name_or_id}")))
    }

    async fn label_id(&self, team_id: &str, name: &str) -> Result<Option<String>, LinearError> {
        let data = self
            .call(
                "LabelByName",
                "query LabelByName($name: String!, $teamId: ID!) { issueLabels(filter: {name: {eq: $name}, or: [{team: {id: {eq: $teamId}}}, {team: {null: true}}]}) { nodes { id } } }",
                json!({"name": name, "teamId": team_id}),
            )
            .await?;
        Ok(first_id(&data, &["issueLabels", "nodes"]))
    }

    async fn create_label(&self, team_id: &str, name: &str) -> Result<String, LinearError> {
        let data = self
            .call(
                "LabelCreate",
                "mutation LabelCreate($input: IssueLabelCreateInput!) { issueLabelCreate(input: $input) { success issueLabel { id } } }",
                json!({"input": {"teamId": team_id, "name": name}}),
            )
            .await?;
        data.pointer("/issueLabelCreate/issueLabel/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| LinearError::Shape("the label was not created".to_owned()))
    }

    async fn backlog_state_id(&self, team_id: &str) -> Result<String, LinearError> {
        let data = self
            .call(
                "BacklogState",
                "query BacklogState($teamId: ID!) { workflowStates(filter: {team: {id: {eq: $teamId}}, type: {eq: \"backlog\"}}) { nodes { id } } }",
                json!({"teamId": team_id}),
            )
            .await?;
        first_id(&data, &["workflowStates", "nodes"])
            .ok_or_else(|| LinearError::Shape("the team has no Backlog state".to_owned()))
    }

    async fn create_issue(&self, issue: &NewIssue) -> Result<CreatedIssue, LinearError> {
        let data = self
            .call(
                "IssueCreate",
                "mutation IssueCreate($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { id identifier url } } }",
                json!({"input": {
                    "teamId": issue.team_id,
                    "title": issue.title,
                    "description": issue.description,
                    "assigneeId": issue.assignee_id,
                    "labelIds": issue.label_ids,
                    "stateId": issue.state_id,
                }}),
            )
            .await?;
        let created = data
            .pointer("/issueCreate/issue")
            .ok_or_else(|| LinearError::Shape("the issue was not created".to_owned()))?;
        let text = |key: &str| created.get(key).and_then(Value::as_str).map(str::to_owned);
        Ok(CreatedIssue {
            id: text("id").ok_or_else(|| LinearError::Shape("no issue id".to_owned()))?,
            identifier: text("identifier").unwrap_or_default(),
            url: text("url"),
        })
    }

    async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearError> {
        let data = self
            .call(
                "CommentCreate",
                "mutation CommentCreate($input: CommentCreateInput!) { commentCreate(input: $input) { success } }",
                json!({"input": {"issueId": issue_id, "body": body}}),
            )
            .await?;
        match data
            .pointer("/commentCreate/success")
            .and_then(Value::as_bool)
        {
            Some(true) => Ok(()),
            _ => Err(LinearError::Shape("the comment was not created".to_owned())),
        }
    }

    async fn issue_status(&self, issue_id: &str) -> Result<IssueStatus, LinearError> {
        let data = match self
            .call(
                "IssueState",
                "query IssueState($id: String!) { issue(id: $id) { id state { type } canceledAt completedAt } }",
                json!({"id": issue_id}),
            )
            .await
        {
            Ok(data) => data,
            Err(LinearError::Graphql(message)) if message.to_lowercase().contains("not found") => {
                return Ok(IssueStatus::Gone)
            }
            Err(error) => return Err(error),
        };
        let Some(issue) = data.get("issue").filter(|issue| !issue.is_null()) else {
            return Ok(IssueStatus::Gone);
        };
        Ok(match issue.pointer("/state/type").and_then(Value::as_str) {
            Some("canceled") => IssueStatus::Canceled(instant(issue.get("canceledAt"))),
            Some("completed") => IssueStatus::Completed(instant(issue.get("completedAt"))),
            Some(_) => IssueStatus::Open,
            None => return Err(LinearError::Shape("the issue has no state".to_owned())),
        })
    }
}
