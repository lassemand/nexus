//! What the main CI watch reads from GitHub, and the one call it makes there:
//! re-running a run's failed jobs. All as the author app.

use serde::Deserialize;

use super::WORKFLOW_FILE;
use crate::github_api::{GithubApiError, GithubRest};
use crate::review::ci_gate::CheckRun;

/// Pages of 100 read of a run's jobs or a range's commits.
const MAX_PAGES: usize = 5;

const PER_PAGE: usize = 100;

/// One run of the `CI` workflow on `main`, in its latest attempt.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WorkflowRun {
    pub id: i64,
    /// Rises with every run of the workflow; a re-run keeps it.
    pub run_number: i64,
    pub run_attempt: i32,
    /// `push`, `schedule`, and so on.
    pub event: String,
    /// `queued`, `in_progress`, `completed`, and so on.
    pub status: String,
    pub conclusion: Option<String>,
    pub head_sha: String,
    pub html_url: String,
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

/// The GitHub calls of the main CI watch.
#[async_trait::async_trait]
pub trait MainCiGithub: Send + Sync {
    /// The newest runs of the `CI` workflow on `main` for a push or a
    /// schedule, in any order.
    async fn main_runs(&self, repo: &str) -> Result<Vec<WorkflowRun>, GithubApiError>;
    /// The jobs of a run's latest attempt.
    async fn run_jobs(&self, repo: &str, run_id: i64) -> Result<Vec<CheckRun>, GithubApiError>;
    /// Re-runs a finished run's failed jobs. Needs the *Actions: write*
    /// permission.
    async fn rerun_failed_jobs(&self, repo: &str, run_id: i64) -> Result<(), GithubApiError>;
    /// The commits after `base` up to and including `head`, oldest first.
    async fn commits_between(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, GithubApiError>;
    /// The pull requests merged into `main` that a commit belongs to.
    async fn merged_pulls(&self, repo: &str, sha: &str) -> Result<Vec<MergedPull>, GithubApiError>;
}

#[async_trait::async_trait]
impl MainCiGithub for GithubRest {
    async fn main_runs(&self, repo: &str) -> Result<Vec<WorkflowRun>, GithubApiError> {
        #[derive(Deserialize)]
        struct Body {
            workflow_runs: Vec<WorkflowRun>,
        }
        let body: Body = self
            .get_json(&format!(
                "/repos/{repo}/actions/workflows/{WORKFLOW_FILE}/runs?branch=main&per_page={PER_PAGE}"
            ))
            .await?;
        Ok(body
            .workflow_runs
            .into_iter()
            .filter(|r| matches!(r.event.as_str(), "push" | "schedule"))
            .collect())
    }

    async fn run_jobs(&self, repo: &str, run_id: i64) -> Result<Vec<CheckRun>, GithubApiError> {
        #[derive(Deserialize)]
        struct Body {
            jobs: Vec<Job>,
        }
        #[derive(Deserialize)]
        struct Job {
            name: String,
            status: String,
            conclusion: Option<String>,
            html_url: Option<String>,
            completed_at: Option<chrono::DateTime<chrono::Utc>>,
        }
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let body: Body = self
                .get_json(&format!(
                    "/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page={PER_PAGE}&page={page}"
                ))
                .await?;
            let last = body.jobs.len() < PER_PAGE;
            out.extend(body.jobs.into_iter().map(|j| CheckRun {
                name: j.name,
                status: j.status,
                conclusion: j.conclusion,
                url: j.html_url.unwrap_or_default(),
                completed_at: j.completed_at,
            }));
            if last {
                break;
            }
        }
        Ok(out)
    }

    async fn rerun_failed_jobs(&self, repo: &str, run_id: i64) -> Result<(), GithubApiError> {
        let response = self
            .send(
                reqwest::Method::POST,
                &format!("/repos/{repo}/actions/runs/{run_id}/rerun-failed-jobs"),
                None,
            )
            .await?;
        Self::check(&response, &[])
    }

