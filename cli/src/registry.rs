//! What `nexus register` and `nexus unregister` add around a
//! `TickerRegistration` (NEX-342): the sender headers of every message, and
//! the check that refuses a Nordic listing whose MFN slug or ISIN already
//! belongs to the same ticker on another MIC.

use anyhow::Result;
use model::generated::TickerRegistration;
use model::registry::{Listing, Origin};

/// The CLI's version: the crate version and, when built from a git checkout,
/// the commit (`0.0.0+1a2b3c4d5e6f`, `-dirty` with uncommitted changes); set
/// by `build.rs`.
pub const CLI_VERSION: &str = env!("NEXUS_CLI_VERSION");

/// `$USER@hostname` of whoever runs the CLI (`unknown` for a part it cannot read).
pub fn sender() -> String {
    let user = ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| model::registry::UNKNOWN.to_owned());
    format!("{}@{}", user.trim(), hostname())
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| model::registry::UNKNOWN.to_owned())
}

/// The arguments of a command that name one listing. Never a secret: only the
/// ticker as typed, `--mic` and the mapping overrides.
#[derive(Debug, Default, Clone)]
pub struct CommandArgs<'a> {
    /// The ticker as the user typed it, e.g. `ABC-B.ST`.
    pub input: &'a str,
    /// `--mic`, when given.
    pub mic: Option<&'a str>,
    /// `--mfn-slug`, when given.
    pub mfn_slug: Option<&'a str>,
    /// `--fi-issuer`, when given.
    pub fi_issuer: Option<&'a str>,
    /// `--isin`, when given.
    pub isin: Option<&'a str>,
}

impl CommandArgs<'_> {
    /// `<command> <input> [--mic M] [--mfn-slug S] [--fi-issuer "F"] [--isin I]`.
    pub fn render(&self, command: &str) -> String {
        let mut out = format!("{command} {}", self.input);
        for (flag, value) in [
            ("--mic", self.mic),
            ("--mfn-slug", self.mfn_slug),
            ("--fi-issuer", self.fi_issuer),
            ("--isin", self.isin),
        ] {
            if let Some(v) = value {
                if v.contains(char::is_whitespace) {
                    out.push_str(&format!(" {flag} \"{v}\""));
                } else {
                    out.push_str(&format!(" {flag} {v}"));
                }
            }
        }
        out
    }
}

/// The origin of a message this CLI sends for `command`.
pub fn origin(sender: &str, command: String) -> Origin {
    Origin {
        sender: Some(sender.to_owned()),
        cli_version: Some(CLI_VERSION.to_owned()),
        command: Some(command),
    }
}

/// Where the duplicate check reads the registered listings from.
pub trait RegisteredListings {
    /// Every listing whose last message on `company.tickers` is a registration.
    fn active(&self) -> Result<Vec<Listing>>;
}

/// The listings on `company.tickers`, replayed from the start like chronicle
/// does; no database.
pub struct KafkaRegistry<'a> {
    /// Kafka brokers.
    pub brokers: &'a str,
    /// The registry topic.
    pub topic: &'a str,
}

impl RegisteredListings for KafkaRegistry<'_> {
    fn active(&self) -> Result<Vec<Listing>> {
        Ok(model::registry::read_registrations(self.brokers, self.topic)?.active)
    }
}

/// Why a registration is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicate {
    /// The ticker being registered.
    pub ticker: String,
    /// The MIC it would be registered on.
    pub exchange_mic: String,
    /// The MIC of the listing that already has the mapping.
    pub existing_mic: String,
    /// `MFN slug <slug>` or `ISIN <isin>`.
    pub what: String,
}

impl std::fmt::Display for Duplicate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} already belongs to {}:{}, the same ticker on another MIC; not registering {}:{}. \
             Pass --mic {} to register it anyway (or --mic {} if you meant that listing).",
            self.what,
            self.ticker,
            self.existing_mic,
            self.ticker,
            self.exchange_mic,
            self.exchange_mic,
            self.existing_mic,
        )
    }
}

