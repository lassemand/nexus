//! The event-driven refresh of the `board` and `management` sections: a
//! `company_announcement` on `special.events` that reads like a change of the
//! board or the management queues a `section` run for that section.
//!
//! The patterns are in code, per language (sv, da, fi, en), never per company.
//! An announcement matches a section when a **role** of the section and a
//! **change** (appoints, resigns, steps down, a new ...) are near each other, in
//! either order, and no auditor is named between them. The board's roles are
//! the ways a person is on it (board member, chair, "to the board"), because
//! "the board appoints" or "the board proposes a dividend" says nothing about
//! the board changing; the bare word counts only after "new". Words are compared as
//! lower-case stems (`utse` matches `utser` and `utsett`); a stem of three
//! letters or fewer must be the whole word (`vd`, `ceo`), and so must a stem
//! written with a trailing `$` (`join$`, which must not match `joint`).
//!
//! The matching is deliberately simple. A false match costs one run of the
//! dynamic Job, capped at one per company, section and day; a miss is caught at
//! the company's next scheduled refresh.

use std::sync::Arc;

use async_trait::async_trait;
use model::generated::SpecialEvent;
use prost::Message;
use tokio::sync::Notify;
use tracing::{info, warn};

use super::consumer::{consume, PayloadHandler};
use super::queue::Enqueued;
use super::runs::{ProfileKind, Trigger};
use crate::clock::Clock;
use crate::metrics;
use crate::schedule::SignalSchedule;
use crate::store::Store;

/// The Kafka consumer group of the event-driven refresh, apart from the
/// release path's group.
pub const EVENTS_GROUP: &str = "analyst-profile-events";
/// How many words apart a role and a change may be.
pub const NEARBY_WORDS: usize = 8;
/// The most words of an announcement that are read.
pub const MAX_WORDS: usize = 20_000;

/// A role, as the words it is written with; each is a stem.
type Role = &'static [&'static str];

struct Language {
    management: &'static [Role],
    board: &'static [Role],
    board_if_new: &'static [Role],
    changes: &'static [Role],
    new_words: &'static [&'static str],
    excluded: &'static [&'static str],
}

