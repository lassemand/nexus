//! `nexus analyst claude-token`: rotates the Claude token the analyst's Jobs run on.
//!
//! Shares `setup-token`, token extraction, the Vault patch and the ExternalSecret
//! sync with `nexus conductor claude-token` (`conductor_token`). Unlike conductor
//! nothing is restarted: every Job reads the Secret when it starts, and the
//! analyst reads the expiry date through the Kubernetes API every 10 minutes.
//! The token is never printed, logged, passed as an argument or written to disk.

use crate::conductor_token::{
    compute_expiry, force_sync, metric_value, obtain_token, precheck_vault, sha256_hex,
    vault_patch, wait_for_secret, Runner, Tools, EXPIRES_KEY, SECRET_KEY,
};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use std::time::{Duration, Instant};

const NAMESPACE: &str = "analyst";
const DEPLOYMENT: &str = "deploy/analyst";
const TOKEN_SECRET: &str = "analyst-prep-secret";
const META_SECRET: &str = "analyst-credential-meta";
/// Name of the expiry gauge the analyst exports.
pub const EXPIRY_GAUGE: &str = "analyst_claude_credential_expiry_timestamp_seconds";

/// Settings of one rotation.
#[derive(Debug, Clone)]
pub struct Options {
    /// Kube context; no other context is ever used.
    pub context: String,
    /// Vault KV path to patch.
    pub vault_path: String,
    /// How long a `setup-token` token is assumed to be valid.
    pub valid_days: i64,
    /// Explicit expiry date, replacing the estimate.
    pub expires_at: Option<String>,
    /// Print the steps without running `setup-token` or writing anything.
    pub dry_run: bool,
    /// Pause between polls.
    pub poll_interval: Duration,
    /// Longest wait for the Kubernetes Secret to carry the new token.
    pub sync_timeout: Duration,
    /// Longest wait for the analyst's metric to show the new date.
    pub verify_timeout: Duration,
}

fn read_metric(run: &Runner, want_ts: i64) -> Result<f64, String> {
    let metrics = run
        .kubectl_text(&[
            "exec",
            DEPLOYMENT,
            "--",
            "curl",
            "-s",
            "localhost:9464/metrics",
        ])
        .map_err(|e| e.to_string())?;
    match metric_value(&metrics, EXPIRY_GAUGE, None) {
        Some(v) if v == want_ts as f64 => Ok(v),
        Some(v) => Err(format!("{EXPIRY_GAUGE} is {v}, expected {want_ts}")),
        None => Err(format!("{EXPIRY_GAUGE} is not exported")),
    }
}

fn verify(run: &Runner, opts: &Options, want_ts: i64) -> Result<f64, String> {
    let started = Instant::now();
    loop {
        match read_metric(run, want_ts) {
            Ok(v) => return Ok(v),
            Err(e) if started.elapsed() >= opts.verify_timeout => return Err(e),
            Err(_) => std::thread::sleep(opts.poll_interval),
        }
    }
}

