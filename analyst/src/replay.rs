//! The age limit on re-sent releases.
//!
//! chronicle sends old releases again (a backfill, and every night the latest
//! page of each company's feed). A release published longer ago than
//! `REPLAY_MAX_AGE` when it is consumed is too old for the analyst to act on:
//! it starts no profile run and writes no decision. Every consumer asks the
//! one function here, with the instant it consumed the release.

use std::time::Duration;

use chrono::{DateTime, Utc};

/// The default of `REPLAY_MAX_AGE`.
pub const DEFAULT_REPLAY_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// True when a release published at `published_at` is more than `max_age`
/// older than `now`. Exactly at the limit is not too old, and neither is a
/// publish time in the future.
pub fn too_old(now: DateTime<Utc>, published_at: DateTime<Utc>, max_age: Duration) -> bool {
    (now - published_at).to_std().is_ok_and(|age| age > max_age)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as Chrono, TimeZone};

    #[test]
    fn the_limit_itself_and_the_future_are_not_too_old() {
        let now = Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap();
        let limit = Duration::from_secs(7 * 24 * 3600);
        assert!(!too_old(now, now - Chrono::days(7), limit));
        assert!(too_old(
            now,
            now - Chrono::days(7) - Chrono::seconds(1),
            limit
        ));
        assert!(!too_old(now, now - Chrono::days(6), limit));
        assert!(!too_old(now, now + Chrono::hours(1), limit));
        assert!(too_old(now, now - Chrono::days(30), limit));
    }
}
