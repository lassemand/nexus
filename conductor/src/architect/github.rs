//! What an architect job reads from GitHub, as the author app. The session
//! never calls GitHub: conductor collects this and hands it over as files.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::github_api::{GithubApiError, GithubRest};
use crate::review::ci_gate::CheckRun;
use crate::review::ReviewGithub;

/// Most bytes of one job log kept; the end of a longer log is what counts.
const MAX_LOG_DOWNLOAD: usize = 32 * 1024 * 1024;

/// How long a log download may take.
const LOG_TIMEOUT: Duration = Duration::from_secs(60);

const PER_PAGE: usize = 100;

/// Pages read of a pull request's commits or files.
const MAX_PAGES: usize = 5;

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

/// A run of a workflow, as the `workflow_run` webhook and the API describe it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    pub run_attempt: u64,
    /// The workflow's file, `.github/workflows/<file>`.
    pub path: String,
    /// What started it: `push`, `workflow_run`, `workflow_dispatch`, ...
    pub event: String,
    /// The branch or tag it ran on.
    pub head_branch: Option<String>,
    pub conclusion: Option<String>,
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

/// The GitHub reads of an architect job.
#[async_trait::async_trait]
pub trait ArchitectGithub: Send + Sync {
    /// The pull request as it is now.
    async fn pull(&self, repo: &str, number: u64) -> Result<PullDetail, GithubApiError>;
    /// The pull request's commits.
    async fn commits(&self, repo: &str, number: u64) -> Result<Vec<CommitInfo>, GithubApiError>;
    /// The pull request's changed files.
    async fn files(&self, repo: &str, number: u64) -> Result<Vec<ChangedFile>, GithubApiError>;
    /// Every check run of a commit.
    async fn checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GithubApiError>;
    /// The steps of an Actions job.
    async fn job_steps(&self, repo: &str, job: u64) -> Result<Vec<Step>, GithubApiError>;
    /// The log of an Actions job.
    async fn job_log(&self, repo: &str, job: u64) -> Result<String, GithubApiError>;
    /// The completed runs of a workflow file that can have finished after
    /// `since`.
    async fn runs(
        &self,
        repo: &str,
        workflow: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<WorkflowRun>, GithubApiError>;
    /// The jobs of one attempt of a run.
    async fn run_jobs(
        &self,
        repo: &str,
        run: u64,
        attempt: u64,
    ) -> Result<Vec<RunJob>, GithubApiError>;
    /// The annotations of a job.
    async fn annotations(&self, repo: &str, job: u64) -> Result<Vec<Annotation>, GithubApiError>;
    /// The tags that start with `prefix`.
    async fn tags(&self, repo: &str, prefix: &str) -> Result<Vec<String>, GithubApiError>;
    /// The messages of the commits in `head` but not in `base`, oldest first.
    async fn range(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, GithubApiError>;
}

impl GithubRest {
    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, GithubApiError> {
        let response = self.send(reqwest::Method::GET, path, None).await?;
        Self::check(&response, &[])?;
        response
            .json()
            .await
            .map_err(|e| GithubApiError::Malformed(e.without_url().to_string()))
    }

    pub(crate) async fn get_pages<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, GithubApiError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let got: Vec<T> = self
                .get_json(&format!("{path}?per_page={PER_PAGE}&page={page}"))
                .await?;
            let last = got.len() < PER_PAGE;
            out.extend(got);
            if last {
                break;
            }
        }
        Ok(out)
    }
}

