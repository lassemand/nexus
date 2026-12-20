//! Client for Inderes newsroom widgets (NEX-362).
//!
//! Companies whose newsroom runs on Inderes publish their non-regulatory press
//! releases "internally", and MFN's feed and WebSocket leave them out. Inderes
//! and MFN are one platform: an Inderes publication id **is** the MFN
//! `news_id`, with the same title and publish instant. So these releases are
//! read here and published as ordinary MFN company announcements (see
//! [`super::live_inderes`]).
//!
//! # Endpoints (unofficial, read by the widget code on company pages)
//!
//! * The loader `https://widgets.inderes.fi/widget` sets one global token,
//!   `window.inderesWidgetsToken` (an encrypted PASETO, the same for every
//!   company). It is read at startup, hourly and after any 401/403, and never
//!   logged.
//! * The list `GET {base}/widgetProps/PublicationArchive?widgetId=<id>&lang=<lang>&startDate=<instant>`,
//!   newest first; without `startDate` it returns the whole history.
//! * One publication `GET {base}/widgetData?type=Publication&publicationId=<id>`,
//!   with the HTML `content` and the other language versions in `translations`.
//!
//! The public bucket `inderes-widgets-prod-assets/<org>/publications` is cached
//! for an hour and only has a minified text, so it is not used.

use super::feed::NewsItem;
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use scraper::{ElementRef, Html, Node};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;
use uuid::Uuid;

/// The loader that sets `window.inderesWidgetsToken`.
pub const DEFAULT_LOADER_URL: &str = "https://widgets.inderes.fi/widget";
/// Base URL of the list and publication endpoints.
pub const DEFAULT_BASE_URL: &str = "https://europe-west1-inderes-widgets-prod.cloudfunctions.net";
/// MFN's `source` of releases that come from Inderes.
pub const MFN_SOURCE_INDERES: &str = "ind";
/// The tag of a regulatory release, which MFN carries itself.
pub const REGULATORY_TAG: &str = "STOCK_EXCHANGE_RELEASE";
/// How long one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Column the plain text is wrapped at, as in MFN's text of the same HTML.
const WRAP_AT: usize = 80;

/// Why a request failed.
#[derive(Debug, thiserror::Error)]
pub enum InderesError {
    /// 401 or 403: the token is no longer accepted.
    #[error("unauthorized ({0})")]
    Unauthorized(u16),
    /// 429: Inderes limits this client; `Retry-After` when it sent one.
    #[error("rate limited (retry after {0:?})")]
    RateLimited(Option<Duration>),
    /// Any other HTTP status.
    #[error("HTTP {0}")]
    Status(u16),
    /// The request did not complete (connect, timeout, body).
    #[error("request failed: {0}")]
    Transport(String),
    /// The response is not of the expected shape.
    #[error("unexpected response: {0}")]
    Invalid(String),
}

impl InderesError {
    /// The `outcome` label of `nordic_live_inderes_polls_total`.
    pub fn outcome(&self) -> &'static str {
        match self {
            InderesError::Unauthorized(_) => "unauthorized",
            InderesError::RateLimited(_) => "rate_limited",
            InderesError::Status(_) | InderesError::Transport(_) => "error",
            InderesError::Invalid(_) => "invalid",
        }
    }

    /// True for a status that asking again will not change: a 4xx other than
    /// 401, 403 and 429 (for example a deleted release or a draft translation).
    pub fn is_permanent(&self) -> bool {
        matches!(self, InderesError::Status(code)
            if (400..500).contains(code) && !matches!(code, 401 | 403 | 429))
    }
}

/// The error of an HTTP status, `None` for a success: 401/403 are
/// [`InderesError::Unauthorized`], 429 is [`InderesError::RateLimited`] with
/// its `Retry-After`, anything else not 2xx is [`InderesError::Status`].
pub fn status_error(status: u16, retry_after: Option<&str>) -> Option<InderesError> {
    match status {
        200..=299 => None,
        401 | 403 => Some(InderesError::Unauthorized(status)),
        429 => Some(InderesError::RateLimited(parse_retry_after(retry_after))),
        _ => Some(InderesError::Status(status)),
    }
}

