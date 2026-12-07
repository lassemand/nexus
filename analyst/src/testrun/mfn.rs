//! The text of one MFN release, fetched by its news id. A test run reads its
//! target report this way, and only after the test kernel was accepted.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;
use serde::Deserialize;

/// How long one MFN request may take.
pub const MFN_TIMEOUT: Duration = Duration::from_secs(20);

/// Why the text could not be had.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReportError {
    /// MFN has no release with that id for the company.
    #[error("MFN has no release {0} for the company")]
    NotFound(String),
    /// The request failed or the answer was unusable; it may work later.
    #[error("{0}")]
    Unavailable(String),
}

/// Where release texts come from.
#[async_trait]
pub trait ReportSource: Send + Sync {
    /// The text of release `news_id` of the company with MFN slug `slug`, as
    /// the release path sees it: the title, a blank line, MFN's `content.text`.
    async fn text(&self, slug: &str, news_id: &str) -> Result<String, ReportError>;
}

#[derive(Deserialize)]
struct Content {
    title: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Item {
    news_id: String,
    content: Option<Content>,
}

#[derive(Deserialize)]
struct Feed {
    #[serde(default)]
    items: Vec<Item>,
}

/// A [`ReportSource`] over HTTP against MFN's company feed, which filters on
/// `news_id`.
#[derive(Debug, Clone)]
pub struct HttpReportSource {
    client: reqwest::Client,
    base: Url,
}

impl HttpReportSource {
    /// A client for MFN at `base` (`https://mfn.se`).
    pub fn new(base: &str) -> Result<HttpReportSource, String> {
        let base = Url::parse(base).map_err(|e| format!("MFN_BASE_URL: {e}"))?;
        let client = reqwest::Client::builder()
            .timeout(MFN_TIMEOUT)
            .user_agent("nexus-analyst")
            .build()
            .map_err(|e| e.to_string())?;
        Ok(HttpReportSource { client, base })
    }

    /// The only URL this client ever requests: `<base>/all/a/<slug>.json?news_id=<id>`.
    pub fn item_url(&self, slug: &str, news_id: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!("/all/a/{slug}.json"));
        url.set_query(None);
        url.query_pairs_mut().append_pair("news_id", news_id);
        url
    }
}

#[async_trait]
impl ReportSource for HttpReportSource {
    async fn text(&self, slug: &str, news_id: &str) -> Result<String, ReportError> {
        let response = self
            .client
            .get(self.item_url(slug, news_id))
            .send()
            .await
            .map_err(|e| ReportError::Unavailable(format!("transport: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ReportError::Unavailable(format!(
                "HTTP {}",
                status.as_u16()
            )));
        }
        let feed: Feed = response
            .json()
            .await
            .map_err(|e| ReportError::Unavailable(format!("malformed feed: {e}")))?;
        let item = feed
            .items
            .into_iter()
            .find(|item| item.news_id == news_id)
            .ok_or_else(|| ReportError::NotFound(news_id.to_owned()))?;
        let content = item.content.unwrap_or(Content {
            title: None,
            text: None,
        });
        Ok(format!(
            "{}\n\n{}",
            content.title.unwrap_or_default(),
            content.text.unwrap_or_default()
        ))
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn the_text_is_the_title_a_blank_line_and_the_content() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/all/a/acme.json"))
            .and(query_param("news_id", "n-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [
                    {"news_id": "other", "content": {"title": "No", "text": "no"}},
                    {"news_id": "n-1", "content": {"title": "Acme: Interim report", "text": "Net sales were 5 (4).\n"}}
                ]
            })))
            .mount(&server)
            .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1").await.expect("text"),
            "Acme: Interim report\n\nNet sales were 5 (4).\n"
        );
        let requests = server.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "GET");
    }

    #[tokio::test]
    async fn a_release_that_is_not_there_is_not_found_and_a_failure_is_unavailable() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})),
            )
            .mount(&server)
            .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1").await,
            Err(ReportError::NotFound("n-1".into()))
        );
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert!(matches!(
            source.text("acme", "n-1").await,
            Err(ReportError::Unavailable(_))
        ));
    }

    #[test]
    fn the_client_only_builds_the_company_feed_path() {
        let source = HttpReportSource::new("https://mfn.se/anything?x=1").expect("client");
        assert_eq!(
            source.item_url("acme", "n 1").as_str(),
            "https://mfn.se/all/a/acme.json?news_id=n+1"
        );
    }
}
