//! The text of one MFN release. A test run reads its target report this way,
//! and only after the test kernel was accepted.
//!
//! The company's feed (`/all/a/<slug>.json`) is paged like the prep entrypoint
//! pages it, newest first, `limit=100` and `next_url`, until the release is
//! found or a page's items are older than the report: a replayed report is
//! usually weeks old and the company has published more releases since than fit
//! on one page.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::Url;
use serde::Deserialize;

/// How long one MFN request may take.
pub const MFN_TIMEOUT: Duration = Duration::from_secs(20);
/// Items asked for per page.
pub const PAGE_SIZE: u32 = 100;
/// The most pages read before the release is declared not found.
pub const MAX_PAGES: usize = 40;
/// Paging stops at a page whose oldest item is this much older than the report.
pub const STOP_MARGIN: ChronoDuration = ChronoDuration::hours(1);

/// Why the text could not be had.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReportError {
    /// MFN's feed has no such release for the company.
    #[error("MFN has no release {0} for the company")]
    NotFound(String),
    /// The request failed or the answer was unusable; it may work later.
    #[error("{0}")]
    Unavailable(String),
}

/// Where release texts come from.
#[async_trait]
pub trait ReportSource: Send + Sync {
    /// The text of release `news_id`, published at `published_at`, of the
    /// company with MFN slug `slug`, as the release path sees it: the title, a
    /// blank line, MFN's `content.text`.
    async fn text(
        &self,
        slug: &str,
        news_id: &str,
        published_at: DateTime<Utc>,
    ) -> Result<String, ReportError>;
}

#[derive(Deserialize)]
struct Content {
    title: Option<String>,
    text: Option<String>,
    publish_date: Option<String>,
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
    next_url: Option<String>,
}

impl Item {
    fn published(&self) -> Option<DateTime<Utc>> {
        let text = self.content.as_ref()?.publish_date.as_deref()?;
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    }

    fn text(self) -> String {
        let content = self.content.unwrap_or(Content {
            title: None,
            text: None,
            publish_date: None,
        });
        format!(
            "{}\n\n{}",
            content.title.unwrap_or_default(),
            content.text.unwrap_or_default()
        )
    }
}

/// A [`ReportSource`] over HTTP against MFN's company feed.
#[derive(Debug, Clone)]
pub struct HttpReportSource {
    client: reqwest::Client,
    base: Url,
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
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

    /// The first page of the company's feed, the only URL this client builds:
    /// `<base>/all/a/<slug>.json?limit=100`. Every later page is the feed's own
    /// `next_url`, followed only when it stays on the same origin.
    pub fn feed_url(&self, slug: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!("/all/a/{slug}.json"));
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("limit", &PAGE_SIZE.to_string());
        url
    }

    async fn page(&self, url: Url) -> Result<Feed, ReportError> {
        let response = self
            .client
            .get(url)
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
        response
            .json()
            .await
            .map_err(|e| ReportError::Unavailable(format!("malformed feed: {e}")))
    }
}

#[async_trait]
impl ReportSource for HttpReportSource {
    async fn text(
        &self,
        slug: &str,
        news_id: &str,
        published_at: DateTime<Utc>,
    ) -> Result<String, ReportError> {
        let mut next = Some(self.feed_url(slug));
        for _ in 0..MAX_PAGES {
            let Some(url) = next.take() else {
                break;
            };
            let feed = self.page(url).await?;
            let oldest = feed.items.iter().filter_map(Item::published).min();
            let empty = feed.items.is_empty();
            let following = feed.next_url.clone();
            if let Some(item) = feed.items.into_iter().find(|item| item.news_id == news_id) {
                return Ok(item.text());
            }
            if empty || oldest.is_some_and(|oldest| oldest < published_at - STOP_MARGIN) {
                break;
            }
            next = following
                .and_then(|text| self.base.join(&text).ok())
                .filter(|url| same_origin(url, &self.base));
        }
        Err(ReportError::NotFound(news_id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, 6, 0, 0)
            .single()
            .expect("instant")
    }

    fn item(id: &str, day: u32) -> serde_json::Value {
        serde_json::json!({
            "news_id": id,
            "content": {"title": format!("Title {id}"), "text": format!("Text {id}\n"),
                        "publish_date": at(day).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)}
        })
    }

