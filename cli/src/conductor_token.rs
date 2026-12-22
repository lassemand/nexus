//! `nexus conductor claude-token`: rotates the Claude token conductor runs on.
//!
//! The command runs on the operator's machine with the operator's own
//! `claude`, `vault` and `kubectl` logins. It never prints, logs, passes in an
//! argument list or writes to disk the token it obtains: the token travels only
//! from `claude setup-token` to the stdin of `vault kv patch`, and is compared
//! with the cluster's copy by SHA-256.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Prefixes of a token printed by `claude setup-token`: `oat02-` as well as
/// `oat01-` since Claude Code 2.1.332.
pub const TOKEN_PREFIXES: &[&str] = &["sk-ant-oat01-", "sk-ant-oat02-"];

/// The part every entry of [`TOKEN_PREFIXES`] starts with.
const TOKEN_PREFIX_STEM: &str = "sk-ant-oat";

/// The entry of [`TOKEN_PREFIXES`] that `text` starts with, if any.
pub fn token_prefix(text: &str) -> Option<&'static str> {
    TOKEN_PREFIXES.iter().copied().find(|p| text.starts_with(p))
}

/// Namespace and deployment conductor runs as.
const NAMESPACE: &str = "conductor";
const DEPLOYMENT: &str = "deploy/conductor";
const EXTERNAL_SECRET: &str = "conductor-secret";
pub(crate) const SECRET_KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub(crate) const EXPIRES_KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT";

/// Name of the expiry gauge conductor exports (`conductor/src/credential.rs`).
pub const EXPIRY_GAUGE: &str = "conductor_claude_credential_expiry_timestamp_seconds";
/// Name of the gauge saying whether the expiry is known.
pub const KNOWN_GAUGE: &str = "conductor_claude_credential_expiry_known";
/// Value of the `source` label for a static `CLAUDE_CODE_OAUTH_TOKEN`.
pub const EXPIRY_SOURCE: &str = "oauth_token";

/// Resolved locations of the three programs the command drives.
#[derive(Debug, Clone)]
pub struct Tools {
    /// The `claude` binary.
    pub claude: PathBuf,
    /// The `vault` binary.
    pub vault: PathBuf,
    /// The `kubectl` binary.
    pub kubectl: PathBuf,
}

impl Tools {
    /// Finds `claude`, `vault` and `kubectl` in the directories of `path_var`.
    ///
    /// # Errors
    ///
    /// One line naming the first missing program and how to get it.
    pub fn resolve(path_var: &OsStr) -> Result<Self> {
        let find = |name: &str, fix: &str| {
            std::env::split_paths(path_var)
                .map(|d| d.join(name))
                .find(|p| p.is_file())
                .ok_or_else(|| anyhow!("`{name}` is not on PATH: {fix}"))
        };
        Ok(Self {
            claude: find(
                "claude",
                "install Claude Code (https://claude.com/claude-code)",
            )?,
            vault: find("vault", "install the HashiCorp Vault CLI")?,
            kubectl: find("kubectl", "install kubectl")?,
        })
    }
}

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
    /// Restart even when sessions are busy.
    pub force: bool,
    /// Wait for busy sessions to finish.
    pub wait: bool,
    /// Longest wait for busy sessions.
    pub wait_timeout: Duration,
    /// Do steps 1 and 2 only and print the rest.
    pub dry_run: bool,
    /// Pause between polls.
    pub poll_interval: Duration,
    /// Longest wait for the Kubernetes Secret to carry the new token.
    pub sync_timeout: Duration,
    /// Longest wait for the metric after the restart.
    pub verify_timeout: Duration,
}

/// Spawns `cmd`. In tests this holds the crate-wide spawn lock for reading, so
/// no child is forked while a test is writing a fake script (the NEX-328 race:
/// a child that inherits a file open for writing makes its `exec` fail).
pub(crate) fn spawn(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    #[cfg(test)]
    let _guard = crate::test_support::SPAWN
        .read()
        .unwrap_or_else(|e| e.into_inner());
    cmd.spawn()
}

