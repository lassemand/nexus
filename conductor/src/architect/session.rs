//! Running one architect session: Claude Code as its own uid, one shot, with
//! what it did read from its output stream.
//!
//! Conductor starts `conductor-architect-switch`, which can only become the
//! architect uid and run `conductor-architect-session` there. That uid cannot
//! be signalled by conductor's, so the session script enforces the timeout;
//! the one here is a backstop that gives up waiting.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use super::guard::{COMMENT, CREATE};

/// How much longer than the session's own timeout conductor waits.
const GRACE: Duration = Duration::from_secs(90);

/// Most of the session's stderr kept for the log.
const MAX_STDERR: u64 = 4_000;

/// What a session's output stream says it did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Exit status; `None` when it was killed or never ended.
    pub status: Option<i32>,
    /// Whether the one write to Linear went through.
    pub written: bool,
    /// Whether Claude's usage or rate limit stopped it.
    pub rate_limited: bool,
    /// When that limit resets, if Claude said so.
    pub resets_at: Option<DateTime<Utc>>,
    /// The result's subtype, e.g. `success` or `error_max_turns`.
    pub subtype: Option<String>,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Turns taken.
    pub turns: Option<u64>,
    /// The session's last message.
    pub text: String,
    /// The end of its stderr.
    pub stderr: String,
}

impl Outcome {
    /// Whether the session ended by itself with a result.
    pub fn healthy(&self) -> bool {
        self.status == Some(0) && self.subtype.is_some() && !self.is_error
    }

    /// How it ended, for an error message.
    pub fn describe(&self) -> String {
        let status = self
            .status
            .map_or("without an exit status".to_string(), |s| {
                format!("exit {s}")
            });
        let subtype = self.subtype.as_deref().unwrap_or("no result");
        let mut out = format!("Claude Code ended with {status}, {subtype}");
        if let Some(last) = self.stderr.trim().lines().last() {
            out += &format!(": {last}");
        }
        out
    }
}

/// Reads Claude Code's `stream-json` output line by line.
#[derive(Debug, Default)]
pub struct StreamReader {
    outcome: Outcome,
    writes: HashSet<String>,
    limit_seen: bool,
}

impl StreamReader {
    /// Takes in one line; anything that is not a JSON object is skipped.
    pub fn line(&mut self, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let content = value["message"]["content"].as_array();
        match value["type"].as_str() {
            Some("assistant") => {
                self.limit_seen |=
                    value["error"] == "rate_limit" || value["api_error_status"] == 429;
                for part in content.into_iter().flatten() {
                    let name = part["name"].as_str().unwrap_or_default();
                    if let (true, Some(id)) =
                        (matches!(name, CREATE | COMMENT), part["id"].as_str())
                    {
                        self.writes.insert(id.to_string());
                    }
                }
            }
            Some("user") => {
                for part in content.into_iter().flatten() {
                    let id = part["tool_use_id"].as_str().unwrap_or_default();
                    if part["type"] == "tool_result"
                        && part["is_error"] != true
                        && self.writes.contains(id)
                    {
                        self.outcome.written = true;
                    }
                }
            }
            Some("rate_limit_event") => {
                let info = &value["rate_limit_info"];
                self.limit_seen |= info["status"] == "rejected";
                if let Some(at) = info["resetsAt"].as_f64().filter(|at| *at > 0.0) {
                    let secs = if at > 1e11 { at / 1000.0 } else { at };
                    self.outcome.resets_at = DateTime::from_timestamp(secs as i64, 0);
                }
            }
            Some("result") => {
                self.limit_seen |= value["api_error_status"] == 429;
                self.outcome.subtype = value["subtype"].as_str().map(str::to_string);
                self.outcome.is_error = value["is_error"] == true;
                self.outcome.turns = value["num_turns"].as_u64();
                self.outcome.text = value["result"].as_str().unwrap_or_default().to_string();
            }
            _ => {}
        }
    }

    /// The outcome, once the session has ended with `status`. A limit counts
    /// only when the session failed: Claude Code retries a passing one itself.
    pub fn finish(mut self, status: Option<i32>, stderr: String) -> Outcome {
        self.outcome.status = status;
        self.outcome.stderr = stderr;
        self.outcome.rate_limited = self.limit_seen && (status != Some(0) || self.outcome.is_error);
        self.outcome
    }
}

/// Starts sessions. Tests replace it.
#[async_trait::async_trait]
pub trait ArchitectSession: Send + Sync {
    /// Whether a session can start here; `Err` says why not.
    async fn ready(&self) -> Result<(), String>;
    /// Runs one session on the job folder `job` (a name under the jobs
    /// folder, with `plan.json`, `prompt.md`, `context/` and `repo/` in it).
    async fn run(&self, job: &str) -> std::io::Result<Outcome>;
}

/// [`ArchitectSession`] through the uid switch.
#[derive(Debug, Clone)]
pub struct SwitchSession {
    /// `conductor-architect-switch`.
    pub switch: PathBuf,
    /// The uid it must become.
    pub uid: u32,
    /// The reviewer's folder, which that uid must not be able to enter.
    pub review_root: PathBuf,
    pub model: String,
    pub max_turns: u32,
    pub timeout: Duration,
}

/// Whether users outside owner and group have any access to `path`.
fn open_to_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o007 != 0)
}

