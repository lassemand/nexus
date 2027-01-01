//! Measures whether reading Cision's newsroom RSS directly delivers a release
//! before MFN does (NEX-400). A one-off spike: it is in no image and no chart,
//! and writes nothing to Kafka or a database.
//!
//! * `poll` polls the RSS feed of every language of every chosen company and
//!   appends one JSON line per first-seen item to a file ([`Record`]). It can be
//!   stopped and restarted on the same file.
//! * `report` joins that file with MFN's feed and with nordic-live's receive
//!   times in Loki, and prints the results as markdown tables.
//!
//! The companies come from `company.tickers`; those whose recent MFN items have
//! `source: "cis"` are polled. Their newsroom slugs come from a local JSON file,
//! `{"<mfn_slug>": "<newsroom_slug>"}`, and a slug is accepted only if its feed
//! holds a release id that MFN has for that company.

use anyhow::{anyhow, bail, Context};
use chronicle_lib::nordic::calendar::{MfnClient, MFN_BASE_URL};
use chronicle_lib::nordic::feed::first_page_url;
use chronicle_lib::nordic::inderes::{html_to_text, parse_retry_after};
use chronicle_lib::nordic::live_inderes::next_delay;
use chronicle_lib::registry;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc, Weekday};
use clap::{Args, Parser, Subcommand};
use reqwest::header::{DATE, LOCATION, RETRY_AFTER};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{error, info, warn};

const USER_AGENT: &str = "nexus-chronicle/cision-probe (lasse.alm@gsfleet.io)";
const NEWS_URL: &str = "https://news.cision.com";
const NEWS_HOST: &str = "news.cision.com";
/// The `source` of the RSS records.
const RSS: &str = "rss";
/// MFN's `source` of releases imported from Cision.
const MFN_SOURCE_CISION: &str = "cis";
/// Path prefixes of the language feeds; the empty one is English.
const LANGUAGES: &[(&str, &str)] = &[
    ("en", ""),
    ("sv", "se"),
    ("da", "dk"),
    ("fi", "fi"),
    ("no", "no"),
    ("de", "de"),
];
/// A company or a language feed without a release this recent is not polled.
const ACTIVE_WITHIN: ChronoDuration = ChronoDuration::days(365);
/// Requests per second kept free for release pages when the interval is set.
const PAGE_RPS_RESERVE: f64 = 0.5;
/// The shortest pause after a 429 or 403; doubles with every refusal in a row.
const REFUSAL_PAUSE: Duration = Duration::from_secs(60);
/// Refusals in a row after which the source is stopped.
const MAX_REFUSALS: u32 = 5;
/// A refusal this long after the last pause ended starts a new row. A success
/// does not: a rate limit always lets requests through again after a pause.
const REFUSAL_MEMORY: Duration = Duration::from_secs(10 * 60);
const PAGE_ATTEMPTS: u32 = 6;
const PAGE_RETRY: Duration = Duration::from_secs(2);
const STATS_EVERY: Duration = Duration::from_secs(5 * 60);
/// A first-seen time this long after the feed's previous good poll says more
/// about the tool's gap than about Cision, so it is left out of the percentiles.
const MAX_POLL_GAP: ChronoDuration = ChronoDuration::seconds(30);
/// nordic-live reads MFN's push within about 20 s of the publish instant; a
/// receipt later than this is its catch-up after an outage of ours.
const MAX_RECEIPT_DELAY: ChronoDuration = ChronoDuration::seconds(60);
/// How long after the last poll a release may still have been about to appear.
const COVERAGE_MARGIN: ChronoDuration = ChronoDuration::minutes(2);
const MIN_RELEASES: usize = 20;
const MIN_TRADING_DAYS: usize = 3;
const PASS_P50_MS: i64 = -5_000;
const PASS_P90_MS: i64 = 0;
const LOKI_LIMIT: usize = 5_000;
const MFN_MAX_PAGES: usize = 20;

#[derive(Parser)]
#[command(about = "Measure Cision's newsroom RSS against nordic-live (NEX-400)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Poll the newsroom feeds and append first-seen items to a file.
    Poll(PollArgs),
    /// Join the file with MFN and Loki and print the results.
    Report(ReportArgs),
}

#[derive(Args)]
struct PollArgs {
    #[arg(long, env = "KAFKA_BROKERS")]
    kafka_brokers: String,

    #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = registry::TICKERS_TOPIC)]
    tickers_topic: String,

    #[arg(long, default_value = MFN_BASE_URL)]
    mfn_base_url: String,

    /// JSON object of MFN slug to news.cision.com slug.
    #[arg(long)]
    slugs: PathBuf,

    /// The JSON Lines file to append to.
    #[arg(long)]
    out: PathBuf,

    /// Seconds between two polls of one feed; stretched to respect --max-rps.
    #[arg(long, default_value_t = 5)]
    interval: u64,

    /// The most requests per second to Cision, all feeds and pages together, at
    /// most 7. Cision answered 429 after about 9 s at 6.5 per second.
    #[arg(long, default_value_t = 5.0)]
    max_rps: f64,

    /// Stop by itself after this many minutes (default: run until Ctrl-C).
    #[arg(long)]
    minutes: Option<u64>,
}

#[derive(Args)]
struct ReportArgs {
    /// The file `poll` wrote.
    #[arg(long)]
    input: PathBuf,

    #[arg(long, env = "LOKI_URL")]
    loki_url: String,

    #[arg(long, default_value = MFN_BASE_URL)]
    mfn_base_url: String,
}

/// One line of the output file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    /// Written when polling starts.
    Run(Run),
    /// The first time a release was seen in a feed.
    Item(Item),
    /// The outcome of reading the release page of an item.
    Page(Page),
    /// Written every [`STATS_EVERY`] and at the end: the run was alive until `at`.
    Stats(Stats),
    /// Cision answered 429 or 403.
    Refused(Refused),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Run {
    source: String,
    started_at: DateTime<Utc>,
    interval_ms: u64,
    /// Local clock minus Cision's `Date` header (whole seconds, so about ±1 s).
    clock_offset_ms: i64,
    feeds: Vec<Feed>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Feed {
    ticker: String,
    exchange_mic: String,
    mfn_slug: String,
    newsroom: String,
    lang: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    source: String,
    ticker: String,
    exchange_mic: String,
    mfn_slug: String,
    lang: String,
    release_id: String,
    title: String,
    url: String,
    pub_date: DateTime<Utc>,
    first_seen: DateTime<Utc>,
    /// The feed's previous good poll, which did not have the item.
    previous_poll: Option<DateTime<Utc>>,
    /// Already in the feed at its first poll of the run.
    baseline: bool,
    excerpt_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Page {
    source: String,
    release_id: String,
    /// When the full text had been read; `None` if it never came.
    full_text_at: Option<DateTime<Utc>>,
    chars: usize,
    attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Stats {
    source: String,
    at: DateTime<Utc>,
    polls: u64,
    failures: u64,
    gaps: u64,
    gap_total_ms: u64,
    gap_max_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Refused {
    source: String,
    at: DateTime<Utc>,
    status: u16,
    /// Cision's `Retry-After`, when it sent one in seconds.
    #[serde(default)]
    retry_after_s: Option<u64>,
    pause_s: u64,
    stopped: bool,
}

#[derive(Debug, Deserialize)]
struct RssDocument {
    channel: RssChannel,
}

#[derive(Debug, Deserialize)]
struct RssChannel {
    #[serde(default, rename = "item")]
    items: Vec<RssItem>,
}

#[derive(Debug, Deserialize)]
struct RssItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "pubDate")]
    pub_date: String,
}

/// One release of a feed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    id: String,
    title: String,
    url: String,
    excerpt: String,
    pub_date: DateTime<Utc>,
}

