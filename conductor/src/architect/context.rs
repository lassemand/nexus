//! What the session reads: failed checks with trimmed logs, the pull request's
//! text and its diff, each a named [`Block`] of untrusted text.

use std::collections::HashSet;

use chrono::{DateTime, Utc};

use super::dependabot::{self, Dependency};
use super::github::ArchitectGithub;
use super::release::{previous_release, tag_prefix, Release};
use super::store::Job;
use super::Kind;
use crate::github_api::types::{ChangedFile, PullDetail, RunJob, Step};
use crate::github_api::GithubApiError;
use crate::review::ci_gate::{classify, CheckRun, CommitChecks};

/// The check that only sums up the others; its own log says nothing.
const AGGREGATE_CHECK: &str = "ci-ok";

const LAST_LINES: usize = 150;
const MAX_ERROR_LINES: usize = 100;
const MAX_LINE: usize = 500;
const MAX_LOGS: usize = 5;
const MAX_LOG_BYTES: usize = 22_000;
const MAX_LOGS_BYTES: usize = 55_000;

/// One named piece of untrusted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub name: String,
    pub text: String,
}

fn block(name: &str, text: String) -> Block {
    Block {
        name: name.to_string(),
        text,
    }
}

/// The id of the Actions job a check run's link points at; `None` for a check
/// of another kind or repository.
pub fn actions_job_id(url: &str, repo: &str) -> Option<u64> {
    let rest = url.strip_prefix(&format!("https://github.com/{repo}/actions/runs/"))?;
    let (_, job) = rest.split_once("/job/")?;
    let digits: String = job.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The instant a log line starts with, and the rest of the line.
fn split_stamp(line: &str) -> (Option<DateTime<Utc>>, &str) {
    let line = line.trim_start_matches('\u{feff}');
    let end = line.find(' ').unwrap_or(line.len());
    match DateTime::parse_from_rfc3339(&line[..end]) {
        Ok(at) if end >= 20 => (
            Some(at.with_timezone(&Utc)),
            line[end..].strip_prefix(' ').unwrap_or(""),
        ),
        _ => (None, line),
    }
}

fn is_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let passed =
        line.contains("PASS [") || line.ends_with("... ok") || line.contains("test result: ok.");
    !passed
        && ["error", "failed", "panicked"]
            .iter()
            .any(|w| lower.contains(w))
}

/// Drops moon's `project:task |` prefix.
fn without_task(line: &str) -> &str {
    let word = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    };
    match line.split_once(" |") {
        Some((task, rest))
            if task
                .trim_start()
                .split_once(':')
                .is_some_and(|(p, t)| word(p) && word(t)) =>
        {
            rest.trim()
        }
        _ => line.trim(),
    }
}

/// How many of the lines, from the first one on, fit in `limit` bytes.
fn fitting<'a>(lines: impl Iterator<Item = &'a str>, limit: usize) -> usize {
    let mut left = limit;
    lines
        .take_while(|line| match left.checked_sub(line.len() + 1) {
            Some(rest) => {
                left = rest;
                true
            }
            None => false,
        })
        .count()
}

/// The last lines of the failing steps (of the whole log when no step's time
/// is known), then every other distinct error line, in about `limit` bytes.
/// The end of the step gets two thirds and is cut from its start, because the
/// root cause is usually last. Step times are whole seconds, so the next steps
/// can fall in the same one: the text ends at the step's `##[error]`.
pub fn trim_log(log: &str, steps: &[&Step], limit: usize) -> String {
    let windows: Vec<_> = steps
        .iter()
        .filter_map(|s| {
            Some((
                s.started_at?,
                s.completed_at? + chrono::Duration::seconds(2),
            ))
        })
        .collect();
    let mut inside = windows.is_empty();
    let lines: Vec<(bool, String)> = log
        .lines()
        .map(|raw| {
            let (at, text) = split_stamp(raw);
            if let (Some(at), false) = (at, windows.is_empty()) {
                inside = windows.iter().any(|(start, end)| *start <= at && at < *end);
            }
            let text: String = strip_ansi(text).trim_end().chars().take(MAX_LINE).collect();
            (inside, text)
        })
        .collect();
    let mut in_step: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].0).collect();
    if in_step.is_empty() {
        in_step = (0..lines.len()).collect();
    }
    if let Some(end) = in_step
        .iter()
        .rposition(|&i| lines[i].1.starts_with("##[error]"))
    {
        in_step.truncate(end + 1);
    }
    let tail = &in_step[in_step.len().saturating_sub(LAST_LINES)..];
    let shown: HashSet<usize> = tail.iter().copied().collect();

    let mut seen = HashSet::new();
    let errors: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(i, (_, text))| !shown.contains(i) && is_error(text))
        .map(|(_, (_, text))| without_task(text))
        .filter(|text| seen.insert(*text))
        .collect();

    let kept = fitting(
        tail.iter().rev().map(|&i| lines[i].1.as_str()),
        limit * 2 / 3,
    );
    let mut out = format!("== last {kept} lines of the step\n");
    for &i in &tail[tail.len() - kept..] {
        out += &lines[i].1;
        out.push('\n');
    }
    let listed = fitting(errors.iter().copied().take(MAX_ERROR_LINES), limit / 3);
    if listed > 0 {
        out += &format!(
            "== other error lines of the log ({}, the first {listed})\n",
            errors.len()
        );
        for line in &errors[..listed] {
            out += line;
            out.push('\n');
        }
    }
    out
}