/// `Retry-After` in seconds; an HTTP date or anything else gives `None`.
pub fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    value?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// One entry of the publication list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    /// The publication id, MFN's `news_id`.
    pub id: Uuid,
    /// When it was published (UTC, milliseconds).
    pub published_at: DateTime<Utc>,
    /// Title.
    pub title: String,
    /// Language code, e.g. `en`.
    pub lang: Option<String>,
    /// Inderes tags, e.g. `PRESS_RELEASE`, `STOCK_EXCHANGE_RELEASE`.
    pub tags: Vec<String>,
}

impl ListItem {
    /// True for a regulatory release (tagged [`REGULATORY_TAG`]): MFN carries those.
    pub fn is_regulatory(&self) -> bool {
        is_regulatory(&self.tags)
    }
}

fn is_regulatory(tags: &[String]) -> bool {
    tags.iter().any(|t| t == REGULATORY_TAG)
}

/// A parsed list response.
#[derive(Debug, Default)]
pub struct PublicationList {
    /// The entries that parsed, in response order (newest first).
    pub items: Vec<ListItem>,
    /// One note per entry that did not.
    pub invalid: Vec<String>,
    /// Entries whose id is not a UUID, with their `publishedAt`: releases
    /// distributed by Cision (`cision-<org>-<n>`), which MFN carries from Cision
    /// under its own news id, so they are never published from Inderes.
    pub cision: Vec<(String, DateTime<Utc>)>,
}

/// One publication with its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publication {
    /// The publication id, MFN's `news_id`.
    pub id: Uuid,
    /// When it was published.
    pub published_at: DateTime<Utc>,
    /// Title.
    pub title: String,
    /// Language code.
    pub lang: Option<String>,
    /// Inderes tags.
    pub tags: Vec<String>,
    /// The HTML `content`, as plain text ([`html_to_text`]).
    pub text: String,
    /// Ids of the other language versions, by language (never this one).
    pub translations: Vec<(String, Uuid)>,
    /// Links to the publication's PDF files.
    pub pdf_urls: Vec<String>,
}

impl Publication {
    /// True for a regulatory release.
    pub fn is_regulatory(&self) -> bool {
        is_regulatory(&self.tags)
    }

    /// The release as an MFN item of `author_slug`: source `ind`, no tags and
    /// no URL, as MFN gives a non-regulatory Inderes release, so a later MFN
    /// copy of it is the same item.
    pub fn into_news_item(self, author_slug: &str) -> NewsItem {
        NewsItem {
            news_id: self.id,
            url: None,
            lang: self.lang,
            tags: Vec::new(),
            title: self.title,
            published_at: self.published_at,
            author_name: None,
            author_slug: author_slug.to_string(),
            author_slugs: Vec::new(),
            author_tickers: Vec::new(),
            author_isins: Vec::new(),
            source: Some(MFN_SOURCE_INDERES.to_string()),
            attachment_urls: self.pdf_urls,
            text: Some(self.text),
        }
    }
}

#[derive(Deserialize)]
struct RawList {
    props: RawProps,
}

#[derive(Deserialize)]
struct RawProps {
    publications: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawListItem {
    #[serde(rename = "_id")]
    id: String,
    #[serde(rename = "publishedAt")]
    published_at: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    url: Option<String>,
    #[serde(default, rename = "mimeType")]
    mime_type: Option<String>,
}

#[derive(Deserialize)]
struct RawPublication {
    #[serde(rename = "_id")]
    id: Uuid,
    #[serde(rename = "publishedAt")]
    published_at: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    translations: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    files: Option<Vec<RawFile>>,
}

fn instant(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("bad publishedAt {s:?}: {e}"))
}

fn non_empty(lang: Option<String>) -> Option<String> {
    lang.map(|l| l.trim().to_string()).filter(|l| !l.is_empty())
}

/// Parses a list response. Fails only when the document is not a list at all;
/// an entry without an id or with a bad date is reported in `invalid`.
pub fn parse_list(body: &str) -> Result<PublicationList, InderesError> {
    let raw: RawList =
        serde_json::from_str(body).map_err(|e| InderesError::Invalid(e.to_string()))?;
    let mut out = PublicationList::default();
    for value in raw.props.publications {
        let parsed = serde_json::from_value::<RawListItem>(value)
            .map_err(|e| e.to_string())
            .and_then(|r| Ok((r.id.parse::<Uuid>(), instant(&r.published_at)?, r)));
        match parsed {
            Ok((Ok(id), published_at, r)) => out.items.push(ListItem {
                id,
                published_at,
                title: r.title,
                lang: non_empty(r.lang),
                tags: r.tags.unwrap_or_default(),
            }),
            Ok((Err(_), published_at, r)) => out.cision.push((r.id, published_at)),
            Err(e) => out.invalid.push(e),
        }
    }
    Ok(out)
}