/// Parses a newsroom feed. An item without a release id in its link or with a
/// bad `pubDate` is dropped and counted in the second value.
fn parse_rss(body: &str) -> anyhow::Result<(Vec<Release>, usize)> {
    let doc: RssDocument = quick_xml::de::from_str(body.trim_start_matches('\u{feff}'))
        .context("the feed is not RSS")?;
    let total = doc.channel.items.len();
    let releases: Vec<Release> = doc
        .channel
        .items
        .into_iter()
        .filter_map(|i| {
            Some(Release {
                id: link_release_id(&i.link)?,
                title: i.title.trim().to_string(),
                url: i.link.trim().to_string(),
                excerpt: i.description.trim().to_string(),
                pub_date: DateTime::parse_from_rfc2822(i.pub_date.trim())
                    .ok()?
                    .with_timezone(&Utc),
            })
        })
        .collect();
    let dropped = total - releases.len();
    Ok((releases, dropped))
}

/// The release id at the end of a release link: `…,c4432202` gives `4432202`.
fn link_release_id(link: &str) -> Option<String> {
    let id = link.trim().rsplit_once(",c")?.1;
    is_number(id).then(|| id.to_string())
}

/// The release id in a Cision attachment link,
/// `https://mb.cision.com/{Main,Public}/<customer>/<release>/<file>`.
fn attachment_release_id(link: &str) -> Option<String> {
    let url = reqwest::Url::parse(link).ok()?;
    if url.host_str() != Some("mb.cision.com") {
        return None;
    }
    let mut segments = url.path_segments()?;
    if !matches!(segments.next()?, "Main" | "Public") || !is_number(segments.next()?) {
        return None;
    }
    let id = segments.next()?;
    is_number(id).then(|| id.to_string())
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Plain text of a release page's `<article>`; empty when it has none.
fn article_text(html: &str) -> String {
    let selector = Selector::parse("article").expect("a constant selector is valid");
    Html::parse_document(html)
        .select(&selector)
        .next()
        .map(|article| html_to_text(&article.inner_html()))
        .unwrap_or_default()
}

/// Length without whitespace, to compare a page's text with an excerpt.
fn text_len(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// One item of MFN's feed, with every attachment (not only the PDFs).
#[derive(Debug, Clone, PartialEq)]
struct MfnItem {
    news_id: String,
    source: Option<String>,
    lang: Option<String>,
    regulatory: bool,
    title: String,
    publish_date: DateTime<Utc>,
    release_ids: BTreeSet<String>,
}

impl MfnItem {
    fn is_cision(&self) -> bool {
        self.source.as_deref() == Some(MFN_SOURCE_CISION)
    }
}

/// Parses a page of MFN's feed into its items and `next_url`.
fn parse_mfn(body: &str) -> anyhow::Result<(Vec<MfnItem>, Option<String>)> {
    #[derive(Deserialize)]
    struct Doc {
        #[serde(default)]
        items: Option<Vec<Raw>>,
        #[serde(default)]
        next_url: Option<String>,
    }
    #[derive(Deserialize)]
    struct Raw {
        news_id: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        properties: Properties,
        content: Content,
    }
    #[derive(Default, Deserialize)]
    struct Properties {
        #[serde(default)]
        lang: Option<String>,
        #[serde(default)]
        tags: Option<Vec<String>>,
    }
    #[derive(Deserialize)]
    struct Content {
        #[serde(default)]
        title: String,
        publish_date: DateTime<Utc>,
        #[serde(default)]
        attachments: Option<Vec<Attachment>>,
    }
    #[derive(Deserialize)]
    struct Attachment {
        #[serde(default)]
        url: Option<String>,
    }
    let doc: Doc = serde_json::from_str(body).context("decoding MFN's feed")?;
    let items = doc
        .items
        .unwrap_or_default()
        .into_iter()
        .map(|r| MfnItem {
            news_id: r.news_id,
            source: r.source,
            lang: r.properties.lang,
            regulatory: r
                .properties
                .tags
                .unwrap_or_default()
                .iter()
                .any(|t| t == ":regulatory"),
            title: r.content.title,
            publish_date: r.content.publish_date,
            release_ids: r
                .content
                .attachments
                .unwrap_or_default()
                .iter()
                .filter_map(|a| attachment_release_id(a.url.as_deref()?))
                .collect(),
        })
        .collect();
    Ok((items, doc.next_url.filter(|u| !u.is_empty())))
}

/// True if MFN's title is Cision's, with or without the issuer prefix MFN puts
/// before it (`GomSpace A/S: <title>`).
fn same_title(mfn: &str, cision: &str) -> bool {
    let words = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let (mfn, cision) = (words(mfn), words(cision));
    !cision.is_empty()
        && (mfn == cision
            || mfn
                .strip_suffix(&cision)
                .is_some_and(|prefix| prefix.ends_with(": ")))
}

/// MFN's copy of a release: the item with its release id, else, among items
/// without any release id, the one with its title and publish second.
fn find_mfn<'a>(items: &'a [MfnItem], item: &Item) -> Option<&'a MfnItem> {
    items
        .iter()
        .find(|m| m.release_ids.contains(&item.release_id))
        .or_else(|| {
            items.iter().find(|m| {
                m.release_ids.is_empty()
                    && m.publish_date.timestamp() == item.pub_date.timestamp()
                    && same_title(&m.title, &item.title)
            })
        })
}

/// The interval between two polls of one feed: `wanted`, or longer so that
/// `feeds` stay under `max_rps` with room for the release pages.
fn poll_interval(wanted: Duration, feeds: usize, max_rps: f64) -> Duration {
    let budget = (max_rps - PAGE_RPS_RESERVE).max(max_rps / 2.0);
    wanted.max(Duration::from_secs_f64(feeds as f64 / budget))
}

/// Appends records to the output file, one line each, written at once.
#[derive(Clone)]
struct Output(Arc<Mutex<File>>);

impl Output {
    fn open(path: &Path) -> anyhow::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if !std::fs::read(path)?.is_empty() && !std::fs::read(path)?.ends_with(b"\n") {
            file.write_all(b"\n")?;
        }
        Ok(Self(Arc::new(Mutex::new(file))))
    }

    fn write(&self, record: &Record) -> anyhow::Result<()> {
        let mut line = serde_json::to_string(record)?;
        line.push('\n');
        self.0
            .lock()
            .expect("no holder of the file lock panics")
            .write_all(line.as_bytes())
            .context("writing the output file")
    }
}

/// Reads the records of a file; a line cut off by a crash is skipped and logged.
fn read_records(path: &Path) -> anyhow::Result<Vec<Record>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut records = Vec::new();
    for (n, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(&line) {
            Ok(r) => records.push(r),
            Err(e) => warn!(line = n + 1, error = %e, "unreadable line skipped"),
        }
    }
    Ok(records)
}

/// What a refusal means for the source.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// Another request was refused already and the source is paused.
    AlreadyPaused,
    /// Wait this long.
    Pause(Duration),
    /// Stop asking.
    Stop,
}

/// Paces the requests to Cision and holds them back after a 429 or 403.
#[derive(Debug)]
struct Gate {
    gap: Duration,
    next: Instant,
    paused_until: Option<Instant>,
    refusals: u32,
    stopped: bool,
}

impl Gate {
    fn new(max_rps: f64, now: Instant) -> Self {
        Self {
            gap: Duration::from_secs_f64(1.0 / max_rps),
            next: now,
            paused_until: None,
            refusals: 0,
            stopped: false,
        }
    }

    /// Reserves the next free slot, `None` once stopped.
    fn reserve(&mut self, now: Instant) -> Option<Instant> {
        if self.stopped {
            return None;
        }
        let at = self.next.max(now).max(self.paused_until.unwrap_or(now));
        self.next = at + self.gap;
        Some(at)
    }