/// A secret that cannot be printed by accident.
pub(crate) struct Secret(pub(crate) String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&n) {
                    break;
                }
            }
        }
    }
    out
}

/// Takes the last token with one of [`TOKEN_PREFIXES`] out of `output`,
/// ignoring terminal escape sequences. `None` when there is none.
pub fn extract_token(output: &str) -> Option<String> {
    let clean = strip_ansi(output);
    let mut found = None;
    let mut rest = clean.as_str();
    while let Some(at) = rest.find(TOKEN_PREFIX_STEM) {
        let tail = &rest[at..];
        let len = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .count();
        if let Some(prefix) = token_prefix(tail) {
            if len > prefix.len() {
                found = Some(tail[..len].to_string());
            }
        }
        rest = &tail[len.max(1)..];
    }
    found
}

fn expiry_timestamp(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp());
    }
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
}

/// The expiry to register: `now + valid_days - 1 day` as a date, or the
/// operator's `expires_at`. Returns the text written to Vault and its Unix time.
///
/// # Errors
///
/// `expires_at` is neither an RFC 3339 date nor date-time, or `valid_days`
/// leaves no time after the one-day margin.
pub fn compute_expiry(
    now: DateTime<Utc>,
    valid_days: i64,
    expires_at: Option<&str>,
) -> Result<(String, i64)> {
    if let Some(raw) = expires_at {
        let ts = expiry_timestamp(raw).ok_or_else(|| {
            anyhow!("--expires-at `{raw}` is not an RFC 3339 date such as 2027-11-14")
        })?;
        return Ok((raw.trim().to_string(), ts));
    }
    if valid_days < 2 {
        bail!("--valid-days must be at least 2 (one day is kept as a margin)");
    }
    let date = (now + ChronoDuration::days(valid_days - 1)).date_naive();
    let text = date.format("%Y-%m-%d").to_string();
    let ts = expiry_timestamp(&text).expect("a formatted date parses");
    Ok((text, ts))
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum Key {
    Named(String),
    Issue(String),
    Unresolved,
    Review(String),
}

#[derive(Debug, Deserialize)]
struct StateObj {
    state: String,
}

#[derive(Debug, Deserialize)]
struct SessionGroup {
    key: Key,
    state: StateObj,
}

/// The sets of `conductor sessions list --json` that are mid-turn, as
/// `<set> (<state>)` lines. A review is a set named `review-<issue>`.
///
/// # Errors
///
/// `json` is not the output of `sessions list --json`.
pub fn busy_sessions(json: &str) -> Result<Vec<String>> {
    let groups: Vec<SessionGroup> = serde_json::from_str(json)
        .context("conductor's `sessions list --json` was not understood")?;
    Ok(groups
        .into_iter()
        .filter(|g| {
            matches!(
                g.state.state.as_str(),
                "running" | "attached" | "starting" | "delivering" | "busy"
            )
        })
        .map(|g| {
            let name = match g.key {
                Key::Named(n) => n,
                Key::Issue(i) => format!("linear-{}", i.to_lowercase()),
                Key::Unresolved => "unresolved".into(),
                Key::Review(i) => format!("review-{}", i.to_lowercase()),
            };
            format!("{name} ({})", g.state.state)
        })
        .collect())
}

/// Reads a gauge value for `name` (optionally requiring a label) from
/// Prometheus text exposition.
pub fn metric_value(metrics: &str, name: &str, label: Option<&str>) -> Option<f64> {
    metrics.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?;
        if !(rest.starts_with('{') || rest.starts_with(' ')) {
            return None;
        }
        if let Some(l) = label {
            if !rest.contains(l) {
                return None;
            }
        }
        line.split_whitespace().last()?.parse().ok()
    })
}

pub(crate) struct Runner<'a> {
    pub(crate) tools: &'a Tools,
    pub(crate) context: &'a str,
    pub(crate) namespace: &'a str,
}

