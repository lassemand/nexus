//! Resolving the review threads Annette accepts.
//!
//! GitHub lets only someone with write access resolve a conversation, and for
//! an app that means Contents write. Her session never holds such a token:
//! conductor mints one per verdict, keeps it in memory, and uses it here.

use std::time::Duration;

use serde_json::{json, Value};

use crate::github_api::GithubApiError;
use crate::review::app::{resolver_permissions, ReviewerApp};
use crate::review::{PrUnderReview, Verdict};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Most threads resolved for one pull request in one verdict.
pub const MAX_THREADS_PER_PR: usize = 100;

/// What GitHub says about a review thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadInfo {
    /// `owner/name` of the pull request's repository.
    pub repo: String,
    /// The pull request's number.
    pub number: u64,
    /// Login of the author of the thread's first comment.
    pub first_author: String,
    /// Whether the thread is already resolved.
    pub resolved: bool,
}

/// Opens a [`ThreadSession`], which holds the write token for one verdict.
#[async_trait::async_trait]
pub trait ThreadsApi: Send + Sync {
    /// Mints the write token and returns a session that uses it.
    async fn open(&self) -> Result<Box<dyn ThreadSession>, GithubApiError>;
}

/// The GitHub calls that resolve threads, under one write token.
#[async_trait::async_trait]
pub trait ThreadSession: Send + Sync {
    /// Reads a thread; `None` when the id is not a review thread.
    async fn inspect(&self, id: &str) -> Result<Option<ThreadInfo>, GithubApiError>;
    /// Resolves a thread.
    async fn resolve(&self, id: &str) -> Result<(), GithubApiError>;
}

/// [`ThreadsApi`] over GitHub's GraphQL API, with tokens minted for the reviewer app.
pub struct GraphqlThreads {
    http: reqwest::Client,
    api_url: String,
    app: ReviewerApp,
}

impl GraphqlThreads {
    /// A client against `api_url` (`https://api.github.com` in production).
    pub fn new(api_url: &str, app: ReviewerApp) -> Result<Self, GithubApiError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("nexus-conductor")
            .build()
            .map_err(|e| GithubApiError::Network(e.to_string()))?;
        Ok(Self {
            http,
            api_url: api_url.trim_end_matches('/').to_string(),
            app,
        })
    }
}

#[async_trait::async_trait]
impl ThreadsApi for GraphqlThreads {
    async fn open(&self) -> Result<Box<dyn ThreadSession>, GithubApiError> {
        let minted = self
            .app
            .mint(&resolver_permissions())
            .await
            .map_err(|e| GithubApiError::NoToken(e.to_string()))?;
        Ok(Box::new(GraphqlSession {
            http: self.http.clone(),
            url: format!("{}/graphql", self.api_url),
            token: minted.token,
        }))
    }
}

struct GraphqlSession {
    http: reqwest::Client,
    url: String,
    token: String,
}

impl GraphqlSession {
    async fn call(&self, query: &str, id: &str) -> Result<Value, GithubApiError> {
        let response = self
            .http
            .post(&self.url)
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&json!({ "query": query, "variables": { "id": id } }))
            .send()
            .await
            .map_err(|e| GithubApiError::Network(e.without_url().to_string()))?;
        if !response.status().is_success() {
            return Err(GithubApiError::Status(response.status().as_u16()));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| GithubApiError::Malformed(e.without_url().to_string()))?;
        if let Some(errors) = body.get("errors").and_then(Value::as_array) {
            let first = errors
                .first()
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(GithubApiError::Malformed(format!("GraphQL error: {first}")));
        }
        Ok(body)
    }
}

const INSPECT: &str = "query($id:ID!){node(id:$id){__typename ... on PullRequestReviewThread{isResolved pullRequest{number repository{nameWithOwner}} comments(first:1){nodes{author{login}}}}}}";

const RESOLVE: &str =
    "mutation($id:ID!){resolveReviewThread(input:{threadId:$id}){thread{isResolved}}}";