const LANGUAGES: &[Language] = &[
    Language {
        management: &[
            &["ceo"],
            &["cfo"],
            &["coo"],
            &["cto"],
            &["chief", "executive"],
            &["chief", "financial"],
            &["chief", "operating"],
            &["managing", "director"],
            &["president"],
            &["management", "team"],
            &["executive", "management"],
            &["executive", "committee"],
            &["group", "management"],
        ],
        board: &[
            &["board", "member"],
            &["board", "director"],
            &["member", "of", "the", "board"],
            &["to", "the", "board"],
            &["on", "the", "board"],
            &["from", "the", "board"],
            &["chair"],
        ],
        board_if_new: &[&["board"]],
        changes: &[
            &["appoint"],
            &["resign"],
            &["step", "down"],
            &["steps", "down"],
            &["stepping", "down"],
            &["depart$"],
            &["departs$"],
            &["departed$"],
            &["departing$"],
            &["departure$"],
            &["succeed"],
            &["retire$"],
            &["retires$"],
            &["retired$"],
            &["retiring$"],
            &["nominat"],
            &["elect$"],
            &["elected$"],
            &["electing$"],
            &["election$"],
            &["leav"],
            &["join$"],
            &["joins$"],
            &["joined$"],
            &["joining$"],
            &["exit"],
            &["replac"],
            &["dismiss"],
        ],
        new_words: &["new", "interim", "acting", "incoming", "outgoing"],
        excluded: &["auditor", "auditors"],
    },
    Language {
        management: &[
            &["vd"],
            &["verkställande", "direktör"],
            &["koncernchef"],
            &["ekonomichef"],
            &["finanschef"],
            &["ledningsgrupp"],
            &["koncernledning"],
            &["företagsledning"],
            &["ceo"],
            &["cfo"],
        ],
        board: &[
            &["styrelseledam"],
            &["styrelseordförande"],
            &["ordförande", "i", "styrelsen"],
            &["ledam"],
            &["till", "styrelsen"],
            &["ur", "styrelsen"],
            &["från", "styrelsen"],
        ],
        board_if_new: &[&["styrelse"]],
        changes: &[
            &["utnämn"],
            &["utse"],
            &["utsett"],
            &["tillsätt"],
            &["avgå"],
            &["avgår"],
            &["avgått"],
            &["lämna"],
            &["avsked"],
            &["tillträd"],
            &["efterträd"],
            &["rekryter"],
            &["slutar"],
            &["pensionerar$"],
            &["pensioneras$"],
            &["pensionering$"],
            &["nominer"],
            &["invald"],
            &["invälj"],
        ],
        new_words: &["ny", "nye", "ytterligare", "tillförordnad", "konstituerad"],
        excluded: &["revisor", "revisorer", "revisionsbolag"],
    },
    Language {
        management: &[
            &["adm", "direktør"],
            &["administrerende", "direktør"],
            &["koncerndirektør"],
            &["finansdirektør"],
            &["direktion"],
            &["koncernledelse"],
            &["økonomichef"],
            &["finanschef"],
            &["cfo"],
            &["ceo"],
        ],
        board: &[
            &["bestyrelsesmed"],
            &["bestyrelsesformand"],
            &["formand"],
            &["medlem", "af", "bestyrelsen"],
            &["til", "bestyrelsen"],
            &["fra", "bestyrelsen"],
            &["ud", "af", "bestyrelsen"],
        ],
        board_if_new: &[&["bestyrelse"]],
        changes: &[
            &["udnævn"],
            &["ansæt"],
            &["fratræd"],
            &["træder"],
            &["forlader"],
            &["afgår"],
            &["efterfølg"],
            &["tiltræd"],
            &["udtræd"],
            &["pensionerer$"],
            &["pensioneres$"],
            &["pensionering$"],
            &["indvalg"],
            &["nominer"],
            &["valgt"],
        ],
        new_words: &["ny", "nye", "nyt", "midlertidig"],
        excluded: &["revisor", "revisorer", "revisionsfirma"],
    },
    Language {
        management: &[
            &["toimitusjohtaja"],
            &["talousjohtaja"],
            &["konsernijohtaja"],
            &["johtoryhm"],
            &["cfo"],
            &["ceo"],
        ],
        board: &[
            &["hallituksen", "puheenjohtaja"],
            &["hallituksen", "jäsen"],
            &["hallitukseen"],
            &["hallituksesta"],
            &["puheenjohtaja"],
        ],
        board_if_new: &[&["hallitu"]],
        changes: &[
            &["nimit"],
            &["valit"],
            &["valitsee"],
            &["eroa"],
            &["erota"],
            &["siirty"],
            &["jättä"],
            &["seuraaja"],
            &["aloitt"],
            &["eläkkee"],
        ],
        new_words: &["uusi", "uuden", "uudeksi", "uutta", "väliaikainen"],
        excluded: &["tilintarkasta"],
    },
];

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(MAX_WORDS)
        .map(str::to_lowercase)
        .collect()
}

fn stem_matches(stem: &str, word: &str) -> bool {
    if let Some(whole) = stem.strip_suffix('$') {
        word == whole
    } else if stem.chars().count() <= 3 {
        word == stem
    } else {
        word.starts_with(stem)
    }
}

fn phrase_at(phrase: Role, words: &[String], at: usize) -> bool {
    at + phrase.len() <= words.len()
        && phrase
            .iter()
            .enumerate()
            .all(|(offset, stem)| stem_matches(stem, &words[at + offset]))
}

fn phrases_at(phrases: &[Role], words: &[String], at: usize) -> Option<usize> {
    phrases
        .iter()
        .find(|phrase| phrase_at(phrase, words, at))
        .map(|phrase| phrase.len())
}

