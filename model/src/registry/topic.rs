//! Replay of `company.tickers` into listings, shared by chronicle (which keeps
//! its `companies` table in line with it) and the `nexus` CLI (which shows it).

use crate::generated::TickerRegistration;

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

pub fn given(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Mappings {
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
    pub fn overlay(&mut self, newer: Mappings) {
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
        crate::asset::mic::XNAS.to_string()
    } else {
        r.exchange_mic.clone()
    };
    Some((ticker, exchange_mic))
}

impl Listing {
    pub fn is(&self, ticker: &str, exchange_mic: &str) -> bool {
        self.ticker == ticker && self.exchange_mic == exchange_mic
    }

    /// Normalises a registration the same way signal does: uppercase ticker,
    /// `XNAS` when no MIC was sent, currency derived from the MIC when absent.
    /// Returns `None` for a registration without a ticker, or without a
    /// currency on a MIC whose currency is unknown (logged).
    pub fn from_registration(r: &TickerRegistration) -> Option<Self> {
        let (ticker, exchange_mic) = listing_key(r)?;
        let currency = if r.currency.is_empty() {
            match crate::asset::mic::currency(&exchange_mic) {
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
}

impl Registrations {
    /// The distinct tickers of the active listings, sorted.
    pub fn tickers(&self) -> Vec<String> {
        let mut tickers: Vec<String> = self.active.iter().map(|l| l.ticker.clone()).collect();
        tickers.sort();
        tickers.dedup();
        tickers
    }
}

/// Replays registrations in log order. The last message for a listing wins;
/// a repeated registration keeps the first one's currency and adds the
/// mappings it gives.
pub fn replay<I: IntoIterator<Item = TickerRegistration>>(messages: I) -> Registrations {
    replay_stamped(messages.into_iter().map(|r| (0, r))).0
}

/// A withdrawn listing `(ticker, exchange_mic)` and the timestamp of its unregistration.
pub type WithdrawnAt = ((String, String), i64);

/// [`replay`] over `(timestamp_ms, registration)` pairs. Also returns, for each
/// withdrawn listing, the timestamp of the unregistering message that withdrew
/// it. The registrations are identical to [`replay`]'s.
pub fn replay_stamped<I: IntoIterator<Item = (i64, TickerRegistration)>>(
    messages: I,
) -> (Registrations, Vec<WithdrawnAt>) {
    let mut out = Registrations::default();
    let mut stamps: Vec<WithdrawnAt> = Vec::new();
    for (ts, r) in messages {
        if r.unregister {
            let Some((ticker, exchange_mic)) = listing_key(&r) else {
                continue;
            };
            out.active.retain(|l| !l.is(&ticker, &exchange_mic));
            let key = (ticker, exchange_mic);
            if !out.withdrawn.contains(&key) {
                out.withdrawn.push(key.clone());
            }
            stamps.retain(|(k, _)| *k != key);
            stamps.push((key, ts));
        } else if let Some(listing) = Listing::from_registration(&r) {
            out.withdrawn.retain(|(t, m)| !listing.is(t, m));
            stamps.retain(|((t, m), _)| !listing.is(t, m));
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
    (out, stamps)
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

    fn unreg(ticker: &str, mic: &str) -> TickerRegistration {
        TickerRegistration {
            unregister: true,
            ..reg(ticker, mic)
        }
    }

    #[test]
    fn stamps_record_the_unregistering_message_until_registered_again() {
        let (r, stamps) = replay_stamped([
            (1, reg("AAA", "XSTO")),
            (2, unreg("AAA", "XSTO")),
            (3, reg("BBB", "XSTO")),
            (4, unreg("BBB", "XSTO")),
            (5, reg("BBB", "XSTO")),
        ]);
        assert_eq!(r.tickers(), vec!["BBB"]);
        assert_eq!(stamps, vec![(("AAA".into(), "XSTO".into()), 2)]);
    }
}
