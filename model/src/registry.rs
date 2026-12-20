//! Source mappings sent with `TickerRegistration`s on `company.tickers`.
//!
//! `nexus register` looks up a listing's display name, MFN slug and ISIN and
//! sends them along. A mapping a registration leaves empty means "not given":
//! a reader keeps what it already has, and a later registration with a value
//! replaces an earlier one. [`replay`] applies those rules to a whole topic,
//! and (feature `postgres`) [`store_mappings`] writes one listing's mappings
//! to a `companies` table that has the `name`, `mfn_slug`, `isin` and
//! `inderes_widget_id` columns.

pub mod topic;

use crate::asset::mic;
use crate::generated::TickerRegistration;

/// The mappings of one registration. `None` means "not given".
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Mappings {
    /// Display name, as MFN spells it.
    pub name: Option<String>,
    /// Slug of the company page on MFN.
    pub mfn_slug: Option<String>,
    /// ISIN of the listing.
    pub isin: Option<String>,
    /// Widget id of the company's Inderes newsroom (press releases).
    pub inderes_widget_id: Option<String>,
}

pub(crate) fn given(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Mappings {
    /// The mappings a registration gives; blank fields are not given.
    pub fn from_registration(r: &TickerRegistration) -> Self {
        Self {
            name: given(&r.name),
            mfn_slug: given(&r.mfn_slug),
            isin: given(&r.isin),
            inderes_widget_id: given(&r.inderes_widget_id),
        }
    }

    /// Whether no mapping is given.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.mfn_slug.is_none()
            && self.isin.is_none()
            && self.inderes_widget_id.is_none()
    }

    /// Takes every mapping `newer` gives and keeps the others.
    pub fn overlay(&mut self, newer: Mappings) {
        if newer.name.is_some() {
            self.name = newer.name;
        }
        if newer.mfn_slug.is_some() {
            self.mfn_slug = newer.mfn_slug;
        }
        if newer.isin.is_some() {
            self.isin = newer.isin;
        }
        if newer.inderes_widget_id.is_some() {
            self.inderes_widget_id = newer.inderes_widget_id;
        }
    }
}

/// Uppercase ticker and MIC (`XNAS` when none was sent) of a registration, or
/// `None` without a ticker. The same normalisation every consumer applies.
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

/// A listing whose last message on the topic is a registration, with the
/// mappings of every registration since it was last withdrawn, merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveListing {
    /// Uppercase ticker symbol.
    pub ticker: String,
    /// ISO 10383 MIC.
    pub exchange_mic: String,
    /// The merged mappings, later registrations winning.
    pub mappings: Mappings,
}

/// Replays registrations in log order and returns the active listings, in
/// first-registered order. An unregistration drops a listing and its
/// mappings; a registration after it starts again from nothing.
pub fn replay<I: IntoIterator<Item = TickerRegistration>>(messages: I) -> Vec<ActiveListing> {
    let mut active: Vec<ActiveListing> = Vec::new();
    for r in messages {
        let Some((ticker, exchange_mic)) = listing_key(&r) else {
            continue;
        };
        let found = active
            .iter()
            .position(|l| l.ticker == ticker && l.exchange_mic == exchange_mic);
        if r.unregister {
            if let Some(i) = found {
                active.remove(i);
            }
            continue;
        }
        let mappings = Mappings::from_registration(&r);
        match found {
            Some(i) => active[i].mappings.overlay(mappings),
            None => active.push(ActiveListing {
                ticker,
                exchange_mic,
                mappings,
            }),
        }
    }
    active
}

/// What [`store_mappings`] did with one listing's mappings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingOutcome {
    /// At least one stored mapping changed.
    Updated,
    /// The row already had every given mapping, or there is no row.
    Unchanged,
    /// The table refused them (a slug or ISIN another row has, or a malformed
    /// one); the row keeps its current mappings.
    Rejected,
}

impl MappingOutcome {
    /// The metric label of the outcome.
    pub fn as_str(self) -> &'static str {
        match self {
            MappingOutcome::Updated => "updated",
            MappingOutcome::Unchanged => "unchanged",
            MappingOutcome::Rejected => "rejected",
        }
    }
}