impl GithubRest {
    /// The items GitHub lists under `field` of a paged object.
    async fn get_listed<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        query: &str,
        field: &str,
    ) -> Result<Vec<T>, GithubApiError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let mut body: serde_json::Value = self
                .get_json(&format!("{path}?{query}per_page={PER_PAGE}&page={page}"))
                .await?;
            let got: Vec<T> = serde_json::from_value(body[field].take())
                .map_err(|e| GithubApiError::Malformed(e.to_string()))?;
            let last = got.len() < PER_PAGE;
            out.extend(got);
            if last {
                break;
            }
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl ArchitectGithub for GithubRest {
    async fn pull(&self, repo: &str, number: u64) -> Result<PullDetail, GithubApiError> {
        #[derive(Deserialize)]
        struct Body {
            title: Option<String>,
            body: Option<String>,
            html_url: String,
            state: String,
            #[serde(default)]
            merged: bool,
            head: Head,
        }
        #[derive(Deserialize)]
        struct Head {
            sha: String,
        }
        let pr: Body = self
            .get_json(&format!("/repos/{repo}/pulls/{number}"))
            .await?;
        Ok(PullDetail {
            title: pr.title.unwrap_or_default(),
            body: pr.body.unwrap_or_default(),
            url: pr.html_url,
            head_sha: pr.head.sha,
            open: pr.state == "open" && !pr.merged,
            merged: pr.merged,
        })
    }

    async fn commits(&self, repo: &str, number: u64) -> Result<Vec<CommitInfo>, GithubApiError> {
        #[derive(Deserialize)]
        struct Item {
            author: Option<User>,
            commit: Commit,
        }
        #[derive(Deserialize)]
        struct User {
            login: Option<String>,
        }
        #[derive(Deserialize)]
        struct Commit {
            message: String,
        }
        let items: Vec<Item> = self
            .get_pages(&format!("/repos/{repo}/pulls/{number}/commits"))
            .await?;
        Ok(items
            .into_iter()
            .map(|i| CommitInfo {
                author: i.author.and_then(|a| a.login).unwrap_or_default(),
                message: i.commit.message,
            })
            .collect())
    }

    async fn files(&self, repo: &str, number: u64) -> Result<Vec<ChangedFile>, GithubApiError> {
        self.get_pages(&format!("/repos/{repo}/pulls/{number}/files"))
            .await
    }

    async fn checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        ReviewGithub::check_runs(self, repo, sha).await
    }

    async fn job_steps(&self, repo: &str, job: u64) -> Result<Vec<Step>, GithubApiError> {
        #[derive(Deserialize)]
        struct Body {
            #[serde(default)]
            steps: Vec<Step>,
        }
        let body: Body = self
            .get_json(&format!("/repos/{repo}/actions/jobs/{job}"))
            .await?;
        Ok(body.steps)
    }

    /// GitHub answers with a redirect to a storage host; reqwest drops the
    /// `Authorization` header when it follows one to another host.
    async fn job_log(&self, repo: &str, job: u64) -> Result<String, GithubApiError> {
        let mut response = self
            .send_within(
                reqwest::Method::GET,
                &format!("/repos/{repo}/actions/jobs/{job}/logs"),
                None,
                Some(LOG_TIMEOUT),
            )
            .await?;
        Self::check(&response, &[])?;
        let mut log: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| GithubApiError::Network(e.without_url().to_string()))?
        {
            log.extend_from_slice(&chunk);
            if log.len() > 2 * MAX_LOG_DOWNLOAD {
                log.drain(..log.len() - MAX_LOG_DOWNLOAD);
            }
        }
        Ok(String::from_utf8_lossy(&log).into_owned())
    }

    /// GitHub filters by creation only, so runs created up to a day earlier
    /// are read too: they can have finished, or been run again, since.
    async fn runs(
        &self,
        repo: &str,
        workflow: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<WorkflowRun>, GithubApiError> {
        let created = (since - chrono::Duration::days(1)).format("%Y-%m-%dT%H:%M:%SZ");
        self.get_listed(
            &format!("/repos/{repo}/actions/workflows/{workflow}/runs"),
            &format!("status=completed&created=%3E%3D{created}&"),
            "workflow_runs",
        )
        .await
    }

    async fn run_jobs(
        &self,
        repo: &str,
        run: u64,
        attempt: u64,
    ) -> Result<Vec<RunJob>, GithubApiError> {
        let path = format!("/repos/{repo}/actions/runs/{run}/attempts/{attempt}/jobs");
        self.get_listed(&path, "", "jobs").await
    }

    async fn annotations(&self, repo: &str, job: u64) -> Result<Vec<Annotation>, GithubApiError> {
        self.get_pages(&format!("/repos/{repo}/check-runs/{job}/annotations"))
            .await
    }

    async fn tags(&self, repo: &str, prefix: &str) -> Result<Vec<String>, GithubApiError> {
        #[derive(Deserialize)]
        struct Item {
            #[serde(rename = "ref")]
            name: String,
        }
        let path = format!("/repos/{repo}/git/matching-refs/tags/{prefix}");
        let items: Vec<Item> = self.get_pages(&path).await?;
        Ok(items
            .iter()
            .filter_map(|i| i.name.strip_prefix("refs/tags/"))
            .map(str::to_string)
            .collect())
    }

    async fn range(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, GithubApiError> {
        #[derive(Deserialize)]
        struct Item {
            commit: Commit,
        }
        #[derive(Deserialize)]
        struct Commit {
            message: String,
        }
        let path = format!("/repos/{repo}/compare/{base}...{head}");
        let items: Vec<Item> = self.get_listed(&path, "", "commits").await?;
        Ok(items.into_iter().map(|i| i.commit.message).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_api::GithubToken;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> GithubRest {
        GithubRest::new(&server.uri(), GithubToken::Static("ghs_x".into())).unwrap()
    }

    #[tokio::test]
    async fn a_log_redirect_to_another_host_does_not_carry_the_token() {
        let api = MockServer::start().await;
        let storage = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/actions/jobs/9/logs"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/blob", storage.uri())),
            )
            .mount(&api)
            .await;
        Mock::given(path("/blob"))
            .respond_with(ResponseTemplate::new(200).set_body_string("error: boom\n"))
            .mount(&storage)
            .await;
        let log = client(&api).job_log("o/r", 9).await.unwrap();
        assert_eq!(log, "error: boom\n");
        let asked = &storage.received_requests().await.unwrap()[0];
        assert!(!asked.headers.contains_key("authorization"));
        let first = &api.received_requests().await.unwrap()[0];
        assert_eq!(first.headers["authorization"], "Bearer ghs_x");
    }

    #[tokio::test]
    async fn reads_a_pull_request_its_commits_and_files() {
        let api = MockServer::start().await;
        for (at, body) in [
            (
                "/repos/o/r/pulls/7",
                json!({"title": "bump", "body": null, "html_url": "u", "state": "closed", "merged": true, "head": {"sha": "abc"}}),
            ),
            (
                "/repos/o/r/pulls/7/commits",
                json!([{"author": null, "commit": {"message": "a"}},
                       {"author": {"login": "dependabot[bot]"}, "commit": {"message": "b"}}]),
            ),
            (
                "/repos/o/r/pulls/7/files",
                json!([{"filename": "Cargo.lock", "status": "modified", "additions": 1, "deletions": 2}]),
            ),
            (
                "/repos/o/r/actions/jobs/9",
                json!({"steps": [{"name": "test", "conclusion": "failure", "started_at": "2026-01-01T00:00:00Z", "completed_at": null}]}),
            ),
        ] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&api)
                .await;
        }
        let gh = client(&api);
        let pr = gh.pull("o/r", 7).await.unwrap();
        assert!(!pr.open && pr.merged);
        let commits = gh.commits("o/r", 7).await.unwrap();
        assert_eq!(commits[1].author, "dependabot[bot]");
        assert_eq!(gh.files("o/r", 7).await.unwrap()[0].patch, None);
        assert_eq!(gh.job_steps("o/r", 9).await.unwrap()[0].name, "test");
    }
    #[tokio::test]
    async fn reads_the_runs_and_jobs_of_a_workflow() {
        let api = MockServer::start().await;
        let run = json!({"id": 5, "run_attempt": 2, "path": ".github/workflows/release-auto.yml", "event": "workflow_run",
                         "head_branch": "main", "conclusion": "failure", "updated_at": "2027-01-01T10:00:00Z"});
        let job = json!({"id": 9, "name": "nexus / plan", "conclusion": "success", "html_url": "u", "head_sha": "abc", "head_branch": "main"});
        for (at, body) in [
            (
                "/repos/o/r/actions/workflows/release-auto.yml/runs",
                json!({"total_count": 1, "workflow_runs": [run]}),
            ),
            (
                "/repos/o/r/actions/runs/5/attempts/2/jobs",
                json!({"total_count": 1, "jobs": [job]}),
            ),
            (
                "/repos/o/r/git/matching-refs/tags/v",
                json!([{"ref": "refs/tags/v1.2.3"}]),
            ),
            (
                "/repos/o/r/compare/v1.2.3...abc",
                json!({"commits": [{"commit": {"message": "a change"}}]}),
            ),
        ] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&api)
                .await;
        }
        let gh = client(&api);
        let since = "2027-01-01T09:00:00Z".parse().unwrap();
        let runs = gh.runs("o/r", "release-auto.yml", since).await.unwrap();
        assert_eq!((runs[0].id, runs[0].run_attempt), (5, 2));
        let asked = &api.received_requests().await.unwrap()[0];
        let created = asked.url.query_pairs().find(|(k, _)| k == "created");
        assert_eq!(created.unwrap().1, ">=2026-12-31T09:00:00Z");
        let jobs = gh.run_jobs("o/r", 5, 2).await.unwrap();
        assert_eq!(jobs[0].name, "nexus / plan");
        let tags = gh.tags("o/r", "v").await.unwrap();
        assert_eq!(tags, ["v1.2.3"]);
        let range = gh.range("o/r", "v1.2.3", "abc").await.unwrap();
        assert_eq!(range, ["a change"]);
    }
}