    async fn commits_between(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, GithubApiError> {
        #[derive(Deserialize)]
        struct Body {
            commits: Vec<Commit>,
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let body: Body = self
                .get_json(&format!(
                    "/repos/{repo}/compare/{base}...{head}?per_page={PER_PAGE}&page={page}"
                ))
                .await?;
            let last = body.commits.len() < PER_PAGE;
            out.extend(body.commits.into_iter().map(|c| c.sha));
            if last {
                break;
            }
        }
        Ok(out)
    }

    async fn merged_pulls(&self, repo: &str, sha: &str) -> Result<Vec<MergedPull>, GithubApiError> {
        #[derive(Deserialize)]
        struct Pull {
            number: u64,
            title: Option<String>,
            html_url: String,
            body: Option<String>,
            merged_at: Option<chrono::DateTime<chrono::Utc>>,
            head: Side,
            base: Side,
        }
        #[derive(Deserialize)]
        struct Side {
            #[serde(rename = "ref")]
            branch: String,
            repo: Option<Repo>,
        }
        #[derive(Deserialize)]
        struct Repo {
            full_name: String,
        }
        let pulls: Vec<Pull> = self
            .get_json(&format!("/repos/{repo}/commits/{sha}/pulls?per_page=100"))
            .await?;
        Ok(pulls
            .into_iter()
            .filter(|p| p.base.branch == "main")
            .filter_map(|p| {
                Some(MergedPull {
                    merged_at: p.merged_at?,
                    number: p.number,
                    title: p.title.unwrap_or_default(),
                    url: p.html_url,
                    body: p.body.unwrap_or_default(),
                    head_ref: p.head.branch,
                    head_repo: p.head.repo.map(|r| r.full_name),
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_api::GithubToken;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> GithubRest {
        GithubRest::new(&server.uri(), GithubToken::Static("ghs_x".into())).unwrap()
    }

    fn run(id: i64, event: &str) -> serde_json::Value {
        json!({ "id": id, "run_number": id, "run_attempt": 1, "event": event,
                "status": "completed", "conclusion": "failure", "head_sha": "abc",
                "html_url": "https://github.com/o/r/actions/runs/1" })
    }

    #[tokio::test]
    async fn only_push_and_schedule_runs_of_the_ci_workflow_on_main_are_read() {
        let api = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/actions/workflows/ci.yml/runs"))
            .and(query_param("branch", "main"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "workflow_runs":
                [run(1, "push"), run(2, "schedule"), run(3, "pull_request"), run(4, "workflow_dispatch")] })))
            .mount(&api)
            .await;
        let runs = client(&api).main_runs("o/r").await.unwrap();
        assert_eq!(runs.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2]);
    }

    #[tokio::test]
    async fn the_failed_jobs_are_re_run_and_a_refusal_is_an_error() {
        let api = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/actions/runs/9/rerun-failed-jobs"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&api)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/actions/runs/8/rerun-failed-jobs"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&api)
            .await;
        client(&api).rerun_failed_jobs("o/r", 9).await.unwrap();
        assert!(matches!(
            client(&api).rerun_failed_jobs("o/r", 8).await,
            Err(GithubApiError::Status(403))
        ));
    }

    #[tokio::test]
    async fn only_pull_requests_merged_into_main_count() {
        let api = MockServer::start().await;
        let pull = |n: u64, merged: Option<&str>, base: &str| {
            json!({ "number": n, "title": "t", "html_url": "u", "body": null, "merged_at": merged,
                    "head": { "ref": "feature/NEX-1-x", "repo": { "full_name": "o/r" } },
                    "base": { "ref": base, "repo": { "full_name": "o/r" } } })
        };
        let at = Some("2026-12-30T19:15:09Z");
        Mock::given(path("/repos/o/r/commits/abc/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                pull(1, at, "main"),
                pull(2, None, "main"),
                pull(3, at, "feature/stack")
            ])))
            .mount(&api)
            .await;
        let pulls = client(&api).merged_pulls("o/r", "abc").await.unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].number, 1);
        assert_eq!(pulls[0].head_repo.as_deref(), Some("o/r"));
    }

    #[tokio::test]
    async fn jobs_and_ranges_are_read() {
        let api = MockServer::start().await;
        Mock::given(path("/repos/o/r/actions/runs/9/jobs"))
            .and(query_param("filter", "latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "jobs": [
                { "name": "moon config checks", "status": "completed", "conclusion": "failure",
                  "html_url": "https://github.com/o/r/job/1", "completed_at": null }] })))
            .mount(&api)
            .await;
        Mock::given(path("/repos/o/r/compare/a...b"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "commits": [{ "sha": "x" }, { "sha": "b" }] })),
            )
            .mount(&api)
            .await;
        let jobs = client(&api).run_jobs("o/r", 9).await.unwrap();
        assert_eq!(jobs[0].name, "moon config checks");
        let commits = client(&api).commits_between("o/r", "a", "b").await.unwrap();
        assert_eq!(commits, ["x", "b"]);
    }
}
