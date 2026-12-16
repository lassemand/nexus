//! One-off correction of stored Nordic release types (NEX-357):
//! `signal reclassify-nordic [--apply]`.
//!
//! chronicle once made any regulatory release whose title said "report" a
//! report, whatever MFN's `sub:` tag said, and never made an annual report
//! document one. Since NEX-357 the tag decides
//! ([`model::nordic::classify::classify_item`], shared with chronicle so the rule
//! exists once). signal never changes the type of a release it already has, so
//! a republish cannot repair the stored rows; this does, in one transaction:
//!
//! 1. Every MFN row with a `sub:` tag is classified again from its stored tags
//!    and title. A report or correction that is no longer one becomes a
//!    `company_announcement` (merged with its other language version, English
//!    preferred, the earliest instant kept), or is removed if it is a calendar
//!    notice. A scheduled report it took over is restored: a future one becomes
//!    a scheduled row again under the same id (so the analyst's target follows
//!    it), a past one moves its expected fields to the real report, or is
//!    scheduled again when there is none.
//! 2. An announcement that is now a report is stored as a report through the
//!    same path as a new release (twins merged, scheduled rows matched with the
//!    NEX-357 guards), without `body_text`.
//! 3. In every affected company, a report that was made a same-day re-send
//!    correction only because of a wrong row is a report again, re-sends are
//!    flagged again and corrections are linked again.
//!
//! Without `--apply` everything runs and is rolled back: a dry run listing every
//! change. Running it again changes nothing. After an applied run the share-price
//! reactions of the affected companies are recomputed.

use crate::announcements::{self, Announcement, COMPANY_ANNOUNCEMENT};
use crate::reports::{
    self, Recorded, Release, Scheduled, ANNUAL, CORRECTION, QUARTERLY, SOURCE_MFN,
};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use model::nordic::classify::{classify_item, Classification, ReportKind};
use sqlx::{PgConnection, PgPool};
use std::collections::BTreeSet;
use std::fmt;
use tracing::{info, warn};

/// One stored MFN row, as read for the correction.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Stored {
    id: i64,
    ticker: String,
    exchange_mic: String,
    event_type: String,
    occurred_at: DateTime<Utc>,
    source_id: Option<String>,
    description: Option<String>,
    url: Option<String>,
    lang: Option<String>,
    tags: Vec<String>,
    company_name: Option<String>,
    report_kind: Option<String>,
    fiscal_period: Option<String>,
    expected_date: Option<NaiveDate>,
    expected_time: Option<NaiveTime>,
    calendar_label: Option<String>,
    calendar_fetched_at: Option<DateTime<Utc>>,
}

impl Stored {
    fn title(&self) -> &str {
        self.description.as_deref().unwrap_or_default()
    }

    fn classify(&self) -> Classification {
        classify_item(&self.tags, self.title())
    }

    fn is_report_row(&self) -> bool {
        [QUARTERLY, ANNUAL, CORRECTION].contains(&self.event_type.as_str())
    }

    fn company(&self) -> (String, String) {
        (self.ticker.clone(), self.exchange_mic.clone())
    }

    /// The scheduled report this row took over, if it did.
    fn took_over(&self) -> Option<TakenOver> {
        Some(TakenOver {
            row_id: self.id,
            ticker: self.ticker.clone(),
            exchange_mic: self.exchange_mic.clone(),
            company_name: self.company_name.clone(),
            scheduled: Scheduled {
                expected_date: self.expected_date?,
                expected_time: self.expected_time,
                calendar_label: self.calendar_label.clone().unwrap_or_default(),
                report_kind: restored_kind(
                    self.fiscal_period.as_deref(),
                    self.report_kind.as_deref(),
                ),
                fiscal_period: self.fiscal_period.clone(),
            },
            fetched_at: self.calendar_fetched_at.unwrap_or(self.occurred_at),
        })
    }

    fn announcement(&self) -> Announcement<'_> {
        Announcement {
            ticker: &self.ticker,
            exchange_mic: &self.exchange_mic,
            occurred_at: self.occurred_at,
            source_id: self.source_id.as_deref().unwrap_or_default(),
            description: self.description.as_deref(),
            url: self.url.as_deref(),
            lang: self.lang.as_deref(),
            tags: &self.tags,
            body_text: None,
            company_name: self.company_name.as_deref(),
        }
    }
}