    /// True if a slot reserved earlier may be used now: no refusal came since.
    fn open(&self, now: Instant) -> bool {
        !self.stopped && self.paused_until.is_none_or(|until| now >= until)
    }

    fn refused(&mut self, retry_after: Option<Duration>, now: Instant) -> Refusal {
        if self.stopped || self.paused_until.is_some_and(|until| now < until) {
            return Refusal::AlreadyPaused;
        }
        if self
            .paused_until
            .is_some_and(|until| now - until >= REFUSAL_MEMORY)
        {
            self.refusals = 0;
        }
        self.refusals += 1;
        if self.refusals >= MAX_REFUSALS {
            self.stopped = true;
            return Refusal::Stop;
        }
        let backoff = REFUSAL_PAUSE * 2u32.pow(self.refusals - 1);
        let pause = retry_after.unwrap_or_default().max(backoff);
        self.paused_until = Some(now + pause);
        Refusal::Pause(pause)
    }
}

/// Why a request to Cision gave no body.
#[derive(Debug, thiserror::Error)]
enum FetchError {
    #[error("stopped after repeated refusals")]
    Stopped,
    #[error("refused with HTTP {0}")]
    Refused(u16),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("not a {NEWS_HOST} link: {0}")]
    BadUrl(String),
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),
}

struct Fetched {
    body: String,
    /// When the whole body had been read.
    at: DateTime<Utc>,
    server_date: Option<DateTime<Utc>>,
}

/// Client for news.cision.com shared by every feed.
#[derive(Clone)]
struct Cision {
    http: reqwest::Client,
    gate: Arc<Mutex<Gate>>,
    out: Output,
}

impl Cision {
    fn new(max_rps: f64, out: Output) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            gate: Arc::new(Mutex::new(Gate::new(max_rps, Instant::now()))),
            out,
        })
    }

    fn gate(&self) -> std::sync::MutexGuard<'_, Gate> {
        self.gate.lock().expect("no holder of the gate lock panics")
    }

    async fn get(&self, url: &str) -> Result<Fetched, FetchError> {
        loop {
            let slot = self.gate().reserve(Instant::now());
            tokio::time::sleep_until(slot.ok_or(FetchError::Stopped)?).await;
            if self.gate().open(Instant::now()) {
                break;
            }
        }
        let response = self.http.get(url).send().await?;
        let status = response.status().as_u16();
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v: &reqwest::header::HeaderValue| v.to_str().ok())
                .map(str::to_string)
        };
        if matches!(status, 403 | 429) {
            self.refused(status, header(RETRY_AFTER).as_deref());
            return Err(FetchError::Refused(status));
        }
        if status != 200 {
            if let Some(to) = header(LOCATION) {
                warn!(url, status, to, "Cision redirects, not followed");
            }
            return Err(FetchError::Status(status));
        }
        let server_date = header(DATE)
            .and_then(|d| DateTime::parse_from_rfc2822(&d).ok())
            .map(|d| d.with_timezone(&Utc));
        let body = response.text().await?;
        Ok(Fetched {
            body,
            at: Utc::now(),
            server_date,
        })
    }

    fn refused(&self, status: u16, retry_after: Option<&str>) {
        let retry_after = parse_retry_after(retry_after);
        let outcome = self.gate().refused(retry_after, Instant::now());
        let (pause_s, stopped) = match outcome {
            Refusal::AlreadyPaused => return,
            Refusal::Pause(pause) => (pause.as_secs(), false),
            Refusal::Stop => (0, true),
        };
        warn!(status, pause_s, stopped, "Cision refused a request");
        let record = Record::Refused(Refused {
            source: RSS.into(),
            at: Utc::now(),
            status,
            retry_after_s: retry_after.map(|d| d.as_secs()),
            pause_s,
            stopped,
        });
        if let Err(e) = self.out.write(&record) {
            error!(error = %e, "could not record the refusal");
        }
    }

    async fn feed(&self, newsroom: &str, lang: &str) -> anyhow::Result<(Vec<Release>, Fetched)> {
        let fetched = self.get(&feed_url(newsroom, lang)?).await?;
        let (releases, dropped) = parse_rss(&fetched.body)?;
        if dropped > 0 {
            warn!(newsroom, lang, dropped, "items without an id or a date");
        }
        Ok((releases, fetched))
    }

    /// Reads a release's page until it holds at least as much text as the
    /// excerpt, at most [`PAGE_ATTEMPTS`] times.
    async fn page(&self, item: &Item) -> Page {
        let mut page = Page {
            source: RSS.into(),
            release_id: item.release_id.clone(),
            full_text_at: None,
            chars: 0,
            attempts: 0,
        };
        let url = match page_url(&item.url) {
            Ok(url) => url,
            Err(e) => {
                warn!(error = %e, "release page not read");
                return page;
            }
        };
        while page.attempts < PAGE_ATTEMPTS {
            if page.attempts > 0 {
                tokio::time::sleep(PAGE_RETRY).await;
            }
            page.attempts += 1;
            match self.get(&url).await {
                Ok(fetched) => {
                    page.chars = text_len(&article_text(&fetched.body));
                    if page.chars > 0 && page.chars >= item.excerpt_chars {
                        page.full_text_at = Some(fetched.at);
                        return page;
                    }
                }
                Err(FetchError::Stopped) => return page,
                Err(e) => warn!(url, error = %e, "reading a release page failed"),
            }
        }
        page
    }
}

fn feed_url(newsroom: &str, lang: &str) -> anyhow::Result<String> {
    let prefix = LANGUAGES
        .iter()
        .find(|(code, _)| *code == lang)
        .map(|(_, prefix)| *prefix)
        .ok_or_else(|| anyhow!("unknown language {lang}"))?;
    let mut url = reqwest::Url::parse(NEWS_URL)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("base url cannot be a base"))?
        .pop_if_empty()
        .extend(Some(prefix).filter(|p| !p.is_empty()))
        .extend([newsroom, "rss", "all"]);
    Ok(url.into())
}

/// A release link over HTTPS (old items say `http`), only on [`NEWS_HOST`].
fn page_url(link: &str) -> Result<String, FetchError> {
    let bad = || FetchError::BadUrl(link.to_string());
    let mut url = reqwest::Url::parse(link).map_err(|_| bad())?;
    if url.host_str() != Some(NEWS_HOST) || url.port().is_some() {
        return Err(bad());
    }
    url.set_scheme("https").map_err(|_| bad())?;
    Ok(url.into())
}

#[derive(Debug, Default)]
struct Counters {
    polls: u64,
    failures: u64,
    gaps: u64,
    gap_total_ms: u64,
    gap_max_ms: u64,
}

impl Counters {
    fn gap(&mut self, gap: Duration) {
        let ms = u64::try_from(gap.as_millis()).unwrap_or(u64::MAX);
        self.gaps += 1;
        self.gap_total_ms += ms;
        self.gap_max_ms = self.gap_max_ms.max(ms);
    }

    fn take(&mut self, at: DateTime<Utc>) -> Stats {
        let c = std::mem::take(self);
        Stats {
            source: RSS.into(),
            at,
            polls: c.polls,
            failures: c.failures,
            gaps: c.gaps,
            gap_total_ms: c.gap_total_ms,
            gap_max_ms: c.gap_max_ms,
        }
    }
}

/// The releases of a poll that were not seen before, as records.
fn new_items(
    feed: &Feed,
    releases: Vec<Release>,
    seen: &mut HashSet<String>,
    first_seen: DateTime<Utc>,
    previous_poll: Option<DateTime<Utc>>,
) -> Vec<Item> {
    releases
        .into_iter()
        .filter(|r| seen.insert(r.id.clone()))
        .map(|r| Item {
            source: RSS.into(),
            ticker: feed.ticker.clone(),
            exchange_mic: feed.exchange_mic.clone(),
            mfn_slug: feed.mfn_slug.clone(),
            lang: feed.lang.clone(),
            release_id: r.id,
            title: r.title,
            url: r.url,
            pub_date: r.pub_date,
            first_seen,
            previous_poll,
            baseline: previous_poll.is_none(),
            excerpt_chars: text_len(&r.excerpt),
        })
        .collect()
}

