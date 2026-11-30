//! The reviewer app's installation tokens.
//!
//! Annette's private key is readable by conductor's own uid only. Conductor
//! mints every token from it through the GitHub App credential helper (`token`
//! mode, which takes the permissions to limit the token to) and hands the
//! review session nothing but a read-only one, in a file. The write token that
//! resolves review threads is minted per verdict and lives in memory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

/// Lifetime of an installation token, set by GitHub.
pub const TOKEN_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// Name of the session's token file in the identity directory.
pub const TOKEN_FILE: &str = "token";

/// How old the session's token file may get before it is replaced.
pub const RENEW_AFTER: Duration = Duration::from_secs(30 * 60);

/// How much of a token's life must remain, beyond the longest a session runs.
pub const TOKEN_MARGIN: Duration = Duration::from_secs(2 * 60);

/// How long the helper may take to mint a token.
const MINT_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a token could not be had.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    /// The helper failed or answered nothing usable.
    #[error("cannot mint a token for the reviewer app: {0}")]
    Mint(String),
    /// GitHub returned permissions the session must never hold.
    #[error("the reviewer app's token is too powerful for a review session: {0}")]
    TooPowerful(String),
    /// The token file could not be written.
    #[error("cannot write the review session's token file: {0}")]
    File(String),
}

/// The permissions of the token a review session holds.
pub fn session_permissions() -> Value {
    json!({
        "contents": "read",
        "pull_requests": "write",
        "issues": "read",
        "metadata": "read",
    })
}

/// The permissions of the token that resolves review threads.
pub fn resolver_permissions() -> Value {
    json!({ "contents": "write", "pull_requests": "write" })
}

/// The permissions of the token that labels pull requests.
pub fn label_permissions() -> Value {
    json!({ "pull_requests": "write" })
}

/// An installation token and what GitHub says it may do.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedToken {
    /// The token itself; never logged.
    pub token: String,
    /// GitHub's expiry time, as it sent it.
    pub expires_at: Option<String>,
    /// The permissions GitHub granted.
    pub permissions: Map<String, Value>,
}

impl std::fmt::Debug for MintedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedToken")
            .field("expires_at", &self.expires_at)
            .field("permissions", &self.permissions)
            .finish_non_exhaustive()
    }
}

/// `Ok` when a token with these permissions may go to a review session: no
/// `contents` above read, nothing `administration` or `workflows`, and nothing
/// of any kind with admin rights.
pub fn check_session_permissions(permissions: &Map<String, Value>) -> Result<(), TokenError> {
    let level = |name: &str| permissions.get(name).and_then(Value::as_str);
    if !matches!(level("contents"), None | Some("read")) {
        return Err(TokenError::TooPowerful(format!(
            "contents: {}",
            level("contents").unwrap_or("?")
        )));
    }
    for name in ["administration", "workflows"] {
        if permissions.contains_key(name) {
            return Err(TokenError::TooPowerful(name.into()));
        }
    }
    if let Some((name, _)) = permissions
        .iter()
        .find(|(_, v)| v.as_str() == Some("admin"))
    {
        return Err(TokenError::TooPowerful(format!("{name}: admin")));
    }
    Ok(())
}

/// Whether a review that may run `longest` after its token was minted ends
/// before the token expires, with [`TOKEN_MARGIN`] to spare. The review MCP
/// server reads its token once, at session start, so this bound is what keeps
/// it valid for the whole review.
pub fn token_outlives(longest: Duration) -> Result<(), String> {
    if longest + TOKEN_MARGIN <= TOKEN_LIFETIME {
        Ok(())
    } else {
        Err(format!(
            "a review may run {}s after its token is minted, but a token lasts {}s and {}s of margin are required; lower CONDUCTOR_REVIEW_TIMEOUT",
            longest.as_secs(),
            TOKEN_LIFETIME.as_secs(),
            TOKEN_MARGIN.as_secs()
        ))
    }
}

#[derive(Deserialize)]
struct HelperAnswer {
    token: String,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    permissions: Map<String, Value>,
}

/// The reviewer app, as conductor reaches it: its ids, its key (readable by
/// conductor's uid only) and the credential helper that signs for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerApp {
    /// The credential helper script.
    pub helper: PathBuf,
    /// The App ID or client ID.
    pub app_id: String,
    /// The installation to mint tokens for.
    pub installation_id: String,
    /// The private key; conductor's own uid reads it, the review session never.
    pub key_path: PathBuf,
}