#[async_trait::async_trait]
impl ArchitectSession for SwitchSession {
    async fn ready(&self) -> Result<(), String> {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if !set("CLAUDE_CODE_OAUTH_TOKEN") && !set("ANTHROPIC_API_KEY") {
            return Err("neither CLAUDE_CODE_OAUTH_TOKEN nor ANTHROPIC_API_KEY is set".into());
        }
        if open_to_others(&self.review_root) {
            return Err(format!(
                "{} is open to other users, so the session could read the reviewer's identity \
                 (the chart's init container closes it)",
                self.review_root.display()
            ));
        }
        let out = tokio::process::Command::new(&self.switch)
            .arg("--probe")
            .output()
            .await
            .map_err(|e| format!("{} cannot run: {e}", self.switch.display()))?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || said != self.uid.to_string() {
            return Err(format!(
                "{} does not switch to uid {}: {said} {}",
                self.switch.display(),
                self.uid,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    async fn run(&self, job: &str) -> std::io::Result<Outcome> {
        let mut child = tokio::process::Command::new(&self.switch)
            .arg(job)
            .arg(self.timeout.as_secs().to_string())
            .arg(self.max_turns.to_string())
            .arg(&self.model)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let errors = tokio::spawn(async move {
            let mut kept = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = (&mut stderr).take(MAX_STDERR).read_to_end(&mut kept).await;
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            }
            String::from_utf8_lossy(&kept).into_owned()
        });
        let mut reader = StreamReader::default();
        let ended = tokio::time::timeout(self.timeout + GRACE, async {
            if let Some(stdout) = stdout {
                let mut lines = BufReader::new(stdout).lines();
                while let Some(line) = lines.next_line().await? {
                    reader.line(&line);
                }
            }
            child.wait().await
        })
        .await;
        match ended {
            Ok(status) => {
                let status = status?;
                Ok(reader.finish(status.code(), errors.await.unwrap_or_default()))
            }
            Err(_) => {
                errors.abort();
                Ok(reader.finish(None, "it did not end at its timeout".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(lines: &[Value], status: i32) -> Outcome {
        let mut reader = StreamReader::default();
        reader.line("not json");
        for line in lines {
            reader.line(&line.to_string());
        }
        reader.finish(Some(status), String::new())
    }

    fn call(name: &str, id: &str) -> Value {
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name}]}})
    }

    fn result_of(id: &str, is_error: bool) -> Value {
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": is_error}]}})
    }

    #[test]
    fn a_write_counts_only_when_it_succeeded() {
        let done = json!({"type": "result", "subtype": "success", "num_turns": 9, "result": "ok"});
        let outcome = read(&[call(CREATE, "a"), result_of("a", false), done.clone()], 0);
        assert!(outcome.written && outcome.healthy());
        assert_eq!((outcome.turns, outcome.text.as_str()), (Some(9), "ok"));
        assert!(!read(&[call(CREATE, "a"), result_of("a", true), done.clone()], 0).written);
        assert!(!read(&[call(CREATE, "a"), done.clone()], 0).written);
        assert!(!read(&[call("Read", "a"), result_of("a", false), done], 0).written);
    }

    #[test]
    fn a_usage_limit_is_read_from_claudes_own_fields() {
        let failed = json!({"type": "result", "subtype": "success", "is_error": true, "api_error_status": 429});
        assert!(read(&[failed], 1).rate_limited);
        let event = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": 1_800_000_000}});
        let outcome = read(std::slice::from_ref(&event), 1);
        assert!(outcome.rate_limited);
        assert_eq!(outcome.resets_at.unwrap().timestamp(), 1_800_000_000);
        assert!(read(&[json!({"type": "assistant", "error": "rate_limit"})], 1).rate_limited);
        let done = json!({"type": "result", "subtype": "success"});
        assert!(
            !read(&[event, done], 0).rate_limited,
            "it went on by itself"
        );
        let text = json!({"type": "result", "is_error": true, "result": "rate_limit 429"});
        assert!(!read(&[text], 1).rate_limited, "never from text");
    }

    #[test]
    fn a_session_without_a_result_is_not_healthy() {
        let outcome = read(&[], 124);
        assert!(!outcome.healthy());
        assert_eq!(
            outcome.describe(),
            "Claude Code ended with exit 124, no result"
        );
    }

    fn switch(dir: &Path, script: &str) -> SwitchSession {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("switch");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        SwitchSession {
            switch: path,
            uid: 1002,
            review_root: dir.join("review"),
            model: "opus".into(),
            max_turns: 30,
            timeout: Duration::from_secs(20),
        }
    }

    #[tokio::test]
    async fn the_switch_gets_the_job_and_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let session = switch(
            dir.path(),
            r#"echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$*\"}"; echo oops >&2; exit 3"#,
        );
        let outcome = session.run("job-1-1").await.unwrap();
        assert_eq!(outcome.text, "job-1-1 20 30 opus");
        assert_eq!(outcome.status, Some(3));
        assert_eq!(outcome.stderr, "oops\n");
    }

    #[tokio::test]
    async fn it_is_not_ready_while_the_reviewers_folder_is_open_or_the_uid_is_wrong() {
        use std::os::unix::fs::PermissionsExt;
        std::env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "t");
        let dir = tempfile::tempdir().unwrap();
        let review = dir.path().join("review");
        std::fs::create_dir(&review).unwrap();
        let mode =
            |m| std::fs::set_permissions(&review, std::fs::Permissions::from_mode(m)).unwrap();
        let session = switch(dir.path(), "echo 1002");
        mode(0o755);
        let reason = session.ready().await.unwrap_err();
        assert!(reason.contains("open to other users"), "{reason}");
        mode(0o750);
        session.ready().await.unwrap();
        let session = switch(dir.path(), "echo 1000");
        assert!(session.ready().await.is_err());
    }
}
