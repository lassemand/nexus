//! Tests of the Inderes poller against recorded responses
//! (`tests/fixtures/inderes/`, one Vestas press-release widget) with a fake
//! clock: every poll gets its `now`.

use super::*;
use crate::nordic::events::EventSink;
use crate::nordic::inderes::{parse_list, parse_publication, PublicationList};
use crate::nordic::live::{handle_inderes_items, Handling, SeenSet};
use crate::nordic::live_emit::Emitter;
use async_trait::async_trait;
use chrono::{NaiveDate, NaiveTime};
use model::generated::SpecialEvent;
use model::session::{Calendar, Exchange};
use sqlx::PgPool;
use std::sync::Mutex;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/inderes/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture exists")
}

fn id(s: &str) -> Uuid {
    s.parse().unwrap()
}

const NEWEST: &str = "0ee68755-7ca5-4205-87cf-5ac8e85290f7";
const DEC_17: &str = "4334cb4d-7e88-4fc1-9912-1975e4d03d29";
const DEC_16: &str = "131a9fa9-2e34-4c35-a42f-08d218dac9a0";
const BUYBACK: &str = "7833952f-c7f8-49b2-915e-de3a3ac75816";
const DANISH: &str = "9f1c2d3e-4b5a-4c6d-8e7f-a0b1c2d3e4f5";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// Replays recorded responses. A publication without a fixture is made from
/// its entry in the full list, else it is a 404. The first `reject` tokens handed out are refused with 401.
struct FakeInderes {
    list: Mutex<String>,
    full: String,
    publications: Mutex<HashMap<Uuid, String>>,
    tokens_issued: Mutex<u32>,
    reject: u32,
    reject_all: bool,
    list_status: Mutex<Option<u16>>,
    loader_down: Mutex<bool>,
    failing: Mutex<HashSet<Uuid>>,
    calls: Mutex<Vec<(String, tokio::time::Instant)>>,
    since: Mutex<Vec<Option<DateTime<Utc>>>>,
}

impl FakeInderes {
    fn new() -> Self {
        let mut publications = HashMap::new();
        for p in [
            NEWEST,
            DEC_17,
            DEC_16,
            "de87850d-9e3a-4d04-94eb-0b0180d81865",
        ] {
            publications.insert(id(p), fixture(&format!("publication_{p}.json")));
        }
        Self {
            list: Mutex::new(fixture("list_since.json")),
            full: fixture("list_full.json"),
            publications: Mutex::new(publications),
            tokens_issued: Mutex::new(0),
            reject: 0,
            reject_all: false,
            list_status: Mutex::new(None),
            loader_down: Mutex::new(false),
            failing: Mutex::new(HashSet::new()),
            calls: Mutex::new(Vec::new()),
            since: Mutex::new(Vec::new()),
        }
    }

    fn rejecting(mut self, first: u32) -> Self {
        self.reject = first;
        self
    }

    fn check(&self, token: &str) -> Result<(), InderesError> {
        let n: u32 = token.trim_start_matches("tok-").parse().unwrap();
        if self.reject_all || n <= self.reject {
            Err(InderesError::Unauthorized(401))
        } else {
            Ok(())
        }
    }

    fn calls(&self, kind: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == kind)
            .count()
    }

    fn with_danish_translation(self) -> Self {
        let mut main: serde_json::Value =
            serde_json::from_str(&fixture(&format!("publication_{NEWEST}.json"))).unwrap();
        main["translations"] = serde_json::json!({ "en": NEWEST, "da": DANISH });
        let mut danish = main.clone();
        danish["_id"] = DANISH.into();
        danish["lang"] = "da".into();
        danish["title"] = "Vestas modtager ordrer på 65 MW fra WN Energie".into();
        danish["publishedAt"] = "2026-12-18T12:17:19.020Z".into();
        danish["content"] = "<p>Vestas er stolt af at annoncere følgende ordrer.</p>".into();
        {
            let mut p = self.publications.lock().unwrap();
            p.insert(id(NEWEST), main.to_string());
            p.insert(id(DANISH), danish.to_string());
        }
        self
    }
}