fn matches_section(
    language: &Language,
    roles: &[Role],
    roles_if_new: &[Role],
    words: &[String],
) -> bool {
    for at in 0..words.len() {
        let new_before = at > 0 && language.new_words.contains(&words[at - 1].as_str());
        let role_len = phrases_at(roles, words, at).or_else(|| {
            if new_before {
                phrases_at(roles_if_new, words, at)
            } else {
                None
            }
        });
        let Some(role_len) = role_len else {
            continue;
        };
        let from = at.saturating_sub(NEARBY_WORDS);
        let to = (at + role_len + NEARBY_WORDS).min(words.len());
        if words[from..to].iter().any(|word| {
            language
                .excluded
                .iter()
                .any(|stem| stem_matches(stem, word))
        }) {
            continue;
        }
        let change_nearby = (from..to)
            .filter(|index| *index < at || *index >= at + role_len)
            .any(|index| phrases_at(language.changes, words, index).is_some());
        if new_before || change_nearby {
            return true;
        }
    }
    false
}

/// The sections (`board`, `management`) an announcement reads like a change of.
pub fn sections_for(title: &str, text: &str) -> Vec<&'static str> {
    let combined = format!("{title}\n{text}");
    let words = words(&combined);
    let mut sections = Vec::new();
    if LANGUAGES
        .iter()
        .any(|l| matches_section(l, l.board, l.board_if_new, &words))
    {
        sections.push("board");
    }
    if LANGUAGES
        .iter()
        .any(|l| matches_section(l, l.management, &[], &words))
    {
        sections.push("management");
    }
    sections
}