impl Runner<'_> {
    pub(crate) fn exec(program: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output> {
        let mut child = spawn(
            Command::new(program)
                .args(args)
                .stdin(if stdin.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .with_context(|| format!("could not start {}", program.display()))?;
        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(data)?;
        }
        Ok(child.wait_with_output()?)
    }

    pub(crate) fn kubectl(&self, args: &[&str]) -> Result<Output> {
        let mut full = vec!["--context", self.context, "-n", self.namespace];
        full.extend_from_slice(args);
        Self::exec(&self.tools.kubectl, &full, None)
    }

    pub(crate) fn kubectl_text(&self, args: &[&str]) -> Result<String> {
        let out = self.kubectl(args)?;
        if !out.status.success() {
            bail!(
                "`kubectl {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn sessions(&self) -> Result<Vec<String>> {
        let json = self.kubectl_text(&[
            "exec",
            DEPLOYMENT,
            "-c",
            "conductor",
            "--",
            "conductor",
            "sessions",
            "list",
            "--json",
        ])?;
        busy_sessions(&json)
    }
}

/// Fails unless `vault token lookup` works.
pub(crate) fn precheck_vault(tools: &Tools) -> Result<()> {
    let vault = Runner::exec(&tools.vault, &["token", "lookup"], None)?;
    if !vault.status.success() {
        bail!("`vault token lookup` failed: log in with `vault login` and check VAULT_ADDR");
    }
    Ok(())
}

/// Runs `claude setup-token` (or asks for the token when its output has none)
/// and checks the token's prefix. Nothing has been changed when this fails.
pub(crate) fn obtain_token(tools: &Tools) -> Result<Secret> {
    let token = match run_setup_token(tools)? {
        Some(t) => t,
        None => {
            eprintln!("could not find a token in the output of `claude setup-token`");
            prompt_hidden("paste the token (input is hidden): ")?
        }
    };
    if token_prefix(&token.0).is_none() {
        bail!(
            "the token does not start with {}. Nothing was changed",
            TOKEN_PREFIXES.join(" or ")
        );
    }
    Ok(token)
}

/// Patches the token (on stdin) and its expiry into the Vault KV `path`.
pub(crate) fn vault_patch(tools: &Tools, path: &str, token: &Secret, expiry: &str) -> Result<()> {
    let kv_token = format!("{SECRET_KEY}=-");
    let kv_expiry = format!("{EXPIRES_KEY}={expiry}");
    let patch = Runner::exec(
        &tools.vault,
        &["kv", "patch", path, &kv_token, &kv_expiry],
        Some(token.0.as_bytes()),
    )?;
    if !patch.status.success() {
        bail!(
            "`vault kv patch {path}` failed: {}. Nothing was changed in Vault or the cluster",
            String::from_utf8_lossy(&patch.stderr).trim()
        );
    }
    println!("vault updated: {path}");
    Ok(())
}

/// Forces the External Secrets Operator to sync `name` now.
pub(crate) fn force_sync(run: &Runner, name: &str) -> Result<()> {
    let stamp = Utc::now().timestamp().to_string();
    let annotation = format!("force-sync={stamp}");
    run.kubectl_text(&[
        "annotate",
        "externalsecret",
        name,
        &annotation,
        "--overwrite",
    ])
    .map(|_| ())
}

fn precheck(tools: &Tools, run: &Runner) -> Result<()> {
    precheck_vault(tools)?;
    let reach = run.kubectl(&["get", "deployment", "conductor", "-o", "name"])?;
    if !reach.status.success() {
        bail!(
            "kube context `{}` cannot reach deploy/conductor in namespace {NAMESPACE}: {}; pass --context",
            run.context,
            String::from_utf8_lossy(&reach.stderr).trim()
        );
    }
    Ok(())
}

fn check_busy(run: &Runner, opts: &Options, state: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let busy = run
            .sessions()
            .with_context(|| format!("could not list conductor's sessions. {state}"))?;
        if busy.is_empty() {
            return Ok(());
        }
        if opts.force {
            println!(
                "--force: restarting although these are busy: {}",
                busy.join(", ")
            );
            return Ok(());
        }
        if opts.dry_run {
            println!(
                "busy sessions (a real run would stop here): {}",
                busy.join(", ")
            );
            return Ok(());
        }
        if !opts.wait || started.elapsed() >= opts.wait_timeout {
            bail!(
                "restarting would kill these running turns: {}. {state}. \
                 Use --wait to wait for them or --force to restart anyway",
                busy.join(", ")
            );
        }
        println!("waiting for busy sessions: {}", busy.join(", "));
        std::thread::sleep(opts.poll_interval);
    }
}

pub(crate) fn run_setup_token(tools: &Tools) -> Result<Option<Secret>> {
    let mut child = spawn(
        Command::new(&tools.claude)
            .arg("setup-token")
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped()),
    )
    .with_context(|| format!("could not start {}", tools.claude.display()))?;
    let mut pipe = child.stdout.take().expect("stdout was piped");
    let mut captured = Vec::new();
    let mut buf = [0u8; 4096];
    let mut stdout = std::io::stdout();
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        captured.extend_from_slice(&buf[..n]);
        stdout.write_all(&buf[..n])?;
        stdout.flush()?;
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("`claude setup-token` failed ({status}). Nothing was changed");
    }
    Ok(extract_token(&String::from_utf8_lossy(&captured)).map(Secret))
}

