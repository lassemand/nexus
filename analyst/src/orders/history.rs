//! The order history of a company: one row per past order announcement, with
//! the share's moves after it. Limits are judged on it.
//!
//! [`assemble`] is pure: it takes the announcements signal stored, the days of
//! the company's reports, the cached minute-bar moves and an "as of" instant,
//! and uses nothing published, and no price, after that instant.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::money::{Currency, Quantity};
use super::parse::{parse_order, OrderInput, OrderKind, Parsed};

/// A company announcement as signal stores it, with its daily reaction.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PastAnnouncement {
    /// MFN's news id.
    pub news_id: String,
    /// The language of the stored copy (twins merged, English preferred).
    pub lang: String,
    /// The title.
    pub title: String,
    /// The release text.
    pub text: String,
    /// When it was published.
    pub published_at: DateTime<Utc>,
    /// `pre_open`, `intraday`, `after_close` or `non_trading_day`.
    pub release_session: Option<String>,
    /// The first trading day the market could react.
    pub reaction_date: Option<NaiveDate>,
    /// The daily move in percent, previous close to the reaction day's close.
    pub move_pct: Option<Decimal>,
    /// `ok`, or why there is no move.
    pub data_status: Option<String>,
    /// The move is over 40% and probably a split.
    pub needs_review: Option<bool>,
}

/// One move after an announcement, from minute bars: entry at the high of the
/// release minute (or the next open), the horizon at the low of its minute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMove {
    /// `5m`, `15m`, `30m`, `60m`, `120m` or `close`.
    pub horizon: String,
    /// The start of the minute the price comes from.
    pub at: DateTime<Utc>,
    /// `(price - entry) / entry * 100`.
    #[serde(with = "super::money::decimal_string")]
    pub pct: Decimal,
}

/// The cached minute-bar moves of one announcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMoves {
    /// How the simulation ended (`closed`, `no_history`, `no_bar`, ...).
    pub outcome: String,
    /// The entry minute, when there was one.
    pub entry_at: Option<DateTime<Utc>>,
    /// Every horizon that had a price; missing ones are left out, never 0.
    pub moves: Vec<PostMove>,
}

/// Why an order announcement is left out of the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusion {
    /// Published on the reaction day of a quarterly or annual report.
    ReportDay,
    /// The company published several announcements that reaction day.
    SeveralAnnouncements,
    /// The stored reaction is not `ok`.
    ReactionNotOk,
    /// The stored reaction needs review (over 40%, probably a split).
    NeedsReview,
    /// The reaction day had not closed at the "as of" instant.
    AfterAsOf,
}

impl Exclusion {
    /// The reason as stored and counted.
    pub fn as_str(&self) -> &'static str {
        match self {
            Exclusion::ReportDay => "report_day",
            Exclusion::SeveralAnnouncements => "several_announcements",
            Exclusion::ReactionNotOk => "reaction_not_ok",
            Exclusion::NeedsReview => "needs_review",
            Exclusion::AfterAsOf => "after_as_of",
        }
    }
}

/// One past order announcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryRow {
    /// MFN's news id.
    pub news_id: String,
    /// When it was published.
    pub published_at: DateTime<Utc>,
    /// The title.
    pub title: String,
    /// The order's kind.
    pub kind: OrderKind,
    /// The order's size (a value, or a capacity in MW), when the parser read
    /// one.
    pub value: Option<Quantity>,
    /// What the parser read.
    #[serde(skip)]
    pub parsed: Parsed,
    /// The stored daily reaction.
    #[serde(with = "super::money::optional_decimal_string")]
    pub move_pct: Option<Decimal>,
    /// The release session.
    pub release_session: Option<String>,
    /// The reaction day.
    pub reaction_date: Option<NaiveDate>,
    /// The minute-bar moves at or before the "as of" instant.
    pub moves: Vec<PostMove>,
    /// Why the row is left out of the checks.
    pub excluded: Option<Exclusion>,
    /// True when the only reason is that the company published several
    /// announcements that day: limits with a day total use the row
    /// (NEX-373).
    #[serde(skip)]
    pub only_several: bool,
}

impl HistoryRow {
    /// The minute-bar move at `horizon`, if there is one.
    pub fn move_at(&self, horizon: &str) -> Option<Decimal> {
        self.moves
            .iter()
            .find(|m| m.horizon == horizon)
            .map(|m| m.pct)
    }
}

