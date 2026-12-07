//! The web calls of a test run, read from its transcript.
//!
//! The prep agent keeps `WebSearch` and `WebFetch` in a test run, so what it
//! read can contain look-ahead. This lists every such call, with the URLs, so
//! a person can audit it, and flags a call whose URL or result is visibly dated
//! after the cutoff. The flag is a heuristic for where to look, not a verdict:
//! it only sees dates written as `YYYY-MM-DD` or `YYYY/MM/DD`.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gunzip::gunzip_limited;

/// The most decoded transcript a run's web calls are read from.
pub const DECODE_LIMIT: usize = 64 * 1024 * 1024;
/// The most result URLs kept per search.
pub const MAX_RESULT_URLS: usize = 20;

/// One `WebSearch` or `WebFetch` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCall {
    /// `WebSearch` or `WebFetch`.
    pub tool: String,
    /// The page a `WebFetch` read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// What a `WebSearch` asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The URLs a `WebSearch` returned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result_urls: Vec<String>,
    /// Whether the URL, the query or the result mentions a date after the cutoff.
    pub flagged: bool,
    /// The first such date, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The first date in `text` that is later than `cutoff_day`.
pub fn date_after(text: &str, cutoff_day: NaiveDate) -> Option<NaiveDate> {
    let bytes = text.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_digit);
    let number = |from: usize, len: usize| -> Option<u32> {
        let slice = text.get(from..from + len)?;
        slice.parse().ok()
    };
    let mut i = 0;
    while i + 10 <= bytes.len() {
        let separator = bytes[i + 4];
        let shaped = (separator == b'-' || separator == b'/')
            && bytes[i + 7] == separator
            && (0..4).all(|k| digit(i + k))
            && (5..7).all(|k| digit(i + k))
            && (8..10).all(|k| digit(i + k))
            && (i == 0 || !digit(i - 1))
            && !digit(i + 10);
        if shaped {
            if let (Some(year), Some(month), Some(day)) =
                (number(i, 4), number(i + 5, 2), number(i + 8, 2))
            {
                if (2000..=2099).contains(&year) {
                    if let Some(date) = i32::try_from(year)
                        .ok()
                        .and_then(|year| NaiveDate::from_ymd_opt(year, month, day))
                    {
                        if date > cutoff_day {
                            return Some(date);
                        }
                    }
                }
            }
            i += 10;
        } else {
            i += 1;
        }
    }
    None
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn urls_in(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for start in text.match_indices("http").map(|(at, _)| at) {
        let rest = &text[start..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            continue;
        }
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | '>' | '<' | ',')
            })
            .unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(['.', ';']).to_owned();
        if !urls.contains(&url) {
            urls.push(url);
        }
        if urls.len() >= MAX_RESULT_URLS {
            break;
        }
    }
    urls
}

/// Every web call in a stream-json transcript, in order, flagged against
/// `cutoff`. Lines that are not JSON objects are skipped.
pub fn web_calls_in(stream: &str, cutoff: DateTime<Utc>) -> Vec<WebCall> {
    let cutoff_day = cutoff.date_naive();
    let mut calls: Vec<(WebCall, String)> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for line in stream.lines() {
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(blocks) = event
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let tool = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if tool != "WebSearch" && tool != "WebFetch" {
                        continue;
                    }
                    let input = block.get("input");
                    let text_of = |key: &str| {
                        input
                            .and_then(|input| input.get(key))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    };
                    let call = WebCall {
                        tool: tool.to_owned(),
                        url: text_of("url"),
                        query: text_of("query"),
                        result_urls: Vec::new(),
                        flagged: false,
                        reason: None,
                    };
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        by_id.insert(id.to_owned(), calls.len());
                    }
                    calls.push((call, String::new()));
                }
                Some("tool_result") => {
                    let Some(index) = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .and_then(|id| by_id.get(id))
                    else {
                        continue;
                    };
                    let text = block.get("content").map(result_text).unwrap_or_default();
                    calls[*index].1 = text;
                }
                _ => {}
            }
        }
    }
    calls
        .into_iter()
        .map(|(mut call, result)| {
            if call.tool == "WebSearch" {
                call.result_urls = urls_in(&result);
            }
            let found = [
                call.url.as_deref(),
                call.query.as_deref(),
                Some(result.as_str()),
            ]
            .into_iter()
            .flatten()
            .find_map(|text| date_after(text, cutoff_day));
            if let Some(date) = found {
                call.flagged = true;
                call.reason = Some(format!("mentions {date}, after the cutoff {cutoff_day}"));
            }
            call
        })
        .collect()
}