#[async_trait]
impl InderesApi for FakeInderes {
    async fn token(&self) -> Result<String, InderesError> {
        self.calls
            .lock()
            .unwrap()
            .push(("token".into(), tokio::time::Instant::now()));
        if *self.loader_down.lock().unwrap() {
            return Err(InderesError::Status(503));
        }
        let mut n = self.tokens_issued.lock().unwrap();
        *n += 1;
        Ok(format!("tok-{n}"))
    }

    async fn list(
        &self,
        token: &str,
        widget_id: &str,
        lang: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<PublicationList, InderesError> {
        assert_eq!(widget_id, "acme-widget");
        assert_eq!(lang, "en");
        self.calls
            .lock()
            .unwrap()
            .push(("list".into(), tokio::time::Instant::now()));
        self.since.lock().unwrap().push(since);
        self.check(token)?;
        match *self.list_status.lock().unwrap() {
            Some(429) => return Err(InderesError::RateLimited(Some(Duration::from_secs(30)))),
            Some(code) => return Err(InderesError::Status(code)),
            None => {}
        }
        match since {
            Some(_) => parse_list(&self.list.lock().unwrap()),
            None => parse_list(&self.full),
        }
    }

    async fn publication(&self, token: &str, id: Uuid) -> Result<Publication, InderesError> {
        self.calls
            .lock()
            .unwrap()
            .push(("publication".into(), tokio::time::Instant::now()));
        self.check(token)?;
        if self.failing.lock().unwrap().contains(&id) {
            return Err(InderesError::Status(503));
        }
        if let Some(body) = self.publications.lock().unwrap().get(&id) {
            return parse_publication(body);
        }
        let entry = parse_list(&self.full)?
            .items
            .into_iter()
            .find(|i| i.id == id)
            .ok_or(InderesError::Status(404))?;
        Ok(Publication {
            id,
            published_at: entry.published_at,
            title: entry.title.clone(),
            lang: entry.lang,
            tags: entry.tags,
            text: entry.title,
            translations: Vec::new(),
            pdf_urls: Vec::new(),
        })
    }
}

fn company() -> InderesCompany {
    InderesCompany {
        ticker: "VWS".into(),
        exchange_mic: "XCSE".into(),
        widget_id: "acme-widget".into(),
        name: Some("Vestas Wind Systems A/S".into()),
        mfn_slug: Some("vestas-wind-systems".into()),
    }
}

async fn poll(api: &FakeInderes, tokens: &Tokens, state: &mut CompanyState, now: &str) -> Polled {
    poll_company(api, tokens, &company(), state, "en", at(now)).await
}

fn ids(p: &Polled) -> Vec<String> {
    p.items.iter().map(|i| i.news_id.to_string()).collect()
}

#[tokio::test]
async fn a_companys_first_poll_sets_the_watermark_to_now_and_publishes_no_history() {
    let api = FakeInderes::new();
    let (tokens, mut state) = (Tokens::default(), CompanyState::default());
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "first");
    assert!(p.items.is_empty());
    assert!(p.watermark_moved);
    assert_eq!(state.watermark, Some(at("2026-12-18T12:20:00Z")));
    assert_eq!(
        api.since.lock().unwrap()[0],
        Some(at("2026-12-18T12:10:00Z")),
        "listed from now minus the overlap"
    );
    assert_eq!(api.calls("publication"), 0);

    let again = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert_eq!(again.outcome, "ok");
    assert!(
        again.items.is_empty(),
        "what the first poll listed is history"
    );
}

#[tokio::test]
async fn new_non_regulatory_releases_are_published_oldest_first_with_their_text() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-16T00:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "ok");
    assert_eq!(ids(&p), vec![DEC_16, DEC_17, NEWEST]);
    assert!(
        !ids(&p).contains(&BUYBACK.to_string()),
        "the regulatory buy-back comes from MFN"
    );
    assert_eq!(state.watermark, Some(at("2026-12-18T12:17:18.314Z")));
    assert!(p.watermark_moved);
    assert_eq!(
        api.since.lock().unwrap()[0],
        Some(at("2026-12-15T23:50:00Z"))
    );

    let newest = p.items.last().unwrap();
    assert_eq!(
        newest.title,
        "Vestas announces 65 MW of new orders with WN Energie"
    );
    assert_eq!(newest.lang.as_deref(), Some("en"));
    assert!(newest
        .text
        .as_deref()
        .unwrap()
        .contains("Vestas is proud to announce the following orders"));
    assert!(newest.tags.is_empty());
    assert_eq!(newest.source.as_deref(), Some("ind"));
}

