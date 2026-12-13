//! Claude Code hook intake.
//!
//! Interactive sessions never exit, so busy/idle is learned from hooks instead:
//! Claude runs `conductor hook` for `SessionStart`, `UserPromptSubmit`, `Stop`
//! and `SessionEnd`, which forwards the hook JSON to a loopback-only listener
//! inside `conductor serve`. Hooks fire for prompts a human typed as well as for
//! pasted ones.
//!
//! # Does `Stop` fire when a turn is interrupted with Escape?
//!
//! **Not verified.** The sandbox this was written in has neither tmux nor
//! Claude credentials, so it could not be run against the pinned version in
//! `infra/Dockerfile.conductor`. Claude Code's hook documentation says `Stop`
//! runs "when the main agent has finished responding" and notes it does *not*
//! run on user interrupts, which suggests it does not fire. Until someone
//! confirms with a real run, treat an interrupted turn as possibly leaving the
//! group `Busy` with no `Stop` coming: timeout handling must not rely on `Stop`
//! after `interrupt`, and should poll the pane or force a fresh state itself.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use axum::{extract::State, http::StatusCode, routing::post, Router};
use serde::Deserialize;
use uuid::Uuid;

use crate::registry::{GroupKey, HookEvent, Registry};
use crate::tmux::SessionRuntime;

/// Default port of the loopback hook listener.
pub const DEFAULT_HOOK_PORT: u16 = 8789;
/// Environment variable overriding the hook port.
pub const HOOK_PORT_ENV: &str = "CONDUCTOR_HOOK_PORT";
/// How long `conductor hook` waits for the server.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(2);

/// The hook port from the environment.
pub fn hook_port() -> u16 {
    std::env::var(HOOK_PORT_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_HOOK_PORT)
}

/// The fields of Claude's hook payload that conductor uses.
///
/// Lenient on purpose: payloads gain fields between Claude Code versions, and
/// unknown ones are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HookPayload {
    pub hook_event_name: String,
    pub session_id: String,
    pub cwd: String,
    pub transcript_path: String,
}

impl HookPayload {
    /// The state-machine event for this hook, if conductor cares about it.
    pub fn event(&self) -> Option<HookEvent> {
        match self.hook_event_name.as_str() {
            "SessionStart" => Some(HookEvent::SessionStart),
            "UserPromptSubmit" => Some(HookEvent::UserPromptSubmit),
            "Stop" => Some(HookEvent::Stop),
            "SessionEnd" => Some(HookEvent::SessionEnd),
            _ => None,
        }
    }
}

/// State for the hook listener.
#[derive(Clone)]
pub struct HookState {
    pub registry: Registry,
    pub runtime: Arc<dyn SessionRuntime>,
    /// Wakes the scheduler: a turn ending frees capacity and may unblock work.
    pub wake: Arc<Notify>,
    /// Signalled on every applied hook, for tasks waiting on a state change.
    /// They re-read the registry on each wake; the signal is only a prompt.
    pub events: Arc<Notify>,
}

/// Router for the loopback listener. Kept apart from the public webhook router.
pub fn router(state: HookState) -> Router {
    Router::new()
        .route("/hook", post(handle_hook))
        .with_state(state)
}

/// Binds `addr` (which must be loopback) and serves hooks until stopped.
pub async fn serve(addr: &str, state: HookState) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr, "hook listener up");
    axum::serve(listener, router(state)).await
}

/// `POST /hook`.
async fn handle_hook(State(state): State<HookState>, body: axum::body::Bytes) -> StatusCode {
    match serde_json::from_slice::<HookPayload>(&body) {
        Ok(payload) => process(&state, &payload).await,
        Err(e) => {
            tracing::warn!(error = %e, "unparseable hook payload");
            StatusCode::BAD_REQUEST
        }
    }
}

