//! Expiry of the Claude subscription token the analyst's Jobs run on.
//!
//! The Jobs get `CLAUDE_CODE_OAUTH_TOKEN` from `analyst-prep-secret`, a token
//! from `claude setup-token` that is valid for about a year and cannot renew
//! itself. Whoever stores it writes its expiry next to it in Vault
//! (`CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT`), and the ExternalSecret
//! [`META_SECRET`] holds that date alone. The analyst reads it through the
//! Kubernetes API at startup and every [`REFRESH_INTERVAL`], so a rotation
//! needs no restart, and exports [`EXPIRY_GAUGE`] and [`KNOWN_GAUGE`]. The
//! analyst can read only that one Secret, never the token.
//!
//! The date's format and the gauges' meaning are the same as conductor's
//! (`conductor/src/credential.rs`): an RFC 3339 date-time, or a date alone as
//! 00:00 UTC; an unknown date never sets the expiry gauge, and the 0/1 gauge
//! says whether the date is still being confirmed.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate};
use k8s_openapi::api::core::v1::Secret;
use kube::Api;
use tokio::sync::watch;

/// The Secret holding only the token's expiry date.
pub const META_SECRET: &str = "analyst-credential-meta";
/// The key of the expiry date in [`META_SECRET`].
pub const EXPIRES_AT_KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT";
/// Name of the expiry gauge, in Unix seconds.
pub const EXPIRY_GAUGE: &str = "analyst_claude_credential_expiry_timestamp_seconds";
/// Name of the 0/1 gauge that says whether the expiry could be read.
pub const KNOWN_GAUGE: &str = "analyst_claude_credential_expiry_known";
/// How often the Secret is read again.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(600);

/// What reading [`META_SECRET`] gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaState {
    /// The Secret does not exist.
    Missing,
    /// The Secret could not be read (no permission, API error).
    Unreadable,
    /// The value of [`EXPIRES_AT_KEY`], `None` when the key is absent.
    Value(Option<Vec<u8>>),
}

/// The outcome of one evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// The expiry, in Unix seconds.
    Known(i64),
    /// No usable date, and why. The expiry gauge is left as it is.
    Unknown(&'static str),
}

/// Parses an RFC 3339 date-time, or a date alone as 00:00 UTC, to Unix seconds.
pub fn parse_expires_at(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp());
    }
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
}

/// The expiry a read of the Secret gives. Pure, so it is tested without a
/// cluster.
pub fn expiry(state: &MetaState) -> Reading {
    let bytes = match state {
        MetaState::Missing => return Reading::Unknown("analyst-credential-meta does not exist"),
        MetaState::Unreadable => {
            return Reading::Unknown("analyst-credential-meta could not be read")
        }
        MetaState::Value(None) => {
            return Reading::Unknown("CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT is not set")
        }
        MetaState::Value(Some(bytes)) => bytes,
    };
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return Reading::Unknown("CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT is not UTF-8");
    };
    if raw.trim().is_empty() {
        return Reading::Unknown("CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT is not set");
    }
    match parse_expires_at(raw) {
        Some(ts) => Reading::Known(ts),
        None => Reading::Unknown(
            "CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT is not an RFC 3339 date or date-time",
        ),
    }
}

/// Applies a reading to the gauges. An unknown reading leaves the expiry gauge
/// untouched (a date is never invented, and a gauge cannot be removed), so
/// [`KNOWN_GAUGE`] is what tells Prometheus the date is no longer confirmed.
pub fn publish(reading: Reading) {
    match reading {
        Reading::Known(ts) => {
            metrics::gauge!(EXPIRY_GAUGE).set(ts as f64);
            metrics::gauge!(KNOWN_GAUGE).set(1.0);
        }
        Reading::Unknown(_) => metrics::gauge!(KNOWN_GAUGE).set(0.0),
    }
}

/// Logs a warning when an unknown reading differs from the previous one, and
/// an info line when it recovers. Quiet while the state does not change.
#[derive(Debug, Default)]
pub struct StateLog {
    last: Option<Reading>,
}

impl StateLog {
    /// Records `reading`, logging only on a change of state.
    pub fn observe(&mut self, reading: Reading) {
        let state = |r: &Reading| match r {
            Reading::Unknown(why) => Some(*why),
            Reading::Known(_) => None,
        };
        let before = self.last.as_ref().and_then(state);
        let now = state(&reading);
        if before != now {
            match now {
                Some(why) => tracing::warn!(
                    reason = why,
                    "Claude credential expiry unknown; the expiry gauge is not set"
                ),
                None if self.last.is_some() => {
                    tracing::info!("Claude credential expiry known again")
                }
                None => {}
            }
        }
        self.last = Some(reading);
    }
}