#[tokio::test]
async fn ids_already_published_are_not_sent_again() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-16T00:00:00Z"));
    let first = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(first.items.len(), 3);
    let fetched = api.calls("publication");
    let second = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert!(second.items.is_empty());
    assert!(!second.watermark_moved);
    assert_eq!(api.calls("publication"), fetched, "no text read again");
}

#[tokio::test]
async fn an_item_dated_in_the_future_waits_for_its_time() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-17T10:00:00Z"));
    let before = poll(&api, &tokens, &mut state, "2026-12-18T12:17:00Z").await;
    assert_eq!(ids(&before), vec![DEC_17]);
    assert_eq!(
        state.watermark,
        Some(at("2026-12-17T10:08:48.017Z")),
        "the watermark never passes an unpublished item"
    );
    let after = poll(&api, &tokens, &mut state, "2026-12-18T12:17:20Z").await;
    assert_eq!(ids(&after), vec![NEWEST]);
}

#[tokio::test]
async fn a_restart_catches_up_from_the_stored_watermark_with_the_overlap() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-17T10:15:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(
        ids(&p),
        vec![DEC_17, NEWEST],
        "an item 6 minutes before the watermark is inside the overlap"
    );
    assert_eq!(
        api.since.lock().unwrap()[0],
        Some(at("2026-12-17T10:05:00Z"))
    );
}

#[tokio::test]
async fn a_release_in_two_languages_gives_two_items() {
    let api = FakeInderes::new().with_danish_translation();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(ids(&p), vec![NEWEST, DANISH]);
    assert_eq!(p.items[1].lang.as_deref(), Some("da"));
    assert_eq!(
        p.items[1].text.as_deref(),
        Some("Vestas er stolt af at annoncere følgende ordrer.")
    );

    let mut listed: serde_json::Value = serde_json::from_str(&api.list.lock().unwrap()).unwrap();
    listed["props"]["publications"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            serde_json::json!({"_id": DANISH, "publishedAt": "2026-12-18T12:17:19.020Z",
                               "title": "Vestas modtager", "lang": "da", "tags": ["PRESS_RELEASE"]}),
        );
    *api.list.lock().unwrap() = listed.to_string();
    let again = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert!(
        again.items.is_empty(),
        "the translation listed on its own is not sent twice"
    );
}

#[tokio::test]
async fn a_refused_token_is_read_again_and_the_request_retried_once() {
    let api = FakeInderes::new().rejecting(1);
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "ok");
    assert_eq!(ids(&p), vec![NEWEST]);
    assert_eq!(api.calls("token"), 2);
    assert_eq!(api.calls("list"), 2);
}

#[tokio::test]
async fn a_token_refused_again_fails_the_poll_and_is_tried_at_the_next_one() {
    let mut api = FakeInderes::new();
    api.reject_all = true;
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "unauthorized");
    assert!(p.items.is_empty());
    assert_eq!(api.calls("list"), 2, "retried once, not more");
    assert_eq!(api.calls("token"), 2);
    assert_eq!(state.watermark, Some(at("2026-12-18T12:00:00Z")));

    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:30Z").await;
    assert_eq!(p.outcome, "unauthorized");
    assert_eq!(
        api.calls("list"),
        3,
        "the token read after a refusal is not re-read at once"
    );
    assert_eq!(api.calls("token"), 2);

    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:21:05Z").await;
    assert_eq!(p.outcome, "unauthorized");
    assert_eq!(api.calls("token"), 3, "re-read once a minute has passed");
    assert_eq!(api.calls("list"), 5);

    api.reject_all = false;
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:21:10Z").await;
    assert_eq!(ids(&p), vec![NEWEST]);
}

#[tokio::test]
async fn a_token_another_company_already_replaced_is_used_without_reading_the_loader() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let now = at("2026-12-18T12:00:00Z");
    assert_eq!(tokens.get(&api, now).await.unwrap(), "tok-1");
    assert!(tokens.refused("tok-1", now).await);
    assert_eq!(tokens.get(&api, now).await.unwrap(), "tok-2");
    assert!(
        tokens.refused("tok-1", now).await,
        "the refused token is old: retry with the current one"
    );
    assert_eq!(tokens.get(&api, now).await.unwrap(), "tok-2");
    assert_eq!(api.calls("token"), 2);
}