/// Sets the mappings `mappings` gives on the `companies` row of
/// `(ticker, exchange_mic)`, never clearing one it leaves empty. A rejection
/// by the table's unique indexes or format checks is logged as a warning and
/// returned as [`MappingOutcome::Rejected`], so one bad registration never
/// blocks its caller; any other database error is returned.
#[cfg(feature = "postgres")]
pub async fn store_mappings<'e, E>(
    executor: E,
    ticker: &str,
    exchange_mic: &str,
    mappings: &Mappings,
) -> sqlx::Result<MappingOutcome>
where
    E: sqlx::PgExecutor<'e>,
{
    if mappings.is_empty() {
        return Ok(MappingOutcome::Unchanged);
    }
    let set = sqlx::query(
        "UPDATE companies SET name = COALESCE($3, name), \
                              mfn_slug = COALESCE($4, mfn_slug), \
                              isin = COALESCE($5, isin), \
                              inderes_widget_id = COALESCE($6, inderes_widget_id) \
         WHERE ticker = $1 AND exchange_mic = $2 \
           AND (name IS DISTINCT FROM COALESCE($3, name) \
             OR mfn_slug IS DISTINCT FROM COALESCE($4, mfn_slug) \
             OR isin IS DISTINCT FROM COALESCE($5, isin) \
             OR inderes_widget_id IS DISTINCT FROM COALESCE($6, inderes_widget_id))",
    )
    .bind(ticker)
    .bind(exchange_mic)
    .bind(&mappings.name)
    .bind(&mappings.mfn_slug)
    .bind(&mappings.isin)
    .bind(&mappings.inderes_widget_id)
    .execute(executor)
    .await;
    match set {
        Ok(done) if done.rows_affected() > 0 => Ok(MappingOutcome::Updated),
        Ok(_) => Ok(MappingOutcome::Unchanged),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() || e.is_check_violation() => {
            tracing::warn!(
                ticker,
                exchange_mic,
                name = ?mappings.name,
                mfn_slug = ?mappings.mfn_slug,
                isin = ?mappings.isin,
                inderes_widget_id = ?mappings.inderes_widget_id,
                error = %e,
                "registration's mappings rejected, keeping the row's current ones"
            );
            Ok(MappingOutcome::Rejected)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(ticker: &str, mfn_slug: &str, name: &str, isin: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: "XSTO".into(),
            name: name.into(),
            mfn_slug: mfn_slug.into(),
            isin: isin.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_blank_mapping_is_not_given() {
        let m = Mappings::from_registration(&reg("abc", "  ", "", "SE0000000001"));
        assert_eq!(m.name, None);
        assert_eq!(m.mfn_slug, None);
        assert_eq!(m.isin.as_deref(), Some("SE0000000001"));
    }

    #[test]
    fn later_registrations_overlay_the_mappings_they_give() {
        let active = replay([
            reg("abc", "abc-group", "ABC Group", ""),
            reg("ABC", "", "", "SE0000000001"),
            reg("abc", "abc-new", "", ""),
        ]);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].ticker, "ABC");
        assert_eq!(
            active[0].mappings,
            Mappings {
                name: Some("ABC Group".into()),
                mfn_slug: Some("abc-new".into()),
                isin: Some("SE0000000001".into()),
                inderes_widget_id: None,
            }
        );
    }

    #[test]
    fn an_inderes_widget_id_is_carried_and_replaced_by_a_later_one() {
        let with_widget = |id: &str| TickerRegistration {
            inderes_widget_id: id.into(),
            ..reg("abc", "", "", "")
        };
        let active = replay([
            with_widget("acme-1"),
            with_widget(" "),
            reg("abc", "", "", ""),
        ]);
        assert_eq!(
            active[0].mappings.inderes_widget_id.as_deref(),
            Some("acme-1")
        );
        let active = replay([with_widget("acme-1"), with_widget("acme-2")]);
        assert_eq!(
            active[0].mappings.inderes_widget_id.as_deref(),
            Some("acme-2")
        );
        assert!(!Mappings::from_registration(&with_widget("acme-1")).is_empty());
    }

    #[test]
    fn an_unregistration_drops_the_listing_and_its_mappings() {
        let mut gone = reg("abc", "", "", "");
        gone.unregister = true;
        let active = replay([
            reg("abc", "abc-group", "ABC Group", ""),
            reg("def", "def", "", ""),
            gone,
            reg("abc", "", "", "SE0000000001"),
        ]);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].ticker, "DEF");
        assert_eq!(active[1].ticker, "ABC");
        assert_eq!(active[1].mappings.mfn_slug, None);
        assert_eq!(active[1].mappings.isin.as_deref(), Some("SE0000000001"));
    }

    #[test]
    fn a_registration_without_a_ticker_or_mic_is_normalised() {
        let mut no_mic = reg("aapl", "", "", "");
        no_mic.exchange_mic.clear();
        let active = replay([reg(" ", "x", "", ""), no_mic]);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].exchange_mic, "XNAS");
    }
}