async fn poll_feed(
    cision: Cision,
    feed: Feed,
    interval: Duration,
    start_after: Duration,
    seen: Arc<Mutex<HashSet<String>>>,
    counters: Arc<Mutex<Counters>>,
) -> anyhow::Result<()> {
    let mut previous_poll = None;
    let mut previous_success: Option<Instant> = None;
    let mut failures = 0u32;
    let mut ticks = tokio::time::interval_at(Instant::now() + start_after, interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let result = cision.feed(&feed.newsroom, &feed.lang).await;
        let mut counts = counters.lock().expect("no holder of the counters panics");
        counts.polls += 1;
        match result {
            Ok((releases, fetched)) => {
                failures = 0;
                let now = Instant::now();
                if let Some(before) = previous_success.replace(now) {
                    counts.gap(now - before);
                }
                drop(counts);
                let items = new_items(
                    &feed,
                    releases,
                    &mut seen.lock().expect("no holder of the seen set panics"),
                    fetched.at,
                    previous_poll,
                );
                previous_poll = Some(fetched.at);
                for item in items {
                    cision.out.write(&Record::Item(item.clone()))?;
                    if item.baseline {
                        continue;
                    }
                    info!(ticker = %item.ticker, lang = %item.lang, release_id = %item.release_id,
                          pub_date = %item.pub_date, first_seen = %item.first_seen,
                          title = %item.title, "new release");
                    let cision = cision.clone();
                    tokio::spawn(async move {
                        let page = cision.page(&item).await;
                        if let Err(e) = cision.out.write(&Record::Page(page)) {
                            error!(error = %e, "could not record the release page");
                        }
                    });
                }
            }
            Err(e) => {
                counts.failures += 1;
                drop(counts);
                if matches!(e.downcast_ref(), Some(FetchError::Stopped)) {
                    return Ok(());
                }
                failures += 1;
                let wait = next_delay(interval, failures - 1);
                warn!(newsroom = %feed.newsroom, lang = %feed.lang, error = format!("{e:#}"),
                      ?wait, "polling a feed failed");
                ticks.reset_after(wait);
            }
        }
    }
}

/// The feeds to poll: every active language of every company that publishes
/// through Cision and whose newsroom slug holds a release MFN has.
async fn choose_feeds(
    args: &PollArgs,
    cision: &Cision,
    slugs: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<Feed>> {
    let (brokers, topic) = (args.kafka_brokers.clone(), args.tickers_topic.clone());
    let registered =
        tokio::task::spawn_blocking(move || registry::read_registrations(&brokers, &topic))
            .await??;
    let mut mfn = mfn_client(&args.mfn_base_url)?;
    let since = Utc::now() - ACTIVE_WITHIN;
    let mut feeds = Vec::new();
    for listing in registered.active {
        let Some(mfn_slug) = listing.mappings.mfn_slug else {
            continue;
        };
        let url = first_page_url(&mfn.base()?, &mfn_slug)?;
        let (mut items, _) = parse_mfn(&mfn.get_text(url).await?)?;
        items.retain(|i| i.is_cision() && i.publish_date >= since);
        if items.is_empty() {
            continue;
        }
        let Some(newsroom) = slugs.get(&mfn_slug) else {
            warn!(ticker = %listing.ticker, mfn_slug, "publishes through Cision but has no newsroom slug, skipped");
            continue;
        };
        let known: HashSet<&String> = items.iter().flat_map(|i| &i.release_ids).collect();
        let mut verified = false;
        let mut active = Vec::new();
        for (lang, _) in LANGUAGES {
            let (releases, _) = cision
                .feed(newsroom, lang)
                .await
                .with_context(|| format!("reading the {lang} feed of {newsroom}"))?;
            verified |= releases.iter().any(|r| known.contains(&r.id));
            if releases.iter().any(|r| r.pub_date >= since) {
                active.push(*lang);
            }
        }
        if !verified {
            error!(ticker = %listing.ticker, newsroom, "no release id in common with MFN, slug rejected");
            continue;
        }
        info!(ticker = %listing.ticker, newsroom, languages = ?active, "newsroom accepted");
        feeds.extend(active.into_iter().map(|lang| Feed {
            ticker: listing.ticker.clone(),
            exchange_mic: listing.exchange_mic.clone(),
            mfn_slug: mfn_slug.clone(),
            newsroom: newsroom.clone(),
            lang: lang.to_string(),
        }));
    }
    Ok(feeds)
}

fn mfn_client(base_url: &str) -> anyhow::Result<MfnClient> {
    MfnClient::with_options(
        base_url,
        Duration::from_secs(1),
        USER_AGENT,
        Duration::from_secs(20),
    )
}

async fn poll(args: PollArgs) -> anyhow::Result<()> {
    if !(args.max_rps > 0.0 && args.max_rps <= 7.0) {
        bail!("--max-rps must be above 0 and at most 7");
    }
    let slugs: BTreeMap<String, String> = serde_json::from_str(
        &std::fs::read_to_string(&args.slugs)
            .with_context(|| format!("reading {}", args.slugs.display()))?,
    )
    .context("the slugs file is not a JSON object of strings")?;
    let out = Output::open(&args.out)?;
    let seen: HashSet<String> = read_records(&args.out)?
        .into_iter()
        .filter_map(|r| match r {
            Record::Item(i) => Some(i.release_id),
            _ => None,
        })
        .collect();
    let cision = Cision::new(args.max_rps, out.clone())?;
    let feeds = choose_feeds(&args, &cision, &slugs).await?;
    let Some(first) = feeds.first() else {
        bail!("no newsroom feed to poll");
    };
    let (_, probe) = cision.feed(&first.newsroom, &first.lang).await?;
    let clock_offset_ms = probe
        .server_date
        .map_or(0, |d| (probe.at - d).num_milliseconds());
    if !(-1_000..=2_500).contains(&clock_offset_ms) {
        warn!(
            clock_offset_ms,
            "the local clock disagrees with Cision's, check NTP"
        );
    }
    let interval = poll_interval(
        Duration::from_secs(args.interval.max(1)),
        feeds.len(),
        args.max_rps,
    );
    info!(
        feeds = feeds.len(),
        ?interval,
        already_seen = seen.len(),
        clock_offset_ms,
        "polling"
    );
    out.write(&Record::Run(Run {
        source: RSS.into(),
        started_at: Utc::now(),
        interval_ms: u64::try_from(interval.as_millis())?,
        clock_offset_ms,
        feeds: feeds.clone(),
    }))?;

    let seen = Arc::new(Mutex::new(seen));
    let counters = Arc::new(Mutex::new(Counters::default()));
    let count = u32::try_from(feeds.len())?;
    let mut tasks = tokio::task::JoinSet::new();
    for (n, feed) in (0u32..).zip(feeds) {
        tasks.spawn(poll_feed(
            cision.clone(),
            feed,
            interval,
            interval * n / count,
            seen.clone(),
            counters.clone(),
        ));
    }
    let write_stats = || {
        let stats = counters
            .lock()
            .expect("no holder of the counters panics")
            .take(Utc::now());
        out.write(&Record::Stats(stats))
    };
    let deadline = args
        .minutes
        .map(|m| Instant::now() + Duration::from_secs(m * 60));
    let mut stats_tick = tokio::time::interval_at(Instant::now() + STATS_EVERY, STATS_EVERY);
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => break Ok(()),
            _ = stats_tick.tick() => write_stats()?,
            ended = tasks.join_next() => match ended {
                None => break Err(anyhow!("Cision kept refusing, every feed is stopped")),
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(e))) => break Err(e),
                Some(Err(e)) => break Err(e.into()),
            },
        }
    };
    write_stats()?;
    result
}