#[tokio::test]
async fn a_failing_loader_is_asked_again_only_after_a_growing_wait() {
    let api = FakeInderes::new();
    *api.loader_down.lock().unwrap() = true;
    let tokens = Tokens::default();
    let now = at("2026-12-18T12:00:00Z");
    assert!(tokens.get(&api, now).await.is_err());
    assert!(tokens
        .get(&api, now + ChronoDuration::seconds(2))
        .await
        .is_err());
    assert_eq!(api.calls("token"), 1, "not asked again within 5 s");
    assert!(tokens
        .get(&api, now + ChronoDuration::seconds(6))
        .await
        .is_err());
    assert_eq!(api.calls("token"), 2);
    assert!(tokens
        .get(&api, now + ChronoDuration::seconds(12))
        .await
        .is_err());
    assert_eq!(api.calls("token"), 2, "the second wait is 10 s");
    *api.loader_down.lock().unwrap() = false;
    assert_eq!(
        tokens
            .get(&api, now + ChronoDuration::seconds(17))
            .await
            .unwrap(),
        "tok-1"
    );
}

#[test]
fn a_failing_company_waits_twice_as_long_per_failure_up_to_five_minutes() {
    let five = Duration::from_secs(5);
    assert_eq!(next_delay(five, 0), five);
    assert_eq!(next_delay(five, 1), Duration::from_secs(10));
    assert_eq!(next_delay(five, 2), Duration::from_secs(20));
    assert_eq!(next_delay(five, 5), Duration::from_secs(160));
    assert_eq!(next_delay(five, 6), MAX_BACKOFF);
    assert_eq!(next_delay(five, 40), MAX_BACKOFF);
    assert_eq!(next_delay(Duration::from_secs(60), 3), MAX_BACKOFF);
}

#[test]
fn first_polls_are_spread_evenly_across_the_interval() {
    let five = Duration::from_secs(5);
    let offsets: Vec<Duration> = (0..4).map(|i| start_offset(i, 4, five)).collect();
    assert_eq!(
        offsets,
        vec![
            Duration::ZERO,
            Duration::from_millis(1250),
            Duration::from_millis(2500),
            Duration::from_millis(3750)
        ]
    );
    assert_eq!(start_offset(0, 0, five), Duration::ZERO);
}

#[tokio::test]
async fn a_429_fails_the_poll_and_asks_every_company_to_pause_for_retry_after() {
    let api = FakeInderes::new();
    *api.list_status.lock().unwrap() = Some(429);
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "rate_limited");
    assert!(!p.succeeded());
    assert_eq!(p.rate_limited, Some(Duration::from_secs(30)));
    assert_eq!(api.calls("list"), 1, "a 429 is not retried at once");

    *api.list_status.lock().unwrap() = Some(503);
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:21:00Z").await;
    assert_eq!(p.outcome, "error");
    assert_eq!(p.rate_limited, None);
}

#[tokio::test]
async fn a_translation_that_is_gone_never_holds_the_watermark_back() {
    let api = FakeInderes::new();
    let mut main: serde_json::Value =
        serde_json::from_str(&fixture(&format!("publication_{NEWEST}.json"))).unwrap();
    main["translations"] = serde_json::json!({ "en": NEWEST, "da": DANISH });
    api.publications
        .lock()
        .unwrap()
        .insert(id(NEWEST), main.to_string());
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "ok");
    assert_eq!(
        ids(&p),
        vec![NEWEST],
        "the release is published without its 404 translation"
    );
    assert_eq!(state.watermark, Some(at("2026-12-18T12:17:18.314Z")));
    let fetched = api.calls("publication");
    let again = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert!(again.items.is_empty());
    assert_eq!(
        api.calls("publication"),
        fetched,
        "the missing translation is not asked for again"
    );
}

#[tokio::test]
async fn the_token_is_read_again_after_an_hour() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let now = at("2026-12-18T12:00:00Z");
    assert_eq!(tokens.get(&api, now).await.unwrap(), "tok-1");
    assert_eq!(
        tokens
            .get(&api, now + ChronoDuration::minutes(59))
            .await
            .unwrap(),
        "tok-1"
    );
    assert_eq!(
        tokens
            .get(&api, now + ChronoDuration::minutes(61))
            .await
            .unwrap(),
        "tok-2"
    );
}

