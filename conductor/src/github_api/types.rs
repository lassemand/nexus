//! What conductor reads from GitHub, as plain types. The traits that read them
//! live with their users: [`crate::architect::github`] and
//! [`crate::review::main_ci::github`].

use serde::{Deserialize, Serialize};

/// A pull request with the text a ticket needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullDetail {
    pub title: String,
    pub body: String,
    pub url: String,
    pub head_sha: String,
    pub open: bool,
    pub merged: bool,
}

/// One commit: its author's login and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub author: String,
    pub message: String,
}

/// One changed file with its patch, which GitHub leaves out when it is large.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChangedFile {
    pub filename: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub patch: Option<String>,
}

/// One step of an Actions job.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Step {
    pub name: String,
    pub conclusion: Option<String>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One run of a workflow, in its latest attempt, as the API and the
/// `workflow_run` webhook describe it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: i64,
    /// Rises with every run of the workflow; a re-run keeps it.
    pub run_number: i64,
    pub run_attempt: i32,
    /// The workflow's file, `.github/workflows/<file>`.
    pub path: String,
    /// The branch or tag it ran on.
    pub head_branch: Option<String>,
    /// `push`, `schedule`, and so on.
    pub event: String,
    /// `queued`, `in_progress`, `completed`, and so on.
    pub status: String,
    pub conclusion: Option<String>,
    pub head_sha: String,
    pub html_url: String,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// One job of a run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RunJob {
    pub id: u64,
    /// With the calling jobs in front: `nexus / build nexus / docker`.
    pub name: String,
    pub conclusion: Option<String>,
    pub html_url: String,
    pub head_sha: String,
    pub head_branch: Option<String>,
}

/// A message a job left on its check run (`::notice title=...::...`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Annotation {
    pub title: Option<String>,
    pub message: Option<String>,
}

/// A merged pull request a commit on `main` came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPull {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub head_ref: String,
    /// Repository the head branch lives in, when GitHub says.
    pub head_repo: Option<String>,
    pub merged_at: chrono::DateTime<chrono::Utc>,
}
