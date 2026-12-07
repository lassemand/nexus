//! The company profile as `PREP_INPUT.profile` (NEX-322): what a preparation
//! or a test run starts from, read as of its cutoff so that a test run never
//! sees a fact from after the report it replays.
//!
//! The shape is `{as_of, sections: {section: {key: {value, source_name,
//! source_url, as_of}}}, derived: {upcoming_events, insider_transactions}}`,
//! the facts known at `as_of` without the store's own bookkeeping. A company
//! with no stored fact has no profile in the input.

use serde_json::{json, Map, Value};

use crate::launcher::PrepInput;
use crate::profile::Profile;

/// The most `PREP_INPUT` may be, in bytes of JSON. The input travels in one
/// environment variable, and Linux caps one `execve` string at 128 KiB (131072
/// bytes, the name and the terminator included); this leaves a margin.
pub const MAX_PREP_INPUT_BYTES: usize = 120_000;

/// The profile as the input's `profile` field; `None` when the company has no
/// stored fact as of the profile's instant.
pub fn profile_input(profile: &Profile) -> Option<Value> {
    if profile.sections.is_empty() {
        return None;
    }
    let mut sections = Map::new();
    for (section, keys) in &profile.sections {
        let mut facts = Map::new();
        for (key, fact) in keys {
            facts.insert(
                key.clone(),
                json!({
                    "value": fact.value,
                    "source_name": fact.source_name,
                    "source_url": fact.source_url,
                    "as_of": fact.as_of,
                }),
            );
        }
        sections.insert(section.clone(), Value::Object(facts));
    }
    Some(json!({
        "as_of": profile.as_of,
        "sections": sections,
        "derived": profile.derived,
    }))
}

fn size(input: &PrepInput) -> usize {
    serde_json::to_vec(input).map_or(usize::MAX, |bytes| bytes.len())
}