#[tokio::test]
async fn a_changed_response_shape_is_invalid_and_never_panics() {
    let api = FakeInderes::new();
    *api.list.lock().unwrap() = r#"{"props":{"items":[]}}"#.into();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "invalid");
    assert!(p.items.is_empty());

    *api.list.lock().unwrap() = fixture("list_since.json");
    api.publications
        .lock()
        .unwrap()
        .insert(id(NEWEST), r#"{"unexpected":true}"#.into());
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert_eq!(p.outcome, "ok");
    assert!(p.items.is_empty(), "the unreadable release is skipped");
    assert_eq!(state.watermark, Some(at("2026-12-18T12:17:18.314Z")));
}

#[tokio::test]
async fn a_failed_text_request_leaves_the_release_for_the_next_poll() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-16T00:00:00Z"));
    api.failing.lock().unwrap().insert(id(DEC_17));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    assert_eq!(p.outcome, "error", "the 503 ends the poll");
    assert_eq!(ids(&p), vec![DEC_16]);
    assert_eq!(state.watermark, Some(at("2026-12-16T07:32:31.589Z")));

    api.failing.lock().unwrap().clear();
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:05Z").await;
    assert_eq!(ids(&p), vec![DEC_17, NEWEST], "read again at the next poll");
}

#[tokio::test]
async fn releases_are_emitted_as_mfn_company_announcements_keyed_by_company() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let mut p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    p.items[0].title = "Vestas – Interim Report, Third Quarter 2026".into();

    let (emitter, mut jobs) = Emitter::channel(8);
    let handling = Handling {
        emitter: Some(&emitter),
        ..Handling::default()
    };
    let mut seen = SeenSet::new(16);
    let received = at("2026-12-18T12:17:22Z");
    let handled = handle_inderes_items(
        p.items.clone(),
        received,
        &company().registered(),
        &mut seen,
        &handling,
    )
    .await;
    assert_eq!(handled.dispositions.len(), 1);
    let job = jobs.try_recv().unwrap();
    assert_eq!(job.key, "VWS:XCSE");
    assert_eq!(
        job.inderes_published_at,
        Some(at("2026-12-18T12:17:18.314Z"))
    );
    let e = &job.event;
    assert_eq!(e.event_type, "company_announcement", "never a report");
    assert_eq!(e.source, "mfn");
    assert_eq!(e.source_id, NEWEST);
    assert_eq!(
        e.occurred_at_unix_secs,
        at("2026-12-18T12:17:18Z").timestamp()
    );
    assert_eq!(e.url, "");
    assert!(e.tags.is_empty());
    assert_eq!(e.lang, "en");
    assert_eq!(e.company_name, "Vestas Wind Systems A/S");
    assert!(e.text.contains("43 MW"));
    assert!(e.report_kind.is_empty());

    let again = handle_inderes_items(
        p.items,
        received,
        &company().registered(),
        &mut seen,
        &handling,
    )
    .await;
    assert!(
        again.dispositions.is_empty(),
        "an id the socket or a poll had is not sent"
    );
    assert!(jobs.try_recv().is_err());
}

#[tokio::test]
async fn the_event_matches_the_one_mfns_copy_of_the_release_would_give() {
    let api = FakeInderes::new();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll(&api, &tokens, &mut state, "2026-12-18T12:20:00Z").await;
    let ours = announcement_event(&company().registered().as_company(), &p.items[0]);
    let mut mfn_copy = p.items[0].clone();
    mfn_copy.published_at = at("2026-12-18T12:17:18Z");
    mfn_copy.url = Some("https://mfn.se/ind/a/vestas-wind-systems/x-0ee68755".into());
    let theirs = announcement_event(&company().registered().as_company(), &mfn_copy);
    assert_eq!(
        SpecialEvent {
            url: String::new(),
            ..theirs
        },
        ours,
        "same source, id, instant in whole seconds, tags and language"
    );
}

fn copenhagen_with_christmas_eve_closed() -> Sessions {
    let exchange = Exchange {
        mic: "XCSE".into(),
        country: "DK".into(),
        timezone: chrono_tz::Europe::Copenhagen,
        open: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        close: NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        half_day_close: None,
    };
    let closed = [NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()]
        .into_iter()
        .collect();
    let calendar = Calendar::from_holidays(closed, Default::default()).unwrap();
    Sessions::new(vec![(exchange, calendar)])
}