/// A release seen in a feed, with MFN's copy and nordic-live's receive time.
#[derive(Debug, Clone, PartialEq)]
struct Matched {
    item: Item,
    mfn: MfnItem,
    received_at: DateTime<Utc>,
    full_text_at: Option<DateTime<Utc>>,
}

impl Matched {
    fn delta_ms(&self) -> i64 {
        (self.item.first_seen - self.received_at).num_milliseconds()
    }
}

/// What `report` found for one source.
#[derive(Debug, Default)]
struct Results {
    matched: Vec<Matched>,
    /// First seen after a gap in the polling: not a measurement of Cision.
    after_gap: Vec<Item>,
    /// Seen at Cision, not in MFN's feed.
    not_in_mfn: Vec<Item>,
    /// In MFN's feed, but nordic-live logged no receive time.
    not_received: Vec<Item>,
    /// MFN items published while their feed was polled that it never had.
    missed_by_source: Vec<(String, MfnItem)>,
    /// MFN items in a language whose feed was not polled.
    not_polled: Vec<(String, MfnItem)>,
    /// Received by nordic-live after [`MAX_RECEIPT_DELAY`].
    late_receipt: Vec<Item>,
}

/// The time a run polled: from its start to its last record.
#[derive(Debug, Clone)]
struct Window {
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    feeds: Vec<Feed>,
}

fn windows(records: &[Record]) -> Vec<Window> {
    let mut out: Vec<Window> = Vec::new();
    for record in records {
        let at = match record {
            Record::Run(run) => {
                out.push(Window {
                    from: run.started_at,
                    until: run.started_at,
                    feeds: run.feeds.clone(),
                });
                continue;
            }
            Record::Item(i) => i.first_seen,
            Record::Stats(s) => s.at,
            Record::Page(_) | Record::Refused(_) => continue,
        };
        if let Some(window) = out.last_mut() {
            window.until = window.until.max(at);
        }
    }
    out
}

/// Joins the records with MFN's items (by MFN slug) and nordic-live's receive
/// times (by MFN news id).
fn join(
    records: &[Record],
    mfn: &HashMap<String, Vec<MfnItem>>,
    received: &HashMap<String, DateTime<Utc>>,
) -> Results {
    let mut results = Results::default();
    let full_text: HashMap<&str, DateTime<Utc>> = records
        .iter()
        .filter_map(|r| match r {
            Record::Page(p) => Some((p.release_id.as_str(), p.full_text_at?)),
            _ => None,
        })
        .collect();
    let mut seen_news_ids = HashSet::new();
    for record in records {
        let Record::Item(item) = record else {
            continue;
        };
        let found = mfn
            .get(&item.mfn_slug)
            .and_then(|items| find_mfn(items, item));
        if let Some(m) = found {
            seen_news_ids.insert(m.news_id.as_str());
        }
        let Some(previous_poll) = item.previous_poll.filter(|_| !item.baseline) else {
            continue;
        };
        if item.first_seen - previous_poll > MAX_POLL_GAP {
            results.after_gap.push(item.clone());
            continue;
        }
        let Some(m) = found else {
            results.not_in_mfn.push(item.clone());
            continue;
        };
        let Some(received_at) = received.get(&m.news_id) else {
            results.not_received.push(item.clone());
            continue;
        };
        if *received_at - m.publish_date > MAX_RECEIPT_DELAY {
            results.late_receipt.push(item.clone());
            continue;
        }
        results.matched.push(Matched {
            item: item.clone(),
            mfn: m.clone(),
            received_at: *received_at,
            full_text_at: full_text.get(item.release_id.as_str()).copied(),
        });
    }
    let windows = windows(records);
    for (slug, items) in mfn {
        for m in items.iter().filter(|m| m.is_cision()) {
            if seen_news_ids.contains(m.news_id.as_str()) {
                continue;
            }
            let feeds: Vec<&Feed> = windows
                .iter()
                .filter(|w| m.publish_date >= w.from && m.publish_date <= w.until - COVERAGE_MARGIN)
                .flat_map(|w| &w.feeds)
                .filter(|f| f.mfn_slug == *slug)
                .collect();
            if feeds.is_empty() {
                continue;
            }
            let polled = m
                .lang
                .as_ref()
                .is_none_or(|lang| feeds.iter().any(|f| f.lang == *lang));
            let list = if polled {
                &mut results.missed_by_source
            } else {
                &mut results.not_polled
            };
            list.push((slug.clone(), m.clone()));
        }
    }
    results.matched.sort_by_key(|m| m.item.pub_date);
    for list in [&mut results.missed_by_source, &mut results.not_polled] {
        list.sort_by_key(|(_, m)| m.publish_date);
    }
    results
}

/// p50, p90 (nearest rank) and maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Summary {
    p50: i64,
    p90: i64,
    max: i64,
}

fn summarise(mut values: Vec<i64>) -> Option<Summary> {
    values.sort_unstable();
    let rank = |p: usize| values.get((values.len() * p).div_ceil(100).checked_sub(1)?);
    Some(Summary {
        p50: *rank(50)?,
        p90: *rank(90)?,
        max: *values.last()?,
    })
}

/// The pass rule: `delta` p50 at most -5 s and p90 at most 0.
fn passes(delta: Summary) -> bool {
    delta.p50 <= PASS_P50_MS && delta.p90 <= PASS_P90_MS
}

/// The weekdays (in Stockholm) the releases were published on.
fn weekdays(matched: &[Matched]) -> BTreeSet<NaiveDate> {
    matched
        .iter()
        .map(|m| {
            m.item
                .pub_date
                .with_timezone(&chrono_tz::Europe::Stockholm)
                .date_naive()
        })
        .filter(|d| !matches!(d.weekday(), Weekday::Sat | Weekday::Sun))
        .collect()
}

fn seconds(ms: i64) -> String {
    format!("{:.1}", ms as f64 / 1000.0)
}