/// A scheduled report a wrong row took over, to restore.
#[derive(Debug, Clone)]
struct TakenOver {
    row_id: i64,
    ticker: String,
    exchange_mic: String,
    company_name: Option<String>,
    scheduled: Scheduled,
    fetched_at: DateTime<Utc>,
}

/// The kind of a restored scheduled report. The wrong row overwrote the
/// scheduled row's kind, so the fiscal period decides when it is known; the
/// next calendar run (`nordic-calendar --force`) refreshes it either way.
fn restored_kind(period: Option<&str>, stored: Option<&str>) -> &'static str {
    match period {
        Some(p) if p.ends_with("-Q1") || p.ends_with("-Q2") || p.ends_with("-Q3") => "interim",
        Some(p)
            if p.ends_with("-Q4") || (p.len() == 4 && p.bytes().all(|b| b.is_ascii_digit())) =>
        {
            "annual"
        }
        _ if stored == Some("annual") => "annual",
        _ => "interim",
    }
}

fn event_type_of(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Interim => QUARTERLY,
        ReportKind::Annual => ANNUAL,
    }
}

/// One change the correction made (or, in a dry run, would make).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A report row that is not a report became (or merged into) a company
    /// announcement.
    ToAnnouncement {
        id: i64,
        ticker: String,
        source_id: String,
        title: String,
        from: String,
        announcement_id: i64,
        outcome: &'static str,
    },
    /// A report row that is a calendar notice was removed.
    Removed {
        id: i64,
        ticker: String,
        source_id: String,
        title: String,
        from: String,
    },
    /// An announcement that is a report was stored as one.
    ToReport {
        id: i64,
        ticker: String,
        source_id: String,
        title: String,
        to: &'static str,
        recorded: String,
    },
    /// A scheduled report a wrong row had taken over is scheduled again.
    ScheduledRestored {
        id: i64,
        ticker: String,
        expected_date: NaiveDate,
        label: String,
        future: bool,
    },
    /// A past scheduled report's expected fields moved to the real report.
    ScheduledMovedToReport {
        ticker: String,
        expected_date: NaiveDate,
        label: String,
    },
    /// A report that had been made a same-day re-send correction is a report
    /// again.
    ResendRestored {
        id: i64,
        ticker: String,
        source_id: String,
        title: String,
        to: &'static str,
    },
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::ToAnnouncement { id, ticker, source_id, title, from, announcement_id, outcome } => write!(
                f,
                "{ticker}: row {id} ({source_id}) {from} -> company_announcement row {announcement_id} ({outcome}): {title}"
            ),
            Change::Removed { id, ticker, source_id, title, from } => {
                write!(f, "{ticker}: row {id} ({source_id}) {from} removed, a calendar notice: {title}")
            }
            Change::ToReport { id, ticker, source_id, title, to, recorded } => write!(
                f,
                "{ticker}: row {id} ({source_id}) company_announcement -> {to} ({recorded}): {title}"
            ),
            Change::ScheduledRestored { id, ticker, expected_date, label, future } => write!(
                f,
                "{ticker}: scheduled report {expected_date} {label:?} restored as row {id}{}",
                if *future { " (future)" } else { " (past, no report found)" }
            ),
            Change::ScheduledMovedToReport { ticker, expected_date, label } => write!(
                f,
                "{ticker}: scheduled report {expected_date} {label:?} moved to the real report"
            ),
            Change::ResendRestored { id, ticker, source_id, title, to } => write!(
                f,
                "{ticker}: row {id} ({source_id}) report_correction -> {to}, no longer a re-send: {title}"
            ),
        }
    }
}

/// What a run did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Every change, future scheduled reports restored first.
    pub changes: Vec<Change>,
    /// The companies touched, `(ticker, exchange_mic)`.
    pub companies: BTreeSet<(String, String)>,
    /// MFN news ids of the rows that were wrongly reports: the analyst's
    /// `decisions.news_id` to review.
    pub wrong_report_news_ids: Vec<String>,
    /// Ids of rows that had taken over a scheduled report: the analyst's
    /// `report_targets.signal_event_id` to review.
    pub taken_over_row_ids: Vec<i64>,
    /// Reports flagged as same-day re-sends again afterwards.
    pub resends_flagged: u64,
    /// Correction links set afterwards.
    pub corrections_linked: u64,
}

