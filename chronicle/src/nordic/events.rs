//! Nordic reports as `SpecialEvent`s on `special.events` (NEX-171).
//!
//! chronicle only fetches, classifies and publishes; signal stores the events
//! in `special_events` and applies the matching rules. Every message for a
//! company is keyed `"{ticker}:{exchange_mic}"` ([`company_key`]), so one
//! company's events stay in order on one partition.

use super::calendar::CalendarEntry;
use super::calendar_release::ReleaseCalendar;
use super::classify::Classification;
use super::db::Company;
use super::feed::NewsItem;
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use model::generated::{ReportCalendar, ScheduledReport, SpecialEvent};
use model::nordic::MFN_TIMEZONE;
use prost::Message;
use rdkafka::message::{Headers, OwnedHeaders};
use rdkafka::producer::{FutureProducer, FutureRecord};
use rdkafka::ClientConfig;
use std::time::Duration;
use tracing::{warn, Span};

/// Default topic signal consumes special events from.
pub const SPECIAL_EVENTS_TOPIC: &str = "special.events";

/// `source` of every event published here.
pub const SOURCE_MFN: &str = "mfn";

/// The Kafka key of every message about `company`.
pub fn company_key(company: &Company) -> String {
    format!("{}:{}", company.ticker, company.exchange_mic)
}

/// Where events go: Kafka in production ([`KafkaSink`]), a vector in tests.
#[async_trait]
pub trait EventSink {
    /// Delivers one event; returns once the broker acknowledged it.
    async fn send(&self, key: &str, event: &SpecialEvent) -> anyhow::Result<()>;

    /// The topic events go to, for the `messaging.destination.name` attribute and
    /// the `send <topic>` span name.
    fn destination(&self) -> &str {
        SPECIAL_EVENTS_TOPIC
    }
}

/// The trace context of the current span as message headers: `traceparent`, and
/// `tracestate` when it is not empty. Empty outside a span with an OpenTelemetry
/// context, so a send without a span carries no trace headers.
pub fn trace_headers() -> OwnedHeaders {
    telemetry::kafka::inject_current(OwnedHeaders::new())
}

/// Publishes `event` about `company`, keyed by [`company_key`].
pub async fn publish(
    sink: &dyn EventSink,
    company: &Company,
    event: &SpecialEvent,
) -> anyhow::Result<()> {
    sink.send(&company_key(company), event).await
}

/// Publishes to a Kafka topic.
pub struct KafkaSink {
    producer: FutureProducer,
    topic: String,
}

impl KafkaSink {
    /// Like [`KafkaSink::new`], tuned for latency and safety: `linger.ms` 5,
    /// `acks=all`, idempotent producer. Used by `nordic-live`.
    pub fn low_latency(brokers: &str, topic: impl Into<String>) -> anyhow::Result<Self> {
        let producer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("message.timeout.ms", "10000")
            .set("linger.ms", "5")
            .set("acks", "all")
            .set("enable.idempotence", "true")
            .create()?;
        Ok(Self {
            producer,
            topic: topic.into(),
        })
    }

    /// Connects a producer for `topic` on `brokers`.
    pub fn new(brokers: &str, topic: impl Into<String>) -> anyhow::Result<Self> {
        let producer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("message.timeout.ms", "10000")
            .create()?;
        Ok(Self {
            producer,
            topic: topic.into(),
        })
    }
}

#[async_trait]
impl EventSink for KafkaSink {
    async fn send(&self, key: &str, event: &SpecialEvent) -> anyhow::Result<()> {
        let payload = event.encode_to_vec();
        let headers = trace_headers();
        let mut record = FutureRecord::to(&self.topic).key(key).payload(&payload);
        if headers.count() > 0 {
            record = record.headers(headers);
        }
        let delivery = self
            .producer
            .send(record, Duration::from_secs(10))
            .await
            .map_err(|(e, _)| anyhow::anyhow!("publishing {} for {key}: {e}", event.event_type))?;
        let span = Span::current();
        span.record("messaging.kafka.partition", i64::from(delivery.partition));
        span.record("messaging.kafka.offset", delivery.offset);
        Ok(())
    }

    fn destination(&self) -> &str {
        &self.topic
    }
}