fn render(records: &[Record], results: &Results) -> String {
    let mut out = vec!["## Cision newsroom RSS against nordic-live".to_string()];
    let mut stats = Stats {
        source: RSS.into(),
        at: DateTime::<Utc>::MIN_UTC,
        polls: 0,
        failures: 0,
        gaps: 0,
        gap_total_ms: 0,
        gap_max_ms: 0,
    };
    let mut refusals = 0;
    for record in records {
        match record {
            Record::Run(run) => out.push(format!(
                "Run from {}: {} feeds, planned interval {} s, clock offset {} s.",
                run.started_at.format("%Y-%m-%d %H:%M:%SZ"),
                run.feeds.len(),
                seconds(run.interval_ms as i64),
                seconds(run.clock_offset_ms),
            )),
            Record::Stats(s) => {
                stats.polls += s.polls;
                stats.failures += s.failures;
                stats.gaps += s.gaps;
                stats.gap_total_ms += s.gap_total_ms;
                stats.gap_max_ms = stats.gap_max_ms.max(s.gap_max_ms);
            }
            Record::Refused(_) => refusals += 1,
            Record::Item(_) | Record::Page(_) => {}
        }
    }
    if let Some(mean) = stats.gap_total_ms.checked_div(stats.gaps) {
        out.push(format!(
            "Actual poll interval per feed: mean {} s, longest {} s. {} polls, {} failed, {refusals} refusals (429/403).",
            seconds(mean as i64),
            seconds(stats.gap_max_ms as i64),
            stats.polls,
            stats.failures,
        ));
    }

    let matched = &results.matched;
    out.push(String::new());
    out.push("| seconds | n | p50 | p90 | max |".into());
    out.push("|---|---|---|---|---|".into());
    let deltas: Vec<i64> = matched.iter().map(Matched::delta_ms).collect();
    let since_pub = |at: DateTime<Utc>, m: &Matched| (at - m.item.pub_date).num_milliseconds();
    let rows: [(&str, Vec<i64>); 4] = [
        ("`delta` = first_seen - nordic-live receive", deltas.clone()),
        (
            "first_seen - pubDate",
            matched
                .iter()
                .map(|m| since_pub(m.item.first_seen, m))
                .collect(),
        ),
        (
            "full text - pubDate",
            matched
                .iter()
                .filter_map(|m| Some(since_pub(m.full_text_at?, m)))
                .collect(),
        ),
        (
            "nordic-live receive - pubDate",
            matched
                .iter()
                .map(|m| since_pub(m.received_at, m))
                .collect(),
        ),
    ];
    for (name, values) in rows {
        let n = values.len();
        out.push(match summarise(values) {
            Some(s) => format!(
                "| {name} | {n} | {} | {} | {} |",
                seconds(s.p50),
                seconds(s.p90),
                seconds(s.max)
            ),
            None => format!("| {name} | 0 | - | - | - |"),
        });
    }

    out.push(String::new());
    let dates = weekdays(matched);
    let days = dates.len();
    let verdict = match summarise(deltas) {
        _ if matched.len() < MIN_RELEASES || days < MIN_TRADING_DAYS => format!(
            "**Not enough data**: {} releases on {days} weekdays, need {MIN_RELEASES} on {MIN_TRADING_DAYS}.",
            matched.len()
        ),
        Some(delta) if passes(delta) => "**Pass**: `delta` p50 <= -5 s and p90 <= 0.".into(),
        _ => "**Fail**: needs `delta` p50 <= -5 s and p90 <= 0.".into(),
    };
    out.push(verdict);
    let dates: Vec<String> = dates.iter().map(NaiveDate::to_string).collect();
    out.push(format!(
        "Weekdays with a release (exchange holidays are not taken out, check by hand): {}.",
        dates.join(", ")
    ));
    let regulatory = matched.iter().filter(|m| m.mfn.regulatory).count();
    let mut languages: BTreeMap<&str, usize> = BTreeMap::new();
    for m in matched {
        *languages.entry(&m.item.lang).or_default() += 1;
    }
    out.push(format!(
        "Regulatory: {regulatory} of {}. Languages: {languages:?}.",
        matched.len()
    ));

    out.push(String::new());
    out.push("| pubDate | company | lang | regulatory | first_seen - pubDate | full text - pubDate | nordic-live - pubDate | delta | title |".into());
    out.push("|---|---|---|---|---|---|---|---|---|".into());
    for m in matched {
        out.push(format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            m.item.pub_date.format("%Y-%m-%d %H:%M:%S"),
            m.item.ticker,
            m.item.lang,
            if m.mfn.regulatory { "yes" } else { "no" },
            seconds(since_pub(m.item.first_seen, m)),
            m.full_text_at
                .map_or("-".into(), |at| seconds(since_pub(at, m))),
            seconds(since_pub(m.received_at, m)),
            seconds(m.delta_ms()),
            m.item.title.replace('|', "/"),
        ));
    }

    let item_line = |i: &Item| {
        format!(
            "- {} {} {} c{} {}",
            i.pub_date.format("%Y-%m-%d %H:%M:%S"),
            i.ticker,
            i.lang,
            i.release_id,
            i.title
        )
    };
    let mfn_line = |(slug, m): &(String, MfnItem)| {
        format!(
            "- {} {slug} {} {} {}",
            m.publish_date.format("%Y-%m-%d %H:%M:%S"),
            m.lang.as_deref().unwrap_or("-"),
            m.news_id,
            m.title
        )
    };
    let sections: [(&str, Vec<String>); 6] = [
        (
            "In MFN, never in the RSS feed",
            results.missed_by_source.iter().map(mfn_line).collect(),
        ),
        (
            "In MFN, in a language whose feed was not polled",
            results.not_polled.iter().map(mfn_line).collect(),
        ),
        (
            "Received late by nordic-live (over 60 s, its own outage), left out",
            results.late_receipt.iter().map(item_line).collect(),
        ),
        (
            "In the RSS feed, not in MFN",
            results.not_in_mfn.iter().map(item_line).collect(),
        ),
        (
            "In MFN, but no nordic-live receive time in Loki",
            results.not_received.iter().map(item_line).collect(),
        ),
        (
            "First seen after a polling gap, left out",
            results.after_gap.iter().map(item_line).collect(),
        ),
    ];
    for (title, lines) in sections {
        out.push(String::new());
        out.push(format!("### {title}: {}", lines.len()));
        out.extend(lines);
    }
    out.join("\n")
}

/// An MFN news id and when nordic-live read it.
type Received = (String, DateTime<Utc>);

/// nordic-live's item log lines in a Loki `query_range` answer, and how many
/// lines it had.
fn parse_loki(body: &str) -> anyhow::Result<(Vec<Received>, usize)> {
    #[derive(Deserialize)]
    struct Answer {
        data: Data,
    }
    #[derive(Deserialize)]
    struct Data {
        result: Vec<Stream>,
    }
    #[derive(Deserialize)]
    struct Stream {
        values: Vec<(String, String)>,
    }
    #[derive(Deserialize)]
    struct Line {
        fields: Fields,
    }
    #[derive(Deserialize)]
    struct Fields {
        news_id: String,
        received_at: DateTime<Utc>,
    }
    let answer: Answer = serde_json::from_str(body).context("decoding Loki's answer")?;
    let lines: Vec<String> = answer
        .data
        .result
        .into_iter()
        .flat_map(|s| s.values)
        .map(|(_, line)| line)
        .collect();
    let received = lines
        .iter()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .map(|l| (l.fields.news_id, l.fields.received_at))
        .collect();
    Ok((received, lines.len()))
}

/// nordic-live's first receive time of every Cision item, read day by day.
async fn received_times(
    loki_url: &str,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> anyhow::Result<HashMap<String, DateTime<Utc>>> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;
    let url = format!("{}/loki/api/v1/query_range", loki_url.trim_end_matches('/'));
    let mut received: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut start = from;
    while start < until {
        let end = (start + ChronoDuration::days(1)).min(until);
        let nanos = |t: DateTime<Utc>| format!("{}000000", t.timestamp_millis());
        let body = http
            .get(&url)
            .query(&[
                (
                    "query",
                    r#"{namespace="chronicle",container="nordic-live"} |= "nordic-live item" |= "\"source\":\"cis\"""#,
                ),
                ("start", &nanos(start)),
                ("end", &nanos(end)),
                ("limit", &LOKI_LIMIT.to_string()),
            ])
            .send()
            .await?
            .error_for_status()
            .context("querying Loki")?
            .text()
            .await?;
        let (lines, count) = parse_loki(&body)?;
        if count >= LOKI_LIMIT {
            bail!("Loki cut the answer for {start} to {end} at {LOKI_LIMIT} lines");
        }
        for (news_id, at) in lines {
            received
                .entry(news_id)
                .and_modify(|known| *known = at.min(*known))
                .or_insert(at);
        }
        start = end;
    }
    Ok(received)
}

