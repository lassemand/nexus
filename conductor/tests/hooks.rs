//! The loopback hook endpoint: session lookup, 204s and state transitions.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use conductor::hooks::{router, HookState};
use conductor::registry::{GroupKey, GroupState, Registry, SystemClock};
use conductor::tmux::{SessionRuntime, TmuxError};
use sqlx::PgPool;
use tower::ServiceExt;

struct NoTmux;

#[async_trait::async_trait]
impl SessionRuntime for NoTmux {
    async fn start(
        &self,
        _: &str,
        _: &Path,
        _: &[String],
        _: &[(String, String)],
    ) -> Result<(), TmuxError> {
        Ok(())
    }
    async fn exists(&self, _: &str) -> bool {
        true
    }
    async fn pane_pid(&self, _: &str) -> Option<u32> {
        Some(99)
    }
    async fn clients(&self, _: &str) -> Vec<String> {
        vec![]
    }
    async fn list_sessions(&self) -> Result<Vec<String>, TmuxError> {
        Ok(vec![])
    }
    async fn deliver(&self, _: &str, _: &str) -> Result<(), TmuxError> {
        Ok(())
    }
    async fn submit(&self, _: &str) -> Result<(), TmuxError> {
        Ok(())
    }
    async fn interrupt(&self, _: &str) -> Result<(), TmuxError> {
        Ok(())
    }
    async fn kill(&self, _: &str) -> Result<(), TmuxError> {
        Ok(())
    }
    async fn detach_clients(&self, _: &str) -> Result<(), TmuxError> {
        Ok(())
    }
    fn attach_command(&self, _: &str, _: bool) -> Vec<String> {
        vec![]
    }
}

async fn post(app: &axum::Router, body: String) -> StatusCode {
    app.clone()
        .oneshot(
            Request::post("/hook")
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("response")
        .status()
}

#[sqlx::test(migrations = "./migrations")]
async fn hooks_drive_the_group_state(pool: PgPool) {
    let registry = Registry::new(pool.clone(), Arc::new(SystemClock), 7);
    let key = GroupKey::Named("grp".into());
    let mut txn = registry.begin().await.unwrap();
    let (session, _) = txn.session_for_dispatch(&key).await.unwrap();
    txn.commit().await.unwrap();
    sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Starting {
            since: chrono::Utc::now(),
        }))
        .execute(&pool)
        .await
        .unwrap();

    let app = router(HookState {
        registry: registry.clone(),
        runtime: Arc::new(NoTmux),
        wake: Arc::new(tokio::sync::Notify::new()),
        events: Arc::new(tokio::sync::Notify::new()),
    });
    let hook = |name: &str, id: &str| {
        format!(r#"{{"hook_event_name":"{name}","session_id":"{id}","cwd":"/x","extra":1}}"#)
    };
    let state = || async { registry.group_by_slug("grp").await.unwrap().unwrap().state };

    assert_eq!(
        post(&app, hook("SessionStart", &session.to_string())).await,
        StatusCode::NO_CONTENT
    );
    assert!(matches!(
        state().await,
        GroupState::Ready { pane_pid: 99, .. }
    ));
    post(&app, hook("UserPromptSubmit", &session.to_string())).await;
    assert!(matches!(
        state().await,
        GroupState::Busy {
            delivered_event: None,
            ..
        }
    ));
    post(&app, hook("Stop", &session.to_string())).await;
    assert!(matches!(state().await, GroupState::Ready { .. }));

    // Unknown session, unknown event and non-UUID ids are all quietly accepted.
    let other = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        post(&app, hook("Stop", &other)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(&app, hook("Notification", &session.to_string())).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(&app, hook("Stop", "not-a-uuid")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(post(&app, "nope".into()).await, StatusCode::BAD_REQUEST);

    post(&app, hook("SessionEnd", &session.to_string())).await;
    assert_eq!(state().await, GroupState::NoSession);
    // A stray Stop after the session ended changes nothing.
    post(&app, hook("Stop", &session.to_string())).await;
    assert_eq!(state().await, GroupState::NoSession);
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A worktree on branch `agent/grp` with two commits, and remote-tracking refs
/// as `refs` names them (`HEAD` or the first commit, `old`).
fn worktree(refs: &[(&str, &str)]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git(dir, &["init", "-q", "-b", "agent/grp"]);
    for (k, v) in [("user.name", "t"), ("user.email", "t@example.com")] {
        git(dir, &["config", k, v]);
    }
    git(dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let old = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "two"]);
    for (name, at) in refs {
        let at = if *at == "old" { old.as_str() } else { at };
        git(
            dir,
            &["update-ref", &format!("refs/remotes/origin/{name}"), at],
        );
    }
    git(
        dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    repo
}

/// Runs one turn of set `grp` in `dir` with `owned` branches recorded on
/// other sets first, and returns the branches `grp` recorded.
async fn branches_after_stop(pool: PgPool, dir: &Path, owned: &[(GroupKey, &str)]) -> Vec<String> {
    let registry = Registry::new(pool.clone(), Arc::new(SystemClock), 7);
    let key = GroupKey::Named("grp".into());
    let mut txn = registry.begin().await.unwrap();
    let (session, _) = txn.session_for_dispatch(&key).await.unwrap();
    for (other, branch) in owned {
        txn.session_for_dispatch(other).await.unwrap();
        txn.record_branch(other, branch).await.unwrap();
    }
    txn.commit().await.unwrap();
    sqlx::query("UPDATE session_groups SET state = $2, worktree = $3 WHERE slug = $1")
        .bind(key.slug())
        .bind(sqlx::types::Json(GroupState::Starting {
            since: chrono::Utc::now(),
        }))
        .bind(dir.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let app = router(HookState {
        registry: registry.clone(),
        runtime: Arc::new(NoTmux),
        wake: Arc::new(tokio::sync::Notify::new()),
        events: Arc::new(tokio::sync::Notify::new()),
    });
    let hook = |name: &str| {
        format!(r#"{{"hook_event_name":"{name}","session_id":"{session}","cwd":"/x"}}"#)
    };
    post(&app, hook("SessionStart")).await;
    post(&app, hook("UserPromptSubmit")).await;
    post(&app, hook("Stop")).await;

    registry
        .group_by_slug("grp")
        .await
        .unwrap()
        .unwrap()
        .branches
        .into_iter()
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn stop_records_branches_pushed_from_head_but_not_main_or_another_sets(pool: PgPool) {
    let repo = worktree(&[
        ("main", "old"),
        ("bug/NEX-1-pushed", "HEAD"),
        ("taken-by-other", "HEAD"),
        ("seen-by-fallback", "HEAD"),
        ("old-work", "old"),
    ]);
    let owned = [
        (GroupKey::Named("other".into()), "taken-by-other"),
        (
            GroupKey::Named("gh-lassemand-nexus-pr-9".into()),
            "seen-by-fallback",
        ),
    ];

    let branches = branches_after_stop(pool, repo.path(), &owned).await;

    assert_eq!(
        branches,
        vec!["agent/grp", "bug/NEX-1-pushed", "seen-by-fallback"],
        "a fallback set never owns a branch, another set does"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_turn_still_on_main_takes_no_pushed_branch(pool: PgPool) {
    let repo = worktree(&[("main", "HEAD"), ("someone-elses-fresh-branch", "HEAD")]);

    let branches = branches_after_stop(pool, repo.path(), &[]).await;

    assert_eq!(branches, vec!["agent/grp"]);
}