impl ReviewerApp {
    /// The variables the helper needs to act as this app, with the token
    /// limited to `permissions` when given.
    pub fn helper_env(&self, permissions: Option<&Value>) -> Vec<(String, String)> {
        let mut env = vec![
            ("GITHUB_APP_ID".to_string(), self.app_id.clone()),
            (
                "GITHUB_APP_INSTALLATION_ID".to_string(),
                self.installation_id.clone(),
            ),
            (
                "GITHUB_APP_PRIVATE_KEY_PATH".to_string(),
                self.key_path.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(p) = permissions {
            env.push(("GITHUB_APP_PERMISSIONS".to_string(), p.to_string()));
        }
        env
    }

    /// Mints a token limited to `permissions`, and returns it with what GitHub
    /// says it may do.
    pub async fn mint(&self, permissions: &Value) -> Result<MintedToken, TokenError> {
        let child = tokio::process::Command::new(&self.helper)
            .arg("token")
            .envs(self.helper_env(Some(permissions)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(MINT_TIMEOUT, child)
            .await
            .map_err(|_| TokenError::Mint("the helper timed out".into()))?
            .map_err(|e| TokenError::Mint(format!("cannot run the helper: {e}")))?;
        if !out.status.success() {
            return Err(TokenError::Mint("the helper failed".into()));
        }
        let answer: HelperAnswer = serde_json::from_slice(&out.stdout)
            .map_err(|_| TokenError::Mint("the helper's answer is not valid".into()))?;
        if answer.token.is_empty() {
            return Err(TokenError::Mint("the helper returned no token".into()));
        }
        Ok(MintedToken {
            token: answer.token,
            expires_at: answer.expires_at,
            permissions: answer.permissions,
        })
    }

    /// Mints the session's read-only token and rejects it if GitHub granted
    /// more than a review session may hold.
    pub async fn session_token(&self) -> Result<MintedToken, TokenError> {
        let minted = self.mint(&session_permissions()).await?;
        if let Err(e) = check_session_permissions(&minted.permissions) {
            metrics::counter!("conductor_review_token_rejected_total").increment(1);
            return Err(e);
        }
        Ok(minted)
    }

    /// Mints the session's token and replaces the file in `identity_dir`.
    pub async fn write_session_token(&self, identity_dir: &Path) -> Result<(), TokenError> {
        let minted = self.session_token().await?;
        write_token_file(identity_dir, &minted.token)
    }
}

/// Replaces `<dir>/token` with `token`, atomically.
///
/// The file is world-readable: conductor cannot hand a file to another uid
/// without privileges, and the directory is read-only for everyone but
/// conductor. The token is read-only on the repository and expires within the
/// hour. Each write uses its own temporary name, so concurrent writers never
/// unlink each other's file.
pub fn write_token_file(dir: &Path, token: &str) -> Result<(), TokenError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{TOKEN_FILE}.{}.{}",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| -> std::io::Result<()> {
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, dir.join(TOKEN_FILE))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(TokenError::File(e.to_string()));
    }
    Ok(())
}

/// Replaces the session's token every [`RENEW_AFTER`] for as long as conductor
/// runs, so the git credential helper and `conductor-review-gh`, which read the
/// file on every call, never hold an expired token.
pub async fn renew_forever(app: ReviewerApp, identity_dir: PathBuf) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if !identity_dir.join("ready").is_file() {
            continue;
        }
        let age = std::fs::metadata(identity_dir.join(TOKEN_FILE))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a < RENEW_AFTER) {
            continue;
        }
        match app.write_session_token(&identity_dir).await {
            Ok(()) => {
                metrics::counter!("conductor_review_token_renewals_total", "outcome" => "renewed")
                    .increment(1)
            }
            Err(e) => {
                metrics::counter!("conductor_review_token_renewals_total", "outcome" => "failed")
                    .increment(1);
                tracing::warn!(error = %e, "cannot renew the review session's token");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn the_limited_response_is_accepted() {
        let ok = perms(json!({
            "contents": "read", "pull_requests": "write", "issues": "read", "metadata": "read"
        }));
        assert_eq!(check_session_permissions(&ok), Ok(()));
    }

    #[test]
    fn contents_write_administration_workflows_and_admin_are_rejected() {
        for bad in [
            json!({"contents": "write", "pull_requests": "write"}),
            json!({"contents": "read", "administration": "read"}),
            json!({"workflows": "write"}),
            json!({"contents": "read", "members": "admin"}),
        ] {
            assert!(
                matches!(
                    check_session_permissions(&perms(bad.clone())),
                    Err(TokenError::TooPowerful(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_default_timeouts_end_a_review_before_its_token_expires() {
        let worst =
            Duration::from_secs(60) + Duration::from_secs(10 * 60) + Duration::from_secs(45 * 60);
        assert_eq!(token_outlives(worst), Ok(()));
        assert!(token_outlives(Duration::from_secs(59 * 60)).is_err());
    }

    fn fake_helper(dir: &Path, answer: &str) -> ReviewerApp {
        let helper = dir.join("helper");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n[ \"$1\" = token ] || exit 1\necho \"$GITHUB_APP_PERMISSIONS\" > \"{}/asked\"\ncat <<'EOF'\n{answer}\nEOF\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        ReviewerApp {
            helper,
            app_id: "1".into(),
            installation_id: "2".into(),
            key_path: dir.join("key.pem"),
        }
    }

    #[tokio::test]
    async fn a_session_token_is_asked_for_with_the_limited_permissions_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let app = fake_helper(
            dir.path(),
            r#"{"token":"ghs_ok","expires_at":"2030-01-01T00:00:00Z","permissions":{"contents":"read","pull_requests":"write","issues":"read","metadata":"read"}}"#,
        );
        let minted = app.session_token().await.unwrap();
        assert_eq!(minted.token, "ghs_ok");
        let asked: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("asked")).unwrap())
                .unwrap();
        assert_eq!(asked, session_permissions());
        assert!(!format!("{minted:?}").contains("ghs_ok"));
    }

    #[tokio::test]
    async fn a_response_with_contents_write_fails_closed_and_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let app = fake_helper(
            dir.path(),
            r#"{"token":"ghs_bad","permissions":{"contents":"write","pull_requests":"write"}}"#,
        );
        let identity = dir.path().join("identity");
        std::fs::create_dir(&identity).unwrap();
        let err = app.write_session_token(&identity).await.unwrap_err();
        assert!(matches!(err, TokenError::TooPowerful(_)));
        assert!(!identity.join(TOKEN_FILE).exists());
    }

    #[tokio::test]
    async fn the_token_file_is_replaced_atomically() {
        let dir = tempfile::tempdir().unwrap();
        write_token_file(dir.path(), "one").unwrap();
        write_token_file(dir.path(), "two").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(TOKEN_FILE)).unwrap(),
            "two"
        );
    }
}
