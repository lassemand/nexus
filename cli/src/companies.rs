//! `nexus companies list`: the registrations on `company.tickers`, replayed by
//! the code chronicle uses ([`model::registry::topic`]).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use model::asset::mic;
use model::generated::TickerRegistration;
use model::registry::topic::{replay_stamped, Listing, Registrations};
use prost::Message;
use rdkafka::config::RDKafkaLogLevel;
use rdkafka::consumer::{BaseConsumer, Consumer};
use rdkafka::{ClientConfig, Message as _, Offset, TopicPartitionList};
use serde::Serialize;

/// One message read from the topic, or the offset of one that cannot be decoded.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Read {
    /// A decoded registration with its Kafka timestamp in milliseconds, if it has one.
    Message(Option<i64>, TickerRegistration),
    /// The offset of a message that is not a `TickerRegistration`.
    Undecodable(i64),
}

/// A withdrawn listing and the time of the message that withdrew it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Withdrawn {
    /// Uppercase ticker.
    pub ticker: String,
    /// ISO 10383 MIC.
    pub exchange_mic: String,
    /// Kafka timestamp of the unregistering message, RFC 3339.
    pub withdrawn_at: Option<String>,
}

/// One active listing as shown and as printed with `--json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    /// Uppercase ticker.
    pub ticker: String,
    /// ISO 10383 MIC.
    pub exchange_mic: String,
    /// Trading currency.
    pub currency: String,
    /// Display name.
    pub name: Option<String>,
    /// MFN company slug.
    pub mfn_slug: Option<String>,
    /// ISIN.
    pub isin: Option<String>,
    /// Issuer name in FI's insider register.
    pub fi_issuer: Option<String>,
    /// Widget id of the company's Inderes newsroom.
    pub inderes_widget_id: Option<String>,
}

/// What `companies list` shows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Active listings, sorted by MIC then ticker.
    pub active: Vec<Row>,
    /// Withdrawn listings, sorted the same way.
    pub withdrawn: Vec<Withdrawn>,
    /// Warnings for stderr.
    pub warnings: Vec<String>,
}

fn row(l: &Listing) -> Row {
    Row {
        ticker: l.ticker.clone(),
        exchange_mic: l.exchange_mic.clone(),
        currency: l.currency.clone(),
        name: l.mappings.name.clone(),
        mfn_slug: l.mappings.mfn_slug.clone(),
        isin: l.mappings.isin.clone(),
        fi_issuer: l.mappings.fi_issuer.clone(),
        inderes_widget_id: l.mappings.inderes_widget_id.clone(),
    }
}

fn stamp(ms: Option<i64>) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms?).map(|t| t.to_rfc3339())
}

/// Replays `messages` and builds the report, filtered to `only_mic` when given.
pub fn build(messages: impl IntoIterator<Item = Read>, only_mic: Option<&str>) -> Report {
    let mut warnings = Vec::new();
    let mut decoded = Vec::new();
    for m in messages {
        match m {
            Read::Message(ts, r) => decoded.push((ts, r)),
            Read::Undecodable(offset) => {
                warnings.push(format!("message at offset {offset} cannot be decoded"))
            }
        }
    }
    let (Registrations { active, withdrawn }, stamps) = replay_stamped(decoded);

    for l in active
        .iter()
        .filter(|l| mic::NORDIC.contains(&l.exchange_mic.as_str()))
    {
        if l.mappings.mfn_slug.is_none() {
            warnings.push(format!(
                "{}:{} is a Nordic listing without an MFN slug",
                l.ticker, l.exchange_mic
            ));
        }
    }
    for (what, pick) in [
        (
            "MFN slug",
            (|l: &Listing| l.mappings.mfn_slug.clone()) as fn(&Listing) -> Option<String>,
        ),
        ("ISIN", |l: &Listing| l.mappings.isin.clone()),
    ] {
        let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for l in &active {
            if let Some(v) = pick(l) {
                seen.entry(v)
                    .or_default()
                    .push(format!("{}:{}", l.ticker, l.exchange_mic));
            }
        }
        for (v, who) in seen.into_iter().filter(|(_, w)| w.len() > 1) {
            warnings.push(format!(
                "{what} {v} is on several listings: {}",
                who.join(", ")
            ));
        }
    }

    let mut rows: Vec<Row> = active
        .iter()
        .filter(|l| only_mic.is_none_or(|m| l.exchange_mic == m))
        .map(row)
        .collect();
    rows.sort_by(|a, b| (&a.exchange_mic, &a.ticker).cmp(&(&b.exchange_mic, &b.ticker)));
    let mut gone: Vec<Withdrawn> = withdrawn
        .into_iter()
        .filter(|(_, m)| only_mic.is_none_or(|o| m == o))
        .map(|(ticker, exchange_mic)| {
            let at = stamps
                .iter()
                .find(|(k, _)| *k == (ticker.clone(), exchange_mic.clone()))
                .and_then(|(_, ts)| stamp(*ts));
            Withdrawn {
                ticker,
                exchange_mic,
                withdrawn_at: at,
            }
        })
        .collect();
    gone.sort_by(|a, b| (&a.exchange_mic, &a.ticker).cmp(&(&b.exchange_mic, &b.ticker)));
    Report {
        active: rows,
        withdrawn: gone,
        warnings,
    }
}