    async fn page_one(server: &MockServer, items: Vec<serde_json::Value>, next: Option<String>) {
        Mock::given(method("GET"))
            .and(path("/all/a/acme.json"))
            .and(query_param("limit", "100"))
            .and(query_param_is_missing("offset"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"items": items, "next_url": next})),
            )
            .mount(server)
            .await;
    }

    async fn page_at(
        server: &MockServer,
        offset: &str,
        items: Vec<serde_json::Value>,
        next: Option<String>,
    ) {
        Mock::given(method("GET"))
            .and(path("/all/a/acme.json"))
            .and(query_param("offset", offset))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"items": items, "next_url": next})),
            )
            .mount(server)
            .await;
    }

    fn next(server: &MockServer, offset: u32) -> String {
        format!("{}/all/a/acme.json?limit=100&offset={offset}", server.uri())
    }

    #[tokio::test]
    async fn the_text_is_the_title_a_blank_line_and_the_content() {
        let server = MockServer::start().await;
        page_one(&server, vec![item("other", 20), item("n-1", 10)], None).await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1", at(10)).await.expect("text"),
            "Title n-1\n\nText n-1\n"
        );
        let requests = server.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "GET");
        assert!(!requests[0]
            .url
            .query()
            .unwrap_or_default()
            .contains("news_id"));
    }

    #[tokio::test]
    async fn a_report_that_is_not_on_the_first_page_is_found_by_following_next_url() {
        let server = MockServer::start().await;
        page_one(
            &server,
            vec![item("a", 25), item("b", 24)],
            Some(next(&server, 100)),
        )
        .await;
        page_at(
            &server,
            "100",
            vec![item("c", 20), item("n-1", 10)],
            Some(next(&server, 200)),
        )
        .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1", at(10)).await.expect("text"),
            "Title n-1\n\nText n-1\n"
        );
        assert_eq!(server.received_requests().await.expect("recorded").len(), 2);
    }

    #[tokio::test]
    async fn paging_stops_at_a_page_older_than_the_report_and_says_not_found() {
        let server = MockServer::start().await;
        page_one(&server, vec![item("a", 25)], Some(next(&server, 100))).await;
        page_at(
            &server,
            "100",
            vec![item("c", 12), item("d", 5)],
            Some(next(&server, 200)),
        )
        .await;
        page_at(&server, "200", vec![item("e", 1)], None).await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1", at(10)).await,
            Err(ReportError::NotFound("n-1".into()))
        );
        assert_eq!(
            server.received_requests().await.expect("recorded").len(),
            2,
            "the page with items older than the report is the last one read"
        );
    }

    #[tokio::test]
    async fn a_next_url_on_another_origin_is_not_followed() {
        let server = MockServer::start().await;
        page_one(
            &server,
            vec![item("a", 25)],
            Some("https://elsewhere.example/all/a/acme.json?offset=100".into()),
        )
        .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1", at(10)).await,
            Err(ReportError::NotFound("n-1".into()))
        );
        assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
    }

    #[tokio::test]
    async fn an_empty_feed_is_not_found_and_a_failure_is_unavailable() {
        let server = MockServer::start().await;
        page_one(&server, Vec::new(), None).await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert_eq!(
            source.text("acme", "n-1", at(10)).await,
            Err(ReportError::NotFound("n-1".into()))
        );
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let source = HttpReportSource::new(&server.uri()).expect("client");
        assert!(matches!(
            source.text("acme", "n-1", at(10)).await,
            Err(ReportError::Unavailable(_))
        ));
    }

    #[test]
    fn the_client_builds_only_the_company_feed_path() {
        let source = HttpReportSource::new("https://mfn.se/anything?x=1").expect("client");
        assert_eq!(
            source.feed_url("acme").as_str(),
            "https://mfn.se/all/a/acme.json?limit=100"
        );
    }
}