fn dependency_list(updates: &[Dependency]) -> String {
    if updates.is_empty() {
        return "Dependabot's commits list none\n".into();
    }
    updates
        .iter()
        .map(|d| {
            format!(
                "{}: {} -> {} ({})\n",
                d.name,
                d.old,
                d.new,
                d.update.as_str()
            )
        })
        .collect()
}

/// The diff, manifests before lock files.
fn diff(mut files: Vec<ChangedFile>) -> String {
    files.sort_by_key(|f| (f.filename.ends_with(".lock"), f.filename.clone()));
    files
        .iter()
        .map(|f| {
            format!(
                "--- {} ({}, +{} -{})\n{}\n",
                f.filename,
                f.status,
                f.additions,
                f.deletions,
                f.patch
                    .as_deref()
                    .unwrap_or("[GitHub gives no patch: too large or binary]")
            )
        })
        .collect()
}

fn failed_checks(runs: &[CheckRun]) -> Vec<(String, String)> {
    let CommitChecks::Failed(failed) = classify(runs) else {
        return Vec::new();
    };
    let own: Vec<_> = failed
        .iter()
        .filter(|(name, _)| name != AGGREGATE_CHECK)
        .cloned()
        .collect();
    if own.is_empty() {
        failed
    } else {
        own
    }
}

/// The failed checks and their trimmed logs. A log that cannot be read is
/// named as such: the ticket matters more than the excerpt.
async fn failures(
    github: &dyn ArchitectGithub,
    repo: &str,
    failed: &[(String, String)],
) -> Vec<Block> {
    let limit = MAX_LOG_BYTES.min(MAX_LOGS_BYTES / failed.len().clamp(1, MAX_LOGS));
    let mut list = String::new();
    let mut logs = Vec::new();
    for (n, (name, url)) in failed.iter().enumerate() {
        list += &format!("{name}: {url}\n");
        if n >= MAX_LOGS {
            continue;
        }
        let Some(id) = actions_job_id(url, repo) else {
            continue;
        };
        let steps = github.job_steps(repo, id).await.unwrap_or_default();
        let failing: Vec<&Step> = steps
            .iter()
            .filter(|s| {
                matches!(
                    s.conclusion.as_deref(),
                    Some("failure" | "timed_out" | "cancelled")
                )
            })
            .collect();
        for step in &failing {
            list += &format!("  failing step: {}\n", step.name);
        }
        let text = match github.job_log(repo, id).await {
            Ok(log) => trim_log(&log, &failing, limit),
            Err(e) => format!("the log could not be read: {e}\n"),
        };
        logs.push(block(&format!("3-log-{}-{name}.txt", n + 1), text));
    }
    if list.is_empty() {
        list = "no failed check found now; the checks may be running again\n".into();
    }
    let mut out = vec![block("2-failed-checks.txt", list)];
    out.append(&mut logs);
    out
}

/// Everything the session reads about a job, in the order it is shown.
pub async fn collect(
    github: &dyn ArchitectGithub,
    job: &Job,
    pull: &PullDetail,
) -> Result<Vec<Block>, GithubApiError> {
    let commits = github.commits(&job.repo, job.pr_number).await?;
    let files = github.files(&job.repo, job.pr_number).await?;
    let mut out = vec![block(
        "1-dependencies.txt",
        dependency_list(&dependabot::updates(&commits)),
    )];
    let text = format!("Title: {}\n\n{}\n", pull.title, pull.body);
    match job.kind {
        Kind::DependabotCiFailed => {
            let failed = failed_checks(&github.checks(&job.repo, &job.subject).await?);
            out.append(&mut failures(github, &job.repo, &failed).await);
            out.push(block("4-diff.txt", diff(files)));
            out.push(block("5-pull-request.txt", text));
        }
        Kind::DependabotMajor => {
            out.push(block("4-pull-request.txt", text));
            out.push(block("5-diff.txt", diff(files)));
        }
        Kind::ReleaseFailed => {}
    }
    Ok(out)
}

