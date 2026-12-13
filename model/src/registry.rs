//! The company registry on `company.tickers`.
//!
//! `nexus register` publishes a `TickerRegistration` per listing, and
//! `nexus unregister` the same message with `unregister` set. The topic has one
//! partition, so every reader sees the messages in log order, and the last
//! message for a `ticker:MIC` decides whether that listing is registered
//! ([`replay`]). A registration after an unregistration is a real
//! re-registration and brings the listing back.
//!
//! Since NEX-342 the CLI stamps every message with three Kafka headers
//! ([`Origin`]): who sent it, the CLI's version and the command. A message
//! without them (every message before that change) is still applied; its
//! sender reads `unknown`.
//!
//! With the `kafka` feature, [`read_registrations`] replays the topic from the
//! start, without a consumer group.

use std::collections::BTreeMap;

use crate::asset::mic;
use crate::generated::TickerRegistration;

/// Default topic `nexus register` publishes to.
pub const TICKERS_TOPIC: &str = "company.tickers";

/// Header naming who sent a message: `$USER@hostname`.
pub const SENDER_HEADER: &str = "nexus-sender";
/// Header with the version of the `nexus` CLI that sent a message.
pub const CLI_VERSION_HEADER: &str = "nexus-cli-version";
/// Header with the command that sent a message, e.g. `register ABC-B.ST --mic XSTO`.
pub const COMMAND_HEADER: &str = "nexus-command";

/// What a reader logs for a header the message does not carry.
pub const UNKNOWN: &str = "unknown";

/// Where a registry message came from, read from its headers. `None` means the
/// message did not carry that header.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Origin {
    /// `$USER@hostname` of the sender.
    pub sender: Option<String>,
    /// Version of the `nexus` CLI that sent it.
    pub cli_version: Option<String>,
    /// The command, with the arguments that name the listing.
    pub command: Option<String>,
}

impl Origin {
    /// Reads the three headers from `(key, value)` pairs; other keys are
    /// ignored, and an empty or non-UTF-8 value counts as absent.
    pub fn from_headers<'a, I>(headers: I) -> Self
    where
        I: IntoIterator<Item = (&'a str, Option<&'a [u8]>)>,
    {
        let mut origin = Origin::default();
        for (key, value) in headers {
            let slot = match key {
                SENDER_HEADER => &mut origin.sender,
                CLI_VERSION_HEADER => &mut origin.cli_version,
                COMMAND_HEADER => &mut origin.command,
                _ => continue,
            };
            *slot = value
                .and_then(|v| std::str::from_utf8(v).ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
        }
        origin
    }

    /// The headers to send, as `(key, value)` pairs, for the fields that are set.
    pub fn headers(&self) -> Vec<(&'static str, &str)> {
        [
            (SENDER_HEADER, &self.sender),
            (CLI_VERSION_HEADER, &self.cli_version),
            (COMMAND_HEADER, &self.command),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (k, v)))
        .collect()
    }

    /// The sender, or `unknown`.
    pub fn sender(&self) -> &str {
        self.sender.as_deref().unwrap_or(UNKNOWN)
    }

    /// The CLI version, or `unknown`.
    pub fn cli_version(&self) -> &str {
        self.cli_version.as_deref().unwrap_or(UNKNOWN)
    }

    /// The command, or `unknown`.
    pub fn command(&self) -> &str {
        self.command.as_deref().unwrap_or(UNKNOWN)
    }
}

#[cfg(feature = "kafka")]
impl Origin {
    /// Reads the origin from a Kafka message's headers (none: everything unknown).
    pub fn from_kafka<H: rdkafka::message::Headers>(headers: Option<&H>) -> Self {
        match headers {
            Some(h) => Self::from_headers(h.iter().map(|h| (h.key, h.value))),
            None => Self::default(),
        }
    }

    /// The Kafka headers to send with a message.
    pub fn to_kafka(&self) -> rdkafka::message::OwnedHeaders {
        self.headers()
            .into_iter()
            .fold(rdkafka::message::OwnedHeaders::new(), |h, (key, value)| {
                h.insert(rdkafka::message::Header {
                    key,
                    value: Some(value),
                })
            })
    }
}

/// A received registry message with its origin.
#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    /// The message.
    pub registration: TickerRegistration,
    /// Its headers.
    pub origin: Origin,
}

impl From<TickerRegistration> for Received {
    fn from(registration: TickerRegistration) -> Self {
        Self {
            registration,
            origin: Origin::default(),
        }
    }
}

/// A listing as registered on `company.tickers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Uppercase ticker symbol, e.g. `GOMX`.
    pub ticker: String,
    /// ISO 10383 MIC, e.g. `FNSE`.
    pub exchange_mic: String,
    /// ISO 4217 trading currency, e.g. `SEK`.
    pub currency: String,
    /// Source mappings sent with the registration.
    pub mappings: Mappings,
}

/// Source mappings a registration may carry. `None` means "not given".
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Mappings {
    /// Display name.
    pub name: Option<String>,
    /// Slug of the company page on MFN.
    pub mfn_slug: Option<String>,
    /// Issuer name in Finansinspektionen's insider register.
    pub fi_issuer: Option<String>,
    /// ISIN of the listing.
    pub isin: Option<String>,
}