/// The event for an MFN item, or `None` for items signal doesn't store:
/// periodic reports become `quarterly_report` / `annual_report`, corrections
/// `report_correction`; everything else (business news, calendar notices,
/// report documents) is not published.
pub fn release_event(
    company: &Company,
    item: &NewsItem,
    c: &Classification,
) -> Option<SpecialEvent> {
    let (event_type, report_kind) = if c.is_correction {
        ("report_correction", None)
    } else if c.calendar_update {
        return None;
    } else {
        let kind = c.report_kind?;
        let event_type = match kind.as_str() {
            "annual" => "annual_report",
            _ => "quarterly_report",
        };
        (event_type, Some(kind.as_str()))
    };
    Some(SpecialEvent {
        ticker: company.ticker.clone(),
        exchange_mic: company.exchange_mic.clone(),
        event_type: event_type.into(),
        occurred_at_unix_secs: item.published_at.timestamp(),
        description: item.title.clone(),
        source: SOURCE_MFN.into(),
        source_id: item.news_id.to_string(),
        url: item.url.clone().unwrap_or_default(),
        lang: item.lang.clone().unwrap_or_default(),
        tags: item.tags.clone(),
        report_kind: report_kind.unwrap_or_default().into(),
        fiscal_period: c.fiscal_period.clone().unwrap_or_default(),
        is_correction: c.is_correction,
        company_name: company.name.clone().unwrap_or_default(),
        calendar: None,
        text: report_text(company, item),
    })
}

/// `"<title>\n\n<content.text>"` for a report, the text trimmed and cut to
/// [`MAX_RELEASE_TEXT_BYTES`] (a cut is logged at `warn`); `""` when MFN has no
/// text.
fn report_text(company: &Company, item: &NewsItem) -> String {
    let full = item.text.as_deref().unwrap_or_default().trim();
    if full.is_empty() {
        return String::new();
    }
    let body = bounded_text(full, MAX_RELEASE_TEXT_BYTES);
    if body.len() < full.len() {
        warn!(ticker = %company.ticker, news_id = %item.news_id, original_len = full.len(),
              "report text truncated");
    }
    format!("{}\n\n{}", item.title, body)
}

fn scheduled(e: &CalendarEntry) -> ScheduledReport {
    ScheduledReport {
        expected_date: e.date.format("%Y-%m-%d").to_string(),
        expected_time: e
            .time
            .map(|t| t.format("%H:%M").to_string())
            .unwrap_or_default(),
        calendar_label: e.label.clone(),
        report_kind: e.kind.as_str().into(),
        fiscal_period: e.fiscal_period.clone().unwrap_or_default(),
    }
}

/// A `report_calendar` snapshot of `entries` (possibly empty) for `company`.
pub fn calendar_event(
    company: &Company,
    fetched_at: DateTime<Utc>,
    entries: &[CalendarEntry],
) -> SpecialEvent {
    SpecialEvent {
        ticker: company.ticker.clone(),
        exchange_mic: company.exchange_mic.clone(),
        event_type: "report_calendar".into(),
        occurred_at_unix_secs: fetched_at.timestamp(),
        source: SOURCE_MFN.into(),
        company_name: company.name.clone().unwrap_or_default(),
        calendar: Some(ReportCalendar {
            fetched_at_unix_secs: fetched_at.timestamp(),
            entries: entries.iter().map(scheduled).collect(),
        }),
        ..Default::default()
    }
}

/// An issuer-local `time` on `date` as Stockholm time (`MFN_TIMEZONE`), the zone
/// of every `ScheduledReport`. `None` when the exchange or its zone is unknown
/// or the local time does not exist on that date.
pub fn to_mfn_time(exchange_mic: &str, date: NaiveDate, time: NaiveTime) -> Option<NaiveTime> {
    let issuer: Tz = model::exchange::timezone(exchange_mic)?.parse().ok()?;
    let mfn: Tz = MFN_TIMEZONE.parse().ok()?;
    let local = issuer
        .from_local_datetime(&date.and_time(time))
        .earliest()?;
    Some(local.with_timezone(&mfn).time())
}

/// One `report_calendar_release` event for a calendar release `item` of
/// `company`: its report lines, with times converted to Stockholm time. Sent
/// even when `release` has no entries. `occurred_at` and the calendar's
/// `fetched_at` are the publish instant. Signal stores it as a source and
/// decides against the MFN page; nothing is merged here.
pub fn calendar_release_event(
    company: &Company,
    item: &NewsItem,
    release: &ReleaseCalendar,
) -> SpecialEvent {
    let entries: Vec<CalendarEntry> = release
        .entries
        .iter()
        .map(|e| CalendarEntry {
            time: e
                .time
                .and_then(|t| to_mfn_time(&company.exchange_mic, e.date, t)),
            ..e.clone()
        })
        .collect();
    SpecialEvent {
        ticker: company.ticker.clone(),
        exchange_mic: company.exchange_mic.clone(),
        event_type: "report_calendar_release".into(),
        occurred_at_unix_secs: release.published_at.timestamp(),
        description: item.title.clone(),
        source: SOURCE_MFN.into(),
        source_id: release.news_id.to_string(),
        url: item.url.clone().unwrap_or_default(),
        lang: release.lang.clone().unwrap_or_default(),
        tags: item.tags.clone(),
        company_name: company.name.clone().unwrap_or_default(),
        calendar: Some(ReportCalendar {
            fetched_at_unix_secs: release.published_at.timestamp(),
            entries: entries.iter().map(scheduled).collect(),
        }),
        ..Default::default()
    }
}