#[async_trait::async_trait]
impl ThreadSession for GraphqlSession {
    async fn inspect(&self, id: &str) -> Result<Option<ThreadInfo>, GithubApiError> {
        let body = self.call(INSPECT, id).await?;
        let node = &body["data"]["node"];
        if node["__typename"] != "PullRequestReviewThread" {
            return Ok(None);
        }
        let malformed =
            || GithubApiError::Malformed("a review thread without its pull request".into());
        Ok(Some(ThreadInfo {
            repo: node["pullRequest"]["repository"]["nameWithOwner"]
                .as_str()
                .ok_or_else(malformed)?
                .to_string(),
            number: node["pullRequest"]["number"]
                .as_u64()
                .ok_or_else(malformed)?,
            first_author: node["comments"]["nodes"][0]["author"]["login"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            resolved: node["isResolved"].as_bool().unwrap_or(false),
        }))
    }

    async fn resolve(&self, id: &str) -> Result<(), GithubApiError> {
        let body = self.call(RESOLVE, id).await?;
        if body["data"]["resolveReviewThread"]["thread"]["isResolved"] == true {
            Ok(())
        } else {
            Err(GithubApiError::Malformed(
                "the thread is not resolved after the mutation".into(),
            ))
        }
    }
}

/// What happened to one listed thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadOutcome {
    /// Resolved now.
    Resolved,
    /// Its first comment is not the reviewer app's, or it is not a thread.
    NotHers,
    /// It belongs to another pull request than the one it was listed under.
    WrongPr,
    /// It was resolved already.
    AlreadyResolved,
    /// GitHub refused or failed; the thread is still open.
    GithubError,
}

impl ThreadOutcome {
    /// The metric label.
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadOutcome::Resolved => "resolved",
            ThreadOutcome::NotHers => "not_hers",
            ThreadOutcome::WrongPr => "wrong_pr",
            ThreadOutcome::AlreadyResolved => "already_resolved",
            ThreadOutcome::GithubError => "github_error",
        }
    }
}

/// Whether `id` has the shape of a review thread's node id.
pub fn is_thread_id(id: &str) -> bool {
    id.strip_prefix("PRRT_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 128
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

fn same_login(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.trim().trim_end_matches("[bot]").to_ascii_lowercase();
    !strip(a).is_empty() && strip(a) == strip(b)
}

/// Resolves the threads a verdict lists, as far as they pass the checks, and
/// returns the links of the ones that stayed open because GitHub failed.
///
/// A thread is resolved only if it belongs to the pull request it was listed
/// under (one of `prs`), its first comment is by `bot_login`, and it is still
/// unresolved. Anything else is skipped, logged and counted; the rest go on.
/// Nothing here fails the review.
pub async fn resolve_listed(
    api: &dyn ThreadsApi,
    verdict: &Verdict,
    prs: &[PrUnderReview],
    bot_login: Option<&str>,
) -> Vec<String> {
    let listed: Vec<(&PrUnderReview, &str)> = prs
        .iter()
        .flat_map(|pr| {
            verdict
                .prs
                .iter()
                .filter(move |v| v.number == pr.number)
                .flat_map(|v| v.resolved_threads.iter().take(MAX_THREADS_PER_PR))
                .map(move |id| (pr, id.as_str()))
        })
        .collect();
    if listed.is_empty() {
        return Vec::new();
    }
    let count = |outcome: ThreadOutcome| {
        metrics::counter!("conductor_review_threads_resolved_total", "outcome" => outcome.as_str())
            .increment(1)
    };
    let session = match api.open().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "cannot get a token to resolve review threads");
            for _ in &listed {
                count(ThreadOutcome::GithubError);
            }
            return listed.iter().map(|(pr, id)| thread_link(pr, id)).collect();
        }
    };
    let mut open = Vec::new();
    for (pr, id) in listed {
        let outcome = resolve_one(session.as_ref(), pr, id, bot_login).await;
        count(outcome);
        match outcome {
            ThreadOutcome::Resolved => {
                tracing::info!(repo = %pr.repo, pr = pr.number, thread = id, "review thread resolved")
            }
            ThreadOutcome::GithubError => open.push(thread_link(pr, id)),
            skipped => {
                tracing::warn!(repo = %pr.repo, pr = pr.number, thread = id, outcome = skipped.as_str(), "review thread not resolved")
            }
        }
    }
    open
}

fn thread_link(pr: &PrUnderReview, id: &str) -> String {
    format!("PR #{} ({}), thread {id}", pr.number, pr.url)
}