/// Runs the correction (see the module docs) with `today` as the Stockholm
/// date; commits only with `apply`, then recomputes the affected companies'
/// reactions.
pub async fn run(pool: &PgPool, today: NaiveDate, apply: bool) -> sqlx::Result<Outcome> {
    let mut tx = pool.begin().await?;
    let out = correct(&mut tx, today).await?;
    if apply {
        tx.commit().await?;
        for (ticker, mic) in &out.companies {
            if let Err(e) = crate::reactions::refresh_report_reactions(pool, ticker, mic).await {
                warn!(ticker, exchange_mic = mic, error = %e, "failed to refresh reactions after the correction");
            }
        }
    } else {
        tx.rollback().await?;
    }
    Ok(out)
}

/// Logs a run's outcome: one line per change, then the summary and the
/// analyst queries to review.
pub fn log(out: &Outcome, apply: bool) {
    for change in &out.changes {
        info!(apply, change = %change, "reclassify-nordic change");
    }
    let news_ids = out
        .wrong_report_news_ids
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",");
    let row_ids = out
        .taken_over_row_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    info!(
        apply,
        changes = out.changes.len(),
        companies = ?out.companies,
        resends_flagged = out.resends_flagged,
        corrections_linked = out.corrections_linked,
        analyst_decisions_query = %format!(
            "SELECT d.id, d.news_id, d.ticker, d.decision, d.target_id, t.status AS target_status, \
             (SELECT count(*) FROM sim_trades s WHERE s.decision_id = d.id) AS trades \
             FROM decisions d LEFT JOIN report_targets t ON t.id = d.target_id \
             WHERE d.news_id IN ({news_ids})"
        ),
        analyst_targets_query = %format!(
            "SELECT id, ticker, report_kind, fiscal_period, expected_date, status FROM report_targets \
             WHERE signal_event_id IN ({row_ids})"
        ),
        "reclassify-nordic {}",
        if apply { "applied" } else { "dry run, rolled back" }
    );
}

