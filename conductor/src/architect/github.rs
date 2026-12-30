//! What an architect job reads from GitHub, as the author app. The session
//! never calls GitHub: conductor collects this and hands it over as files.

use std::time::Duration;

use serde_json::Value;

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

/// The GitHub reads of an architect job.
#[async_trait::async_trait]
pub trait ArchitectGithub: Send + Sync {
    /// What GitHub answers a `GET` of `path` with.
    async fn json(&self, path: &str) -> Result<Value, GithubApiError>;
    /// Every check run of a commit.
    async fn checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GithubApiError>;
    /// The log of an Actions job.
    async fn job_log(&self, repo: &str, job: u64) -> Result<String, GithubApiError>;
}

/// The text of a JSON string; empty for anything else.
pub(super) fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The items of a paged list.
pub(super) async fn pages(
    github: &dyn ArchitectGithub,
    path: &str,
) -> Result<Vec<Value>, GithubApiError> {
    let mut out = Vec::new();
    for page in 1..=MAX_PAGES {
        let got = github
            .json(&format!("{path}?per_page={PER_PAGE}&page={page}"))
            .await?;
        let Value::Array(items) = got else {
            return Err(GithubApiError::Malformed(format!("{path} is not a list")));
        };
        let last = items.len() < PER_PAGE;
        out.extend(items);
        if last {
            break;
        }
    }
    Ok(out)
}

#[async_trait::async_trait]
impl ArchitectGithub for GithubRest {
    async fn json(&self, path: &str) -> Result<Value, GithubApiError> {
        let response = self.send(reqwest::Method::GET, path, None).await?;
        Self::check(&response, &[])?;
        response
            .json()
            .await
            .map_err(|e| GithubApiError::Malformed(e.without_url().to_string()))
    }

    async fn checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GithubApiError> {
        ReviewGithub::check_runs(self, repo, sha).await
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
}
