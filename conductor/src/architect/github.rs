//! What an architect job reads from GitHub, as the author app. The session
//! never calls GitHub: conductor collects this and hands it over as files.

use std::time::Duration;

use serde::Deserialize;

use crate::github_api::types::{ChangedFile, CommitInfo, PullDetail, Step};
use crate::github_api::{GithubApiError, GithubRest};
use crate::review::ci_gate::CheckRun;
use crate::review::ReviewGithub;

/// Most bytes of one job log kept; the end of a longer log is what counts.
const MAX_LOG_DOWNLOAD: usize = 32 * 1024 * 1024;

/// How long a log download may take.
const LOG_TIMEOUT: Duration = Duration::from_secs(60);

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
}