/// Parses a publication response.
pub fn parse_publication(body: &str) -> Result<Publication, InderesError> {
    let r: RawPublication =
        serde_json::from_str(body).map_err(|e| InderesError::Invalid(e.to_string()))?;
    let published_at = instant(&r.published_at).map_err(InderesError::Invalid)?;
    let translations = r
        .translations
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(lang, id)| Some((lang, id?.parse::<Uuid>().ok()?)))
        .filter(|(_, id)| *id != r.id)
        .collect();
    let pdf_urls = r
        .files
        .unwrap_or_default()
        .into_iter()
        .filter(|f| {
            f.mime_type
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("application/pdf"))
        })
        .filter_map(|f| f.url)
        .collect();
    Ok(Publication {
        id: r.id,
        published_at,
        title: r.title.trim().to_string(),
        lang: non_empty(r.lang),
        tags: r.tags.unwrap_or_default(),
        text: html_to_text(r.content.as_deref().unwrap_or_default()),
        translations,
        pdf_urls,
    })
}

/// Reads `window.inderesWidgetsToken` from the loader script.
pub fn parse_token(loader: &str) -> Result<String, InderesError> {
    let key = "inderesWidgetsToken";
    let at = loader
        .find(key)
        .ok_or_else(|| InderesError::Invalid("no inderesWidgetsToken in the loader".into()))?;
    let rest = &loader[at + key.len()..];
    let rest = rest
        .trim_start()
        .strip_prefix('=')
        .unwrap_or(rest)
        .trim_start();
    let quote = rest
        .chars()
        .next()
        .filter(|c| *c == '"' || *c == '\'')
        .ok_or_else(|| InderesError::Invalid("inderesWidgetsToken is not a string".into()))?;
    let value = &rest[1..];
    let end = value
        .find(quote)
        .ok_or_else(|| InderesError::Invalid("unterminated inderesWidgetsToken".into()))?;
    let token = value[..end].trim();
    if token.is_empty() {
        return Err(InderesError::Invalid("empty inderesWidgetsToken".into()));
    }
    Ok(token.to_string())
}

/// One per line, without a blank line between them.
const LINES: &[&str] = &["li", "tr"];

/// Separated from what is around them by a blank line.
const BLOCKS: &[&str] = &[
    "p",
    "div",
    "ul",
    "ol",
    "table",
    "tbody",
    "thead",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "hr",
    "section",
    "article",
];

#[derive(Default)]
struct TextBuilder {
    lines: Vec<String>,
    current: String,
}

impl TextBuilder {
    fn text(&mut self, s: &str) {
        let space = |out: &mut String| {
            if !out.is_empty() && !out.ends_with([' ', '\t']) {
                out.push(' ');
            }
        };
        if s.starts_with(char::is_whitespace) {
            space(&mut self.current);
        }
        let mut words = s.split_whitespace().peekable();
        while let Some(word) = words.next() {
            self.current.push_str(word);
            if words.peek().is_some() {
                self.current.push(' ');
            }
        }
        if s.ends_with(char::is_whitespace) {
            space(&mut self.current);
        }
    }

    fn cell(&mut self) {
        if !self.current.trim().is_empty() && !self.current.ends_with('\t') {
            let trimmed = self.current.trim_end().to_string();
            self.current = trimmed;
            self.current.push('\t');
        }
    }

    fn line_break(&mut self) {
        let line = self.current.trim().to_string();
        self.lines.push(line);
        self.current.clear();
    }

    fn block_break(&mut self) {
        if !self.current.trim().is_empty() {
            self.line_break();
        }
        if self.lines.last().is_some_and(|l| !l.is_empty()) {
            self.lines.push(String::new());
        }
    }

    fn finish(mut self) -> String {
        self.block_break();
        let mut out: Vec<String> = Vec::new();
        for line in self.lines {
            if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
                continue;
            }
            out.extend(wrap(&line, WRAP_AT));
        }
        while out.last().is_some_and(|l| l.is_empty()) {
            out.pop();
        }
        out.join("\n")
    }
}