/// The release plan: the log of the job that planned it (version, bump, base
/// tag and the titles of the pull requests it holds).
async fn plan_log(github: &dyn ArchitectGithub, repo: &str, plan: &RunJob) -> String {
    let steps = github.job_steps(repo, plan.id).await.unwrap_or_default();
    let planning: Vec<&Step> = steps.iter().filter(|s| s.name == "Plan").collect();
    let text = match github.job_log(repo, plan.id).await {
        Ok(log) => trim_log(&log, &planning, MAX_LOG_BYTES),
        Err(e) => format!("the plan could not be read: {e}\n"),
    };
    format!(
        "Commits: from the plan's base tag to {}, the head of the run\n{text}",
        plan.head_sha
    )
}

/// What [`plan_log`] tells, for a release nothing planned: the commits since
/// the image's previous release tag, newest first. A merge commit's message
/// holds the title of its pull request.
async fn range_since_last(github: &dyn ArchitectGithub, repo: &str, release: &Release) -> String {
    let version = release.version.as_deref();
    let head = release.jobs.first().map_or("", |j| j.head_sha.as_str());
    let tags = match github.tags(repo, &tag_prefix(&release.image)).await {
        Ok(tags) => tags,
        Err(e) => return format!("the release tags could not be read: {e}\n"),
    };
    let Some((base, bump)) = previous_release(&tags, &release.image, version) else {
        return format!("{} has no earlier release tag\n", release.image);
    };
    let mut out = format!(
        "No plan for this run. Release: {}\nPrevious release tag: {base}\nBump: {}\nCommits: {base}...{head}\n\n",
        release.name(),
        bump.unwrap_or("unknown"),
    );
    match github.range(repo, &base, head).await {
        Ok(messages) => {
            for message in messages.iter().rev() {
                let lines = message.lines().map(str::trim).filter(|l| !l.is_empty());
                out += &format!("- {}\n", lines.take(2).collect::<Vec<_>>().join(": "));
            }
        }
        Err(e) => out += &format!("the commits could not be read: {e}\n"),
    }
    out
}