fn dash(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("-")
}

/// Renders the table, the count line and, with `withdrawn`, the withdrawn section.
pub fn render_table(report: &Report, withdrawn: bool) -> String {
    let head = [
        "TICKER",
        "MIC",
        "CURRENCY",
        "NAME",
        "MFN SLUG",
        "ISIN",
        "FI ISSUER",
    ];
    let mut table: Vec<[String; 7]> = vec![head.map(String::from)];
    for r in &report.active {
        table.push([
            r.ticker.clone(),
            r.exchange_mic.clone(),
            r.currency.clone(),
            dash(&r.name).into(),
            dash(&r.mfn_slug).into(),
            dash(&r.isin).into(),
            dash(&r.fi_issuer).into(),
        ]);
    }
    let widths: Vec<usize> = (0..7)
        .map(|c| {
            table
                .iter()
                .map(|r| r[c].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for r in &table {
        let line: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    let n = report.active.len();
    out.push_str(&format!(
        "{n} {}\n",
        if n == 1 { "company" } else { "companies" }
    ));
    if withdrawn {
        out.push_str("\nWithdrawn\n");
        for w in &report.withdrawn {
            out.push_str(&format!(
                "{}  {}  {}\n",
                w.ticker,
                w.exchange_mic,
                w.withdrawn_at.as_deref().unwrap_or("-")
            ));
        }
        out.push_str(&format!("{} withdrawn\n", report.withdrawn.len()));
    }
    out
}

/// Renders the report as one JSON document.
pub fn render_json(report: &Report, withdrawn: bool) -> Result<String> {
    let mut doc = serde_json::json!({ "companies": report.active });
    if withdrawn {
        doc["withdrawn"] = serde_json::to_value(&report.withdrawn)?;
    }
    Ok(serde_json::to_string_pretty(&doc)?)
}

/// The MICs `--mic` accepts.
pub fn known_mics() -> Vec<&'static str> {
    let mut v: Vec<&str> = vec![mic::XNAS, mic::XNYS];
    v.extend(mic::NORDIC.iter().copied());
    v.sort();
    v.dedup();
    v
}

/// Reads partition 0 of `topic` from the start up to the end offset taken now.
/// Manual assignment, no commits, so no consumer group is left behind.
pub fn read_topic(brokers: &str, topic: &str, timeout: Duration) -> Result<Vec<Read>> {
    let fail = |e: &dyn std::fmt::Display| anyhow!("cannot read {topic} from {brokers}: {e}");
    let consumer: BaseConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set(
            "group.id",
            format!("nexus-companies-{}", std::process::id()),
        )
        .set("enable.auto.commit", "false")
        .set_log_level(RDKafkaLogLevel::Emerg)
        .set("fetch.wait.max.ms", "100")
        .set(
            "socket.timeout.ms",
            timeout.as_millis().clamp(1_100, 60_000).to_string(),
        )
        .create()
        .map_err(|e| fail(&e))?;
    let (low, high) = consumer
        .fetch_watermarks(topic, 0, timeout)
        .map_err(|e| fail(&e))?;
    if high <= low {
        return Ok(Vec::new());
    }
    let mut tpl = TopicPartitionList::new();
    tpl.add_partition_offset(topic, 0, Offset::Beginning)
        .map_err(|e| fail(&e))?;
    consumer.assign(&tpl).map_err(|e| fail(&e))?;

    let deadline = Instant::now() + timeout.max(Duration::from_secs(30));
    let mut out = Vec::new();
    let mut next = low;
    while next < high {
        if Instant::now() > deadline {
            bail!("cannot read {topic} from {brokers}: timed out at offset {next} of {high}");
        }
        match consumer.poll(Duration::from_millis(500)) {
            Some(Ok(msg)) => {
                next = msg.offset() + 1;
                let Some(payload) = msg.payload() else {
                    continue;
                };
                match TickerRegistration::decode(payload) {
                    Ok(r) => out.push(Read::Message(msg.timestamp().to_millis(), r)),
                    Err(_) => out.push(Read::Undecodable(msg.offset())),
                }
            }
            Some(Err(e)) => eprintln!("warning: kafka poll error: {e}"),
            None => {}
        }
    }
    Ok(out)
}

/// Runs `nexus companies list`.
pub fn list(
    mic_filter: Option<String>,
    withdrawn: bool,
    json: bool,
    brokers: &str,
    topic: &str,
    timeout: Duration,
) -> Result<()> {
    let mic_filter = mic_filter.map(|m| m.to_uppercase());
    if let Some(m) = &mic_filter {
        if !known_mics().contains(&m.as_str()) {
            bail!("unknown MIC {m}; known MICs: {}", known_mics().join(", "));
        }
    }
    eprintln!("reading {topic} from {brokers} ...");
    let messages = read_topic(brokers, topic, timeout)?;
    let report = build(messages, mic_filter.as_deref());
    if json {
        println!("{}", render_json(&report, withdrawn)?);
    } else {
        print!("{}", render_table(&report, withdrawn));
    }
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(ticker: &str, mic: &str, slug: &str, isin: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: mic.into(),
            mfn_slug: slug.into(),
            isin: isin.into(),
            ..Default::default()
        }
    }

    fn unreg(ticker: &str, mic: &str) -> TickerRegistration {
        TickerRegistration {
            unregister: true,
            ..reg(ticker, mic, "", "")
        }
    }

    fn msgs(v: Vec<TickerRegistration>) -> Vec<Read> {
        v.into_iter()
            .enumerate()
            .map(|(i, r)| Read::Message(Some(1_700_000_000_000 + i as i64 * 1000), r))
            .collect()
    }

    #[test]
    fn register_unregister_register_is_active_with_mappings() {
        let mut a = reg("AAA", "XSTO", "aaa", "");
        a.name = "Alpha".into();
        let r = build(msgs(vec![a.clone(), unreg("AAA", "XSTO"), a]), None);
        assert_eq!(r.active.len(), 1);
        assert_eq!(r.active[0].name.as_deref(), Some("Alpha"));
        assert!(r.withdrawn.is_empty());
    }

    #[test]
    fn a_later_isin_only_registration_keeps_name_and_slug() {
        let mut a = reg("AAA", "XSTO", "aaa", "");
        a.name = "Alpha".into();
        let b = reg("AAA", "XSTO", "", "SE0000000001");
        let r = build(msgs(vec![a, b]), None);
        let row = &r.active[0];
        assert_eq!(row.name.as_deref(), Some("Alpha"));
        assert_eq!(row.mfn_slug.as_deref(), Some("aaa"));
        assert_eq!(row.isin.as_deref(), Some("SE0000000001"));
    }

    #[test]
    fn the_same_ticker_on_two_mics_is_two_rows_sorted_by_mic_then_ticker() {
        let r = build(
            msgs(vec![
                reg("ZZZ", "XSTO", "z", ""),
                reg("AAA", "XSTO", "a", ""),
                reg("AAA", "FNSE", "a2", ""),
            ]),
            None,
        );
        let keys: Vec<_> = r
            .active
            .iter()
            .map(|x| (x.exchange_mic.as_str(), x.ticker.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![("FNSE", "AAA"), ("XSTO", "AAA"), ("XSTO", "ZZZ")]
        );
    }

    #[test]
    fn table_has_dashes_and_a_count_line() {
        let r = build(msgs(vec![reg("AAA", "XNAS", "", "")]), None);
        let t = render_table(&r, false);
        assert!(t.starts_with("TICKER"));
        let line = t.lines().nth(1).unwrap();
        assert_eq!(
            line.split_whitespace().collect::<Vec<_>>(),
            vec!["AAA", "XNAS", "USD", "-", "-", "-", "-"]
        );
        assert!(t.ends_with("1 company\n"));
        assert_eq!(
            render_table(&build(vec![], None), false).lines().last(),
            Some("0 companies")
        );
    }

    #[test]
    fn mic_filter_and_withdrawn_section() {
        let r = build(
            msgs(vec![
                reg("AAA", "XNAS", "", ""),
                reg("BBB", "XNYS", "", ""),
                unreg("CCC", "XNAS"),
                unreg("DDD", "XNYS"),
            ]),
            Some("XNAS"),
        );
        assert_eq!(r.active.len(), 1);
        assert_eq!(r.withdrawn.len(), 1);
        let t = render_table(&r, true);
        assert!(t.contains("Withdrawn"));
        assert!(t.contains("CCC  XNAS  2023-11-14T22:13:22+00:00"));
        assert!(!render_table(&r, false).contains("Withdrawn"));
    }

    #[test]
    fn json_has_nulls_and_optional_withdrawn() {
        let r = build(
            msgs(vec![reg("AAA", "XNAS", "", ""), unreg("BBB", "XNAS")]),
            None,
        );
        let v: serde_json::Value = serde_json::from_str(&render_json(&r, false).unwrap()).unwrap();
        assert_eq!(v["companies"][0]["ticker"], "AAA");
        assert!(v["companies"][0]["mfn_slug"].is_null());
        assert!(v.get("withdrawn").is_none());
        let v: serde_json::Value = serde_json::from_str(&render_json(&r, true).unwrap()).unwrap();
        assert_eq!(v["withdrawn"][0]["ticker"], "BBB");
    }

    #[test]
    fn warns_about_missing_slug_duplicates_and_undecodable_messages() {
        let mut m = msgs(vec![
            reg("AAA", "XSTO", "", ""),
            reg("BBB", "XSTO", "same", "SE0000000001"),
            reg("CCC", "FNSE", "same", "SE0000000001"),
            reg("DDD", "XNAS", "", ""),
        ]);
        m.push(Read::Undecodable(42));
        let w = build(m, None).warnings.join("\n");
        assert!(w.contains("AAA:XSTO is a Nordic listing without an MFN slug"));
        assert!(!w.contains("DDD"));
        assert!(w.contains("MFN slug same is on several listings: BBB:XSTO, CCC:FNSE"));
        assert!(w.contains("ISIN SE0000000001 is on several listings"));
        assert!(w.contains("offset 42"));
    }

    #[test]
    fn an_unreachable_broker_is_one_error_naming_the_brokers() {
        let e = list(
            None,
            false,
            false,
            "127.0.0.1:1",
            "company.tickers",
            Duration::from_millis(500),
        )
        .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("127.0.0.1:1"), "{msg}");
        assert!(!msg.contains('\n'));
        assert!(msg.starts_with("cannot read"), "{msg}");
    }

    #[test]
    fn unknown_mic_is_refused_with_the_known_ones() {
        let e = list(
            Some("ZZZZ".into()),
            false,
            false,
            "127.0.0.1:1",
            "t",
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(e.to_string().contains("known MICs: "));
        assert!(e.to_string().contains("XSTO"));
    }
}