async fn correct(tx: &mut PgConnection, today: NaiveDate) -> sqlx::Result<Outcome> {
    let mut out = Outcome::default();
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT id, ticker, exchange_mic, event_type, occurred_at, source_id, description, url, \
                lang, tags, company_name, report_kind, fiscal_period, expected_date, expected_time, \
                calendar_label, calendar_fetched_at \
         FROM special_events \
         WHERE source = $1 AND status = 'occurred' AND source_id IS NOT NULL \
           AND event_type IN ($2, $3, $4, $5) \
           AND EXISTS (SELECT 1 FROM unnest(tags) t WHERE t LIKE 'sub:%') \
         ORDER BY ticker, exchange_mic, occurred_at, id FOR UPDATE",
    )
    .bind(SOURCE_MFN)
    .bind(QUARTERLY)
    .bind(ANNUAL)
    .bind(CORRECTION)
    .bind(COMPANY_ANNOUNCEMENT)
    .fetch_all(&mut *tx)
    .await?;

    let mut wrong = Vec::new();
    let mut reports_now = Vec::new();
    for row in rows {
        let c = row.classify();
        if row.is_report_row() && !c.is_report_or_correction() {
            wrong.push((row, c));
        } else if row.event_type == COMPANY_ANNOUNCEMENT && c.is_report_or_correction() {
            reports_now.push((row, c));
        }
    }
    let companies: BTreeSet<(String, String)> = wrong
        .iter()
        .chain(&reports_now)
        .map(|(r, _)| r.company())
        .collect();
    for (ticker, mic) in &companies {
        reports::lock_company(tx, ticker, mic).await?;
    }

    let mut future = Vec::new();
    let mut past = Vec::new();
    for (row, c) in &wrong {
        out.wrong_report_news_ids
            .push(row.source_id.clone().unwrap_or_default());
        let taken = row.took_over();
        if taken.is_some() {
            out.taken_over_row_ids.push(row.id);
        }
        let restore_here = match &taken {
            Some(t) if t.scheduled.expected_date >= today => !scheduled_exists(tx, t).await?,
            _ => false,
        };
        sqlx::query("UPDATE special_events SET superseded_by = NULL WHERE superseded_by = $1")
            .bind(row.id)
            .execute(&mut *tx)
            .await?;
        if restore_here {
            let t = taken
                .clone()
                .expect("restore_here implies a taken-over report");
            reschedule_in_place(tx, &t).await?;
            future.push(Change::ScheduledRestored {
                id: row.id,
                ticker: row.ticker.clone(),
                expected_date: t.scheduled.expected_date,
                label: t.scheduled.calendar_label.clone(),
                future: true,
            });
        } else {
            sqlx::query("DELETE FROM special_events WHERE id = $1")
                .bind(row.id)
                .execute(&mut *tx)
                .await?;
            if let Some(t) = taken.filter(|t| t.scheduled.expected_date < today) {
                past.push(t);
            }
        }
        if c.calendar_update {
            out.changes.push(Change::Removed {
                id: row.id,
                ticker: row.ticker.clone(),
                source_id: row.source_id.clone().unwrap_or_default(),
                title: row.title().to_string(),
                from: row.event_type.clone(),
            });
            continue;
        }
        let (outcome, announcement_id) = announcements::record_in(tx, &row.announcement()).await?;
        sqlx::query("UPDATE special_events SET occurred_at = LEAST(occurred_at, $2) WHERE id = $1")
            .bind(announcement_id)
            .bind(row.occurred_at)
            .execute(&mut *tx)
            .await?;
        out.changes.push(Change::ToAnnouncement {
            id: row.id,
            ticker: row.ticker.clone(),
            source_id: row.source_id.clone().unwrap_or_default(),
            title: row.title().to_string(),
            from: row.event_type.clone(),
            announcement_id,
            outcome: outcome.as_str(),
        });
    }

    for (row, c) in &reports_now {
        sqlx::query("DELETE FROM special_events WHERE id = $1")
            .bind(row.id)
            .execute(&mut *tx)
            .await?;
        let (event_type, report_kind) = if c.is_correction {
            (CORRECTION, None)
        } else {
            let kind = c.report_kind.expect("a report has a kind");
            (event_type_of(kind), Some(kind.as_str()))
        };
        let release = Release {
            ticker: &row.ticker,
            exchange_mic: &row.exchange_mic,
            event_type,
            occurred_at: row.occurred_at,
            source_id: row.source_id.as_deref().unwrap_or_default(),
            description: row.description.as_deref(),
            url: row.url.as_deref(),
            lang: row.lang.as_deref(),
            tags: &row.tags,
            report_kind,
            fiscal_period: c.fiscal_period.as_deref(),
            is_correction: c.is_correction,
            company_name: row.company_name.as_deref(),
        };
        let recorded = reports::record_in(tx, &release).await?;
        out.changes.push(Change::ToReport {
            id: row.id,
            ticker: row.ticker.clone(),
            source_id: row.source_id.clone().unwrap_or_default(),
            title: row.title().to_string(),
            to: event_type,
            recorded: match recorded {
                Recorded::Matched(d) => format!("filled the scheduled report of {d}"),
                other => format!("{other:?}"),
            },
        });
    }

    for (ticker, mic) in &companies {
        out.changes.extend(restore_resends(tx, ticker, mic).await?);
    }

    for t in past {
        if reports::fill_occurred(tx, &t.ticker, &t.exchange_mic, &t.scheduled, t.fetched_at)
            .await?
        {
            out.changes.push(Change::ScheduledMovedToReport {
                ticker: t.ticker.clone(),
                expected_date: t.scheduled.expected_date,
                label: t.scheduled.calendar_label.clone(),
            });
        } else if reports::insert_scheduled(
            tx,
            &t.ticker,
            &t.exchange_mic,
            t.company_name.as_deref(),
            SOURCE_MFN,
            &t.scheduled,
            t.fetched_at,
            None,
            None,
            None,
        )
        .await?
        {
            let id: i64 = sqlx::query_scalar(
                "SELECT id FROM special_events WHERE ticker = $1 AND exchange_mic = $2 \
                 AND status = 'scheduled' AND expected_date = $3 AND calendar_label = $4",
            )
            .bind(&t.ticker)
            .bind(&t.exchange_mic)
            .bind(t.scheduled.expected_date)
            .bind(&t.scheduled.calendar_label)
            .fetch_one(&mut *tx)
            .await?;
            out.changes.push(Change::ScheduledRestored {
                id,
                ticker: t.ticker.clone(),
                expected_date: t.scheduled.expected_date,
                label: t.scheduled.calendar_label.clone(),
                future: t.scheduled.expected_date >= today,
            });
        }
    }

    for (ticker, mic) in &companies {
        out.resends_flagged += reports::flag_resends(tx, ticker, mic).await?;
        sqlx::query(
            "UPDATE special_events SET superseded_by = NULL \
             WHERE ticker = $1 AND exchange_mic = $2 AND status = 'occurred' \
               AND superseded_by IS NOT NULL",
        )
        .bind(ticker)
        .bind(mic)
        .execute(&mut *tx)
        .await?;
        out.corrections_linked += reports::link_corrections(tx, ticker, mic).await?;
        reports::clear_links(tx, ticker, mic).await?;
        reports::reevaluate(tx, ticker, mic, today).await?;
    }

    future.sort_by_key(|c| match c {
        Change::ScheduledRestored { expected_date, .. } => *expected_date,
        _ => NaiveDate::MAX,
    });
    future.append(&mut out.changes);
    out.changes = future;
    out.companies = companies;
    Ok(out)
}