/// Applies one hook payload.
///
/// `204` for everything accepted or deliberately ignored; unknown sessions are
/// the entrypoint smoke check and ad-hoc Claude runs, not errors.
pub async fn process(state: &HookState, payload: &HookPayload) -> StatusCode {
    let (Some(event), Ok(session_id)) = (payload.event(), Uuid::parse_str(&payload.session_id))
    else {
        tracing::debug!(event = %payload.hook_event_name, "hook ignored");
        return StatusCode::NO_CONTENT;
    };

    let slug = match state.registry.slug_for_session(session_id).await {
        Ok(Some(slug)) => slug,
        Ok(None) => {
            tracing::debug!(%session_id, event = %payload.hook_event_name, "hook for unknown session");
            return StatusCode::NO_CONTENT;
        }
        Err(e) => {
            tracing::error!(error = %e, "hook lookup failed");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };

    // Read before the transaction so a slow tmux never holds the group lock.
    let pane_pid = match event {
        HookEvent::SessionStart | HookEvent::Stop => state.runtime.pane_pid(&slug).await,
        _ => None,
    }
    .unwrap_or(0);

    let event_label = match event {
        HookEvent::SessionStart => "SessionStart",
        HookEvent::UserPromptSubmit => "UserPromptSubmit",
        HookEvent::Stop => "Stop",
        HookEvent::SessionEnd => "SessionEnd",
    };
    metrics::counter!("conductor_hook_events_total", "event" => event_label).increment(1);
    match state.registry.apply_hook(session_id, event, pane_pid).await {
        Ok(Some((slug, from, to))) => {
            tracing::info!(group = %slug, hook = %payload.hook_event_name, ?from, ?to, "hook applied");
            if event == HookEvent::Stop {
                record_branch(state, &slug).await;
            }
            state.events.notify_waiters();
            state.wake.notify_one();
            StatusCode::NO_CONTENT
        }
        Ok(None) => {
            tracing::debug!(group = %slug, hook = %payload.hook_event_name, "out-of-order hook ignored");
            StatusCode::NO_CONTENT
        }
        Err(e) => {
            tracing::error!(error = %e, "applying hook failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// The default branch, which points at `HEAD` right after a sync and is never
/// a set's own.
const DEFAULT_BRANCH: &str = "main";

/// Branch names from `git for-each-ref --format=%(refname) refs/remotes/origin`
/// output: the `refs/remotes/origin/` prefix removed, without the default
/// branch and `HEAD`.
pub fn pushed_branches(refs: &str) -> Vec<String> {
    refs.lines()
        .filter_map(|line| line.trim().strip_prefix("refs/remotes/origin/"))
        .filter(|b| !b.is_empty() && *b != "HEAD" && *b != DEFAULT_BRANCH)
        .map(str::to_string)
        .collect()
}

/// Whether a set counts as a branch's owner, by the rule of
/// [`crate::resolve::owning_set`]: never a review set or a per-pull-request
/// fallback set.
fn may_own(key: &GroupKey) -> bool {
    match key {
        GroupKey::Named(name) => !crate::resolve::is_pr_fallback_name(name),
        GroupKey::Issue(_) => true,
        GroupKey::Review(_) | GroupKey::Unresolved => false,
    }
}

/// Records the branches of the group's worktree after a turn: the one checked
/// out, and every branch whose remote-tracking ref points at `HEAD`, which is
/// how a `git push origin HEAD:<branch>` shows. While `HEAD` is still on
/// `origin/main` (a turn that committed nothing) no pushed branch is taken:
/// other sets' fresh branches point at that same commit.
///
/// Routing a pull request comment or CI result back to the group depends on
/// every branch the session has worked on, and the agent may have switched
/// during the turn. A pushed branch another set already owns is not taken.
async fn record_branch(state: &HookState, slug: &str) {
    let group = match state.registry.group_by_slug(slug).await {
        Ok(Some(g)) => g,
        _ => return,
    };
    if group.worktree.as_os_str().is_empty() || group.key.is_review() {
        return;
    }
    let current = crate::dispatcher::run_git(&group.worktree, &["branch", "--show-current"])
        .await
        .map(|out| out.trim().to_string())
        .unwrap_or_default();
    let on_main = crate::dispatcher::run_git(
        &group.worktree,
        &[
            "merge-base",
            "--is-ancestor",
            "HEAD",
            &format!("refs/remotes/origin/{DEFAULT_BRANCH}"),
        ],
    )
    .await
    .is_ok();
    let pushed = if on_main {
        Vec::new()
    } else {
        crate::dispatcher::run_git(
            &group.worktree,
            &[
                "for-each-ref",
                "--points-at",
                "HEAD",
                "--format=%(refname)",
                "refs/remotes/origin",
            ],
        )
        .await
        .map(|out| pushed_branches(&out))
        .unwrap_or_default()
    };

    let mut branches = Vec::new();
    if !current.is_empty() {
        branches.push(current.clone());
    }
    for branch in pushed {
        if branch == current || branches.contains(&branch) {
            continue;
        }
        match state.registry.groups_with_branch(&branch).await {
            Ok(owners) => {
                let others: Vec<String> = owners
                    .iter()
                    .map(|(key, _)| key)
                    .filter(|key| **key != group.key && may_own(key))
                    .map(GroupKey::slug)
                    .collect();
                if others.is_empty() {
                    branches.push(branch);
                } else {
                    tracing::warn!(group = %slug, %branch, owners = ?others, "pushed branch is owned by another set; not recorded");
                }
            }
            Err(e) => {
                tracing::error!(group = %slug, %branch, error = %e, "cannot read the branch's owners");
            }
        }
    }
    if branches.is_empty() {
        return;
    }
    let result = async {
        let mut txn = state.registry.begin().await?;
        for branch in &branches {
            txn.record_branch(&group.key, branch).await?;
        }
        txn.commit().await
    }
    .await;
    if let Err(e) = result {
        tracing::error!(group = %slug, error = %e, "cannot record the branch");
    }
}

/// Forwards one hook payload to the listener at `url`.
///
/// Failures are returned for the caller to log on stderr; `conductor hook`
/// still exits 0, because a non-zero exit (a `Stop` hook exiting 2 blocks
/// stopping) or any stdout output can change Claude's behaviour.
pub async fn forward(url: &str, body: Vec<u8>) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(HOOK_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("conductor answered {}", resp.status()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_tolerates_missing_and_unknown_fields() {
        let p: HookPayload = serde_json::from_str(
            r#"{"hook_event_name":"Stop","session_id":"x","brand_new_field":{"a":1}}"#,
        )
        .unwrap();
        assert_eq!(p.event(), Some(HookEvent::Stop));
        assert_eq!(p.cwd, "");
        let empty: HookPayload = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.event(), None);
    }

    #[test]
    fn only_the_four_lifecycle_hooks_map() {
        for (name, ev) in [
            ("SessionStart", Some(HookEvent::SessionStart)),
            ("UserPromptSubmit", Some(HookEvent::UserPromptSubmit)),
            ("Stop", Some(HookEvent::Stop)),
            ("SessionEnd", Some(HookEvent::SessionEnd)),
            ("Notification", None),
            ("PreToolUse", None),
        ] {
            let p = HookPayload {
                hook_event_name: name.into(),
                ..Default::default()
            };
            assert_eq!(p.event(), ev, "{name}");
        }
    }

    #[test]
    fn pushed_branches_drop_the_prefix_main_and_head() {
        let refs = "refs/remotes/origin/HEAD\nrefs/remotes/origin/main\n\
                    refs/remotes/origin/bug/NEX-1-thing\nrefs/remotes/origin/agent/linear-nex-1\n\
                    refs/remotes/upstream/x\n";
        assert_eq!(
            pushed_branches(refs),
            vec!["bug/NEX-1-thing", "agent/linear-nex-1"]
        );
        assert!(pushed_branches("").is_empty());
    }

    #[tokio::test]
    async fn forward_to_nothing_is_an_error_not_a_panic() {
        // Port 1 is never listening.
        assert!(forward("http://127.0.0.1:1/hook", b"{}".to_vec())
            .await
            .is_err());
    }
}
