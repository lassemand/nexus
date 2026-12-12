//! What a preparation Job reports about itself in its upload or abort
//! (`stats`, `transcript`), read leniently, and what the analyst measures of
//! the upload. A field that is missing or malformed is left empty: it never
//! makes a kernel upload fail.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::store::{FailureReason, RunRecord, RunStats, Transcript};

/// The largest transcript stored, gzip-compressed, in bytes.
pub const MAX_TRANSCRIPT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 200;

fn text(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_TEXT_CHARS).collect())
}

fn float(value: Option<&Value>) -> Option<f64> {
    let number = value?.as_f64()?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn integer(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return (number >= 0).then_some(number);
    }
    let number = value.as_f64()?;
    (number.is_finite() && number >= 0.0 && number.fract() == 0.0 && number < 9.0e15)
        .then_some(number as i64)
}

fn small(value: Option<i64>) -> Option<i32> {
    value.map(|v| i32::try_from(v).unwrap_or(i32::MAX))
}

/// Reads the Job's `stats` object: identity, resources and the agent's turns
/// and tokens. Output sizes and checks are not the Job's to report.
pub fn job_stats(stats: Option<&Value>) -> RunStats {
    let Some(stats) = stats.filter(|stats| stats.is_object()) else {
        return RunStats::default();
    };
    let get = |key: &str| stats.get(key);
    RunStats {
        claude_code_version: text(get("claude_code_version")),
        model: text(get("model")),
        cpu_seconds: float(get("cpu_seconds")),
        memory_peak_bytes: integer(get("memory_peak_bytes")),
        wall_seconds: float(get("wall_seconds")),
        fetch_seconds: float(get("fetch_seconds")),
        claude_seconds: float(get("claude_seconds")),
        build_seconds: float(get("build_seconds")),
        turns: small(integer(get("turns"))),
        input_tokens: integer(get("input_tokens")),
        output_tokens: integer(get("output_tokens")),
        ..RunStats::default()
    }
}