/// Trims the profile of `input` until its JSON is at most `max_bytes`, and
/// names what was dropped, in order: the `announcements_summary` section first
/// (the longest and least useful for choosing metrics), then the derived
/// insider transactions, and only then the whole profile. Reports, notes and
/// everything else are never touched: the preparation goes ahead with less
/// profile rather than none of the rest.
pub fn fit(input: &mut PrepInput, max_bytes: usize) -> Vec<&'static str> {
    let mut dropped = Vec::new();
    if size(input) <= max_bytes {
        return dropped;
    }
    if let Some(sections) = input
        .profile
        .as_mut()
        .and_then(|profile| profile.get_mut("sections"))
        .and_then(Value::as_object_mut)
    {
        if sections.remove("announcements_summary").is_some() {
            dropped.push("announcements_summary");
        }
    }
    if size(input) <= max_bytes {
        return dropped;
    }
    if let Some(derived) = input
        .profile
        .as_mut()
        .and_then(|profile| profile.get_mut("derived"))
        .and_then(Value::as_object_mut)
    {
        let has_rows = derived
            .get("insider_transactions")
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty());
        if has_rows {
            derived.insert("insider_transactions".to_owned(), json!([]));
            dropped.push("derived.insider_transactions");
        }
    }
    if size(input) <= max_bytes {
        return dropped;
    }
    if input.profile.take().is_some() {
        dropped.push("profile");
    }
    dropped
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::launcher::{InputCompany, InputReport};
    use crate::profile::{Derived, Fact};

    fn fact(section: &str, key: &str, value: Value) -> Fact {
        Fact {
            id: 1,
            section: section.into(),
            key: key.into(),
            value,
            source_name: "annual report".into(),
            source_url: Some("https://example.com/ar".into()),
            as_of: Some(
                Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0)
                    .single()
                    .expect("instant"),
            ),
            as_of_precision: Some("day".into()),
            known_from: None,
            timeless: false,
            observed_at: Utc
                .with_ymd_and_hms(2026, 3, 2, 0, 0, 0)
                .single()
                .expect("instant"),
            run_id: 7,
            superseded_at: None,
        }
    }

    fn profile(sections: &[(&str, &str, Value)]) -> Profile {
        let mut map: BTreeMap<String, BTreeMap<String, Fact>> = BTreeMap::new();
        for (section, key, value) in sections {
            map.entry((*section).into())
                .or_default()
                .insert((*key).into(), fact(section, key, value.clone()));
        }
        Profile {
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            as_of: Some(
                Utc.with_ymd_and_hms(2026, 11, 9, 18, 0, 0)
                    .single()
                    .expect("instant"),
            ),
            sections: map,
            derived: Derived::default(),
        }
    }

    fn input(profile: Option<Value>) -> PrepInput {
        PrepInput {
            company: InputCompany {
                ticker: "AAA".into(),
                exchange_mic: "XSTO".into(),
                name: "AAA Group".into(),
                mfn_slug: "aaa".into(),
                currency: "SEK".into(),
                news_url: "https://mfn.se/all/a/aaa".into(),
            },
            report: InputReport {
                kind: "interim".into(),
                fiscal_period: None,
                expected_at: "2026-11-10T06:00:00Z".into(),
                expected_time_known: true,
            },
            languages: vec!["en".into()],
            previous_reports: Vec::new(),
            notes: Vec::new(),
            prep_started_at: "2026-11-09T18:00:00Z".into(),
            profile,
        }
    }

    #[test]
    fn a_profile_carries_each_facts_value_source_and_as_of_and_nothing_else() {
        let p = profile(&[("watched_kpis", "kpis", json!([{"name": "order intake"}]))]);
        let value = profile_input(&p).expect("a profile");
        assert_eq!(value["as_of"], "2026-11-09T18:00:00Z");
        let kpis = &value["sections"]["watched_kpis"]["kpis"];
        assert_eq!(kpis["value"], json!([{"name": "order intake"}]));
        assert_eq!(kpis["source_name"], "annual report");
        assert_eq!(kpis["source_url"], "https://example.com/ar");
        assert_eq!(kpis["as_of"], "2026-03-01T00:00:00Z");
        assert_eq!(
            kpis.as_object().expect("object").len(),
            4,
            "no ids, run ids or observed_at"
        );
        assert_eq!(value["derived"]["upcoming_events"], json!([]));
    }

    #[test]
    fn a_company_without_a_fact_has_no_profile() {
        assert_eq!(profile_input(&profile(&[])), None);
    }

    fn big(bytes: usize) -> Value {
        json!({"items": ["x".repeat(bytes)]})
    }

    fn with_everything(summary: usize, insiders: usize) -> PrepInput {
        let mut value = profile_input(&profile(&[
            ("watched_kpis", "kpis", json!([{"name": "order intake"}])),
            ("announcements_summary", "items", big(summary)),
        ]))
        .expect("profile");
        value["derived"]["insider_transactions"] =
            json!([{"person": "p", "note": "y".repeat(insiders)}]);
        input(Some(value))
    }

    #[test]
    fn an_input_within_the_limit_is_left_alone() {
        let mut small = with_everything(100, 100);
        let before = small.clone();
        assert!(fit(&mut small, MAX_PREP_INPUT_BYTES).is_empty());
        assert_eq!(small, before);
    }

    #[test]
    fn the_announcements_summary_goes_first_and_alone_when_that_is_enough() {
        let mut large = with_everything(50_000, 1_000);
        let dropped = fit(&mut large, 20_000);
        assert_eq!(dropped, ["announcements_summary"]);
        let profile = large.profile.expect("the rest of the profile stays");
        assert!(profile["sections"].get("announcements_summary").is_none());
        assert!(profile["sections"].get("watched_kpis").is_some());
        assert_eq!(profile["derived"]["insider_transactions"][0]["person"], "p");
    }

    #[test]
    fn the_insider_transactions_go_next_then_the_whole_profile() {
        let mut large = with_everything(50_000, 50_000);
        let dropped = fit(&mut large, 20_000);
        assert_eq!(
            dropped,
            ["announcements_summary", "derived.insider_transactions"]
        );
        assert_eq!(
            large.profile.as_ref().expect("kept")["derived"]["insider_transactions"],
            json!([])
        );
        assert!(large.profile.as_ref().expect("kept")["sections"]
            .get("watched_kpis")
            .is_some());

        let mut huge = with_everything(50_000, 50_000);
        let dropped = fit(&mut huge, 200);
        assert_eq!(
            dropped,
            [
                "announcements_summary",
                "derived.insider_transactions",
                "profile"
            ]
        );
        assert_eq!(huge.profile, None);
        assert_eq!(huge.company.ticker, "AAA", "nothing else is touched");
    }

    #[test]
    fn an_input_without_a_profile_is_never_trimmed() {
        let mut bare = input(None);
        assert!(fit(&mut bare, 10).is_empty());
    }

    #[test]
    fn the_limit_leaves_room_under_the_execve_string_cap() {
        const { assert!(MAX_PREP_INPUT_BYTES + 1024 < 131_072) };
    }
}