/// Largest MFN `content.text` carried in a `SpecialEvent.text`, in bytes
/// (256 KiB), for reports and announcements alike, so one message stays well
/// under Kafka's default 1 MiB limit.
pub const MAX_RELEASE_TEXT_BYTES: usize = 262_144;

/// `text` trimmed and cut to at most `max` bytes on a char boundary.
fn bounded_text(text: &str, max: usize) -> &str {
    let text = text.trim();
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One `company_announcement` event for `item` of `company`: one event per
/// language version, `text` trimmed and cut to [`MAX_RELEASE_TEXT_BYTES`]
/// (a cut is logged at `warn`). Shared by the poll and `nordic-live`; signal
/// dedupes by `(source, source_id)`.
pub fn announcement_event(company: &Company, item: &NewsItem) -> SpecialEvent {
    let full = item.text.as_deref().unwrap_or_default().trim();
    let text = bounded_text(full, MAX_RELEASE_TEXT_BYTES);
    if text.len() < full.len() {
        warn!(ticker = %company.ticker, news_id = %item.news_id, original_len = full.len(),
              "announcement text truncated");
    }
    SpecialEvent {
        ticker: company.ticker.clone(),
        exchange_mic: company.exchange_mic.clone(),
        event_type: "company_announcement".into(),
        occurred_at_unix_secs: item.published_at.timestamp(),
        description: item.title.clone(),
        source: SOURCE_MFN.into(),
        source_id: item.news_id.to_string(),
        url: item.url.clone().unwrap_or_default(),
        lang: item.lang.clone().unwrap_or_default(),
        tags: item.tags.clone(),
        company_name: company.name.clone().unwrap_or_default(),
        text: text.to_string(),
        ..Default::default()
    }
}

/// Hash of a calendar's entries for change detection: FNV-1a 64 over a sorted,
/// field-separated serialisation, so it is stable across runs, entry order and
/// Rust versions. `fetched_at` is not part of it.
pub fn calendar_hash(entries: &[CalendarEntry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(scheduled)
        .map(|s| {
            [
                s.expected_date,
                s.expected_time,
                s.calendar_label,
                s.report_kind,
                s.fiscal_period,
            ]
            .join("\u{1f}")
        })
        .collect();
    lines.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in lines.join("\u{1e}").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nordic::classify::ReportKind;
    use chrono::{NaiveDate, NaiveTime, TimeZone};
    use uuid::Uuid;

    fn company() -> Company {
        Company {
            ticker: "GOMX".into(),
            exchange_mic: "FNSE".into(),
            mfn_slug: Some("gomspace-group".into()),
            name: Some("GomSpace Group AB (GOMX)".into()),
            isin: None,
        }
    }

    fn item() -> NewsItem {
        NewsItem {
            news_id: Uuid::from_u128(7),
            url: Some("https://mfn.se/x".into()),
            lang: Some("en".into()),
            tags: vec!["sub:report:interim".into()],
            title: "GomSpace: Interim report Q3".into(),
            published_at: Utc.with_ymd_and_hms(2026, 11, 12, 6, 30, 0).unwrap(),
            author_slug: "gomspace-group".into(),
            author_name: None,
            author_slugs: vec![],
            author_tickers: vec!["FNSE:GOMX".into()],
            author_isins: vec!["SE0008348304".into()],
            source: None,
            attachment_urls: vec![],
            text: None,
        }
    }

    fn class(kind: Option<ReportKind>, correction: bool, calendar: bool) -> Classification {
        Classification {
            report_kind: kind,
            is_correction: correction,
            calendar_update: calendar,
            fiscal_period: kind.map(|_| "2026-Q3".into()),
            conflict: None,
        }
    }

    fn entry(date: (i32, u32, u32), time: Option<(u32, u32)>, label: &str) -> CalendarEntry {
        CalendarEntry {
            date: NaiveDate::from_ymd_opt(date.0, date.1, date.2).unwrap(),
            time: time.map(|(h, m)| NaiveTime::from_hms_opt(h, m, 0).unwrap()),
            label: label.into(),
            kind: ReportKind::Interim,
            fiscal_period: None,
        }
    }

    #[test]
    fn announcement_event_maps_every_field() {
        let mut i = item();
        i.text = Some("  Body text \n".into());
        i.tags = vec![":regulatory".into()];
        i.url = Some("https://mfn.se/x".into());
        let e = announcement_event(&company(), &i);
        assert_eq!(e.ticker, company().ticker);
        assert_eq!(e.exchange_mic, company().exchange_mic);
        assert_eq!(e.company_name, company().name.unwrap_or_default());
        assert_eq!(e.event_type, "company_announcement");
        assert_eq!(e.occurred_at_unix_secs, i.published_at.timestamp());
        assert_eq!(e.description, i.title);
        assert_eq!(e.source, "mfn");
        assert_eq!(e.source_id, i.news_id.to_string());
        assert_eq!(e.url, "https://mfn.se/x");
        assert_eq!(e.lang, i.lang.clone().unwrap_or_default());
        assert_eq!(e.tags, vec![":regulatory".to_string()]);
        assert_eq!(e.report_kind, "");
        assert_eq!(e.text, "Body text");
        assert!(e.calendar.is_none());
    }

    #[test]
    fn announcement_without_text_has_an_empty_text() {
        let mut i = item();
        i.text = None;
        assert_eq!(announcement_event(&company(), &i).text, "");
        i.text = Some("   ".into());
        assert_eq!(announcement_event(&company(), &i).text, "");
    }

    #[test]
    fn long_announcement_text_is_cut_on_a_char_boundary() {
        let mut i = item();
        let mut s = "a".repeat(MAX_RELEASE_TEXT_BYTES - 1);
        s.push_str("øøø");
        i.text = Some(s);
        let e = announcement_event(&company(), &i);
        assert_eq!(e.text.len(), MAX_RELEASE_TEXT_BYTES - 1);
        assert!(e.text.chars().all(|c| c == 'a'));
        let mut s = "a".repeat(MAX_RELEASE_TEXT_BYTES - 2);
        s.push_str("øøø");
        i.text = Some(s);
        let e = announcement_event(&company(), &i);
        assert_eq!(e.text.len(), MAX_RELEASE_TEXT_BYTES);
        assert!(e.text.ends_with('ø'));
    }

    fn interim() -> Classification {
        class(Some(ReportKind::Interim), false, false)
    }

    #[test]
    fn report_text_is_title_blank_line_and_content() {
        let mut i = item();
        i.text = Some("  Revenue grew.\n".into());
        let e = release_event(&company(), &i, &interim()).unwrap();
        assert_eq!(e.text, "GomSpace: Interim report Q3\n\nRevenue grew.");
        let fix = release_event(&company(), &i, &class(None, true, false)).unwrap();
        assert_eq!(fix.text, e.text);
    }

    #[test]
    fn report_without_text_has_an_empty_text() {
        let mut i = item();
        assert_eq!(release_event(&company(), &i, &interim()).unwrap().text, "");
        i.text = Some("  \n".into());
        assert_eq!(release_event(&company(), &i, &interim()).unwrap().text, "");
    }

    #[test]
    fn long_report_text_is_cut_on_a_char_boundary() {
        let mut i = item();
        let mut s = "a".repeat(MAX_RELEASE_TEXT_BYTES - 1);
        s.push('ø');
        i.text = Some(s);
        let e = release_event(&company(), &i, &interim()).unwrap();
        let prefix = format!("{}\n\n", i.title);
        assert_eq!(e.text.len(), prefix.len() + MAX_RELEASE_TEXT_BYTES - 1);
        assert!(e.text.ends_with('a'));
    }

    #[test]
    fn the_same_item_gives_the_same_event_on_every_path() {
        let mut i = item();
        i.text = Some("Body".into());
        let a = release_event(&company(), &i, &interim()).unwrap();
        let b = release_event(&company(), &i.clone(), &interim()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn only_reports_and_corrections_are_published() {
        let c = company();
        let e =
            release_event(&c, &item(), &class(Some(ReportKind::Interim), false, false)).unwrap();
        assert_eq!(
            (
                e.event_type.as_str(),
                e.report_kind.as_str(),
                e.source.as_str()
            ),
            ("quarterly_report", "interim", "mfn")
        );
        assert_eq!(e.source_id, Uuid::from_u128(7).to_string());
        assert_eq!(e.description, "GomSpace: Interim report Q3");
        assert_eq!(e.fiscal_period, "2026-Q3");
        assert_eq!(e.company_name, "GomSpace Group AB (GOMX)");

        let annual = release_event(&c, &item(), &class(Some(ReportKind::Annual), false, false));
        assert_eq!(annual.unwrap().event_type, "annual_report");
        let fix = release_event(&c, &item(), &class(None, true, false)).unwrap();
        assert_eq!(
            (fix.event_type.as_str(), fix.is_correction),
            ("report_correction", true)
        );
        assert!(release_event(&c, &item(), &class(None, false, false)).is_none());
        assert!(release_event(&c, &item(), &class(None, false, true)).is_none());
    }

    fn release_of(entries: Vec<CalendarEntry>) -> ReleaseCalendar {
        ReleaseCalendar {
            news_id: Uuid::nil(),
            published_at: Utc.with_ymd_and_hms(2025, 12, 23, 9, 38, 59).unwrap(),
            lang: Some("en".into()),
            entries,
        }
    }

    fn entry_at(date: &str, time: Option<(u32, u32)>) -> CalendarEntry {
        CalendarEntry {
            date: date.parse().unwrap(),
            time: time.and_then(|(h, m)| NaiveTime::from_hms_opt(h, m, 0)),
            label: "Quarterly update".into(),
            kind: ReportKind::Interim,
            fiscal_period: Some("2026-Q3".into()),
        }
    }

    #[test]
    fn release_event_carries_the_source_fields_and_converts_times() {
        let mut fi = company();
        fi.exchange_mic = "XHEL".into();
        let release = release_of(vec![
            entry_at("2026-11-24", Some((8, 0))),
            entry_at("2026-08-26", None),
        ]);
        let e = calendar_release_event(&fi, &item(), &release);
        assert_eq!(e.event_type, "report_calendar_release");
        assert_eq!(e.source, "mfn");
        assert_eq!(e.source_id, Uuid::nil().to_string());
        assert_eq!(e.lang, "en");
        assert_eq!(e.occurred_at_unix_secs, release.published_at.timestamp());
        let cal = e.calendar.unwrap();
        assert_eq!(cal.fetched_at_unix_secs, release.published_at.timestamp());
        assert_eq!(cal.entries[0].expected_time, "07:00");
        assert_eq!(cal.entries[0].fiscal_period, "2026-Q3");
        assert_eq!(cal.entries[1].expected_time, "");
    }

    #[test]
    fn danish_times_are_unchanged_and_unknown_exchanges_drop_the_time() {
        let release = release_of(vec![entry_at("2026-11-24", Some((8, 0)))]);
        let mut dk = company();
        dk.exchange_mic = "XCSE".into();
        let e = calendar_release_event(&dk, &item(), &release);
        assert_eq!(e.calendar.unwrap().entries[0].expected_time, "08:00");
        let mut other = company();
        other.exchange_mic = "XNAS".into();
        let e = calendar_release_event(&other, &item(), &release);
        assert_eq!(e.calendar.unwrap().entries[0].expected_time, "");
    }

    #[test]
    fn a_release_without_entries_is_still_an_event() {
        let e = calendar_release_event(&company(), &item(), &release_of(vec![]));
        assert!(e.calendar.unwrap().entries.is_empty());
    }

    #[test]
    fn calendar_hash_ignores_order_and_fetch_time_but_not_content() {
        let a = entry((2026, 11, 12), Some((7, 30)), "Kvartalsrapport 2026-Q3");
        let b = entry((2027, 2, 18), None, "Bokslutskommuniké 2026");
        let h = calendar_hash(&[a.clone(), b.clone()]);
        assert_eq!(h, calendar_hash(&[b.clone(), a.clone()]));
        let moved = entry((2026, 11, 14), Some((7, 30)), "Kvartalsrapport 2026-Q3");
        assert_ne!(h, calendar_hash(&[moved, b]));
        assert_ne!(calendar_hash(&[]), h);
        // Pinned: a changed algorithm would re-publish every calendar once.
        assert_eq!(calendar_hash(&[]), "cbf29ce484222325");
    }

    #[test]
    fn every_message_for_a_company_has_the_same_key() {
        let c = company();
        let fetched = Utc.with_ymd_and_hms(2026, 10, 24, 4, 30, 0).unwrap();
        let events = [
            release_event(&c, &item(), &class(Some(ReportKind::Interim), false, false)).unwrap(),
            release_event(&c, &item(), &class(None, true, false)).unwrap(),
            calendar_event(
                &c,
                fetched,
                &[entry((2026, 11, 12), None, "Kvartalsrapport")],
            ),
        ];
        for e in &events {
            assert_eq!(format!("{}:{}", e.ticker, e.exchange_mic), company_key(&c));
        }
        assert_eq!(company_key(&c), "GOMX:FNSE");
    }
}