/// Where the expiry date is read from.
#[async_trait]
pub trait MetaSource: Send + Sync {
    /// Reads [`EXPIRES_AT_KEY`] of [`META_SECRET`].
    async fn read(&self) -> MetaState;
}

/// [`META_SECRET`] in the analyst's own namespace, through the Kubernetes API.
pub struct KubeMetaSource {
    secrets: Api<Secret>,
}

impl KubeMetaSource {
    /// Reads the Secret in `namespace` with `client`.
    pub fn new(client: kube::Client, namespace: &str) -> KubeMetaSource {
        KubeMetaSource {
            secrets: Api::namespaced(client, namespace),
        }
    }
}

#[async_trait]
impl MetaSource for KubeMetaSource {
    async fn read(&self) -> MetaState {
        match self.secrets.get_opt(META_SECRET).await {
            Ok(None) => MetaState::Missing,
            Ok(Some(secret)) => MetaState::Value(
                secret
                    .data
                    .and_then(|mut data| data.remove(EXPIRES_AT_KEY))
                    .map(|value| value.0),
            ),
            Err(error) => {
                tracing::debug!(%error, "cannot read analyst-credential-meta");
                MetaState::Unreadable
            }
        }
    }
}

/// Reads the source once, publishes the result and returns it.
pub async fn refresh(source: &dyn MetaSource, log: &mut StateLog) -> Reading {
    let reading = expiry(&source.read().await);
    log.observe(reading);
    publish(reading);
    reading
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Publishes the expiry at startup and every [`REFRESH_INTERVAL`] until `stop`.
pub async fn run(source: Box<dyn MetaSource>, mut stop: watch::Receiver<bool>) {
    let mut log = StateLog::default();
    let mut tick = tokio::time::interval(REFRESH_INTERVAL);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                refresh(source.as_ref(), &mut log).await;
            }
            _ = stopped(&mut stop) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn value(text: &str) -> MetaState {
        MetaState::Value(Some(text.as_bytes().to_vec()))
    }

    #[test]
    fn date_only_is_midnight_utc() {
        assert_eq!(expiry(&value("2027-11-14")), Reading::Known(1_826_150_400));
    }

    #[test]
    fn date_time_is_parsed() {
        assert_eq!(
            expiry(&value("2027-11-14T10:00:00Z")),
            Reading::Known(1_826_150_400 + 36_000)
        );
        assert_eq!(
            expiry(&value("2027-11-14T12:00:00+02:00\n")),
            Reading::Known(1_826_150_400 + 36_000)
        );
    }

    #[test]
    fn a_missing_unreadable_empty_or_invalid_date_is_unknown() {
        for state in [
            MetaState::Missing,
            MetaState::Unreadable,
            MetaState::Value(None),
            value(""),
            value("next year"),
            MetaState::Value(Some(vec![0xff, 0xfe])),
        ] {
            assert!(matches!(expiry(&state), Reading::Unknown(_)), "{state:?}");
        }
    }

    struct Scripted(Mutex<Vec<MetaState>>);

    #[async_trait]
    impl MetaSource for Scripted {
        async fn read(&self) -> MetaState {
            self.0.lock().expect("lock").remove(0)
        }
    }

    #[tokio::test]
    async fn the_value_follows_a_rotated_secret_without_a_restart() {
        let source = Scripted(Mutex::new(vec![
            MetaState::Missing,
            value("2027-11-14"),
            value("2028-11-14"),
            MetaState::Unreadable,
        ]));
        let mut log = StateLog::default();
        assert!(matches!(
            refresh(&source, &mut log).await,
            Reading::Unknown(_)
        ));
        assert_eq!(
            refresh(&source, &mut log).await,
            Reading::Known(1_826_150_400)
        );
        assert_eq!(
            refresh(&source, &mut log).await,
            Reading::Known(1_857_772_800)
        );
        assert!(matches!(
            refresh(&source, &mut log).await,
            Reading::Unknown(_)
        ));
    }

    #[test]
    fn state_log_only_changes_on_transition() {
        let mut log = StateLog::default();
        let unknown = Reading::Unknown("x");
        log.observe(unknown);
        assert_eq!(log.last, Some(unknown));
        log.observe(Reading::Known(1));
        assert_eq!(log.last, Some(Reading::Known(1)));
    }
}
