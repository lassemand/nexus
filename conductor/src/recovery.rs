//! Resuming turns lost to a pod restart or a vanished tmux session (NEX-323).
//!
//! A turn whose session dies before `Stop` is recorded `Lost`. When the event
//! it was working on is a task or an author follow-up, the registry queues a
//! [`InboundEvent::ResumeLost`] in the same transaction, at the front of the
//! set's queue and not before [`ResumeSettings::delay`]. The dispatcher checks
//! the issue in Linear before it starts anything, then resumes the same Claude
//! conversation with a fixed preamble ([`resume_preamble`]) ahead of the
//! original task, so the agent continues the work it already has instead of
//! starting over. At most [`ResumeSettings::max`] resumes are made per issue.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::InboundEvent;

/// Default for `CONDUCTOR_LOST_RESUME_DELAY`.
pub const DEFAULT_RESUME_DELAY: &str = "2m";
/// Default for `CONDUCTOR_LOST_RESUME_MAX`.
pub const DEFAULT_RESUME_MAX: u32 = 2;

/// How a lost turn was detected, which is all conductor knows of its cause.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LostCause {
    /// Found at startup: the previous container ended with the turn running.
    PodRestart,
    /// The set's tmux session disappeared while conductor kept running.
    SessionVanished,
}

impl LostCause {
    /// The cause in words, as comments and the preamble say it.
    pub fn as_str(self) -> &'static str {
        match self {
            LostCause::PodRestart => "pod restart",
            LostCause::SessionVanished => "session vanished",
        }
    }

    /// The `path` label of `conductor_lost_turns_total`.
    pub fn path(self) -> &'static str {
        match self {
            LostCause::PodRestart => "startup",
            LostCause::SessionVanished => "tmux",
        }
    }

    /// Parses [`LostCause::as_str`] back, for the attempt table.
    pub fn from_str_lossy(s: &str) -> LostCause {
        if s == LostCause::PodRestart.as_str() {
            LostCause::PodRestart
        } else {
            LostCause::SessionVanished
        }
    }
}

/// How lost turns are resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeSettings {
    /// Earliest a resume is delivered after the loss.
    pub delay: Duration,
    /// Most resumes per issue before conductor gives up; `0` turns resuming off.
    pub max: u32,
}

impl Default for ResumeSettings {
    fn default() -> Self {
        ResumeSettings {
            delay: Duration::from_secs(120),
            max: DEFAULT_RESUME_MAX,
        }
    }
}

/// `conductor serve` flags for lost-turn recovery.
#[derive(Debug, Clone, clap::Args)]
pub struct ResumeArgs {
    /// How long after a lost turn its resume is delivered at the earliest:
    /// `2m`, `120s`, `1h`, or plain minutes.
    #[arg(long, env = "CONDUCTOR_LOST_RESUME_DELAY", default_value = DEFAULT_RESUME_DELAY, value_parser = crate::review::parse_duration)]
    pub lost_resume_delay: Duration,

    /// Most resumes of lost turns per issue in a row; `0` turns resuming off.
    #[arg(long, env = "CONDUCTOR_LOST_RESUME_MAX", default_value_t = DEFAULT_RESUME_MAX, value_parser = clap::value_parser!(u32).range(0..=100))]
    pub lost_resume_max: u32,
}

impl ResumeArgs {
    /// The resolved settings.
    pub fn settings(&self) -> ResumeSettings {
        ResumeSettings {
            delay: self.lost_resume_delay,
            max: self.lost_resume_max,
        }
    }
}

/// What a lost event is resumed for: the key attempts are counted under (the
/// Linear identifier, or `<repo>#<pr>` for a pull request comment) and the
/// Linear issue to check and comment on, if there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeTarget {
    /// Key of the attempt count.
    pub key: String,
    /// The Linear issue, when the event names one.
    pub issue: Option<String>,
}

/// The target of a lost event, or `None` when such an event is not resumed.
///
/// Tasks and the author's follow-ups are resumed; a resume that is lost again
/// is resumed for its original event. Everything else (close notices, review
/// requests, CI bookkeeping) is not work an agent was doing.
pub fn resume_target(event: &InboundEvent) -> Option<ResumeTarget> {
    let linear = |id: &str| {
        (!id.trim().is_empty()).then(|| ResumeTarget {
            key: id.to_string(),
            issue: Some(id.to_string()),
        })
    };
    match event {
        InboundEvent::LinearIssueTodo { issue, .. } => linear(&issue.identifier),
        InboundEvent::ReviewFeedback { issue, .. }
        | InboundEvent::PrChecksFailed { issue, .. }
        | InboundEvent::PrChecksPassed { issue, .. } => linear(issue),
        InboundEvent::GithubPrComment { comment, .. } => Some(ResumeTarget {
            key: format!("{}#{}", comment.repo, comment.pr_number),
            issue: None,
        }),
        InboundEvent::MainChecksFailed { repo, sha, .. } => Some(ResumeTarget {
            key: format!("{repo}@{sha}"),
            issue: None,
        }),
        InboundEvent::ResumeLost { original, .. } => resume_target(original),
        InboundEvent::LinearIssueClosed { .. }
        | InboundEvent::LinearIssueStateChanged { .. }
        | InboundEvent::ReviewCommand { .. }
        | InboundEvent::GithubChecksCompleted { .. }
        | InboundEvent::GithubMainChecksCompleted { .. }
        | InboundEvent::GithubPrReady { .. }
        | InboundEvent::DependabotPrClosed { .. }
        | InboundEvent::WorkflowRunCompleted { .. }
        | InboundEvent::GithubPrPushed { .. }
        | InboundEvent::ReviewRequested { .. }
        | InboundEvent::DependencyReviewLabelled { .. }
        | InboundEvent::DependencyReviewRequested { .. } => None,
    }
}