pub(crate) fn prompt_hidden(prompt: &str) -> Result<Secret> {
    let tty_in = || std::fs::File::open("/dev/tty");
    let tty = tty_in().context("no terminal to ask for the token on")?;
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let stty = |arg: &str| {
        Command::new("stty")
            .arg(arg)
            .stdin(tty_in().expect("opened above"))
            .status()
    };
    stty("-echo").context("could not turn off echo")?;
    let mut line = String::new();
    let read = std::io::BufRead::read_line(&mut std::io::BufReader::new(tty), &mut line);
    let _ = stty("echo");
    eprintln!();
    read?;
    let token = line.trim().to_string();
    if token.is_empty() {
        bail!("no token entered. Nothing was changed");
    }
    Ok(Secret(token))
}

pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Waits until the Kubernetes Secret `secret` holds a token whose SHA-256 is
/// `want`, polling every `poll` for at most `timeout`.
pub(crate) fn wait_for_secret(
    run: &Runner,
    secret: &str,
    want: &str,
    poll: Duration,
    timeout: Duration,
) -> Result<()> {
    let template = format!("go-template={{{{index .data \"{SECRET_KEY}\" | base64decode}}}}");
    let started = Instant::now();
    loop {
        if let Ok(text) = run.kubectl_text(&["get", "secret", secret, "-o", &template]) {
            if sha256_hex(text.trim()) == want {
                return Ok(());
            }
        }
        if started.elapsed() >= timeout {
            bail!("the Kubernetes Secret did not pick up the new token in time");
        }
        std::thread::sleep(poll);
    }
}

fn verify(run: &Runner, opts: &Options, want_ts: i64) -> Result<f64> {
    let started = Instant::now();
    let label = format!("source=\"{EXPIRY_SOURCE}\"");
    loop {
        let attempt = run
            .kubectl_text(&[
                "exec",
                DEPLOYMENT,
                "-c",
                "conductor",
                "--",
                "curl",
                "-s",
                "localhost:9464/metrics",
            ])
            .map_err(|e| e.to_string())
            .and_then(|m| {
                let known = metric_value(&m, KNOWN_GAUGE, None);
                match metric_value(&m, EXPIRY_GAUGE, Some(&label)) {
                    Some(v) if known == Some(1.0) && v == want_ts as f64 => Ok(v),
                    Some(v) => Err(format!(
                        "{EXPIRY_GAUGE} is {v}, expected {want_ts} (known={known:?})"
                    )),
                    None => Err(format!("{EXPIRY_GAUGE}{{{label}}} is not exported")),
                }
            });
        match attempt {
            Ok(v) => return Ok(v),
            Err(e) if started.elapsed() >= opts.verify_timeout => bail!("{e}"),
            Err(_) => std::thread::sleep(opts.poll_interval),
        }
    }
}