#[test]
fn polls_are_fast_from_six_to_eleven_local_on_trading_days() {
    let s = copenhagen_with_christmas_eve_closed();
    let i = PollIntervals::default();
    let utc = |s: &str| at(s);
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-18T05:00:00Z")),
        i.active,
        "06:00 CET"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-18T04:59:59Z")),
        i.idle,
        "05:59 CET"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-18T21:59:59Z")),
        i.active,
        "22:59 CET"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-18T22:00:00Z")),
        i.idle,
        "23:00 CET"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-19T10:00:00Z")),
        i.idle,
        "Saturday"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2026-12-24T10:00:00Z")),
        i.idle,
        "holiday"
    );
    assert_eq!(
        interval(i, &s, "XCSE", utc("2027-01-04T10:00:00Z")),
        i.active,
        "a year the calendar does not cover: weekdays count"
    );
}

#[test]
fn without_calendars_weekdays_in_the_exchanges_time_zone_count() {
    let s = Sessions::default();
    assert!(
        in_polling_hours(&s, "XHEL", at("2026-12-18T04:30:00Z")),
        "06:30 EET"
    );
    assert!(
        !in_polling_hours(&s, "XHEL", at("2026-12-18T03:30:00Z")),
        "05:30 EET"
    );
    assert!(
        !in_polling_hours(&s, "XHEL", at("2026-12-20T10:00:00Z")),
        "Sunday"
    );
}

#[derive(Default)]
struct VecSink(Mutex<Vec<(String, SpecialEvent)>>);

#[async_trait]
impl EventSink for VecSink {
    async fn send(&self, key: &str, event: &SpecialEvent) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((key.to_string(), event.clone()));
        Ok(())
    }
}

#[test]
fn the_backfill_gap_allows_two_requests_a_second() {
    assert_eq!(BACKFILL_GAP, Duration::from_millis(500));
}