/// Reads the Job's `transcript` object, `{"gzip_base64", "truncated"}`. `None`
/// when it is absent, not base64, not gzip or over [`MAX_TRANSCRIPT_BYTES`].
pub fn job_transcript(transcript: Option<&Value>) -> Option<Transcript> {
    let transcript = transcript?;
    let encoded = transcript.get("gzip_base64")?.as_str()?;
    if encoded.len() > MAX_TRANSCRIPT_BYTES / 3 * 4 + 8 {
        tracing::warn!("a transcript over the cap was not stored");
        return None;
    }
    let gzip = crate::b64::decode(encoded)?;
    if !gzip.starts_with(&[0x1f, 0x8b]) {
        tracing::warn!("a transcript that is not gzip was not stored");
        return None;
    }
    if gzip.len() > MAX_TRANSCRIPT_BYTES {
        tracing::warn!(
            bytes = gzip.len(),
            "a transcript outside its limits was not stored"
        );
        return None;
    }
    Some(Transcript {
        gzip,
        truncated: transcript
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Reads the Job's `failure_reason`, the machine-readable reason it gives for
/// a run that ended without a result (`rate_limited`). An unknown value is
/// logged and ignored: the run is then an ordinary failure.
pub fn job_failure_reason(value: Option<&Value>) -> Option<FailureReason> {
    let raw = value?.as_str()?;
    let reason = FailureReason::parse(raw);
    if reason.is_none() {
        let shown: String = raw.chars().take(MAX_TEXT_CHARS).collect();
        tracing::warn!(failure_reason = %shown, "an unknown failure_reason was ignored");
    }
    reason
}

/// Reads the instant the usage limit resets, `rate_limit_resets_at`: an RFC 3339
/// text or Unix seconds. Anything else is ignored.
pub fn job_rate_limit_resets_at(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text.trim())
            .ok()
            .map(|at| at.with_timezone(&Utc));
    }
    DateTime::from_timestamp(integer(Some(value))?, 0)
}

/// What a Job sent about its run, from the body of an upload or an abort.
pub fn from_body(body: &Value) -> RunRecord {
    RunRecord {
        stats: job_stats(body.get("stats")),
        transcript: job_transcript(body.get("transcript")),
        failure_reason: job_failure_reason(body.get("failure_reason")),
        rate_limit_resets_at: job_rate_limit_resets_at(body.get("rate_limit_resets_at")),
    }
}

fn count(value: Option<&Value>) -> Option<i32> {
    value
        .and_then(Value::as_array)
        .map(|items| i32::try_from(items.len()).unwrap_or(i32::MAX))
}

/// Adds what the analyst measured of an uploaded kernel to what the Job
/// reported: the sizes, the declared counts and the validator's result.
pub fn with_output(
    mut record: RunRecord,
    wasm_bytes: usize,
    source: &str,
    kernel_json: &Value,
    fixtures: usize,
    checks: Value,
) -> RunRecord {
    let stats = &mut record.stats;
    stats.wasm_bytes = Some(i32::try_from(wasm_bytes).unwrap_or(i32::MAX));
    stats.source_lines = Some(i32::try_from(source.lines().count()).unwrap_or(i32::MAX));
    stats.source_bytes = Some(i32::try_from(source.len()).unwrap_or(i32::MAX));
    stats.declared_metrics = count(kernel_json.get("metrics"));
    stats.fixtures = Some(i32::try_from(fixtures).unwrap_or(i32::MAX));
    stats.decision_cases = count(kernel_json.get("decision_cases"));
    stats.checks = Some(checks);
    record
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_known_failure_reason_is_kept() {
        let body =
            json!({"abort": "Claude Code hit a usage limit", "failure_reason": "rate_limited"});
        assert_eq!(
            from_body(&body).failure_reason,
            Some(FailureReason::RateLimited)
        );
        for other in [
            json!({"failure_reason": "tired"}),
            json!({"failure_reason": 429}),
            json!({"failure_reason": null}),
            json!({}),
        ] {
            assert_eq!(from_body(&other).failure_reason, None, "{other}");
        }
    }

    #[test]
    fn a_reset_time_is_read_as_text_or_unix_seconds() {
        let at = DateTime::from_timestamp(1_797_000_000, 0);
        assert_eq!(
            job_rate_limit_resets_at(Some(&json!("2026-12-11T14:40:00Z"))),
            at
        );
        assert_eq!(job_rate_limit_resets_at(Some(&json!(1_797_000_000))), at);
        for bad in [json!("soon"), json!(-5), json!(null), json!({})] {
            assert_eq!(job_rate_limit_resets_at(Some(&bad)), None, "{bad}");
        }
        assert_eq!(job_rate_limit_resets_at(None), None);
    }

    #[test]
    fn the_jobs_numbers_are_read() {
        let stats = job_stats(Some(&json!({
            "claude_code_version": "2.1.285", "model": "claude-opus-5-5",
            "cpu_seconds": 812.5, "memory_peak_bytes": 2147483648u64,
            "wall_seconds": 1500.25, "fetch_seconds": 12.0, "claude_seconds": 1300.0,
            "build_seconds": 40.5, "turns": 61, "input_tokens": 12345, "output_tokens": 6789.0
        })));
        assert_eq!(stats.claude_code_version.as_deref(), Some("2.1.285"));
        assert_eq!(stats.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(stats.cpu_seconds, Some(812.5));
        assert_eq!(stats.memory_peak_bytes, Some(2_147_483_648));
        assert_eq!(stats.wall_seconds, Some(1500.25));
        assert_eq!(stats.turns, Some(61));
        assert_eq!(stats.input_tokens, Some(12345));
        assert_eq!(stats.output_tokens, Some(6789));
    }

    #[test]
    fn missing_null_and_malformed_fields_are_left_empty() {
        let stats = job_stats(Some(&json!({
            "memory_peak_bytes": null, "cpu_seconds": "fast", "turns": -3,
            "wall_seconds": -1.0, "input_tokens": 1.5, "model": "  ", "fetch_seconds": 2.0
        })));
        assert_eq!(
            stats,
            RunStats {
                fetch_seconds: Some(2.0),
                ..RunStats::default()
            }
        );
        assert_eq!(job_stats(None), RunStats::default());
        assert_eq!(job_stats(Some(&json!("nonsense"))), RunStats::default());
    }

    #[test]
    fn a_transcript_is_decoded_or_dropped() {
        let transcript = job_transcript(Some(
            &json!({"gzip_base64": "H4sIAAAAAAAA", "truncated": true}),
        ))
        .expect("a transcript");
        assert_eq!(transcript.gzip, [0x1f, 0x8b, 0x08, 0, 0, 0, 0, 0, 0]);
        assert!(transcript.truncated);
        assert_eq!(
            job_transcript(Some(&json!({"gzip_base64": "H4sIAAAAAAAA"}))).map(|t| t.truncated),
            Some(false)
        );
        for bad in [
            json!({"gzip_base64": "not base64!"}),
            json!({"gzip_base64": ""}),
            json!({"gzip_base64": "Zm9vYmFy"}),
            json!({"truncated": true}),
            json!("text"),
        ] {
            assert_eq!(job_transcript(Some(&bad)), None, "{bad}");
        }
        assert_eq!(job_transcript(None), None);
    }

    #[test]
    fn the_output_is_measured_from_the_upload() {
        let kernel =
            json!({"metrics": [{"key": "a"}, {"key": "b"}], "decision_cases": [{}, {}, {}]});
        let record = with_output(
            RunRecord::default(),
            4096,
            "fn a() {}\nfn b() {}\n",
            &kernel,
            3,
            json!({"failures": []}),
        );
        let stats = record.stats;
        assert_eq!(stats.wasm_bytes, Some(4096));
        assert_eq!(stats.source_lines, Some(2));
        assert_eq!(stats.source_bytes, Some(20));
        assert_eq!(stats.declared_metrics, Some(2));
        assert_eq!(stats.fixtures, Some(3));
        assert_eq!(stats.decision_cases, Some(3));
        assert_eq!(stats.checks, Some(json!({"failures": []})));
        let none = with_output(RunRecord::default(), 0, "", &json!({}), 0, json!({}));
        assert_eq!(none.stats.declared_metrics, None);
        assert_eq!(none.stats.source_lines, Some(0));
    }
}