/// Runs the whole rotation. See the module docs and NEX-311 for the steps.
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
    precheck(tools, &run)?;
    check_busy(&run, opts, "Nothing was changed")?;

    let (expiry, expiry_ts) =
        compute_expiry(Utc::now(), opts.valid_days, opts.expires_at.as_deref())?;
    let restart_cmd = format!(
        "kubectl --context {} rollout restart deploy/conductor -n {NAMESPACE}",
        opts.context
    );

    if opts.dry_run {
        println!("dry run: would now");
        println!("  - run `claude setup-token` and take the token from its output");
        println!("  - estimated expiry: {expiry}");
        println!(
            "  - `vault kv patch {} {SECRET_KEY}=- {EXPIRES_KEY}={expiry}` (token on stdin)",
            opts.vault_path
        );
        println!("  - force-sync ExternalSecret {EXTERNAL_SECRET} and wait for its Secret to hold the token's SHA-256");
        println!("  - `kubectl rollout restart` and `rollout status` of deploy/conductor");
        println!("  - check {EXPIRY_GAUGE}{{source=\"{EXPIRY_SOURCE}\"}} equals {expiry}");
        return Ok(());
    }

    let token = obtain_token(tools)?;
    let want_hash = sha256_hex(&token.0);

    println!(
        "estimated expiry: {expiry} (setup-token tokens last about a year; this is an estimate, not reported by Claude)"
    );

    vault_patch(tools, &opts.vault_path, &token, &expiry)?;

    let after_vault = |what: &str, e: anyhow::Error| {
        anyhow!("Vault updated, but {what}: {e:#}. Once fixed run `{restart_cmd}` and check that the pod becomes Ready")
    };

    force_sync(&run, EXTERNAL_SECRET)
        .map_err(|e| after_vault("the ExternalSecret was not refreshed", e))?;
    println!("waiting for the Kubernetes Secret to carry the new token");
    wait_for_secret(
        &run,
        EXTERNAL_SECRET,
        &want_hash,
        opts.poll_interval,
        opts.sync_timeout,
    )
    .map_err(|e| after_vault("the Secret is not synced, the pod was not restarted", e))?;

    let recheck_state = format!(
        "Vault and the Secret are updated, pod not restarted: run `{restart_cmd}` when they finish"
    );
    check_busy(&run, opts, &recheck_state)?;

    println!("restarting deploy/conductor");
    run.kubectl_text(&["rollout", "restart", DEPLOYMENT])
        .map_err(|e| after_vault("the restart was not started", e))?;
    let status = run.kubectl(&["rollout", "status", DEPLOYMENT, "--timeout=5m"])?;
    if !status.status.success() {
        let logs = run
            .kubectl_text(&["logs", DEPLOYMENT, "-c", "conductor", "--tail=30"])
            .unwrap_or_else(|e| format!("(no logs: {e:#})"));
        bail!(
            "Vault and the Secret are updated, the restart was started but the pod did not become Ready ({}). \
             Last 30 log lines:\n{logs}\nIf the log shows a failed smoke check the token is not accepted: run this command again",
            String::from_utf8_lossy(&status.stderr).trim()
        );
    }

    let value = verify(&run, opts, expiry_ts).map_err(|e| {
        anyhow!("pod restarted but the expiry was not confirmed: {e:#}. Vault holds {expiry}; look at conductor's /metrics")
    })?;
    let days = (value as i64 - Utc::now().timestamp()) / 86400;
    println!("conductor reports expiry {expiry} ({days} days left)");
    Ok(())
}