fn wrap(line: &str, width: usize) -> Vec<String> {
    if line.chars().count() <= width || line.contains('\t') {
        return vec![line.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for word in line.split(' ').filter(|w| !w.is_empty()) {
        let needed =
            current.chars().count() + usize::from(!current.is_empty()) + word.chars().count();
        if !current.is_empty() && needed > width {
            out.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn walk(element: ElementRef<'_>, out: &mut TextBuilder) {
    for child in element.children() {
        match child.value() {
            Node::Text(t) => out.text(&t.replace('\u{a0}', " ")),
            Node::Element(e) => {
                let name = e.name();
                if matches!(name, "script" | "style" | "head") {
                    continue;
                }
                if name == "br" {
                    out.line_break();
                    continue;
                }
                let Some(inner) = ElementRef::wrap(child) else {
                    continue;
                };
                let block = BLOCKS.contains(&name);
                let line = LINES.contains(&name);
                if block {
                    out.block_break();
                } else if line && !out.current.trim().is_empty() {
                    out.line_break();
                }
                walk(inner, out);
                if matches!(name, "td" | "th") {
                    out.cell();
                } else if line {
                    out.line_break();
                } else if block {
                    out.block_break();
                }
            }
            _ => {}
        }
    }
}

/// The plain text of a release's HTML, the way MFN makes the text of the same
/// release: paragraphs separated by one blank line, `<br>` as a line break,
/// list items and table rows one per line (cells separated by a tab, a row never
/// wrapped), entities decoded, runs of whitespace collapsed and other lines
/// wrapped at 80 columns.
pub fn html_to_text(html: &str) -> String {
    let doc = Html::parse_fragment(html);
    let mut out = TextBuilder::default();
    walk(doc.root_element(), &mut out);
    out.finish()
}

/// The three Inderes requests, behind a trait so tests can replay recorded
/// responses.
#[async_trait]
pub trait InderesApi: Send + Sync {
    /// Reads the global widget token from the loader.
    async fn token(&self) -> Result<String, InderesError>;
    /// Lists a widget's publications since `since` (the whole history when `None`).
    async fn list(
        &self,
        token: &str,
        widget_id: &str,
        lang: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<PublicationList, InderesError>;
    /// Reads one publication with its text.
    async fn publication(&self, token: &str, id: Uuid) -> Result<Publication, InderesError>;
}

/// [`InderesApi`] over HTTP.
pub struct HttpInderes {
    client: reqwest::Client,
    loader_url: reqwest::Url,
    base_url: reqwest::Url,
}

impl HttpInderes {
    /// A client with an honest `user_agent` and [`REQUEST_TIMEOUT`].
    pub fn new(loader_url: &str, base_url: &str, user_agent: &str) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .user_agent(user_agent)
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            loader_url: reqwest::Url::parse(loader_url)?,
            base_url: reqwest::Url::parse(base_url)?,
        })
    }

    fn endpoint(&self, path: &str) -> Result<reqwest::Url, InderesError> {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|_| InderesError::Invalid("base url cannot be a base".into()))?
            .pop_if_empty()
            .extend(path.split('/'));
        Ok(url)
    }

    async fn get(&self, url: reqwest::Url, token: Option<&str>) -> Result<String, InderesError> {
        let mut request = self.client.get(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| InderesError::Transport(e.without_url().to_string()))?;
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        if let Some(e) = status_error(response.status().as_u16(), retry_after) {
            return Err(e);
        }
        response
            .text()
            .await
            .map_err(|e| InderesError::Transport(e.without_url().to_string()))
    }
}

/// The `startDate` parameter: RFC 3339 UTC with milliseconds.
pub fn start_date(since: DateTime<Utc>) -> String {
    since.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[async_trait]
impl InderesApi for HttpInderes {
    async fn token(&self) -> Result<String, InderesError> {
        let body = self.get(self.loader_url.clone(), None).await?;
        parse_token(&body)
    }

    async fn list(
        &self,
        token: &str,
        widget_id: &str,
        lang: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<PublicationList, InderesError> {
        let mut url = self.endpoint("widgetProps/PublicationArchive")?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("widgetId", widget_id)
                .append_pair("lang", lang);
            if let Some(since) = since {
                q.append_pair("startDate", &start_date(since));
            }
        }
        parse_list(&self.get(url, Some(token)).await?)
    }

    async fn publication(&self, token: &str, id: Uuid) -> Result<Publication, InderesError> {
        let mut url = self.endpoint("widgetData")?;
        url.query_pairs_mut()
            .append_pair("type", "Publication")
            .append_pair("publicationId", &id.to_string());
        parse_publication(&self.get(url, Some(token)).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/inderes/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture exists")
    }

    #[test]
    fn retry_after_in_seconds_is_read_and_a_date_is_not() {
        assert_eq!(
            parse_retry_after(Some(" 30 ")),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_retry_after(None), None);
        assert!(InderesError::Status(404).is_permanent());
        assert!(!InderesError::Status(503).is_permanent());
        assert!(!InderesError::RateLimited(None).is_permanent());
        assert!(!InderesError::Unauthorized(401).is_permanent());
        assert!(!InderesError::Status(429).is_permanent());
    }

    #[test]
    fn statuses_map_to_their_errors() {
        assert!(status_error(200, None).is_none());
        assert!(matches!(
            status_error(401, None),
            Some(InderesError::Unauthorized(401))
        ));
        assert!(matches!(
            status_error(403, None),
            Some(InderesError::Unauthorized(403))
        ));
        assert!(matches!(
            status_error(429, Some("30")),
            Some(InderesError::RateLimited(Some(d))) if d == Duration::from_secs(30)
        ));
        assert!(matches!(
            status_error(429, None),
            Some(InderesError::RateLimited(None))
        ));
        assert!(matches!(
            status_error(404, None),
            Some(InderesError::Status(404))
        ));
        assert!(matches!(
            status_error(503, None),
            Some(InderesError::Status(503))
        ));
    }

    async fn served(status: u16, retry_after: Option<&str>) -> (wiremock::MockServer, HttpInderes) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status);
        if let Some(r) = retry_after {
            response = response.insert_header("Retry-After", r);
        }
        Mock::given(method("GET"))
            .respond_with(response)
            .mount(&server)
            .await;
        let api = HttpInderes::new(&server.uri(), &server.uri(), "nexus-test").unwrap();
        (server, api)
    }

    #[tokio::test]
    async fn the_http_client_turns_a_429_into_rate_limited_with_retry_after() {
        let (_server, api) = served(429, Some("45")).await;
        let id = Uuid::nil();
        assert!(matches!(
            api.publication("t", id).await,
            Err(InderesError::RateLimited(Some(d))) if d == Duration::from_secs(45)
        ));
        assert!(matches!(
            api.list("t", "w", "en", None).await,
            Err(InderesError::RateLimited(Some(_)))
        ));
        let (_server, api) = served(429, None).await;
        assert!(matches!(
            api.token().await,
            Err(InderesError::RateLimited(None))
        ));
    }

    #[tokio::test]
    async fn the_http_client_reports_refusals_and_other_statuses() {
        let (_server, api) = served(403, None).await;
        assert!(matches!(
            api.publication("t", Uuid::nil()).await,
            Err(InderesError::Unauthorized(403))
        ));
        let (_server, api) = served(404, None).await;
        let e = api.publication("t", Uuid::nil()).await.unwrap_err();
        assert!(e.is_permanent(), "{e}");
    }

    #[test]
    fn the_token_is_read_from_the_loader() {
        assert_eq!(
            parse_token(&fixture("loader.js")).unwrap(),
            "v3.local.TEST-TOKEN"
        );
        assert!(matches!(
            parse_token("window.other = 1;"),
            Err(InderesError::Invalid(_))
        ));
        assert!(parse_token("window.inderesWidgetsToken=\"\";").is_err());
        assert_eq!(
            parse_token("window.inderesWidgetsToken = 'abc';").unwrap(),
            "abc"
        );
    }

    #[test]
    fn the_recorded_list_parses_with_tags_and_millisecond_instants() {
        let list = parse_list(&fixture("list_since.json")).unwrap();
        assert!(list.invalid.is_empty());
        assert_eq!(list.items.len(), 18);
        let first = &list.items[0];
        assert_eq!(first.id.to_string(), "0ee68755-7ca5-4205-87cf-5ac8e85290f7");
        assert_eq!(start_date(first.published_at), "2026-12-18T12:17:18.314Z");
        assert!(!first.is_regulatory());
        assert_eq!(first.lang.as_deref(), Some("en"));
        assert_eq!(list.items.iter().filter(|i| i.is_regulatory()).count(), 7);
    }

    #[test]
    fn a_bad_entry_is_reported_and_its_siblings_kept() {
        let body = r#"{"props":{"publications":[
            {"_id":"0ee68755-7ca5-4205-87cf-5ac8e85290f7","publishedAt":"2026-12-18T12:17:18.314Z","title":"a","tags":["PRESS_RELEASE"]},
            {"_id":"cision-acme-5363506","publishedAt":"2026-05-14T19:30:13.000Z","tags":["PRESS_RELEASE"]},
            {"title":"no id","publishedAt":"2026-12-18T12:17:18.314Z"},
            {"_id":"4334cb4d-7e88-4fc1-9912-1975e4d03d29","publishedAt":"yesterday"}]}}"#;
        let list = parse_list(body).unwrap();
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.invalid.len(), 2);
        assert_eq!(list.cision.len(), 1, "a Cision id is not an MFN news id");
        assert!(matches!(parse_list("{}"), Err(InderesError::Invalid(_))));
        assert!(matches!(
            parse_list("<html>"),
            Err(InderesError::Invalid(_))
        ));
    }

    #[test]
    fn a_publication_has_plain_text_pdfs_and_no_self_translation() {
        let p = parse_publication(&fixture(
            "publication_0ee68755-7ca5-4205-87cf-5ac8e85290f7.json",
        ))
        .unwrap();
        assert_eq!(
            p.title,
            "Vestas announces 65 MW of new orders with WN Energie"
        );
        assert!(p.translations.is_empty(), "its own id is not a translation");
        assert_eq!(p.pdf_urls.len(), 1);
        assert!(!p.text.contains('<'), "{}", p.text);
        assert!(p
            .text
            .contains("Vestas is proud to announce the following orders"));
        assert!(
            p.text.contains("WN Energie GmbH & Co. KG"),
            "entities decoded"
        );
        assert!(p.text.contains("43 MW"));
        assert!(p
            .text
            .lines()
            .all(|l| l.chars().count() <= 80 || l.contains('\t')));
        assert!(p.text.contains(
            "Germany\tEMEA\tWN Energie GmbH & Co. KG\tNieheim Eversen\t43 MW\t6 × V172-7.2 MW"
        ));
    }

    #[test]
    fn missing_translations_and_files_are_fine() {
        let p = parse_publication(
            r#"{"_id":"0ee68755-7ca5-4205-87cf-5ac8e85290f7","publishedAt":"2026-12-18T12:17:18.314Z",
                "title":" T ","lang":"","content":"<p>x</p>","translations":{"da":"131a9fa9-2e34-4c35-a42f-08d218dac9a0","sv":null}}"#,
        )
        .unwrap();
        assert_eq!(p.title, "T");
        assert_eq!(p.lang, None);
        assert_eq!(p.text, "x");
        assert_eq!(p.translations.len(), 1);
        assert_eq!(p.translations[0].0, "da");
    }

    #[test]
    fn html_becomes_text_the_way_mfn_makes_it() {
        let html = "<p>Vestas Wind Systems A/S, Aarhus,<br />Investor News, 26 October 2026</p>\n<p> </p>\n\
            <p>Vestas expects to disclose our Interim Report, Third Quarter 2026 on 11 November 2026.</p>\n\
            <p><strong>Time<br /></strong>11 November 2026 at 10.00 am CET <br /><br /><strong>Q&amp;A<br /></strong>Ask <a href=\"https://x.test\">here</a>.</p>\
            <ul><li>one</li><li>two </li></ul>";
        assert_eq!(
            html_to_text(html),
            "Vestas Wind Systems A/S, Aarhus,\nInvestor News, 26 October 2026\n\n\
             Vestas expects to disclose our Interim Report, Third Quarter 2026 on 11 November\n2026.\n\n\
             Time\n11 November 2026 at 10.00 am CET\n\nQ&A\nAsk here.\n\none\ntwo"
        );
    }

    #[test]
    fn table_cells_are_tab_separated_one_row_per_line() {
        let html = "<table><tr><td>Country</td><td>MW</td></tr><tr><td>Germany</td><td>43 MW</td></tr></table>";
        assert_eq!(html_to_text(html), "Country\tMW\nGermany\t43 MW");
    }

    #[test]
    fn the_news_item_is_shaped_like_mfns_copy() {
        let p = parse_publication(&fixture(
            "publication_0ee68755-7ca5-4205-87cf-5ac8e85290f7.json",
        ))
        .unwrap();
        let item = p.into_news_item("acme");
        assert!(item.tags.is_empty());
        assert_eq!(item.source.as_deref(), Some("ind"));
        assert_eq!(item.url, None);
        assert_eq!(item.author_slug, "acme");
        assert_eq!(item.published_at.timestamp(), 1_797_596_238);
    }
}