/// Runs the whole rotation without restarting anything.
///
/// # Errors
///
/// Any failed step, with the state things were left in and the command that
/// finishes the job by hand.
pub fn rotate(tools: &Tools, opts: &Options) -> Result<()> {
    let run = Runner {
        tools,
        context: &opts.context,
        namespace: NAMESPACE,
    };

    println!("checking vault and kube context `{}`", opts.context);
    precheck_vault(tools)?;
    let reach = run.kubectl(&["get", "deployment", "analyst", "-o", "name"])?;
    if !reach.status.success() {
        bail!(
            "kube context `{}` cannot reach {DEPLOYMENT} in namespace {NAMESPACE}: {}; pass --context. Nothing was changed",
            opts.context,
            String::from_utf8_lossy(&reach.stderr).trim()
        );
    }

    let (expiry, expiry_ts) =
        compute_expiry(Utc::now(), opts.valid_days, opts.expires_at.as_deref())?;
    let sync_cmd = |name: &str| {
        format!(
            "kubectl --context {} -n {NAMESPACE} annotate externalsecret {name} force-sync=$(date +%s) --overwrite",
            opts.context
        )
    };

    if opts.dry_run {
        println!("dry run: would now");
        println!("  - run `claude setup-token` and take the token from its output");
        println!("  - estimated expiry: {expiry}");
        println!(
            "  - `vault kv patch {} {SECRET_KEY}=- {EXPIRES_KEY}={expiry}` (token on stdin)",
            opts.vault_path
        );
        println!("  - force-sync ExternalSecrets {TOKEN_SECRET} and {META_SECRET}");
        println!("  - wait for Secret {TOKEN_SECRET} to hold the token's SHA-256");
        println!(
            "  - check {EXPIRY_GAUGE} equals {expiry} (the analyst re-reads it every 10 minutes)"
        );
        println!("  - restart nothing");
        return Ok(());
    }

    let token = obtain_token(tools)?;
    let want_hash = sha256_hex(&token.0);
    println!(
        "estimated expiry: {expiry} (setup-token tokens last about a year; this is an estimate, not reported by Claude)"
    );
    vault_patch(tools, &opts.vault_path, &token, &expiry)?;

    for name in [TOKEN_SECRET, META_SECRET] {
        force_sync(&run, name).map_err(|e| {
            anyhow!(
                "Vault is updated, but ExternalSecret {name} was not refreshed: {e:#}. Run `{}`; nothing was restarted and none is needed",
                sync_cmd(name)
            )
        })?;
    }
    println!("waiting for the Kubernetes Secret to carry the new token");
    wait_for_secret(
        &run,
        TOKEN_SECRET,
        &want_hash,
        opts.poll_interval,
        opts.sync_timeout,
    )
    .map_err(|e| {
        anyhow!(
            "Vault is updated, the Secret is not synced yet: {e:#}. Run `{}` and check `kubectl --context {} -n {NAMESPACE} get externalsecret`; nothing was restarted and none is needed",
            sync_cmd(TOKEN_SECRET),
            opts.context
        )
    })?;
    println!("Secret {TOKEN_SECRET} holds the new token: the next Job uses it");

    let wait_min = 11;
    match verify(&run, opts, expiry_ts) {
        Ok(value) => {
            let days = (value as i64 - Utc::now().timestamp()) / 86400;
            println!("analyst reports expiry {expiry} ({days} days left)");
            Ok(())
        }
        Err(e) => bail!(
            "Vault and the Secret are updated, so new Jobs use the new token, but the analyst does not show the new expiry yet: {e}. \
             It re-reads {META_SECRET} every 10 minutes: wait up to {wait_min} minutes and check {EXPIRY_GAUGE} on deploy/analyst port 9464 (`kubectl --context {} -n {NAMESPACE} exec {DEPLOYMENT} -- curl -s localhost:9464/metrics`). \
             If it never changes, run `{}`. The analyst was not restarted",
            opts.context,
            sync_cmd(META_SECRET)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const TOKEN: &str = "sk-ant-oat01-AbC_def-0123456789xyz";
    static WRITE_LOCK: Mutex<()> = Mutex::new(());

    struct Fakes {
        dir: PathBuf,
    }

    impl Fakes {
        fn new(metrics_ts: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("nexus-analyst-token-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let d = dir.display();
            std::fs::write(
                dir.join("metrics"),
                format!("{EXPIRY_GAUGE} {metrics_ts}\n"),
            )
            .unwrap();
            std::fs::write(dir.join("secret"), TOKEN).unwrap();
            let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let script = |name: &str, body: &str| {
                let p = dir.join(name);
                std::fs::write(
                    &p,
                    format!("#!/bin/bash\necho \"{name} $*\" >> {d}/log\n{body}\n"),
                )
                .unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            script("claude", &format!("echo 'Your token:'; echo {TOKEN}"));
            script(
                "vault",
                &format!("if [ \"$1 $2\" = 'kv patch' ]; then cat > {d}/vault_stdin; fi"),
            );
            script(
                "kubectl",
                &format!(
                    "case \"$*\" in\n *'get secret'*) cat {d}/secret;;\n *curl*) cat {d}/metrics;;\n esac"
                ),
            );
            Self { dir }
        }

        fn tools(&self) -> Tools {
            Tools::resolve(self.dir.as_os_str()).unwrap()
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
        }
    }

    impl Drop for Fakes {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn options() -> Options {
        Options {
            context: "orbstack".into(),
            vault_path: "secret/nexus/analyst-prep".into(),
            valid_days: 365,
            expires_at: Some("2027-01-01".into()),
            dry_run: false,
            poll_interval: Duration::from_millis(5),
            sync_timeout: Duration::from_millis(100),
            verify_timeout: Duration::from_millis(100),
        }
    }

    #[test]
    fn rotation_patches_vault_syncs_both_secrets_and_restarts_nothing() {
        let f = Fakes::new("1.7987616e+09");
        rotate(&f.tools(), &options()).unwrap();
        let log = f.log();
        assert!(!log.contains(TOKEN), "token leaked into argv: {log}");
        assert!(
            !log.contains("rollout") && !log.contains("restart"),
            "{log}"
        );
        let order: Vec<usize> = [
            "claude setup-token",
            "vault kv patch secret/nexus/analyst-prep CLAUDE_CODE_OAUTH_TOKEN=- CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT=2027-01-01",
            "annotate externalsecret analyst-prep-secret force-sync=",
            "annotate externalsecret analyst-credential-meta force-sync=",
            "get secret analyst-prep-secret",
            "exec deploy/analyst -- curl -s localhost:9464/metrics",
        ]
        .iter()
        .map(|s| log.find(s).unwrap_or_else(|| panic!("missing `{s}` in\n{log}")))
        .collect();
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "out of order:\n{log}"
        );
        assert_eq!(
            std::fs::read_to_string(f.dir.join("vault_stdin")).unwrap(),
            TOKEN
        );
        assert!(log
            .lines()
            .filter(|l| l.starts_with("kubectl"))
            .all(|l| l.starts_with("kubectl --context orbstack -n analyst ")));
    }

    #[test]
    fn dry_run_changes_nothing() {
        let f = Fakes::new("1.7987616e+09");
        let mut o = options();
        o.dry_run = true;
        rotate(&f.tools(), &o).unwrap();
        let log = f.log();
        assert!(!log.contains("setup-token") && !log.contains("kv patch"));
        assert!(!log.contains("annotate"));
    }

    #[test]
    fn unsynced_secret_says_vault_is_updated_and_names_the_sync_command() {
        let f = Fakes::new("1.7987616e+09");
        std::fs::write(f.dir.join("secret"), "sk-ant-oat01-old").unwrap();
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("Vault is updated, the Secret is not synced yet")
                && err.contains("annotate externalsecret analyst-prep-secret"),
            "{err}"
        );
        assert!(!err.contains(TOKEN) && !err.contains("sk-ant-oat01-old"));
        assert!(!f.log().contains("curl"));
    }

    #[test]
    fn metric_without_the_new_date_says_how_long_to_wait() {
        let f = Fakes::new("1.0e+09");
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("new Jobs use the new token")
                && err.contains("wait up to 11 minutes")
                && err.contains("was not restarted"),
            "{err}"
        );
        assert!(!err.contains(TOKEN));
        assert!(!f.log().contains("rollout"));
    }
}