/// The registered listing with the same ticker on another MIC that already
/// has `msg`'s MFN slug or ISIN, if any.
pub fn duplicate_of(msg: &TickerRegistration, active: &[Listing]) -> Option<Duplicate> {
    let ticker = msg.ticker.trim().to_uppercase();
    let slug = Some(msg.mfn_slug.trim()).filter(|s| !s.is_empty());
    let isin = Some(msg.isin.trim()).filter(|s| !s.is_empty());
    active
        .iter()
        .filter(|l| l.ticker == ticker && l.exchange_mic != msg.exchange_mic)
        .find_map(|l| {
            let what = match (slug, isin) {
                (Some(s), _) if l.mappings.mfn_slug.as_deref() == Some(s) => {
                    format!("MFN slug {s}")
                }
                (_, Some(i))
                    if l.mappings
                        .isin
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(i)) =>
                {
                    format!("ISIN {i}")
                }
                _ => return None,
            };
            Some(Duplicate {
                ticker: ticker.clone(),
                exchange_mic: msg.exchange_mic.clone(),
                existing_mic: l.exchange_mic.clone(),
                what,
            })
        })
}

/// Whether `msg` needs the duplicate check: a Nordic listing whose MIC came
/// from Yahoo (no `--mic`) and that carries an MFN slug or an ISIN.
pub fn needs_check(msg: &TickerRegistration, mic_given: bool) -> bool {
    !mic_given
        && crate::lookup::is_nordic(&msg.exchange_mic)
        && (!msg.mfn_slug.trim().is_empty() || !msg.isin.trim().is_empty())
}

/// What [`refuse_duplicates`] returns: the messages to publish (each with what
/// travels with it) and the refused ones.
pub type Checked<T> = (Vec<(TickerRegistration, T)>, Vec<Duplicate>);