/// Whether a scheduled row for the same report exists already (a calendar run
/// recreated it).
async fn scheduled_exists(tx: &mut PgConnection, t: &TakenOver) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM special_events WHERE ticker = $1 AND exchange_mic = $2 \
         AND status = 'scheduled' AND expected_date = $3 AND calendar_label = $4)",
    )
    .bind(&t.ticker)
    .bind(&t.exchange_mic)
    .bind(t.scheduled.expected_date)
    .bind(&t.scheduled.calendar_label)
    .fetch_one(tx)
    .await
}

/// Turns the wrong row back into the scheduled row it took over, under the
/// same id, so an analyst target that followed it finds it again. The release
/// itself is stored again as an announcement by the caller.
async fn reschedule_in_place(tx: &mut PgConnection, t: &TakenOver) -> sqlx::Result<()> {
    let s = &t.scheduled;
    sqlx::query(concat!(
        "UPDATE special_events SET status = 'scheduled', source = $2, source_id = NULL, \
                event_type = $3, report_kind = $4, fiscal_period = $5, \
                occurred_at = (expected_date + COALESCE(expected_time, TIME '00:00')) AT TIME ZONE '",
        model::mfn_timezone!(),
        "', \
                description = $6, url = NULL, lang = NULL, tags = '{}', is_correction = false, \
                superseded_by = NULL, body_text = NULL, release_session = NULL, \
                reaction_date = NULL, base_date = NULL, base_close = NULL, reaction_close = NULL, \
                move_pct = NULL, reaction_volume = NULL, data_status = NULL, needs_review = NULL, \
                reaction_computed_at = NULL, calendar_fetched_at = $7 \
         WHERE id = $1"
    ))
    .bind(t.row_id)
    .bind(SOURCE_MFN)
    .bind(if s.report_kind == "annual" { ANNUAL } else { QUARTERLY })
    .bind(s.report_kind)
    .bind(&s.fiscal_period)
    .bind(&s.calendar_label)
    .bind(t.fetched_at)
    .execute(tx)
    .await?;
    Ok(())
}