/// The order history of one company as of one instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct History {
    /// Nothing published, and no price, after this instant is used.
    pub as_of: DateTime<Utc>,
    /// Every past order announcement, newest first, the excluded ones too.
    pub rows: Vec<HistoryRow>,
    /// The excluded rows, counted by reason.
    pub exclusions: BTreeMap<String, usize>,
    /// Announcements that are not orders.
    pub not_orders: usize,
}

impl History {
    /// The rows the checks use.
    pub fn included(&self) -> impl Iterator<Item = &HistoryRow> {
        self.rows.iter().filter(|r| r.excluded.is_none())
    }

    /// The rows the checks use for limits with a day total: the included
    /// ones and those of days with several announcements.
    pub fn included_with_days(&self) -> impl Iterator<Item = &HistoryRow> {
        self.rows
            .iter()
            .filter(|r| r.excluded.is_none() || r.only_several)
    }
}

/// Builds the history as of `as_of`.
///
/// `announcements` are the company's announcements, `report_days` the
/// reaction days of its quarterly and annual reports, `moves` the cached
/// minute-bar moves by news id, and `closed_by` whether a reaction day had
/// closed by `as_of`. Anything published after `as_of` is ignored, and so is
/// every minute-bar move priced after it.
pub fn assemble(
    as_of: DateTime<Utc>,
    home: Currency,
    announcements: &[PastAnnouncement],
    report_days: &[NaiveDate],
    moves: &HashMap<String, PostMoves>,
    closed_by: impl Fn(NaiveDate) -> bool,
) -> History {
    let known: Vec<&PastAnnouncement> = announcements
        .iter()
        .filter(|a| a.published_at <= as_of)
        .collect();
    let mut per_day: HashMap<NaiveDate, usize> = HashMap::new();
    for announcement in &known {
        if let Some(day) = announcement.reaction_date {
            *per_day.entry(day).or_default() += 1;
        }
    }
    let mut rows = Vec::new();
    let mut not_orders = 0;
    let mut exclusions: BTreeMap<String, usize> = BTreeMap::new();
    for announcement in known {
        let parsed = parse_order(&OrderInput {
            title: &announcement.title,
            text: &announcement.text,
            lang: Some(announcement.lang.as_str()).filter(|l| !l.is_empty()),
            home_currency: home,
        });
        let Parsed::Order(order) = &parsed else {
            not_orders += 1;
            continue;
        };
        let excluded = exclusion(announcement, report_days, &per_day, &closed_by);
        if let Some(reason) = excluded {
            *exclusions.entry(reason.as_str().to_owned()).or_default() += 1;
        }
        let row_moves = moves
            .get(&announcement.news_id)
            .map(|m| {
                m.moves
                    .iter()
                    .filter(|mv| mv.at <= as_of && m.entry_at.is_some_and(|e| e <= as_of))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let move_pct = if excluded == Some(Exclusion::AfterAsOf) {
            None
        } else {
            announcement.move_pct
        };
        rows.push(HistoryRow {
            news_id: announcement.news_id.clone(),
            published_at: announcement.published_at,
            title: announcement.title.clone(),
            kind: order.kind,
            value: order.value,
            parsed: parsed.clone(),
            move_pct,
            release_session: announcement.release_session.clone(),
            reaction_date: announcement.reaction_date,
            moves: row_moves,
            excluded,
            only_several: excluded == Some(Exclusion::SeveralAnnouncements)
                && unusable_reaction(announcement, &closed_by).is_none(),
        });
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.published_at));
    History {
        as_of,
        rows,
        exclusions,
        not_orders,
    }
}

fn exclusion(
    announcement: &PastAnnouncement,
    report_days: &[NaiveDate],
    per_day: &HashMap<NaiveDate, usize>,
    closed_by: &impl Fn(NaiveDate) -> bool,
) -> Option<Exclusion> {
    if let Some(day) = announcement.reaction_date {
        if report_days.contains(&day) {
            return Some(Exclusion::ReportDay);
        }
        if per_day.get(&day).copied().unwrap_or(0) > 1 {
            return Some(Exclusion::SeveralAnnouncements);
        }
    }
    unusable_reaction(announcement, closed_by)
}

fn unusable_reaction(
    announcement: &PastAnnouncement,
    closed_by: &impl Fn(NaiveDate) -> bool,
) -> Option<Exclusion> {
    if announcement.data_status.as_deref() != Some("ok") || announcement.move_pct.is_none() {
        return Some(Exclusion::ReactionNotOk);
    }
    if announcement.needs_review == Some(true) {
        return Some(Exclusion::NeedsReview);
    }
    match announcement.reaction_date {
        Some(day) if closed_by(day) => None,
        _ => Some(Exclusion::AfterAsOf),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::str::FromStr;

    use chrono::TimeZone;

    use super::*;

    pub(crate) fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, day, hour, 0, 0)
            .single()
            .expect("instant")
    }

    pub(crate) fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, day).expect("date")
    }

    pub(crate) fn order(id: &str, day: u32, msek: u32, move_pct: &str) -> PastAnnouncement {
        PastAnnouncement {
            news_id: id.to_owned(),
            lang: "sv".to_owned(),
            title: format!("Bolaget erhåller order värd {msek} MSEK"),
            text: format!(
                "Bolaget har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."
            ),
            published_at: at(day, 8),
            release_session: Some("pre_open".to_owned()),
            reaction_date: Some(date(day)),
            move_pct: Some(Decimal::from_str(move_pct).expect("move")),
            data_status: Some("ok".to_owned()),
            needs_review: Some(false),
        }
    }

    pub(crate) fn order_in_mw(id: &str, day: u32, mw: u32, move_pct: &str) -> PastAnnouncement {
        PastAnnouncement {
            news_id: id.to_owned(),
            lang: "en".to_owned(),
            title: format!("The company wins {mw} MW order in Germany"),
            text: format!(
                "The company has received a firm order for {mw} MW of V150-4.2 MW turbines."
            ),
            ..order(id, day, 1, move_pct)
        }
    }

    fn build(
        announcements: &[PastAnnouncement],
        report_days: &[NaiveDate],
        as_of: DateTime<Utc>,
    ) -> History {
        assemble(
            as_of,
            Currency::SEK,
            announcements,
            report_days,
            &HashMap::new(),
            |day| day < as_of.date_naive(),
        )
    }

    #[test]
    fn one_row_per_order_and_not_orders_counted() {
        let mut report = order("r", 2, 10, "1");
        report.title = "Bolaget offentliggör delårsrapport".into();
        report.text = "Delårsrapport för perioden.".into();
        let history = build(&[order("a", 3, 20, "2.5"), report], &[], at(20, 0));
        assert_eq!(history.rows.len(), 1);
        assert_eq!(history.not_orders, 1);
        let row = &history.rows[0];
        assert_eq!(row.kind, OrderKind::Firm);
        assert_eq!(row.value.map(|v| v.amount), Some(Decimal::from(20_000_000)));
        assert!(row.excluded.is_none());
    }

    #[test]
    fn exclusions_are_counted_by_reason() {
        let mut not_ok = order("c", 6, 20, "1");
        not_ok.data_status = Some("missing_reaction_bar".into());
        not_ok.move_pct = None;
        let mut review = order("d", 9, 20, "55");
        review.needs_review = Some(true);
        let mut second = order("f", 10, 30, "2");
        second.published_at = at(10, 9);
        let history = build(
            &[
                order("a", 3, 20, "1"),
                order("b", 4, 20, "1"),
                not_ok,
                review,
                order("e", 10, 20, "2"),
                second,
            ],
            &[date(4)],
            at(20, 0),
        );
        let counts: Vec<(&str, usize)> = history
            .exclusions
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        assert_eq!(
            counts,
            vec![
                ("needs_review", 1),
                ("reaction_not_ok", 1),
                ("report_day", 1),
                ("several_announcements", 2)
            ]
        );
        assert_eq!(history.included().count(), 1);
    }

    #[test]
    fn nothing_after_as_of_is_used() {
        let mut moves = HashMap::new();
        moves.insert(
            "a".to_owned(),
            PostMoves {
                outcome: "closed".into(),
                entry_at: Some(at(5, 8)),
                moves: vec![
                    PostMove {
                        horizon: "5m".into(),
                        at: at(5, 8),
                        pct: Decimal::ONE,
                    },
                    PostMove {
                        horizon: "close".into(),
                        at: at(5, 16),
                        pct: Decimal::TWO,
                    },
                ],
            },
        );
        let as_of = at(5, 12);
        let history = assemble(
            as_of,
            Currency::SEK,
            &[order("a", 5, 20, "3"), order("late", 6, 90, "9")],
            &[],
            &moves,
            |day| day < as_of.date_naive(),
        );
        assert_eq!(history.rows.len(), 1, "published after as_of: not read");
        let row = &history.rows[0];
        assert_eq!(row.moves.len(), 1, "the close of the 5th is after as_of");
        assert_eq!(row.move_pct, None, "the reaction day has not closed");
        assert_eq!(row.excluded, Some(Exclusion::AfterAsOf));
    }
}