/// The web calls of a gzip-compressed transcript. A transcript that cannot be
/// decoded gives none.
pub fn web_calls(gzip: &[u8], cutoff: DateTime<Utc>) -> Vec<WebCall> {
    match gunzip_limited(gzip, DECODE_LIMIT) {
        Ok((bytes, _)) => web_calls_in(&String::from_utf8_lossy(&bytes), cutoff),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn cutoff() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 9, 6, 0, 0)
            .single()
            .expect("instant")
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("date")
    }

    fn stored_gzip(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff];
        let len = u16::try_from(data.len()).expect("small");
        out.push(0x01);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(data);
        out.extend_from_slice(&[0; 8]);
        out
    }

    #[test]
    fn dates_after_the_cutoff_day_are_found_in_either_notation() {
        let c = day(2026, 11, 9);
        assert_eq!(
            date_after("published 2026-11-10 by x", c),
            Some(day(2026, 11, 10))
        );
        assert_eq!(
            date_after("https://x.example/2026/12/01/report", c),
            Some(day(2026, 12, 1))
        );
        assert_eq!(date_after("2026-11-09 is the cutoff day itself", c), None);
        assert_eq!(date_after("2026-11-08 and 2025-12-31", c), None);
        assert_eq!(
            date_after("no dates 12345-11-10", c),
            None,
            "a longer number is not a date"
        );
        assert_eq!(date_after("2026-13-40 is not one", c), None);
        assert_eq!(
            date_after("2026-10-01 then 2027-02-03", c),
            Some(day(2027, 2, 3))
        );
        assert_eq!(date_after("", c), None);
        assert_eq!(date_after("2026-11-1", c), None);
    }

    fn transcript() -> String {
        let lines = [
            Value::String("not json, skipped".into()),
            serde_json::json!({"type": "system", "subtype": "init"}),
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "searching"},
                {"type": "tool_use", "id": "t1", "name": "WebSearch", "input": {"query": "acme consensus q3"}},
                {"type": "tool_use", "id": "t2", "name": "WebFetch", "input": {"url": "https://news.example/acme-guidance", "prompt": "p"}},
                {"type": "tool_use", "id": "t3", "name": "WebFetch", "input": {"url": "https://news.example/2026/11/12/acme-beats", "prompt": "p"}},
                {"type": "tool_use", "id": "t4", "name": "Read", "input": {"file_path": "/work/input.json"}}
            ]}}),
            serde_json::json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text",
                    "text": "Links: [{\"title\":\"A\",\"url\":\"https://a.example/x\"},{\"title\":\"B\",\"url\":\"https://b.example/y\"}] published 2026-10-20"}]},
                {"type": "tool_result", "tool_use_id": "t2", "content": "Guidance was given on 2026-10-30."},
                {"type": "tool_result", "tool_use_id": "t3", "content": "The page says it was written 2026-11-12."},
                {"type": "tool_result", "tool_use_id": "t4", "content": "ignored"}
            ]}}),
        ];
        lines
            .iter()
            .map(|line| match line {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn every_web_call_is_listed_with_its_urls_and_the_late_ones_are_flagged() {
        let calls = web_calls_in(&transcript(), cutoff());
        assert_eq!(calls.len(), 3, "the Read call is not a web call");
        assert_eq!(calls[0].tool, "WebSearch");
        assert_eq!(calls[0].query.as_deref(), Some("acme consensus q3"));
        assert_eq!(
            calls[0].result_urls,
            ["https://a.example/x", "https://b.example/y"]
        );
        assert!(!calls[0].flagged);
        assert_eq!(
            calls[1].url.as_deref(),
            Some("https://news.example/acme-guidance")
        );
        assert!(!calls[1].flagged, "2026-10-30 is before the cutoff");
        assert!(calls[2].flagged);
        assert_eq!(
            calls[2].reason.as_deref(),
            Some("mentions 2026-11-12, after the cutoff 2026-11-09")
        );
    }

    #[test]
    fn a_result_dated_after_the_cutoff_flags_a_call_with_a_clean_url() {
        let stream = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"WebFetch","input":{"url":"https://x.example/page"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"Updated 2026-11-20"}]}}"#,
        ]
        .join("\n");
        let calls = web_calls_in(&stream, cutoff());
        assert!(calls[0].flagged);
    }

    #[test]
    fn a_gzip_transcript_is_decoded_and_garbage_gives_nothing() {
        let calls = web_calls(&stored_gzip(transcript().as_bytes()), cutoff());
        assert_eq!(calls.len(), 3);
        assert!(web_calls(b"not gzip at all", cutoff()).is_empty());
        assert!(web_calls(&[], cutoff()).is_empty());
    }

    #[test]
    fn a_call_without_a_result_is_still_listed() {
        let stream = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"WebSearch","input":{"query":"q"}}]}}"#;
        let calls = web_calls_in(stream, cutoff());
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].flagged && calls[0].result_urls.is_empty());
    }

    #[test]
    fn calls_serialise_without_empty_fields() {
        let calls = web_calls_in(&transcript(), cutoff());
        let json = serde_json::to_value(&calls[1]).expect("json");
        assert_eq!(
            json,
            serde_json::json!({"tool": "WebFetch", "url": "https://news.example/acme-guidance", "flagged": false})
        );
    }
}