async fn resolve_one(
    session: &dyn ThreadSession,
    pr: &PrUnderReview,
    id: &str,
    bot_login: Option<&str>,
) -> ThreadOutcome {
    if !is_thread_id(id) {
        return ThreadOutcome::NotHers;
    }
    let info = match session.inspect(id).await {
        Ok(Some(info)) => info,
        Ok(None) => return ThreadOutcome::NotHers,
        Err(e) => {
            tracing::warn!(repo = %pr.repo, pr = pr.number, thread = id, error = %e, "cannot read a review thread");
            return ThreadOutcome::GithubError;
        }
    };
    if !info.repo.eq_ignore_ascii_case(&pr.repo) || info.number != pr.number {
        return ThreadOutcome::WrongPr;
    }
    if !bot_login.is_some_and(|bot| same_login(&info.first_author, bot)) {
        return ThreadOutcome::NotHers;
    }
    if info.resolved {
        return ThreadOutcome::AlreadyResolved;
    }
    match session.resolve(id).await {
        Ok(()) => ThreadOutcome::Resolved,
        Err(e) => {
            tracing::warn!(repo = %pr.repo, pr = pr.number, thread = id, error = %e, "cannot resolve a review thread");
            ThreadOutcome::GithubError
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{VerdictKind, VerdictPr};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn pr(number: u64) -> PrUnderReview {
        PrUnderReview {
            repo: "o/r".into(),
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            head_sha: "abc".into(),
            head_ref: "b".into(),
        }
    }

    fn verdict(threads: &[&str]) -> Verdict {
        Verdict {
            verdict: VerdictKind::Approve,
            prs: vec![VerdictPr {
                number: 7,
                head_sha: "abc".into(),
                review_id: None,
                blocking: None,
                non_blocking: None,
                resolved_threads: threads.iter().map(|t| t.to_string()).collect(),
                blocking_titles: Vec::new(),
            }],
            summary: String::new(),
        }
    }

    #[derive(Default)]
    struct Fake {
        threads: HashMap<String, Result<Option<ThreadInfo>, u16>>,
        refuse_resolve: Vec<String>,
        resolved: Arc<Mutex<Vec<String>>>,
        open_fails: bool,
    }

    struct FakeSession(Fake);

    #[async_trait::async_trait]
    impl ThreadsApi for Arc<Fake> {
        async fn open(&self) -> Result<Box<dyn ThreadSession>, GithubApiError> {
            if self.open_fails {
                return Err(GithubApiError::NoToken("no".into()));
            }
            Ok(Box::new(FakeSession(Fake {
                threads: self.threads.clone(),
                refuse_resolve: self.refuse_resolve.clone(),
                resolved: Arc::clone(&self.resolved),
                open_fails: false,
            })))
        }
    }

    #[async_trait::async_trait]
    impl ThreadSession for FakeSession {
        async fn inspect(&self, id: &str) -> Result<Option<ThreadInfo>, GithubApiError> {
            match self.0.threads.get(id) {
                Some(Ok(info)) => Ok(info.clone()),
                Some(Err(code)) => Err(GithubApiError::Status(*code)),
                None => Ok(None),
            }
        }
        async fn resolve(&self, id: &str) -> Result<(), GithubApiError> {
            if self.0.refuse_resolve.iter().any(|r| r == id) {
                return Err(GithubApiError::Malformed(
                    "GraphQL error: Resource not accessible by integration".into(),
                ));
            }
            self.0.resolved.lock().unwrap().push(id.to_string());
            Ok(())
        }
    }

    fn info(number: u64, author: &str, resolved: bool) -> Result<Option<ThreadInfo>, u16> {
        Ok(Some(ThreadInfo {
            repo: "o/r".into(),
            number,
            first_author: author.into(),
            resolved,
        }))
    }

    #[tokio::test]
    async fn only_her_open_threads_of_this_pr_are_resolved_and_the_rest_are_skipped() {
        let mut fake = Fake::default();
        fake.threads
            .insert("PRRT_ok".into(), info(7, "annette-review", false));
        fake.threads.insert(
            "PRRT_bot_suffix".into(),
            info(7, "annette-review[bot]", false),
        );
        fake.threads
            .insert("PRRT_human".into(), info(7, "someone", false));
        fake.threads
            .insert("PRRT_other_pr".into(), info(8, "annette-review", false));
        fake.threads
            .insert("PRRT_done".into(), info(7, "annette-review", true));
        fake.threads.insert("PRRT_down".into(), Err(502));
        fake.threads
            .insert("PRRT_refused".into(), info(7, "annette-review", false));
        fake.refuse_resolve.push("PRRT_refused".into());
        let fake = Arc::new(fake);
        let v = verdict(&[
            "PRRT_ok",
            "PRRT_bot_suffix",
            "PRRT_human",
            "PRRT_other_pr",
            "PRRT_done",
            "PRRT_down",
            "PRRT_refused",
            "PRRT_missing",
            "not-a-thread",
        ]);
        let open = resolve_listed(&fake, &v, &[pr(7)], Some("annette-review[bot]")).await;
        assert_eq!(
            *fake.resolved.lock().unwrap(),
            vec!["PRRT_ok".to_string(), "PRRT_bot_suffix".to_string()]
        );
        assert_eq!(open.len(), 2);
        assert!(open[0].contains("PRRT_down") && open[1].contains("PRRT_refused"));
    }

    #[tokio::test]
    async fn without_a_known_bot_login_nothing_is_resolved() {
        let mut fake = Fake::default();
        fake.threads
            .insert("PRRT_a".into(), info(7, "annette-review", false));
        let fake = Arc::new(fake);
        resolve_listed(&fake, &verdict(&["PRRT_a"]), &[pr(7)], None).await;
        assert!(fake.resolved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_token_that_cannot_be_minted_leaves_every_thread_listed_as_open() {
        let fake = Arc::new(Fake {
            open_fails: true,
            ..Fake::default()
        });
        let open =
            resolve_listed(&fake, &verdict(&["PRRT_a", "PRRT_b"]), &[pr(7)], Some("a")).await;
        assert_eq!(open.len(), 2);
    }

    #[test]
    fn thread_ids_have_a_shape() {
        assert!(is_thread_id("PRRT_kwDOAbc-1_2"));
        assert!(!is_thread_id("PRRC_abc"));
        assert!(!is_thread_id("PRRT_"));
        assert!(!is_thread_id("PRRT_a b"));
    }

    mod graphql {
        use super::*;
        use wiremock::matchers::{body_string_contains, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        fn app(dir: &std::path::Path) -> ReviewerApp {
            let helper = dir.join("helper");
            std::fs::write(
                &helper,
                "#!/bin/sh\necho '{\"token\":\"ghs_write\",\"permissions\":{\"contents\":\"write\",\"pull_requests\":\"write\"}}'\n",
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            ReviewerApp {
                helper,
                app_id: "1".into(),
                installation_id: "2".into(),
                key_path: dir.join("key"),
            }
        }

        #[tokio::test]
        async fn the_write_token_reads_and_resolves_a_thread() {
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(header("Authorization", "Bearer ghs_write"))
                .and(body_string_contains("node(id:$id)"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"data": {"node": {
                        "__typename": "PullRequestReviewThread", "isResolved": false,
                        "pullRequest": {"number": 7, "repository": {"nameWithOwner": "o/r"}},
                        "comments": {"nodes": [{"author": {"login": "annette-review"}}]}
                    }}})),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(header("Authorization", "Bearer ghs_write"))
                .and(body_string_contains("resolveReviewThread"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "resolveReviewThread": {"thread": {"isResolved": true}}}})))
                .expect(1)
                .mount(&server)
                .await;
            let api = GraphqlThreads::new(&server.uri(), app(dir.path())).unwrap();
            let open = resolve_listed(
                &api,
                &verdict(&["PRRT_x"]),
                &[pr(7)],
                Some("annette-review[bot]"),
            )
            .await;
            assert!(open.is_empty());
        }

        #[tokio::test]
        async fn a_graphql_error_leaves_the_thread_open() {
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("node(id:$id)"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"data": {"node": {
                        "__typename": "PullRequestReviewThread", "isResolved": false,
                        "pullRequest": {"number": 7, "repository": {"nameWithOwner": "o/r"}},
                        "comments": {"nodes": [{"author": {"login": "annette-review"}}]}
                    }}})),
                )
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("resolveReviewThread"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "errors": [{"message": "Resource not accessible by integration"}]})))
                .mount(&server)
                .await;
            let api = GraphqlThreads::new(&server.uri(), app(dir.path())).unwrap();
            let open = resolve_listed(
                &api,
                &verdict(&["PRRT_x"]),
                &[pr(7)],
                Some("annette-review[bot]"),
            )
            .await;
            assert_eq!(open.len(), 1);
        }

        #[tracing_test::traced_test]
        #[tokio::test]
        async fn the_write_token_never_reaches_the_logs() {
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "errors": [{"message": "Resource not accessible by integration"}]})))
                .mount(&server)
                .await;
            let api = GraphqlThreads::new(&server.uri(), app(dir.path())).unwrap();
            resolve_listed(
                &api,
                &verdict(&["PRRT_x"]),
                &[pr(7)],
                Some("annette-review[bot]"),
            )
            .await;
            assert!(!logs_contain("ghs_write"));
            assert!(logs_contain("cannot read a review thread"));
        }
    }
}