fn given(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Mappings {
    /// The mappings a registration gives.
    pub fn from_registration(r: &TickerRegistration) -> Self {
        Self {
            name: given(&r.name),
            mfn_slug: given(&r.mfn_slug),
            fi_issuer: given(&r.fi_issuer),
            isin: given(&r.isin),
        }
    }

    /// Whether no mapping is given.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.mfn_slug.is_none()
            && self.fi_issuer.is_none()
            && self.isin.is_none()
    }

    /// Takes every mapping `newer` gives; keeps the others.
    fn overlay(&mut self, newer: Mappings) {
        if newer.name.is_some() {
            self.name = newer.name;
        }
        if newer.mfn_slug.is_some() {
            self.mfn_slug = newer.mfn_slug;
        }
        if newer.fi_issuer.is_some() {
            self.fi_issuer = newer.fi_issuer;
        }
        if newer.isin.is_some() {
            self.isin = newer.isin;
        }
    }
}

/// Uppercase ticker and MIC (`XNAS` when none was sent) of a registration,
/// or `None` without a ticker.
pub fn listing_key(r: &TickerRegistration) -> Option<(String, String)> {
    let ticker = r.ticker.trim().to_uppercase();
    if ticker.is_empty() {
        return None;
    }
    let exchange_mic = if r.exchange_mic.is_empty() {
        mic::XNAS.to_string()
    } else {
        r.exchange_mic.clone()
    };
    Some((ticker, exchange_mic))
}

impl Listing {
    fn is(&self, ticker: &str, exchange_mic: &str) -> bool {
        self.ticker == ticker && self.exchange_mic == exchange_mic
    }

    /// Normalises a registration the same way signal does: uppercase ticker,
    /// `XNAS` when no MIC was sent, currency derived from the MIC when absent.
    /// Returns `None` for a registration without a ticker, or without a
    /// currency on a MIC whose currency is unknown (logged).
    pub fn from_registration(r: &TickerRegistration) -> Option<Self> {
        let (ticker, exchange_mic) = listing_key(r)?;
        let currency = if r.currency.is_empty() {
            match mic::currency(&exchange_mic) {
                Some(c) => c.to_string(),
                None => {
                    tracing::warn!(
                        ticker = %ticker,
                        exchange_mic = %exchange_mic,
                        "skipping registration: no currency given and MIC has no known currency"
                    );
                    return None;
                }
            }
        } else {
            r.currency.clone()
        };
        Some(Self {
            ticker,
            exchange_mic,
            currency,
            mappings: Mappings::from_registration(r),
        })
    }
}

/// The outcome of replaying `company.tickers`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Registrations {
    /// Listings whose last message is a registration, in first-registered order.
    pub active: Vec<Listing>,
    /// `(ticker, exchange_mic)` of listings whose last message is an unregistration.
    pub withdrawn: Vec<(String, String)>,
    /// The origin of the last message per `(ticker, exchange_mic)`.
    pub origins: BTreeMap<(String, String), Origin>,
}

impl Registrations {
    /// The distinct tickers of the active listings, sorted.
    pub fn tickers(&self) -> Vec<String> {
        let mut tickers: Vec<String> = self.active.iter().map(|l| l.ticker.clone()).collect();
        tickers.sort();
        tickers.dedup();
        tickers
    }

    /// The origin of the last message for a listing (unknown when none).
    pub fn origin(&self, ticker: &str, exchange_mic: &str) -> Origin {
        self.origins
            .get(&(ticker.to_owned(), exchange_mic.to_owned()))
            .cloned()
            .unwrap_or_default()
    }
}

/// Replays registrations in log order. The last message for a listing wins;
/// a repeated registration keeps the first one's currency and adds the
/// mappings it gives.
pub fn replay<I, R>(messages: I) -> Registrations
where
    I: IntoIterator<Item = R>,
    R: Into<Received>,
{
    let mut out = Registrations::default();
    for message in messages {
        let Received {
            registration: r,
            origin,
        } = message.into();
        if r.unregister {
            let Some((ticker, exchange_mic)) = listing_key(&r) else {
                continue;
            };
            out.active.retain(|l| !l.is(&ticker, &exchange_mic));
            let key = (ticker, exchange_mic);
            if !out.withdrawn.contains(&key) {
                out.withdrawn.push(key.clone());
            }
            out.origins.insert(key, origin);
        } else if let Some(listing) = Listing::from_registration(&r) {
            out.withdrawn.retain(|(t, m)| !listing.is(t, m));
            out.origins.insert(
                (listing.ticker.clone(), listing.exchange_mic.clone()),
                origin,
            );
            match out
                .active
                .iter_mut()
                .find(|l| l.is(&listing.ticker, &listing.exchange_mic))
            {
                Some(existing) => existing.mappings.overlay(listing.mappings),
                None => out.active.push(listing),
            }
        }
    }
    out
}