/// Parses `30s`, `5m`, `2h` or a bare number of seconds.
///
/// # Errors
///
/// Anything else.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let t = text.trim();
    let (num, unit) = match t.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => t.split_at(i),
        None => (t, "s"),
    };
    let n: u64 = num
        .parse()
        .map_err(|_| format!("`{text}` is not a duration such as 30m"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("`{text}` is not a duration such as 30m")),
    };
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const TOKEN: &str = "sk-ant-oat01-AbC_def-0123456789xyz";

    #[test]
    fn extracts_token_from_setup_token_output() {
        let out = format!("Opening browser...\n\u{1b}[32m✓ Long-lived token created\u{1b}[0m\n\nYour OAuth token (valid for 1 year):\n\n{TOKEN}\n\nStore this token securely.\n");
        assert_eq!(extract_token(&out).as_deref(), Some(TOKEN));
    }

    #[test]
    fn extraction_takes_last_token_and_ignores_bare_prefix() {
        let out = format!("use sk-ant-oat01- like so\nsk-ant-oat01-first111\n{TOKEN}\n");
        assert_eq!(extract_token(&out).as_deref(), Some(TOKEN));
    }

    #[test]
    fn extraction_accepts_both_token_prefixes() {
        let oat02 = "sk-ant-oat02-XyZ_abc-9876543210";
        let out = format!("Your OAuth token (valid for 1 year):\n\n\u{1b}[1m{oat02}\u{1b}[0m\n");
        assert_eq!(extract_token(&out).as_deref(), Some(oat02));
        let out = format!("{oat02}\n{TOKEN}\n");
        assert_eq!(extract_token(&out).as_deref(), Some(TOKEN));
        assert_eq!(extract_token("sk-ant-oat03-NotAPrefixWeKnow\n"), None);
        assert_eq!(token_prefix(oat02), Some("sk-ant-oat02-"));
        assert_eq!(token_prefix("sk-ant-api03-key"), None);
    }

    #[test]
    fn extraction_finds_nothing() {
        assert_eq!(extract_token("Login complete. No token here.\n"), None);
        assert_eq!(extract_token(""), None);
        for prefix in TOKEN_PREFIXES {
            assert_eq!(extract_token(prefix), None);
        }
    }

    #[test]
    fn expiry_is_issue_date_plus_days_minus_margin() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T21:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (text, ts) = compute_expiry(now, 365, None).unwrap();
        assert_eq!(text, "2027-12-04");
        assert_eq!(ts, 1_827_878_400);
        assert_eq!(compute_expiry(now, 30, None).unwrap().0, "2027-01-03");
        assert!(compute_expiry(now, 1, None).is_err());
    }

    #[test]
    fn expires_at_overrides_and_is_validated() {
        let now = Utc::now();
        assert_eq!(
            compute_expiry(now, 365, Some("2027-01-01")).unwrap(),
            ("2027-01-01".into(), 1_798_761_600)
        );
        assert_eq!(
            compute_expiry(now, 365, Some("2027-01-01T00:00:00Z"))
                .unwrap()
                .1,
            1_798_761_600
        );
        assert!(compute_expiry(now, 365, Some("next year")).is_err());
    }

    #[test]
    fn busy_check_lists_only_running_sets() {
        let json = r#"[
          {"key":{"Named":"conductor-cli"},"state":{"state":"busy","since":"2026-12-05T21:00:00Z","delivered_event":null}},
          {"key":{"Review":"NEX-300"},"state":{"state":"running","pid":1,"started_at":"2026-12-05T21:00:00Z"}},
          {"key":{"Issue":"NEX-1"},"state":{"state":"ready","pane_pid":0,"since":"2026-12-05T21:00:00Z"}},
          {"key":{"Named":"idle-one"},"state":{"state":"idle"}},
          {"key":{"Named":"gone"},"state":{"state":"no_session"}}
        ]"#;
        assert_eq!(
            busy_sessions(json).unwrap(),
            vec![
                "conductor-cli (busy)".to_string(),
                "review-nex-300 (running)".to_string()
            ]
        );
        assert!(busy_sessions("[]").unwrap().is_empty());
        assert!(busy_sessions("not json").is_err());
    }

    #[test]
    fn reads_gauges() {
        let m = "# HELP x\nconductor_claude_credential_expiry_known 1\nconductor_claude_credential_expiry_timestamp_seconds{source=\"oauth_token\"} 1.7987616e+09\nconductor_claude_credential_expiry_timestamp_seconds_other 5\n";
        assert_eq!(metric_value(m, KNOWN_GAUGE, None), Some(1.0));
        assert_eq!(
            metric_value(m, EXPIRY_GAUGE, Some("source=\"oauth_token\"")),
            Some(1_798_761_600.0)
        );
        assert_eq!(metric_value(m, EXPIRY_GAUGE, Some("source=\"file\"")), None);
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        assert!(parse_duration("soon").is_err());
    }

    static SPAWN: std::sync::RwLock<()> = std::sync::RwLock::new(());

    /// Fake `claude`, `vault` and `kubectl` scripts in a temporary directory.
    ///
    /// Writing an executable while another thread forks lets the child inherit
    /// the open write handle, and `exec` of that file then fails with `ETXTBSY`.
    /// `new` therefore writes the scripts under the write lock of `SPAWN`, and
    /// each `Fakes` holds a read guard for its lifetime so its process starts
    /// never overlap another test's writes. A test must create only one `Fakes`
    /// at a time: a second `new` in the same thread would wait for the write
    /// lock while this one holds a read guard, and deadlock.
    struct Fakes {
        dir: PathBuf,
        _spawn: std::sync::RwLockReadGuard<'static, ()>,
    }

    impl Fakes {
        fn new(sessions: &str, metrics_ts: &str) -> Self {
            let writing = SPAWN.write().unwrap_or_else(|e| e.into_inner());
            let dir =
                std::env::temp_dir().join(format!("nexus-token-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let d = dir.display();
            std::fs::write(dir.join("sessions.json"), sessions).unwrap();
            std::fs::write(
                dir.join("metrics"),
                format!("conductor_claude_credential_expiry_known 1\nconductor_claude_credential_expiry_timestamp_seconds{{source=\"oauth_token\"}} {metrics_ts}\n"),
            )
            .unwrap();
            std::fs::write(dir.join("secret"), TOKEN).unwrap();
            let _guard = crate::test_support::SPAWN
                .write()
                .unwrap_or_else(|e| e.into_inner());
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
                    "case \"$*\" in\n *'sessions list'*) echo x >> {d}/calls; if [ -f {d}/busy_after_first ] && [ $(wc -l < {d}/calls) -gt 1 ]; then cat {d}/busy_after_first; else cat {d}/sessions.json; fi;;\n *'get secret'*) cat {d}/secret;;\n *curl*) cat {d}/metrics;;\n *'rollout status'*) test ! -f {d}/rollout_fails || {{ echo timed out >&2; exit 1; }};;\n *logs*) echo 'pod log line';;\n esac"
                ),
            );
            drop(writing);
            let _spawn = SPAWN.read().unwrap_or_else(|e| e.into_inner());
            Self { dir, _spawn }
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
            vault_path: "secret/nexus/conductor".into(),
            valid_days: 365,
            expires_at: Some("2027-01-01".into()),
            force: false,
            wait: false,
            wait_timeout: Duration::from_millis(50),
            dry_run: false,
            poll_interval: Duration::from_millis(5),
            sync_timeout: Duration::from_millis(100),
            verify_timeout: Duration::from_millis(100),
        }
    }

    const IDLE: &str = "[]";
    const BUSY: &str = r#"[{"key":{"Named":"x"},"state":{"state":"busy","since":"2026-12-05T21:00:00Z","delivered_event":null}}]"#;

    #[test]
    fn rotation_runs_the_steps_in_order_and_keeps_the_token_out_of_argv() {
        let f = Fakes::new(IDLE, "1.7987616e+09");
        rotate(&f.tools(), &options()).unwrap();
        let log = f.log();
        assert!(!log.contains(TOKEN), "token leaked into argv: {log}");
        assert!(!log.contains("kv put"));
        let order: Vec<usize> = [
            "vault token lookup",
            "get deployment conductor",
            "sessions list --json",
            "claude setup-token",
            "vault kv patch secret/nexus/conductor CLAUDE_CODE_OAUTH_TOKEN=- CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT=2027-01-01",
            "annotate externalsecret conductor-secret force-sync=",
            "get secret conductor-secret",
            "rollout restart deploy/conductor",
            "rollout status deploy/conductor",
            "curl -s localhost:9464/metrics",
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
            .all(|l| l.starts_with("kubectl --context orbstack -n conductor ")));
    }

    #[test]
    fn busy_sessions_stop_the_rotation_before_anything_changes() {
        let f = Fakes::new(BUSY, "1.7987616e+09");
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("x (busy)") && err.contains("Nothing was changed"),
            "{err}"
        );
        let log = f.log();
        assert!(!log.contains("setup-token") && !log.contains("kv patch"));
    }

    #[test]
    fn wait_times_out_and_force_goes_ahead() {
        let f = Fakes::new(BUSY, "1.7987616e+09");
        let mut o = options();
        o.wait = true;
        assert!(rotate(&f.tools(), &o).is_err());
        assert!(!f.log().contains("kv patch"));
        o.wait = false;
        o.force = true;
        rotate(&f.tools(), &o).unwrap();
        assert!(f.log().contains("kv patch"));
    }

    #[test]
    fn a_turn_started_during_login_blocks_the_restart() {
        let f = Fakes::new(IDLE, "1.7987616e+09");
        std::fs::write(f.dir.join("busy_after_first"), BUSY).unwrap();
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("x (busy)")
                && err.contains("Vault and the Secret are updated, pod not restarted")
                && err.contains("rollout restart deploy/conductor -n conductor"),
            "{err}"
        );
        let log = f.log();
        assert!(log.contains("kv patch") && !log.contains("rollout restart"));
    }

    #[test]
    fn force_restarts_despite_a_turn_started_during_login() {
        let f = Fakes::new(IDLE, "1.7987616e+09");
        std::fs::write(f.dir.join("busy_after_first"), BUSY).unwrap();
        let mut o = options();
        o.force = true;
        rotate(&f.tools(), &o).unwrap();
        assert!(f.log().contains("rollout restart"));
    }

    #[test]
    fn dry_run_changes_nothing() {
        let f = Fakes::new(BUSY, "1.7987616e+09");
        let mut o = options();
        o.dry_run = true;
        rotate(&f.tools(), &o).unwrap();
        let log = f.log();
        assert!(
            log.contains("sessions list")
                && !log.contains("setup-token")
                && !log.contains("kv patch")
        );
    }

    #[test]
    fn failed_rollout_says_what_state_things_are_in() {
        let f = Fakes::new(IDLE, "1.7987616e+09");
        std::fs::write(f.dir.join("rollout_fails"), "").unwrap();
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("Vault and the Secret are updated") && err.contains("pod log line"),
            "{err}"
        );
        assert!(!err.contains(TOKEN));
    }

    #[test]
    fn unsynced_secret_names_the_restart_command() {
        let f = Fakes::new(IDLE, "1.7987616e+09");
        std::fs::write(f.dir.join("secret"), "sk-ant-oat01-old").unwrap();
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(
            err.contains("Vault updated")
                && err.contains("rollout restart deploy/conductor -n conductor"),
            "{err}"
        );
        assert!(!f.log().contains("rollout restart"));
    }

    #[test]
    fn wrong_expiry_in_metrics_fails_verification() {
        let f = Fakes::new(IDLE, "1.0e+09");
        let err = rotate(&f.tools(), &options()).unwrap_err().to_string();
        assert!(err.contains("expiry was not confirmed"), "{err}");
    }

    #[test]
    fn missing_tool_is_one_clear_line() {
        let err = Tools::resolve(OsStr::new("/nonexistent-dir"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`claude` is not on PATH"));
    }
}