/// What became of one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventOutcome {
    /// Not a company announcement, or not usable; the reason says why.
    Ignored(&'static str),
    /// An announcement that does not read like a board or management change.
    NoMatch,
    /// A matching announcement; each section's result.
    Matched(Vec<(&'static str, Enqueued)>),
    /// A matching announcement of a company that is not registered.
    NotRegistered,
}

/// Queues section runs for board and management changes.
pub struct EventRefresh {
    store: Store,
    signal: SignalSchedule,
    clock: Arc<dyn Clock>,
    wake: Arc<Notify>,
    replay_max_age: std::time::Duration,
}

impl EventRefresh {
    /// A handler queueing into `store`, reading companies from `signal`, waking
    /// the profile scheduler through `wake`.
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        clock: Arc<dyn Clock>,
        wake: Arc<Notify>,
    ) -> EventRefresh {
        EventRefresh {
            store,
            signal,
            clock,
            wake,
            replay_max_age: crate::replay::DEFAULT_REPLAY_MAX_AGE,
        }
    }

    /// Sets `REPLAY_MAX_AGE`: an announcement published longer ago than this
    /// when consumed queues no section run.
    pub fn with_replay_max_age(mut self, replay_max_age: std::time::Duration) -> EventRefresh {
        self.replay_max_age = replay_max_age;
        self
    }

    /// Handles one `special.events` message. At most one run per company,
    /// section and (UTC) day is queued, however many announcements and language
    /// copies match.
    pub async fn on_event(&self, payload: &[u8]) -> Result<EventOutcome, sqlx::Error> {
        let Ok(event) = SpecialEvent::decode(payload) else {
            return Ok(EventOutcome::Ignored("undecodable"));
        };
        if event.event_type != "company_announcement" {
            return Ok(EventOutcome::Ignored("event_type"));
        }
        let (ticker, mic) = (event.ticker.trim(), event.exchange_mic.trim());
        if ticker.is_empty() || mic.is_empty() {
            return Ok(EventOutcome::Ignored("invalid"));
        }
        let now = self.clock.now();
        if let Some(published) = (event.occurred_at_unix_secs > 0)
            .then(|| chrono::DateTime::from_timestamp(event.occurred_at_unix_secs, 0))
            .flatten()
        {
            if crate::replay::too_old(now, published, self.replay_max_age) {
                metrics::profile_event_trigger("too_old");
                return Ok(EventOutcome::Ignored("too_old"));
            }
        }
        let sections = sections_for(&event.description, &event.text);
        if sections.is_empty() {
            return Ok(EventOutcome::NoMatch);
        }
        if !self.signal.allows(ticker, mic) || !self.signal.is_registered(ticker, mic).await? {
            metrics::profile_event_trigger("not_registered");
            return Ok(EventOutcome::NotRegistered);
        }
        let day = now.format("%Y-%m-%d").to_string();
        let mut results = Vec::new();
        for section in sections {
            let queued = self
                .store
                .enqueue_profile_run(
                    ticker,
                    mic,
                    &ProfileKind::Section(section.to_owned()),
                    Trigger::Event,
                    Some(&day),
                    now,
                )
                .await?;
            match queued {
                Enqueued::Queued(id) => {
                    metrics::profile_event_trigger("queued");
                    info!(run_id = id, %ticker, exchange_mic = %mic, section, news_id = %event.source_id, "section refresh queued by an announcement");
                    self.wake.notify_one();
                }
                Enqueued::AlreadyActive(_) => metrics::profile_event_trigger("already_active"),
                Enqueued::AlreadyFired => metrics::profile_event_trigger("capped"),
            }
            results.push((section, queued));
        }
        Ok(EventOutcome::Matched(results))
    }
}

#[async_trait]
impl PayloadHandler for EventRefresh {
    async fn handle(&self, payload: &[u8]) -> Result<(), sqlx::Error> {
        self.on_event(payload).await.map(|_| ())
    }
}

/// Consumes `topic` in the `analyst-profile-events` group (from the latest
/// offset) until `shutdown` completes.
pub async fn run_event_consumer(
    brokers: &str,
    topic: &str,
    refresh: &EventRefresh,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), rdkafka::error::KafkaError> {
    if let Err(error) = consume(brokers, topic, EVENTS_GROUP, refresh, shutdown).await {
        warn!(%error, "profile event consumer stopped");
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sections(title: &str, text: &str) -> Vec<&'static str> {
        sections_for(title, text)
    }

    #[test]
    fn management_changes_are_found_in_every_language() {
        let cases = [
            ("Acme appoints new CFO", ""),
            ("Acme: CEO steps down", ""),
            (
                "",
                "The board has appointed Jane Doe as Chief Financial Officer.",
            ),
            ("Interim CEO appointed", ""),
            ("Jane Doe joins Acme as CFO", ""),
            ("Acme's CEO retires after ten years", ""),
            (
                "CEO departs",
                "The departure of the CEO was announced today.",
            ),
            ("Acme's CFO has resigned", ""),
            (
                "Svensson pensionerar sig",
                "VD Svensson pensionerar sig i vår.",
            ),
            ("Adm. direktør pensionerer sig", ""),
            ("Acme utser ny verkställande direktör", ""),
            ("VD lämnar bolaget", ""),
            ("Ny CFO tillträder i mars", ""),
            (
                "Acme: Ändring i koncernledningen",
                "Ekonomichefen avgår efter fem år.",
            ),
            ("Acme udnævner ny administrerende direktør", ""),
            ("CFO fratræder", ""),
            ("", "Adm. direktør Jens Hansen forlader selskabet."),
            ("Acme nimittää uuden toimitusjohtajan", ""),
            ("Toimitusjohtaja eroaa", ""),
            ("", "Talousjohtaja siirtyy eläkkeelle."),
        ];
        for (title, text) in cases {
            assert_eq!(
                sections(title, text),
                vec!["management"],
                "{title:?} {text:?}"
            );
        }
    }

    #[test]
    fn board_changes_are_found_in_every_language() {
        let cases = [
            ("Board member resigns", ""),
            (
                "Acme elects a new chair",
                "The chair was elected at the meeting.",
            ),
            (
                "Election of board members",
                "The members of the board were elected.",
            ),
            ("Acme: Chair of the board to leave", ""),
            ("", "The nomination committee proposes a new board member."),
            ("Styrelseledamot avgår", ""),
            ("Valberedningens förslag till ny styrelse", ""),
            ("Acme: Ny styrelseordförande", ""),
            ("Bestyrelsesformand træder tilbage", ""),
            ("Ny bestyrelse udnævnt", ""),
            ("Hallituksen puheenjohtaja valittu", ""),
            ("Hallitukseen nimitetään uusi jäsen", ""),
            ("Hallituksen jäsen eroaa", ""),
        ];
        for (title, text) in cases {
            assert_eq!(sections(title, text), vec!["board"], "{title:?} {text:?}");
        }
    }

    #[test]
    fn one_announcement_can_change_both_sections() {
        assert_eq!(
            sections("Board appoints new CEO and the chair steps down", ""),
            vec!["board", "management"]
        );
        assert_eq!(
            sections("Styrelsen utser ny VD och ordförande i styrelsen avgår", ""),
            vec!["board", "management"]
        );
    }

    #[test]
    fn announcements_that_are_not_changes_do_not_match() {
        let negatives = [
            ("Acme publishes its interim report", ""),
            (
                "CEO comments on the third quarter",
                "Our CEO said demand was stable.",
            ),
            (
                "Board approves dividend",
                "The board proposes a dividend of 2 per share.",
            ),
            (
                "Acme appoints new auditor",
                "Ernst has been appointed as the new auditor.",
            ),
            ("Acme appoints a new distributor in Asia", ""),
            (
                "Kallelse till årsstämma",
                "Styrelsen kallar till årsstämma den 10 maj.",
            ),
            ("Styrelsen har beslutat om utdelning", ""),
            (
                "VD kommenterar rapporten",
                "Vår VD säger att efterfrågan var stabil.",
            ),
            ("Bestyrelsen indkalder til generalforsamling", ""),
            ("Direktionen kommenterer regnskabet", ""),
            ("Hallitus päätti osingosta", ""),
            ("Toimitusjohtaja kommentoi tulosta", ""),
            ("Acme wins a major order", "The order is worth 40 MSEK."),
            (
                "Notice of results presentation",
                "The CEO and CFO will present the results.",
            ),
            (
                "Revisorsbyte",
                "Styrelsen föreslår att bolaget utser Ernst till revisor.",
            ),
        ];
        for (title, text) in negatives {
            assert!(sections(title, text).is_empty(), "{title:?} {text:?}");
        }
    }

    #[test]
    fn a_role_and_a_change_far_apart_do_not_match() {
        let filler = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda";
        let text =
            format!("The CEO presented the results. {filler} Later the company appoints a bank.");
        assert!(sections("", &text).is_empty());
        assert_eq!(
            sections("", "The CEO resigns."),
            vec!["management"],
            "the same words next to each other do"
        );
    }

    #[test]
    fn short_stems_must_be_whole_words() {
        assert!(sections("Provide updates", "The vdx board notes").is_empty());
        assert_eq!(sections("VD avgår", ""), vec!["management"]);
        assert!(sections("Vdn avgår", "").is_empty(), "`vd` is not a prefix");
        assert!(sections("Ceos resign", "").is_empty());
    }

    #[test]
    fn case_and_punctuation_do_not_matter() {
        assert_eq!(
            sections("ACME: THE CEO, MR. DOE, RESIGNS!", ""),
            vec!["management"]
        );
        assert_eq!(
            sections("Verkställande Direktören Avgår", ""),
            vec!["management"]
        );
    }

    #[test]
    fn an_empty_or_huge_text_is_fine() {
        assert!(sections("", "").is_empty());
        let huge = "word ".repeat(100_000);
        assert!(sections("", &huge).is_empty());
    }
}