/// Reads every message on partition 0 of `topic`, from the start, with its
/// headers, and [`replay`]s them.
///
/// Blocking: call it through `spawn_blocking` from async code. Uses manual
/// assignment and never commits, so there is no consumer-group state.
#[cfg(feature = "kafka")]
pub fn read_registrations(brokers: &str, topic: &str) -> anyhow::Result<Registrations> {
    use anyhow::Context;
    use prost::Message as _;
    use rdkafka::consumer::{BaseConsumer, Consumer};
    use rdkafka::{ClientConfig, Message as _, Offset, TopicPartitionList};
    use std::time::{Duration, Instant};

    let consumer: BaseConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set("group.id", format!("nexus-registry-{}", std::process::id()))
        .set("enable.auto.commit", "false")
        .create()
        .context("creating the registry consumer")?;

    let (low, high) = consumer
        .fetch_watermarks(topic, 0, Duration::from_secs(10))
        .with_context(|| format!("reading the watermarks of {topic}"))?;
    if high <= low {
        return Ok(Registrations::default());
    }

    let mut tpl = TopicPartitionList::new();
    tpl.add_partition_offset(topic, 0, Offset::Beginning)?;
    consumer.assign(&tpl)?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut messages = Vec::new();
    let mut next = low;
    while next < high {
        if Instant::now() > deadline {
            anyhow::bail!("timed out reading {topic} at offset {next} of {high}");
        }
        match consumer.poll(Duration::from_millis(500)) {
            Some(Ok(msg)) => {
                next = msg.offset() + 1;
                let Some(payload) = msg.payload() else {
                    continue;
                };
                match TickerRegistration::decode(payload) {
                    Ok(registration) => messages.push(Received {
                        registration,
                        origin: Origin::from_kafka(msg.headers()),
                    }),
                    Err(e) => tracing::warn!(
                        offset = msg.offset(),
                        "malformed TickerRegistration, skipping: {e}"
                    ),
                }
            }
            Some(Err(e)) => tracing::warn!("kafka poll error: {e}"),
            None => {}
        }
    }
    Ok(replay(messages))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(ticker: &str, mic: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: mic.into(),
            ..Default::default()
        }
    }

    fn from(sender: &str, registration: TickerRegistration) -> Received {
        Received {
            registration,
            origin: Origin {
                sender: Some(sender.into()),
                ..Origin::default()
            },
        }
    }

    #[test]
    fn headers_round_trip_and_missing_ones_read_unknown() {
        let origin = Origin {
            sender: Some("ops@mini".into()),
            cli_version: Some("0.0.0+abc".into()),
            command: Some("register ABC-B.ST --mic XSTO".into()),
        };
        let pairs = origin.headers();
        let read = Origin::from_headers(
            pairs
                .iter()
                .map(|(k, v)| (*k, Some(v.as_bytes())))
                .chain([("traceparent", Some(&b"00-x"[..]))]),
        );
        assert_eq!(read, origin);

        let none = Origin::from_headers([(SENDER_HEADER, Some(&b" "[..])), (COMMAND_HEADER, None)]);
        assert_eq!(none, Origin::default());
        assert_eq!(
            (none.sender(), none.cli_version(), none.command()),
            (UNKNOWN, UNKNOWN, UNKNOWN)
        );
        assert!(none.headers().is_empty());
    }

    #[test]
    fn the_origin_of_a_listing_is_its_last_messages() {
        let unregister = TickerRegistration {
            unregister: true,
            ..reg("ABC-B", "FNSE")
        };
        let r = replay([
            from("a@h", reg("ABC-B", "FNSE")),
            from("b@h", reg("ABC-B", "XSTO")),
            from("c@h", unregister),
        ]);
        assert_eq!(r.withdrawn, vec![("ABC-B".into(), "FNSE".into())]);
        assert_eq!(r.origin("ABC-B", "FNSE").sender(), "c@h");
        assert_eq!(r.origin("ABC-B", "XSTO").sender(), "b@h");
        assert_eq!(r.origin("NONE", "XSTO").sender(), UNKNOWN);

        let back = replay([
            from("a@h", reg("ABC-B", "FNSE")),
            from(
                "c@h",
                TickerRegistration {
                    unregister: true,
                    ..reg("ABC-B", "FNSE")
                },
            ),
            from("d@h", reg("abc-b", "FNSE")),
        ]);
        assert_eq!(back.tickers(), vec!["ABC-B"]);
        assert!(back.withdrawn.is_empty());
        assert_eq!(back.origin("ABC-B", "FNSE").sender(), "d@h");
    }

    #[cfg(feature = "kafka")]
    #[test]
    fn kafka_headers_round_trip() {
        use rdkafka::message::Headers as _;
        let origin = Origin {
            sender: Some("ops@mini".into()),
            cli_version: None,
            command: Some("unregister ABC-B --mic FNSE".into()),
        };
        let owned = origin.to_kafka();
        assert_eq!(owned.count(), 2);
        assert_eq!(Origin::from_kafka(Some(&owned)), origin);
        assert_eq!(
            Origin::from_kafka::<rdkafka::message::OwnedHeaders>(None),
            Origin::default()
        );
    }
}