/// A company's MFN items published since `since`.
async fn mfn_items(
    client: &mut MfnClient,
    slug: &str,
    since: DateTime<Utc>,
) -> anyhow::Result<Vec<MfnItem>> {
    let base = client.base()?;
    let mut url = first_page_url(&base, slug)?;
    let mut all = Vec::new();
    for _ in 0..MFN_MAX_PAGES {
        let (items, next_url) = parse_mfn(&client.get_text(url).await?)?;
        let done = items.iter().any(|i| i.publish_date < since);
        all.extend(items);
        let Some(next) = next_url.filter(|_| !done) else {
            all.retain(|i| i.publish_date >= since);
            return Ok(all);
        };
        url = reqwest::Url::parse(&next).context("bad next_url")?;
        if url.origin() != base.origin() {
            bail!("next_url {url} is not on {base}");
        }
    }
    bail!("more than {MFN_MAX_PAGES} pages of {slug} since {since}")
}

async fn report(args: ReportArgs) -> anyhow::Result<()> {
    let records = read_records(&args.input)?;
    let windows = windows(&records);
    let (Some(from), Some(until)) = (
        windows.iter().map(|w| w.from).min(),
        windows.iter().map(|w| w.until).max(),
    ) else {
        bail!("{} holds no run", args.input.display());
    };
    let since = from - ChronoDuration::days(1);
    let slugs: BTreeSet<&str> = windows
        .iter()
        .flat_map(|w| &w.feeds)
        .map(|f| f.mfn_slug.as_str())
        .collect();
    let mut client = mfn_client(&args.mfn_base_url)?;
    let mut mfn = HashMap::new();
    for slug in slugs {
        mfn.insert(slug.to_string(), mfn_items(&mut client, slug, since).await?);
    }
    let to = (until + ChronoDuration::hours(1)).min(Utc::now());
    let received = received_times(&args.loki_url, since, to).await?;
    println!("{}", render(&records, &join(&records, &mfn, &received)));
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::Poll(args) => poll(args).await,
        Command::Report(args) => report(args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<rss version=\"2.0\" xmlns:media=\"http://search.yahoo.com/mrss/\"><channel>\
<title>Cision News</title><link>https://news.cision.com</link>\
<pubDate>Wed, 30 Dec 2026 21:30:53 GMT</pubDate>\
<image><title>Cision News</title><width>146</width></image>\
<item><title>Example wins an order &amp; more</title>\
<link>https://news.cision.com/example/r/example-wins-an-order,c1000002</link>\
<guid isPermaLink=\"false\">cision55</guid>\
<description><![CDATA[Example has <b>won</b> an order.]]></description>\
<pubDate>Wed, 02 Dec 2026 12:50:00 GMT</pubDate></item>\
<item><title>No id</title><link>https://news.cision.com/example</link>\
<pubDate>Wed, 02 Dec 2026 12:50:00 GMT</pubDate></item>\
<item><title>No date</title><link>https://news.cision.com/example/r/x,c1000001</link></item>\
</channel></rss>";

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn feed() -> Feed {
        Feed {
            ticker: "EX".into(),
            exchange_mic: "XSTO".into(),
            mfn_slug: "example".into(),
            newsroom: "example-ab".into(),
            lang: "en".into(),
        }
    }

    fn item(id: &str, first_seen: &str, previous_poll: Option<&str>) -> Item {
        Item {
            source: RSS.into(),
            ticker: "EX".into(),
            exchange_mic: "XSTO".into(),
            mfn_slug: "example".into(),
            lang: "en".into(),
            release_id: id.into(),
            title: "Wins an order".into(),
            url: format!("https://news.cision.com/example-ab/r/wins-an-order,c{id}"),
            pub_date: at("2027-01-04T08:00:00Z"),
            first_seen: at(first_seen),
            previous_poll: previous_poll.map(at),
            baseline: previous_poll.is_none(),
            excerpt_chars: 10,
        }
    }

    fn mfn_item(news_id: &str, release_id: Option<&str>, title: &str) -> MfnItem {
        MfnItem {
            news_id: news_id.into(),
            source: Some("cis".into()),
            lang: Some("en".into()),
            regulatory: true,
            title: title.into(),
            publish_date: at("2027-01-04T08:00:00Z"),
            release_ids: release_id.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn rss_items_are_parsed_and_unusable_ones_counted() {
        let (releases, dropped) = parse_rss(FEED).unwrap();
        assert_eq!(dropped, 2);
        assert_eq!(
            releases,
            vec![Release {
                id: "1000002".into(),
                title: "Example wins an order & more".into(),
                url: "https://news.cision.com/example/r/example-wins-an-order,c1000002".into(),
                excerpt: "Example has <b>won</b> an order.".into(),
                pub_date: at("2026-12-02T12:50:00Z"),
            }]
        );
    }

    #[test]
    fn a_feed_without_items_is_empty_and_a_web_page_is_an_error() {
        let empty = "<rss><channel><title>Cision News</title></channel></rss>";
        assert!(parse_rss(empty).unwrap().0.is_empty());
        assert!(parse_rss("<html><body>Not found</body></html>").is_err());
    }

    #[test]
    fn release_ids_come_from_links_and_attachments() {
        assert_eq!(
            link_release_id("https://news.cision.com/a/r/b,c--d,c42").as_deref(),
            Some("42")
        );
        assert_eq!(link_release_id("https://news.cision.com/a/r/b,cat"), None);
        for link in [
            "https://mb.cision.com/Main/14387/4432202/4402670.pdf",
            "https://mb.cision.com/Public/14387/4432202/9971_100x100ar.jpg",
        ] {
            assert_eq!(attachment_release_id(link).as_deref(), Some("4432202"));
        }
        for link in [
            "https://example.com/Main/14387/4432202/4402670.pdf",
            "https://mb.cision.com/Other/14387/4432202/a.pdf",
            "https://mb.cision.com/Main/14387",
            "not a url",
        ] {
            assert_eq!(attachment_release_id(link), None, "{link}");
        }
    }

    #[test]
    fn feed_and_page_urls_stay_on_the_news_host() {
        assert_eq!(
            feed_url("example-ab", "en").unwrap(),
            "https://news.cision.com/example-ab/rss/all"
        );
        assert_eq!(
            feed_url("example-ab", "sv").unwrap(),
            "https://news.cision.com/se/example-ab/rss/all"
        );
        assert_eq!(
            page_url("http://news.cision.com/a/r/b,c1").unwrap(),
            "https://news.cision.com/a/r/b,c1"
        );
        assert!(page_url("https://example.com/a,c1").is_err());
        assert!(page_url("https://news.cision.com:8443/a,c1").is_err());
    }

    #[test]
    fn the_article_text_leaves_out_the_rest_of_the_page() {
        let html = "<html><body><nav>Menu</nav><article><h1>Title</h1><p>Full text.</p>\
                    </article></body></html>";
        let text = article_text(html);
        assert!(text.contains("Full text.") && !text.contains("Menu"));
        assert_eq!(article_text("<html><body>x</body></html>"), "");
    }

    #[test]
    fn mfn_items_carry_every_cision_attachment_id() {
        let body = r#"{"next_url":"","items":[{"news_id":"n1","source":"cis",
            "properties":{"lang":"en","tags":[":regulatory"]},
            "content":{"title":"Example AB: Wins an order","publish_date":"2027-01-04T08:00:00Z",
            "attachments":[{"url":"https://mb.cision.com/Public/1/77/a.xlsx"},
                           {"url":"https://example.com/b.pdf"}]}}]}"#;
        let (items, next) = parse_mfn(body).unwrap();
        assert_eq!(next, None);
        assert_eq!(
            items,
            vec![mfn_item("n1", Some("77"), "Example AB: Wins an order")]
        );
    }

    #[test]
    fn matching_uses_the_release_id_then_title_and_time() {
        let i = item("77", "2027-01-04T08:00:02Z", None);
        let other = mfn_item("other", Some("78"), "Example AB: Wins an order");
        let by_id = mfn_item("by-id", Some("77"), "A different title");
        let by_title = mfn_item("by-title", None, "Example AB:  wins an order");
        let all = [other.clone(), by_title.clone(), by_id];
        assert_eq!(find_mfn(&all, &i).unwrap().news_id, "by-id");
        assert_eq!(
            find_mfn(&[other.clone(), by_title.clone()], &i)
                .unwrap()
                .news_id,
            "by-title"
        );
        assert!(find_mfn(&[other], &i).is_none());
        let mut later = by_title;
        later.publish_date += ChronoDuration::seconds(1);
        assert!(find_mfn(&[later], &i).is_none());
    }

    #[test]
    fn titles_match_only_after_an_issuer_prefix() {
        assert!(same_title("Wins an order", "Wins an order"));
        assert!(same_title("Example A/S: Wins an order", "Wins an order"));
        assert!(!same_title("Example never wins an order", "wins an order"));
        assert!(!same_title("Example: x", ""));
    }

    #[test]
    fn items_of_the_first_poll_are_baseline_and_never_repeated() {
        let releases = parse_rss(FEED).unwrap().0;
        let mut seen = HashSet::new();
        let now = at("2026-12-30T10:00:00Z");
        let first = new_items(&feed(), releases.clone(), &mut seen, now, None);
        assert_eq!(first.len(), 1);
        assert!(first[0].baseline);
        assert!(new_items(&feed(), releases, &mut seen, now, Some(now)).is_empty());
    }

    #[test]
    fn the_interval_stretches_with_the_number_of_feeds() {
        let five = Duration::from_secs(5);
        assert_eq!(poll_interval(five, 10, 7.0), five);
        assert_eq!(poll_interval(five, 65, 7.0), Duration::from_secs(10));
    }

    #[test]
    fn the_gate_spaces_requests_and_holds_them_back_after_a_refusal() {
        let now = Instant::now();
        let mut gate = Gate::new(2.0, now);
        assert_eq!(gate.reserve(now), Some(now));
        assert_eq!(gate.reserve(now), Some(now + Duration::from_millis(500)));
        let retry = Duration::from_secs(90);
        assert_eq!(gate.refused(Some(retry), now), Refusal::Pause(retry));
        assert_eq!(gate.refused(None, now), Refusal::AlreadyPaused);
        assert!(!gate.open(now) && gate.open(now + retry));
        assert_eq!(gate.reserve(now), Some(now + retry));
    }

    #[test]
    fn a_rate_limit_that_lets_requests_through_between_refusals_stops_the_source() {
        let mut now = Instant::now();
        let mut gate = Gate::new(5.0, now);
        for n in 0..MAX_REFUSALS - 1 {
            let pause = REFUSAL_PAUSE * 2u32.pow(n);
            let short_retry_after = Some(Duration::from_secs(1));
            assert_eq!(gate.refused(short_retry_after, now), Refusal::Pause(pause));
            now += pause;
            for _ in 0..45 {
                now = gate.reserve(now).unwrap();
                assert!(gate.open(now));
            }
        }
        assert_eq!(gate.refused(None, now), Refusal::Stop);
        assert_eq!(gate.reserve(now), None);
    }

    #[test]
    fn a_long_time_without_a_refusal_starts_the_backoff_again() {
        let now = Instant::now();
        let mut gate = Gate::new(5.0, now);
        assert_eq!(gate.refused(None, now), Refusal::Pause(REFUSAL_PAUSE));
        let later = now + REFUSAL_PAUSE + REFUSAL_MEMORY;
        assert_eq!(gate.refused(None, later), Refusal::Pause(REFUSAL_PAUSE));
    }

    #[test]
    fn join_separates_matches_misses_and_gaps() {
        let run = Record::Run(Run {
            source: RSS.into(),
            started_at: at("2027-01-04T07:00:00Z"),
            interval_ms: 5000,
            clock_offset_ms: 0,
            feeds: vec![feed()],
        });
        let before = Some("2027-01-04T07:59:58Z");
        let records = vec![
            run,
            Record::Item(item("1", "2027-01-04T07:00:01Z", None)),
            Record::Item(item("2", "2027-01-04T08:00:03Z", before)),
            Record::Item(item("3", "2027-01-04T08:00:03Z", before)),
            Record::Item(item("4", "2027-01-04T08:00:03Z", before)),
            Record::Item(item("5", "2027-01-04T09:00:00Z", before)),
            Record::Item(item("7", "2027-01-04T08:00:03Z", before)),
            Record::Page(Page {
                source: RSS.into(),
                release_id: "2".into(),
                full_text_at: Some(at("2027-01-04T08:00:04Z")),
                chars: 100,
                attempts: 1,
            }),
        ];
        let mut finnish = mfn_item("n8", Some("8"), "h");
        finnish.lang = Some("fi".into());
        let mfn = HashMap::from([(
            "example".to_string(),
            vec![
                mfn_item("n1", Some("1"), "a"),
                mfn_item("n2", Some("2"), "b"),
                mfn_item("n3", Some("3"), "c"),
                mfn_item("n6", Some("6"), "f"),
                mfn_item("n7", Some("7"), "g"),
                finnish,
            ],
        )]);
        let received = HashMap::from([
            ("n2".to_string(), at("2027-01-04T08:00:11Z")),
            ("n7".to_string(), at("2027-01-04T08:05:00Z")),
        ]);
        let results = join(&records, &mfn, &received);
        assert_eq!(results.matched.len(), 1);
        assert_eq!(results.matched[0].delta_ms(), -8000);
        assert!(results.matched[0].full_text_at.is_some());
        assert_eq!(results.not_received[0].release_id, "3");
        assert_eq!(results.not_in_mfn[0].release_id, "4");
        assert_eq!(results.after_gap[0].release_id, "5");
        let missed: Vec<&str> = results
            .missed_by_source
            .iter()
            .map(|(_, m)| m.news_id.as_str())
            .collect();
        assert_eq!(missed, ["n6"]);
        assert_eq!(results.not_polled.len(), 1);
        assert_eq!(results.not_polled[0].1.news_id, "n8");
        assert_eq!(results.late_receipt.len(), 1);
        assert_eq!(results.late_receipt[0].release_id, "7");
        let text = render(&records, &results);
        assert!(text.contains("| 1 | -8.0 | -8.0 | -8.0 |"), "{text}");
        assert!(text.contains("Not enough data"));
        assert!(text.contains("check by hand): 2027-01-04."), "{text}");
    }

    #[test]
    fn percentiles_use_the_nearest_rank_and_decide_the_pass() {
        assert_eq!(summarise(vec![]), None);
        let s = summarise((1..=20).rev().collect()).unwrap();
        assert_eq!((s.p50, s.p90, s.max), (10, 18, 20));
        let delta = |p50, p90| Summary { p50, p90, max: 1 };
        assert!(passes(delta(-5_000, 0)));
        assert!(!passes(delta(-4_999, 0)));
        assert!(!passes(delta(-5_000, 1)));
    }

    #[test]
    fn records_survive_a_cut_off_line() {
        let dir = std::env::temp_dir().join(format!("cision-probe-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("out.jsonl");
        let record = Record::Item(item("1", "2027-01-04T08:00:03Z", None));
        std::fs::write(&path, "{\"record\":\"item\",\"sou").unwrap();
        Output::open(&path).unwrap().write(&record).unwrap();
        let records = read_records(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(records, vec![record]);
    }

    #[test]
    fn loki_lines_give_the_receive_time() {
        let line = r#"{"fields":{"news_id":"n1","received_at":"2027-01-04T08:00:11.5+00:00"}}"#;
        let body = serde_json::json!({
            "data": {"result": [{"values": [["1", line], ["2", "not json"]]}]}
        });
        let (received, lines) = parse_loki(&body.to_string()).unwrap();
        assert_eq!(lines, 2);
        assert_eq!(
            received,
            vec![("n1".to_string(), at("2027-01-04T08:00:11.5Z"))]
        );
    }
}