/// Everything the session reads about a failed release: the release plan or,
/// when none succeeded, the commits since the last release, then the failed
/// jobs and their logs.
pub async fn collect_release(
    github: &dyn ArchitectGithub,
    repo: &str,
    release: &Release,
) -> Vec<Block> {
    let failed: Vec<(String, String)> = release
        .jobs
        .iter()
        .filter(|j| {
            matches!(
                j.conclusion.as_deref(),
                Some("failure" | "timed_out" | "startup_failure")
            )
        })
        .map(|j| (j.name.clone(), j.html_url.clone()))
        .collect();
    let planned = |j: &&RunJob| j.conclusion.as_deref() == Some("success");
    let plan = match release.plan.as_ref().filter(planned) {
        Some(plan) => plan_log(github, repo, plan).await,
        None => range_since_last(github, repo, release).await,
    };
    let mut out = vec![block("1-release-plan.txt", plan)];
    out.append(&mut failures(github, repo, &failed).await);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::architect::testing::{job, FakeGithub};

    fn step() -> Step {
        let at = |s: &str| Some(s.parse().expect("an instant"));
        Step {
            name: "test".into(),
            conclusion: Some("failure".into()),
            started_at: at("2026-01-01T00:01:00Z"),
            completed_at: at("2026-01-01T00:02:00Z"),
        }
    }

    #[test]
    fn the_failing_steps_end_and_every_distinct_error_line() {
        let mut log = vec![
            "\u{feff}2026-01-01T00:00:01.0Z setup".to_string(),
            "2026-01-01T00:01:01.0Z thread 'x' panicked at y".into(),
        ];
        log.extend((0..300).map(|n| format!("2026-01-01T00:01:02.0Z line {n}")));
        for at in [50, 60] {
            log[at] = "2026-01-01T00:01:02.0Z a:test | \u{1b}[31merror: boom\u{1b}[0m".into();
        }
        log[70] = "2026-01-01T00:01:02.0Z PASS [ 0.1s] tests::an_error_is_retried".into();
        log.push("2026-01-01T00:02:00.1Z ##[error]Process completed with exit code 1.".into());
        log.push("2026-01-01T00:02:00.2Z next step".into());
        let text = trim_log(&log.join("\n"), &[&step()], MAX_LOG_BYTES);
        assert!(text.contains("thread 'x' panicked at y"));
        assert_eq!(text.matches("error: boom").count(), 1);
        for absent in [
            "\u{1b}",
            "setup",
            "an_error_is_retried",
            "next step",
            "line 100\n",
            "a:test",
        ] {
            assert!(!text.contains(absent), "{absent:?} in {text}");
        }
        assert!(text.contains(
            "line 299\n##[error]Process completed with exit code 1.\n== other error lines"
        ));
    }

    #[test]
    fn a_small_limit_keeps_the_end_of_the_step() {
        let mut log: Vec<String> = (0..400)
            .map(|n| format!("2026-01-01T00:01:02.0Z error {n} {}", "x".repeat(400)))
            .collect();
        log.push("2026-01-01T00:01:03.0Z root cause".into());
        let text = trim_log(&log.join("\n"), &[&step()], 9_000);
        assert!(text
            .contains("root cause\n== other error lines of the log (251, the first 7)\nerror 0 "));
        assert!(text.len() < 9_200);
    }

    #[test]
    fn without_step_times_the_end_of_the_whole_log() {
        assert!(trim_log("a\nlast words", &[], 1_000).contains("last words"));
        let outside = "2026-01-01T09:00:00Z last words";
        assert!(trim_log(outside, &[&step()], 1_000).contains("last words"));
        assert!(trim_log("", &[&step()], 1_000).starts_with("== last 0"));
    }

    #[test]
    fn a_job_id_comes_only_from_this_repositorys_actions_link() {
        let id = |url| actions_job_id(url, "o/r");
        assert_eq!(id("https://github.com/o/r/actions/runs/5/job/9"), Some(9));
        assert_eq!(
            id("https://github.com/o/r/actions/runs/5/job/9?pr=7"),
            Some(9)
        );
        assert_eq!(id("https://github.com/o/r/runs/9"), None);
        assert_eq!(id("https://github.com/x/r/actions/runs/5/job/9"), None);
        assert_eq!(id("https://example.org/o/r/actions/runs/5/job/9"), None);
    }

    async fn names(github: &FakeGithub, kind: Kind) -> Vec<Block> {
        let job = job(kind);
        let pull = github.pull(&job.repo, job.pr_number).await.unwrap();
        collect(github, &job, &pull).await.unwrap()
    }

    #[tokio::test]
    async fn a_red_pull_request_shows_logs_before_the_diff() {
        let blocks = names(&FakeGithub::red(), Kind::DependabotCiFailed).await;
        let order: Vec<_> = blocks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(
            order,
            [
                "1-dependencies.txt",
                "2-failed-checks.txt",
                "3-log-1-moon ci (crates).txt",
                "4-diff.txt",
                "5-pull-request.txt"
            ]
        );
        assert!(blocks[1].text.contains("/job/9\n  failing step: test"));
        assert!(!blocks[1].text.contains("ci-ok"));
        assert!(blocks[2].text.contains("error: boom"));
        let at = |file| blocks[3].text.find(file).expect("in the diff");
        assert!(at("Cargo.toml") < at("Cargo.lock"));
    }

    #[tokio::test]
    async fn a_major_update_shows_the_release_notes_before_the_diff() {
        let blocks = names(&FakeGithub::green("major"), Kind::DependabotMajor).await;
        let order: Vec<_> = blocks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(
            order,
            ["1-dependencies.txt", "4-pull-request.txt", "5-diff.txt"]
        );
        assert!(blocks[1].text.contains("Release notes"));
    }

    #[tokio::test]
    async fn an_unreadable_log_still_gives_the_rest() {
        let mut github = FakeGithub::red();
        github.log = None;
        let blocks = names(&github, Kind::DependabotCiFailed).await;
        assert!(blocks[2].text.contains("could not be read"));
    }

    #[tokio::test]
    async fn the_aggregate_check_counts_when_nothing_else_failed() {
        let mut github = FakeGithub::red();
        github.checks.retain(|c| c.name != "moon ci (crates)");
        let blocks = names(&github, Kind::DependabotCiFailed).await;
        assert!(blocks[1].text.contains("ci-ok"));
    }
}