/// Splits `messages` into those to publish and those refused as duplicates.
/// Reads `registry` only when a message needs the check; an error reading it
/// is returned, so nothing is registered on a guess.
pub fn refuse_duplicates<T>(
    messages: Vec<(TickerRegistration, T)>,
    mic_given: bool,
    registry: &dyn RegisteredListings,
) -> Result<Checked<T>> {
    if !messages.iter().any(|(m, _)| needs_check(m, mic_given)) {
        return Ok((messages, Vec::new()));
    }
    let active = registry.active().map_err(|e| {
        anyhow::anyhow!(
            "could not read the registered listings to check for a duplicate listing, \
             so nothing was registered: {e:#}"
        )
    })?;
    let mut keep = Vec::with_capacity(messages.len());
    let mut refused = Vec::new();
    for (msg, extra) in messages {
        match needs_check(&msg, mic_given)
            .then(|| duplicate_of(&msg, &active))
            .flatten()
        {
            Some(dup) => refused.push(dup),
            None => keep.push((msg, extra)),
        }
    }
    Ok((keep, refused))
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::registry::replay;
    use std::cell::Cell;

    /// A registry replayed from given messages, counting its reads.
    struct FakeRegistry {
        log: Vec<TickerRegistration>,
        reads: Cell<usize>,
        fail: bool,
    }

    impl FakeRegistry {
        fn new(log: Vec<TickerRegistration>) -> Self {
            Self {
                log,
                reads: Cell::new(0),
                fail: false,
            }
        }
    }

    impl RegisteredListings for FakeRegistry {
        fn active(&self) -> Result<Vec<Listing>> {
            self.reads.set(self.reads.get() + 1);
            if self.fail {
                anyhow::bail!("broker down");
            }
            Ok(replay(self.log.clone()).active)
        }
    }

    fn reg(ticker: &str, mic: &str, slug: &str, isin: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: mic.into(),
            currency: "SEK".into(),
            mfn_slug: slug.into(),
            isin: isin.into(),
            ..Default::default()
        }
    }

    fn one(msg: TickerRegistration) -> Vec<(TickerRegistration, ())> {
        vec![(msg, ())]
    }

    #[test]
    fn a_slug_registered_on_xsto_refuses_the_same_ticker_on_fnse_without_mic() {
        let registry = FakeRegistry::new(vec![reg("ABC-B", "XSTO", "abc", "")]);
        let (keep, refused) =
            refuse_duplicates(one(reg("ABC-B", "FNSE", "abc", "")), false, &registry).unwrap();
        assert!(keep.is_empty());
        assert_eq!(refused.len(), 1);
        let message = refused[0].to_string();
        assert!(
            message.contains("MFN slug abc already belongs to ABC-B:XSTO"),
            "{message}"
        );
        assert!(
            message.contains("Pass --mic FNSE to register it anyway"),
            "{message}"
        );
    }

    #[test]
    fn with_mic_the_same_registration_is_accepted_without_reading_kafka() {
        let registry = FakeRegistry::new(vec![reg("ABC-B", "XSTO", "abc", "")]);
        let (keep, refused) =
            refuse_duplicates(one(reg("ABC-B", "FNSE", "abc", "")), true, &registry).unwrap();
        assert_eq!(keep.len(), 1);
        assert!(refused.is_empty());
        assert_eq!(registry.reads.get(), 0);
    }

    #[test]
    fn an_isin_on_another_mic_is_a_duplicate_too() {
        let registry = FakeRegistry::new(vec![reg("ABC-B", "XSTO", "", "SE0000000001")]);
        let (_, refused) = refuse_duplicates(
            one(reg("abc-b", "FNSE", "", "se0000000001")),
            false,
            &registry,
        )
        .unwrap();
        assert_eq!(refused[0].what, "ISIN se0000000001");
        assert_eq!(refused[0].existing_mic, "XSTO");
    }

    #[test]
    fn other_tickers_same_mic_unregistered_and_us_listings_pass() {
        let unregistered = TickerRegistration {
            unregister: true,
            ..reg("GONE", "XSTO", "", "")
        };
        let registry = FakeRegistry::new(vec![
            reg("ABC-A", "XSTO", "abc", "SE0000000001"),
            reg("ABC-B", "FNSE", "abc", "SE0000000002"),
            reg("GONE", "XSTO", "gone", ""),
            unregistered,
        ]);
        let messages = vec![
            (
                reg("ABC-B", "FNSE", "abc", "SE0000000002"),
                "same listing again",
            ),
            (
                reg("ABC-B", "FNSE", "abc", "SE0000000001"),
                "other ticker has it",
            ),
            (reg("GONE", "FNSE", "gone", ""), "the other is unregistered"),
            (reg("AAPL", "XNAS", "", ""), "not nordic"),
        ];
        let (keep, refused) = refuse_duplicates(messages, false, &registry).unwrap();
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(keep.len(), 4);
    }

    #[test]
    fn a_registry_that_cannot_be_read_refuses_everything() {
        let mut registry = FakeRegistry::new(Vec::new());
        registry.fail = true;
        let error = refuse_duplicates(one(reg("ABC-B", "FNSE", "abc", "")), false, &registry)
            .unwrap_err()
            .to_string();
        assert!(error.contains("nothing was registered"), "{error}");
        assert!(error.contains("broker down"), "{error}");

        let (keep, _) =
            refuse_duplicates(one(reg("AAPL", "XNAS", "", "")), false, &registry).unwrap();
        assert_eq!(
            keep.len(),
            1,
            "a listing that needs no check never reads Kafka"
        );
    }

    #[test]
    fn the_command_names_the_listing_and_nothing_else() {
        let args = CommandArgs {
            input: "ABC-B.ST",
            mic: Some("XSTO"),
            mfn_slug: Some("abc"),
            fi_issuer: Some("ABC AB"),
            isin: None,
        };
        assert_eq!(
            args.render("register"),
            "register ABC-B.ST --mic XSTO --mfn-slug abc --fi-issuer \"ABC AB\""
        );
        let plain = CommandArgs {
            input: "ABC-B",
            ..CommandArgs::default()
        };
        assert_eq!(plain.render("unregister"), "unregister ABC-B");
    }

    #[test]
    fn the_origin_carries_sender_version_and_command() {
        let o = origin("ops@mini", "unregister ABC-B --mic FNSE".into());
        assert_eq!(o.sender.as_deref(), Some("ops@mini"));
        assert_eq!(o.cli_version.as_deref(), Some(CLI_VERSION));
        assert!(CLI_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert_eq!(o.command.as_deref(), Some("unregister ABC-B --mic FNSE"));
        let s = sender();
        assert!(
            s.contains('@') && !s.starts_with('@') && !s.ends_with('@'),
            "{s}"
        );
    }
}