/// The event a resume stands for, unwrapping resumes of resumes.
pub fn original_event(event: &InboundEvent) -> &InboundEvent {
    match event {
        InboundEvent::ResumeLost { original, .. } => original_event(original),
        other => other,
    }
}

/// Formats a duration for a comment: whole minutes when it is a whole number
/// of them, else seconds.
pub fn describe_delay(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        let m = secs / 60;
        format!("{m} minute{}", if m == 1 { "" } else { "s" })
    } else {
        format!("{secs} second{}", if secs == 1 { "" } else { "s" })
    }
}

/// The Linear comment for one lost turn that will be resumed.
pub fn interrupted_comment(
    cause: LostCause,
    at: DateTime<Utc>,
    delay: Duration,
    attempt: u32,
    max: u32,
) -> String {
    format!(
        "Run interrupted ({}) at {}; resuming in {} (attempt {attempt} of {max}).",
        cause.as_str(),
        at.to_rfc3339_opts(SecondsFormat::Secs, true),
        describe_delay(delay),
    )
}

/// The Linear comment when the attempt limit is reached.
pub fn limit_comment(lost: u32, cause: LostCause) -> String {
    format!(
        "Run lost {lost} times in a row (last cause: {}); not restarted automatically. \
         Likely out of memory — move the issue to Todo to retry.",
        cause.as_str()
    )
}

/// The fixed text put ahead of the original task in a resumed turn.
///
/// Only conductor's own values go into it (the identifier, the cause, the
/// attempt and the branch); nothing from the crash.
pub fn resume_preamble(
    issue: Option<&str>,
    cause: LostCause,
    attempt: u32,
    max: u32,
    branch: Option<&str>,
) -> String {
    let subject = issue.unwrap_or("this pull request");
    let never = match issue {
        Some(id) => format!("Never open a second pull request for {id}."),
        None => "Never open a second pull request.".to_string(),
    };
    let head = match branch {
        Some(b) => b.to_string(),
        None => "\"$(git branch --show-current)\"".to_string(),
    };
    format!(
        "<conductor-resume issue=\"{subject}\" cause=\"{cause}\" attempt=\"{attempt}\" of=\"{max}\">\n\
         Your previous turn on {subject} was interrupted ({cause}) before it finished. \
         The worktree, including uncommitted changes, is as that turn left it.\n\
         Before anything else:\n\
         1. Run `git status` and `git log --oneline -20` to see what the interrupted turn already did.\n\
         2. Look for an existing pull request for the branch: `gh pr list --head {head} --state all` \
         (or the GitHub MCP `list_pull_requests` with that head).\n\
         3. Continue that work from where it stopped; do not start over.\n\
         4. Push to the existing pull request. {never}\n\
         The original task follows.\n\
         </conductor-resume>\n",
        cause = cause.as_str(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests_support::linear_event;

    #[test]
    fn delays_read_in_minutes_or_seconds() {
        assert_eq!(describe_delay(Duration::from_secs(120)), "2 minutes");
        assert_eq!(describe_delay(Duration::from_secs(60)), "1 minute");
        assert_eq!(describe_delay(Duration::from_secs(90)), "90 seconds");
        assert_eq!(describe_delay(Duration::from_secs(1)), "1 second");
    }

    #[test]
    fn comments_say_what_the_ticket_asks() {
        let at = DateTime::parse_from_rfc3339("2026-12-08T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            interrupted_comment(
                LostCause::PodRestart,
                at,
                Duration::from_secs(120),
                1,
                2
            ),
            "Run interrupted (pod restart) at 2026-12-08T10:00:00Z; resuming in 2 minutes (attempt 1 of 2)."
        );
        assert_eq!(
            limit_comment(3, LostCause::SessionVanished),
            "Run lost 3 times in a row (last cause: session vanished); not restarted automatically. \
             Likely out of memory — move the issue to Todo to retry."
        );
    }

    #[test]
    fn the_preamble_names_the_issue_cause_branch_and_the_rules() {
        let p = resume_preamble(
            Some("NEX-1"),
            LostCause::SessionVanished,
            1,
            2,
            Some("feature/NEX-1-x"),
        );
        for needle in [
            "NEX-1",
            "session vanished",
            "git status",
            "git log",
            "gh pr list --head feature/NEX-1-x",
            "Continue that work",
            "Push to the existing pull request",
            "Never open a second pull request for NEX-1.",
        ] {
            assert!(p.contains(needle), "{needle} missing from {p}");
        }
        let p = resume_preamble(None, LostCause::PodRestart, 2, 2, None);
        assert!(p.contains("this pull request"));
        assert!(p.contains("$(git branch --show-current)"));
    }

    #[test]
    fn tasks_and_follow_ups_are_resumed_and_bookkeeping_is_not() {
        let todo = linear_event("NEX-7", &[]);
        assert_eq!(
            resume_target(&todo),
            Some(ResumeTarget {
                key: "NEX-7".into(),
                issue: Some("NEX-7".into())
            })
        );
        let resume = InboundEvent::ResumeLost {
            original: Box::new(todo.clone()),
            issue: Some("NEX-7".into()),
            cause: LostCause::PodRestart,
            attempt: 1,
            max: 2,
            lost_at: Utc::now(),
            not_before: Utc::now(),
            checked: false,
            fresh_fallback: false,
        };
        assert_eq!(resume_target(&resume), resume_target(&todo));
        assert_eq!(original_event(&resume), &todo);
        let pushed = InboundEvent::GithubPrPushed {
            repo: "o/r".into(),
            pr_number: 1,
            head_sha: "abc".into(),
            delivery_id: None,
        };
        assert_eq!(resume_target(&pushed), None);
    }
}