/// Same-day re-send corrections of a company whose own tags and title make
/// them a report and that no earlier report of the same type precedes on that
/// day any more: reports again.
async fn restore_resends(
    tx: &mut PgConnection,
    ticker: &str,
    mic: &str,
) -> sqlx::Result<Vec<Change>> {
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT id, ticker, exchange_mic, event_type, occurred_at, source_id, description, url, \
                lang, tags, company_name, report_kind, fiscal_period, expected_date, expected_time, \
                calendar_label, calendar_fetched_at \
         FROM special_events \
         WHERE ticker = $1 AND exchange_mic = $2 AND source = $3 AND status = 'occurred' \
           AND event_type = $4 ORDER BY occurred_at, id",
    )
    .bind(ticker)
    .bind(mic)
    .bind(SOURCE_MFN)
    .bind(CORRECTION)
    .fetch_all(&mut *tx)
    .await?;
    let mut changes = Vec::new();
    for row in rows {
        let c = row.classify();
        let Some(kind) = c.report_kind.filter(|_| !c.is_correction) else {
            continue;
        };
        let to = event_type_of(kind);
        let restored = sqlx::query(concat!(
            "UPDATE special_events r SET event_type = $2, is_correction = false, \
                    report_kind = $3, fiscal_period = COALESCE(r.fiscal_period, $4) \
             WHERE r.id = $1 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM special_events e \
                   WHERE e.ticker = r.ticker AND e.exchange_mic = r.exchange_mic \
                     AND e.status = 'occurred' AND e.event_type = $2 AND NOT e.is_correction \
                     AND e.id <> r.id AND e.occurred_at <= r.occurred_at \
                     AND (e.occurred_at AT TIME ZONE '",
            model::mfn_timezone!(),
            "')::date = (r.occurred_at AT TIME ZONE '",
            model::mfn_timezone!(),
            "')::date)"
        ))
        .bind(row.id)
        .bind(to)
        .bind(kind.as_str())
        .bind(&c.fiscal_period)
        .execute(&mut *tx)
        .await?;
        if restored.rows_affected() == 1 {
            changes.push(Change::ResendRestored {
                id: row.id,
                ticker: row.ticker.clone(),
                source_id: row.source_id.clone().unwrap_or_default(),
                title: row.title().to_string(),
                to,
            });
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use model::generated::SpecialEvent;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
    }

    fn news_id(n: u32) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    #[allow(clippy::too_many_arguments)]
    fn event(
        ticker: &str,
        n: u32,
        event_type: &str,
        kind: &str,
        when: DateTime<Utc>,
        lang: &str,
        tags: &[&str],
        title: &str,
    ) -> SpecialEvent {
        SpecialEvent {
            ticker: ticker.into(),
            exchange_mic: "XCSE".into(),
            event_type: event_type.into(),
            occurred_at_unix_secs: when.timestamp(),
            description: title.into(),
            source: SOURCE_MFN.into(),
            source_id: news_id(n),
            url: format!("https://mfn.se/{n}"),
            lang: lang.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            report_kind: kind.into(),
            text: if event_type == COMPANY_ANNOUNCEMENT {
                format!("{title} text")
            } else {
                String::new()
            },
            ..Default::default()
        }
    }

    async fn store(pool: &PgPool, e: &SpecialEvent) -> String {
        reports::handle(pool, &reports::parse(e).unwrap())
            .await
            .unwrap()
    }

    async fn schedule(pool: &PgPool, ticker: &str, date: &str, kind: &str, period: &str) {
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, \
               source, report_kind, fiscal_period, expected_date, expected_time, calendar_label, \
               calendar_fetched_at) \
             VALUES ($1, 'XCSE', CASE WHEN $3 = 'annual' THEN 'annual_report' ELSE 'quarterly_report' END, \
               ($2::date + TIME '08:00') AT TIME ZONE 'Europe/Stockholm', 'scheduled', 'mfn', $3, $4, \
               $2::date, '08:00', 'Report ' || $4, '2026-10-01T00:00:00Z')",
        )
        .bind(ticker)
        .bind(date)
        .bind(kind)
        .bind(period)
        .execute(pool)
        .await
        .unwrap();
    }

    type RowView = (
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
        Option<NaiveDate>,
        Option<String>,
        Option<i64>,
        Option<String>,
        DateTime<Utc>,
    );

    async fn company_rows(pool: &PgPool, ticker: &str) -> Vec<RowView> {
        sqlx::query_as(
            "SELECT id, event_type, status, lang, fiscal_period, is_correction, expected_date, \
                    source_id, superseded_by, body_text, occurred_at \
             FROM special_events WHERE ticker = $1 ORDER BY occurred_at, id",
        )
        .bind(ticker)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    const CI_INSIDER: &[&str] = &[":regulatory", "sub:ci", "sub:ci:insider"];

    /// Stores every case of the issue the way the old classifier published
    /// them, and returns the id of Rockwool's wrong report.
    async fn seed(pool: &PgPool) -> i64 {
        // Rockwool: the English insider notice was a report and took the
        // scheduled report two days later; the Danish copy is an announcement.
        schedule(pool, "ROCK", "2026-12-18", "interim", "2026-Q3").await;
        let en = event(
            "ROCK",
            1,
            "quarterly_report",
            "interim",
            at(2026, 12, 16, 7, 0, 0),
            "en",
            CI_INSIDER,
            "Report on transactions of executives and related parties in ROCKWOOL A/S shares",
        );
        assert_eq!(store(pool, &en).await, "Matched(2026-12-18)");
        let da = event(
            "ROCK", 2, COMPANY_ANNOUNCEMENT, "", at(2026, 12, 16, 7, 0, 30), "da", CI_INSIDER,
            "Indberetning af ledende medarbejderes og n\u{e6}rtst\u{e5}endes transaktioner med ROCKWOOL A/S aktier",
        );
        assert_eq!(store(pool, &da).await, "inserted");

        // A calendar notice MFN tagged sub:ci:calendar, stored as a report.
        let cal = event(
            "CALN",
            3,
            "quarterly_report",
            "interim",
            at(2026, 9, 1, 6, 0, 0),
            "en",
            &[":regulatory", "sub:ci", "sub:ci:calendar"],
            "Issuer AB: Issuer changes date for publication of half-year report",
        );
        assert_eq!(store(pool, &cal).await, "Inserted");

        // A profit warning took the past Q3 date and made the real Q3 report,
        // later the same day, a re-send correction.
        schedule(pool, "PAST", "2026-11-05", "interim", "2026-Q3").await;
        let warning = event(
            "PAST",
            4,
            "quarterly_report",
            "interim",
            at(2026, 11, 5, 5, 0, 0),
            "en",
            &[":regulatory", "sub:ci", "sub:ci:other"],
            "Issuer A/S: Profit warning, the Q3 report will show lower sales",
        );
        assert_eq!(store(pool, &warning).await, "Matched(2026-11-05)");
        let q3 = event(
            "PAST",
            5,
            "quarterly_report",
            "interim",
            at(2026, 11, 5, 6, 0, 0),
            "en",
            &[
                ":regulatory",
                "sub:report",
                "sub:report:interim",
                "sub:report:interim:q3",
            ],
            "Issuer A/S: Interim report Q3 2026",
        );
        assert_eq!(store(pool, &q3).await, "Inserted");

        // An annual report document, stored as one announcement of two languages.
        let annual_tags = &[":regulatory", "sub:report", "sub:report:annual"];
        let doc_en = event(
            "VOLV",
            6,
            COMPANY_ANNOUNCEMENT,
            "",
            at(2026, 2, 26, 7, 0, 0),
            "en",
            annual_tags,
            "AB Volvo: Volvo Group publishes Annual Report 2025",
        );
        let doc_sv = event(
            "VOLV",
            7,
            COMPANY_ANNOUNCEMENT,
            "",
            at(2026, 2, 26, 7, 0, 20),
            "sv",
            annual_tags,
            "AB Volvo: Volvokoncernen publicerar \u{e5}rsredovisning 2025",
        );
        assert_eq!(store(pool, &doc_sv).await, "inserted");
        assert_eq!(store(pool, &doc_en).await, "twin");

        sqlx::query_scalar("SELECT id FROM special_events WHERE source_id = $1")
            .bind(news_id(1))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn wrong_rows(pool: &PgPool) -> (i64, i64) {
        sqlx::query_as(
            "SELECT \
               count(*) FILTER (WHERE event_type IN ('quarterly_report','annual_report','report_correction') \
                 AND EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:ci' OR t LIKE 'sub:ci:%')), \
               count(*) FILTER (WHERE event_type = 'company_announcement' \
                 AND EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:report' OR t LIKE 'sub:report:%') \
                 AND NOT EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:ci' OR t LIKE 'sub:ci:%')) \
             FROM special_events WHERE status = 'occurred'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_future_report_already_scheduled_again_moves_to_no_real_report(pool: PgPool) {
        let q3 = event(
            "ROCK",
            10,
            "quarterly_report",
            "interim",
            at(2026, 12, 12, 6, 0, 0),
            "en",
            &[":regulatory", "sub:report", "sub:report:interim"],
            "Rockwool A/S: Interim report Q3 2026",
        );
        assert_eq!(store(&pool, &q3).await, "Inserted");
        let rockwool_id = seed(&pool).await;
        schedule(&pool, "ROCK", "2026-12-18", "interim", "2026-Q3").await;
        let out = run(&pool, today(), true).await.unwrap();
        assert!(!out.changes.iter().any(
            |c| matches!(c, Change::ScheduledMovedToReport { ticker, .. } if ticker == "ROCK")
        ));
        let expected: Option<NaiveDate> =
            sqlx::query_scalar("SELECT expected_date FROM special_events WHERE source_id = $1")
                .bind(news_id(10))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(expected, None, "the recent report keeps no future date");
        let gone: bool =
            sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM special_events WHERE id = $1)")
                .bind(rockwool_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(gone);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_dry_run_lists_the_changes_and_changes_nothing(pool: PgPool) {
        seed(&pool).await;
        let before: Vec<RowView> = sqlx::query_as(
            "SELECT id, event_type, status, lang, fiscal_period, is_correction, expected_date, \
                    source_id, superseded_by, body_text, occurred_at FROM special_events ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let out = run(&pool, today(), false).await.unwrap();
        assert!(!out.changes.is_empty());
        assert!(matches!(
            out.changes[0],
            Change::ScheduledRestored { future: true, .. }
        ));
        let after: Vec<RowView> = sqlx::query_as(
            "SELECT id, event_type, status, lang, fiscal_period, is_correction, expected_date, \
                    source_id, superseded_by, body_text, occurred_at FROM special_events ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(before, after);
        assert_eq!(wrong_rows(&pool).await, (3, 1));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_correction_repairs_every_case_and_is_idempotent(pool: PgPool) {
        let rockwool_id = seed(&pool).await;
        let out = run(&pool, today(), true).await.unwrap();
        for c in &out.changes {
            tracing::info!(change = %c);
        }
        assert_eq!(wrong_rows(&pool).await, (0, 0));
        let mut wrong = out.wrong_report_news_ids.clone();
        wrong.sort();
        assert_eq!(wrong, [news_id(1), news_id(3), news_id(4)]);
        let mut taken = out.taken_over_row_ids.clone();
        taken.sort_unstable();
        assert_eq!(taken.len(), 2);
        assert!(taken.contains(&rockwool_id));

        // Rockwool: one announcement, English, at the earliest instant; the
        // scheduled report is back under the same id, so its analyst target
        // follows it again.
        let rock = company_rows(&pool, "ROCK").await;
        assert_eq!(rock.len(), 2, "{rock:?}");
        let ann = &rock[0];
        assert_eq!(
            (
                ann.1.as_str(),
                ann.2.as_str(),
                ann.3.as_deref(),
                ann.7.as_deref(),
                ann.10
            ),
            (
                COMPANY_ANNOUNCEMENT,
                "occurred",
                Some("en"),
                Some(news_id(1).as_str()),
                at(2026, 12, 16, 7, 0, 0)
            )
        );
        let sched = &rock[1];
        assert_eq!(
            (
                sched.0,
                sched.1.as_str(),
                sched.2.as_str(),
                sched.4.as_deref(),
                sched.6,
                sched.7.clone()
            ),
            (
                rockwool_id,
                QUARTERLY,
                "scheduled",
                Some("2026-Q3"),
                NaiveDate::from_ymd_opt(2026, 12, 18),
                None
            )
        );

        // The calendar notice is gone.
        assert!(company_rows(&pool, "CALN").await.is_empty());

        // The profit warning is an announcement, the Q3 report a report again
        // with the scheduled date it should have filled, and nothing links them.
        let past = company_rows(&pool, "PAST").await;
        assert_eq!(past.len(), 2, "{past:?}");
        assert_eq!(
            (past[0].1.as_str(), past[0].6, past[0].8),
            (COMPANY_ANNOUNCEMENT, None, None)
        );
        assert_eq!(
            (past[1].1.as_str(), past[1].5, past[1].6, past[1].8),
            (QUARTERLY, false, NaiveDate::from_ymd_opt(2026, 11, 5), None)
        );

        // The annual report document is one annual report, English, no text.
        let volv = company_rows(&pool, "VOLV").await;
        assert_eq!(volv.len(), 1, "{volv:?}");
        assert_eq!(
            (
                volv[0].1.as_str(),
                volv[0].3.as_deref(),
                volv[0].4.as_deref(),
                volv[0].9.clone()
            ),
            (ANNUAL, Some("en"), Some("2025"), None)
        );

        let again = run(&pool, today(), true).await.unwrap();
        assert!(again.changes.is_empty(), "{:?}", again.changes);
        assert_eq!(again.resends_flagged, 0);
    }
}