#[tokio::test]
async fn the_backfill_publishes_the_whole_history_one_request_per_gap() {
    let api = FakeInderes::new();
    let sink = VecSink::default();
    let gap = Duration::from_millis(40);
    let summary = backfill(&api, &company(), "en", &sink, gap).await.unwrap();
    let full = parse_list(&fixture("list_full.json")).unwrap();
    let press: Vec<&ListItem> = full.items.iter().filter(|i| !i.is_regulatory()).collect();
    assert_eq!(summary.listed, full.items.len() + full.cision.len());
    assert_eq!(summary.cision, 3, "the Cision copies are MFN's own items");
    assert_eq!(summary.published, press.len());
    assert_eq!(summary.regulatory, full.items.len() - press.len());
    assert_eq!(summary.failed, 0);
    assert_eq!(
        api.since.lock().unwrap().as_slice(),
        &[None],
        "one list, no startDate"
    );

    let sent = sink.0.lock().unwrap();
    assert_eq!(sent.len(), press.len());
    assert!(sent.iter().all(|(k, e)| k == "VWS:XCSE"
        && e.event_type == "company_announcement"
        && e.source == "mfn"));
    let times: Vec<i64> = sent.iter().map(|(_, e)| e.occurred_at_unix_secs).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "oldest first");

    let calls = api.calls.lock().unwrap();
    let requests: Vec<tokio::time::Instant> = calls
        .iter()
        .filter(|(k, _)| k != "token")
        .map(|(_, t)| *t)
        .collect();
    for window in requests.windows(2) {
        assert!(
            window[1] - window[0] >= gap,
            "requests are at least one gap apart: 2 a second with BACKFILL_GAP"
        );
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn watermarks_are_stored_per_company_and_never_move_back(pool: PgPool) {
    sqlx::query(
        "INSERT INTO companies (ticker, exchange_mic, currency, mfn_slug, inderes_widget_id, name) \
         VALUES ('VWS', 'XCSE', 'DKK', 'vestas-wind-systems', 'acme-widget', 'Vestas Wind Systems A/S'), \
                ('GOMX', 'FNSE', 'SEK', 'gomspace-group', NULL, NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let loaded = load_companies(&pool).await.unwrap();
    assert_eq!(
        loaded,
        vec![company()],
        "companies without a widget are untouched"
    );

    assert!(load_watermarks(&pool).await.unwrap().is_empty());
    let c = company();
    let t1 = at("2026-12-18T12:17:18.314Z");
    store_watermark(&pool, &c, t1, at("2026-12-18T12:20:00Z"))
        .await
        .unwrap();
    store_watermark(
        &pool,
        &c,
        at("2026-12-18T11:00:00Z"),
        at("2026-12-18T12:21:00Z"),
    )
    .await
    .unwrap();
    assert_eq!(
        load_watermarks(&pool).await.unwrap().get("VWS:XCSE"),
        Some(&t1)
    );

    let bad = sqlx::query("UPDATE companies SET inderes_widget_id = 'a b' WHERE ticker = 'GOMX'")
        .execute(&pool)
        .await;
    assert!(bad.is_err(), "a widget id must be URL-safe");
}

#[sqlx::test(migrations = "./migrations")]
async fn unregistering_a_company_drops_its_inderes_state(pool: PgPool) {
    sqlx::query(
        "INSERT INTO companies (ticker, exchange_mic, currency) VALUES ('VWS', 'XCSE', 'DKK')",
    )
    .execute(&pool)
    .await
    .unwrap();
    store_watermark(
        &pool,
        &company(),
        at("2026-12-18T12:00:00Z"),
        at("2026-12-18T12:00:00Z"),
    )
    .await
    .unwrap();
    crate::registry::delete_listings(&pool, &[("VWS".into(), "XCSE".into())])
        .await
        .unwrap();
    assert!(load_watermarks(&pool).await.unwrap().is_empty());
}

async fn inderes_server(retry_after: &str) -> wiremock::MockServer {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/widget"))
        .respond_with(ResponseTemplate::new(200).set_body_string(fixture("loader.js")))
        .mount(&server)
        .await;
    let mut list: serde_json::Value = serde_json::from_str(&fixture("list_since.json")).unwrap();
    list["props"]["publications"]
        .as_array_mut()
        .unwrap()
        .retain(|p| p["_id"] == NEWEST);
    Mock::given(method("GET"))
        .and(path("/widgetProps/PublicationArchive"))
        .respond_with(ResponseTemplate::new(200).set_body_string(list.to_string()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/widgetData"))
        .and(query_param("publicationId", NEWEST))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", retry_after))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/widgetData"))
        .and(query_param("publicationId", NEWEST))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(fixture(&format!("publication_{NEWEST}.json"))),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_429_from_inderes_pauses_and_the_release_is_published_at_the_next_poll() {
    let server = inderes_server("40").await;
    let api = crate::nordic::inderes::HttpInderes::new(
        &format!("{}/widget", server.uri()),
        &server.uri(),
        "nexus-test",
    )
    .unwrap();
    let tokens = Tokens::default();
    let mut state = CompanyState::resumed(at("2026-12-18T12:00:00Z"));
    let p = poll_company(
        &api,
        &tokens,
        &company(),
        &mut state,
        "en",
        at("2026-12-18T12:20:00Z"),
    )
    .await;
    assert_eq!(p.outcome, "rate_limited");
    assert_eq!(p.rate_limited, Some(Duration::from_secs(40)));
    assert!(p.items.is_empty());
    assert_eq!(
        state.watermark,
        Some(at("2026-12-18T12:00:00Z")),
        "a rate-limited release is not handled"
    );

    let p = poll_company(
        &api,
        &tokens,
        &company(),
        &mut state,
        "en",
        at("2026-12-18T12:21:00Z"),
    )
    .await;
    assert_eq!(p.outcome, "ok");
    assert_eq!(ids(&p), vec![NEWEST]);
}

#[tokio::test]
async fn the_backfill_waits_out_a_429_and_publishes_the_release() {
    let server = inderes_server("0").await;
    let api = crate::nordic::inderes::HttpInderes::new(
        &format!("{}/widget", server.uri()),
        &server.uri(),
        "nexus-test",
    )
    .unwrap();
    let sink = VecSink::default();
    let summary = backfill(&api, &company(), "en", &sink, Duration::from_millis(1))
        .await
        .unwrap();
    assert_eq!(summary.published, 1);
    assert_eq!(
        summary.failed, 0,
        "a 429 is waited out, not counted as failed"
    );
    assert_eq!(sink.0.lock().unwrap()[0].1.source_id, NEWEST);
}
