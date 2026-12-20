//! `nexus orders`: chooses the companies whose order announcements the
//! analyst trades on **simulated** money, and shows, refreshes and overrides
//! their order limits, through the analyst's loopback-only admin API (reached
//! with the port-forward of [`crate::analyst_test::Forward`]). Nothing here
//! places a real order.

use std::future::Future;
use std::io::Write;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::analyst_report::local_time;

/// How often a followed run is read.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The default hold, in trading minutes: the analyst's `HOLD`.
pub const DEFAULT_HOLD_MINUTES: u32 = 120;

/// What a command ended with, for the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Done.
    Ok,
    /// Something failed (a ticker of several, or the run followed).
    Failed,
    /// Following was stopped with Ctrl-C; the run goes on.
    Interrupted,
}

/// What a refresh request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Queued {
    /// A new run.
    New(i64),
    /// A run was already queued or running (its id, when the analyst said).
    Active(Option<i64>),
}

/// The order routes of the analyst's admin API.
pub trait Api {
    /// The registered listings of a ticker: `(ticker, mic)`.
    fn listings(&self, ticker: &str) -> impl Future<Output = Result<Vec<(String, String)>>>;
    /// Enables (`true`) or disables a company; whether that changed anything.
    fn set_enabled(
        &self,
        ticker: &str,
        mic: &str,
        enabled: bool,
    ) -> impl Future<Output = Result<bool>>;
    /// Every company ever enabled.
    fn companies(&self) -> impl Future<Output = Result<Vec<Value>>>;
    /// One company, `None` if it was never enabled.
    fn company(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<Option<Value>>>;
    /// The company's newest runs; `None` when runs are off.
    fn runs(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<Option<Vec<Value>>>>;
    /// One run, `None` for an unknown id.
    fn run(&self, id: i64) -> impl Future<Output = Result<Option<Value>>>;
    /// Queues a run.
    fn refresh(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<Queued>>;
    /// The company's newest live decisions.
    fn decisions(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<Vec<Value>>>;
    /// The checks on `limits`, stored nowhere.
    fn check(&self, ticker: &str, mic: &str, limits: &Value)
        -> impl Future<Output = Result<Value>>;
    /// Sets the owner's override.
    fn set_override(
        &self,
        ticker: &str,
        mic: &str,
        body: &Value,
    ) -> impl Future<Output = Result<Value>>;
    /// Removes the owner's override; the restored agent version, if any.
    fn remove_override(&self, ticker: &str, mic: &str) -> impl Future<Output = Result<Value>>;
    /// The end of the Claude pause, if one is running.
    fn paused_until(&self) -> impl Future<Output = Result<Option<String>>>;
}

/// The admin API over HTTP.
pub struct HttpApi {
    base: String,
    client: reqwest::Client,
}

impl HttpApi {
    /// An API at `base`, e.g. `http://127.0.0.1:41234`.
    pub fn new(base: String) -> HttpApi {
        HttpApi {
            base,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("a client with only a timeout configured can be built"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn call(&self, request: reqwest::RequestBuilder) -> Result<(u16, Value)> {
        let response = request
            .send()
            .await
            .map_err(|e| anyhow!("the analyst is unreachable ({e}); is deploy/analyst running?"))?;
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(Value::Null);
        Ok((status, body))
    }
}

fn error_line(status: u16, body: &Value) -> anyhow::Error {
    let text = body
        .get("error")
        .and_then(Value::as_str)
        .map_or_else(|| format!("the analyst answered {status}"), str::to_owned);
    match body.get("checks").and_then(Value::as_array) {
        Some(checks) => {
            let failed: Vec<String> = checks
                .iter()
                .filter(|c| c.get("passed") == Some(&Value::Bool(false)))
                .map(|c| {
                    format!(
                        "{} (found {}, required {})",
                        str_of(c, "name"),
                        str_of(c, "found"),
                        str_of(c, "required")
                    )
                })
                .collect();
            anyhow!("{text}: {}", failed.join("; "))
        }
        None => anyhow!(text),
    }
}

impl Api for HttpApi {
    async fn listings(&self, ticker: &str) -> Result<Vec<(String, String)>> {
        let (status, body) = self
            .call(
                self.client
                    .get(self.url(&format!("/orders/listings/{ticker}"))),
            )
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body["listings"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|r| (str_of(r, "ticker"), str_of(r, "exchange_mic")))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn set_enabled(&self, ticker: &str, mic: &str, enabled: bool) -> Result<bool> {
        let verb = if enabled { "enable" } else { "disable" };
        let (status, body) = self
            .call(
                self.client
                    .post(self.url(&format!("/orders/companies/{ticker}/{mic}/{verb}"))),
            )
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body["changed"].as_bool().unwrap_or(false))
    }

    async fn companies(&self) -> Result<Vec<Value>> {
        let (status, body) = self
            .call(self.client.get(self.url("/orders/companies")))
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body["companies"].as_array().cloned().unwrap_or_default())
    }

    async fn company(&self, ticker: &str, mic: &str) -> Result<Option<Value>> {
        let (status, body) = self
            .call(
                self.client
                    .get(self.url(&format!("/orders/companies/{ticker}/{mic}"))),
            )
            .await?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            _ => Err(error_line(status, &body)),
        }
    }

    async fn runs(&self, ticker: &str, mic: &str) -> Result<Option<Vec<Value>>> {
        let (status, body) = self
            .call(
                self.client
                    .get(self.url(&format!("/orders/companies/{ticker}/{mic}/runs"))),
            )
            .await?;
        match status {
            200 => Ok(Some(body["runs"].as_array().cloned().unwrap_or_default())),
            503 => Ok(None),
            _ => Err(error_line(status, &body)),
        }
    }

    async fn run(&self, id: i64) -> Result<Option<Value>> {
        let (status, body) = self
            .call(self.client.get(self.url(&format!("/orders/runs/{id}"))))
            .await?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            _ => Err(error_line(status, &body)),
        }
    }

    async fn refresh(&self, ticker: &str, mic: &str) -> Result<Queued> {
        let (status, body) = self
            .call(
                self.client
                    .post(self.url(&format!("/orders/companies/{ticker}/{mic}/runs"))),
            )
            .await?;
        let id = body.get("run_id").and_then(Value::as_i64);
        match (status, id) {
            (202, Some(id)) => Ok(Queued::New(id)),
            (200, id) => Ok(Queued::Active(id)),
            _ => Err(error_line(status, &body)),
        }
    }

    async fn decisions(&self, ticker: &str, mic: &str) -> Result<Vec<Value>> {
        let (status, body) = self
            .call(
                self.client
                    .get(self.url(&format!("/orders/companies/{ticker}/{mic}/decisions")))
                    .query(&[("limit", "10")]),
            )
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body["decisions"].as_array().cloned().unwrap_or_default())
    }

    async fn check(&self, ticker: &str, mic: &str, limits: &Value) -> Result<Value> {
        let (status, body) = self
            .call(
                self.client
                    .post(self.url(&format!("/orders/companies/{ticker}/{mic}/check")))
                    .json(limits),
            )
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body)
    }

    async fn set_override(&self, ticker: &str, mic: &str, body: &Value) -> Result<Value> {
        let (status, answer) = self
            .call(
                self.client
                    .put(self.url(&format!("/orders/companies/{ticker}/{mic}/override")))
                    .json(body),
            )
            .await?;
        if status != 201 {
            return Err(error_line(status, &answer));
        }
        Ok(answer)
    }

    async fn remove_override(&self, ticker: &str, mic: &str) -> Result<Value> {
        let (status, body) = self
            .call(
                self.client
                    .delete(self.url(&format!("/orders/companies/{ticker}/{mic}/override"))),
            )
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body)
    }

    async fn paused_until(&self) -> Result<Option<String>> {
        let (status, body) = self
            .call(self.client.get(self.url("/orders/status")))
            .await?;
        if status != 200 {
            return Err(error_line(status, &body));
        }
        Ok(body["paused_until"].as_str().map(str::to_owned))
    }
}

fn str_of(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn opt_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// An amount the owner typed, as an exact decimal string in whole currency
/// units, and whether it had a scale suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Amount {
    /// The amount, e.g. `50000000` or `1200000000` or `0.5`.
    pub value: String,
    /// True for `50m`, `1.2bn`, `500k`; false for a plain number.
    pub scaled: bool,
}

/// Parses `50m`, `50000000`, `1.2bn`, `500k` (also `50M`, `1.2BN`, `50 000 000`
/// and `50_000_000`) into an exact decimal string: no floating point.
pub fn parse_amount(input: &str) -> Result<Amount> {
    let cleaned: String = input
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '\u{a0}'))
        .collect::<String>()
        .to_lowercase();
    let (number, shift) = if let Some(n) = cleaned.strip_suffix("bn") {
        (n, 9)
    } else if let Some(n) = cleaned.strip_suffix('b') {
        (n, 9)
    } else if let Some(n) = cleaned.strip_suffix("mn") {
        (n, 6)
    } else if let Some(n) = cleaned.strip_suffix('m') {
        (n, 6)
    } else if let Some(n) = cleaned.strip_suffix('k') {
        (n, 3)
    } else {
        (cleaned.as_str(), 0)
    };
    let (whole, fraction) = match number.split_once('.') {
        Some((w, f)) => (w, f),
        None => (number, ""),
    };
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if whole.is_empty() && fraction.is_empty() || !digits(whole) || !digits(fraction) {
        bail!("'{input}' is not an amount: write e.g. 50m, 1.2bn or 50000000");
    }
    let mut fraction = fraction.to_owned();
    let mut whole = whole.to_owned();
    for _ in 0..shift {
        if fraction.is_empty() {
            whole.push('0');
        } else {
            whole.push(fraction.remove(0));
        }
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    let value = if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    };
    if value == "0" {
        bail!("'{input}' is zero; a limit must be above 0");
    }
    Ok(Amount {
        value,
        scaled: shift > 0,
    })
}

/// Parses a capacity the owner typed: `300MW`, `300 MW`, `1.2GW` or a bare
/// `300` (MW), into an exact decimal string of MW.
pub fn parse_capacity(input: &str) -> Result<String> {
    let cleaned: String = input
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '\u{a0}'))
        .collect::<String>()
        .to_lowercase();
    let (number, shift) = if let Some(n) = cleaned.strip_suffix("gw") {
        (n, 3)
    } else if let Some(n) = cleaned.strip_suffix("mw") {
        (n, 0)
    } else {
        (cleaned.as_str(), 0)
    };
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.');
    if !digits(number) || number.matches('.').count() > 1 || number.starts_with('.') {
        bail!("'{input}' is not a capacity: write e.g. 300MW or 1.2GW");
    }
    let amount = parse_amount(&format!("{number}{}", if shift == 3 { "k" } else { "" }))
        .map_err(|_| anyhow::anyhow!("'{input}' is not a capacity above 0: write e.g. 300MW"))?;
    Ok(amount.value)
}

/// A decimal string with spaces between thousands: `50 000 000`.
pub fn grouped(value: &str) -> String {
    let (whole, fraction) = match value.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (value, None),
    };
    let (sign, digits) = match whole.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", whole),
    };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    let fraction = fraction
        .map(|f| f.trim_end_matches('0'))
        .filter(|f| !f.is_empty());
    match fraction {
        Some(f) => format!("{sign}{out}.{f}"),
        None => format!("{sign}{out}"),
    }
}

/// A warning for a plain amount under a thousand: `50` is 50 SEK, not 50 million.
pub fn small_amount_warning(amount: &Amount, currency: &str) -> Option<String> {
    let whole = amount.value.split('.').next().unwrap_or("");
    (!amount.scaled && whole.len() < 4).then(|| {
        format!(
            "warning: {} means {} {currency}, not {} million {currency}; write {}m for millions",
            amount.value, amount.value, amount.value, amount.value
        )
    })
}

/// Parses a hold: `90m`, `90`, `2h`, `1h30m`; in minutes.
pub fn parse_hold(input: &str) -> Result<u32> {
    let s = input.trim().to_lowercase();
    let bad = || anyhow!("'{input}' is not a hold: write e.g. 90m, 2h or 1h30m");
    if let Ok(minutes) = s.parse::<u32>() {
        return if minutes == 0 {
            Err(bad())
        } else {
            Ok(minutes)
        };
    }
    let (hours, rest) = match s.split_once('h') {
        Some((h, rest)) => (h.parse::<u32>().map_err(|_| bad())?, rest),
        None => (0, s.as_str()),
    };
    let minutes = match rest.strip_suffix("min").or_else(|| rest.strip_suffix('m')) {
        Some(m) => m.parse::<u32>().map_err(|_| bad())?,
        None if rest.is_empty() => 0,
        None => return Err(bad()),
    };
    let total = hours * 60 + minutes;
    if total == 0 {
        return Err(bad());
    }
    Ok(total)
}

/// The listing to act on: the one registered listing of `ticker`, or the one
/// on `mic`. Two listings without `--mic` name both.
pub async fn resolve(api: &impl Api, ticker: &str, mic: Option<&str>) -> Result<(String, String)> {
    let listings = api.listings(ticker).await?;
    match mic {
        Some(mic) => {
            let mic = mic.to_uppercase();
            listings
                .into_iter()
                .find(|(_, m)| *m == mic)
                .ok_or_else(|| anyhow!("{ticker} is not registered on {mic}"))
        }
        None => match listings.len() {
            0 => Err(anyhow!("{ticker} is not a registered company")),
            1 => Ok(listings.into_iter().next().expect("one listing")),
            _ => Err(anyhow!(
                "{ticker} is listed on {}; pass --mic",
                listings
                    .iter()
                    .map(|(_, m)| m.as_str())
                    .collect::<Vec<_>>()
                    .join(" and ")
            )),
        },
    }
}

/// Enables or disables each ticker, one line each; `Failed` if any failed.
pub async fn set_enabled(
    api: &impl Api,
    tickers: &[String],
    mic: Option<&str>,
    enabled: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let mut failed = false;
    let mut results = Vec::new();
    for ticker in tickers {
        let result = match resolve(api, ticker, mic).await {
            Ok((t, m)) => api
                .set_enabled(&t, &m, enabled)
                .await
                .map(|changed| (t, m, changed)),
            Err(e) => Err(e),
        };
        match result {
            Ok((t, m, changed)) => {
                let text = match (enabled, changed) {
                    (true, true) => "enabled for simulated order trading; its setup run is queued",
                    (true, false) => "already enabled",
                    (false, true) => "disabled: no new simulated trades, open ones finish",
                    (false, false) => "was not enabled",
                };
                if json {
                    results.push(
                        json!({"ticker": t, "exchange_mic": m, "ok": true, "changed": changed}),
                    );
                } else {
                    writeln!(out, "✓ {t}:{m} — {text}")?;
                }
            }
            Err(e) => {
                failed = true;
                if json {
                    results.push(json!({"ticker": ticker, "ok": false, "error": e.to_string()}));
                } else {
                    writeln!(out, "✗ {ticker} — {e}")?;
                }
            }
        }
    }
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&results)?)?;
    }
    Ok(if failed { Outcome::Failed } else { Outcome::Ok })
}

fn age(since: &str, now: DateTime<Utc>) -> String {
    let Ok(at) = DateTime::parse_from_rfc3339(since) else {
        return "-".to_owned();
    };
    let elapsed = now - at.with_timezone(&Utc);
    if elapsed.num_days() >= 1 {
        format!("{}d", elapsed.num_days())
    } else if elapsed.num_hours() >= 1 {
        format!("{}h", elapsed.num_hours())
    } else {
        format!("{}m", elapsed.num_minutes().max(0))
    }
}

fn set_by(version: &Value) -> String {
    match opt_str(version, "origin") {
        Some("override") => "owner".to_owned(),
        Some(_) => match opt_str(version, "proposed_by") {
            Some(by) => format!("agent ({by})"),
            None => "agent".to_owned(),
        },
        None => "-".to_owned(),
    }
}

fn money(limits: &Value, key: &str) -> String {
    match opt_str(limits, key) {
        Some(value) => format!("{} {}", grouped(value), str_of(limits, "currency")),
        None => "never".to_owned(),
    }
}

fn in_capacity(limits: &Value) -> bool {
    opt_str(limits, "unit") == Some("capacity_mw")
}

/// The unit of `limits` in words.
fn unit_words(limits: &Value) -> &'static str {
    if in_capacity(limits) {
        "capacity (MW)"
    } else {
        "money"
    }
}

fn megawatts(value: &str) -> String {
    format!("{} MW", grouped(value))
}

/// The firm (`framework` false) or framework limit, in the limits' unit.
fn limit_of(limits: &Value, framework: bool) -> String {
    if in_capacity(limits) {
        let key = if framework {
            "min_framework_capacity_mw"
        } else {
            "min_firm_capacity_mw"
        };
        opt_str(limits, key).map_or_else(|| "never".to_owned(), megawatts)
    } else {
        let key = if framework {
            "min_framework_value"
        } else {
            "min_firm_value"
        };
        money(limits, key)
    }
}

/// The enabled companies (every company ever enabled with `all`) as a table.
pub fn render_list(companies: &[Value], all: bool, now: DateTime<Utc>) -> String {
    let rows: Vec<&Value> = companies
        .iter()
        .filter(|c| all || c["enabled"].as_bool() == Some(true))
        .collect();
    if rows.is_empty() {
        return "no company is enabled for simulated order trading; enable one with: nexus orders enable <TICKER>\n".to_owned();
    }
    let mut table: Vec<[String; 8]> = vec![[
        "COMPANY".to_owned(),
        "STATE".to_owned(),
        "UNIT".to_owned(),
        "FIRM FROM".to_owned(),
        "FRAMEWORK FROM".to_owned(),
        "HOLD".to_owned(),
        "AGE".to_owned(),
        "SET BY".to_owned(),
    ]];
    for company in rows {
        let active = &company["active"];
        let limits = &active["limits"];
        let has = active.is_object();
        table.push([
            format!(
                "{}:{}",
                str_of(company, "ticker"),
                str_of(company, "exchange_mic")
            ),
            str_of(company, "state"),
            if has {
                unit_words(limits).to_owned()
            } else {
                "-".to_owned()
            },
            if has {
                limit_of(limits, false)
            } else {
                "-".to_owned()
            },
            if has {
                limit_of(limits, true)
            } else {
                "-".to_owned()
            },
            if has {
                format!("{}m", str_of(limits, "hold_minutes"))
            } else {
                "-".to_owned()
            },
            if has {
                age(&str_of(active, "created_at"), now)
            } else {
                "-".to_owned()
            },
            if has { set_by(active) } else { "-".to_owned() },
        ]);
    }
    let widths: Vec<usize> = (0..8)
        .map(|i| {
            table
                .iter()
                .map(|r| r[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in table {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

/// `nexus orders list`.
pub async fn list(api: &impl Api, all: bool, json: bool, out: &mut dyn Write) -> Result<Outcome> {
    let companies = api.companies().await?;
    if json {
        let shown: Vec<&Value> = companies
            .iter()
            .filter(|c| all || c["enabled"].as_bool() == Some(true))
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&shown)?)?;
    } else {
        write!(out, "{}", render_list(&companies, all, Utc::now()))?;
    }
    Ok(Outcome::Ok)
}

/// Everything `show` reads.
#[derive(Debug, Clone, Default)]
pub struct Shown {
    /// The company view.
    pub company: Value,
    /// Its newest runs (`None`: runs are off).
    pub runs: Option<Vec<Value>>,
    /// Its newest decisions.
    pub decisions: Vec<Value>,
    /// The end of the Claude pause.
    pub paused_until: Option<String>,
}

fn failed_checks(check: &Value) -> Vec<String> {
    check["checks"]
        .as_array()
        .map(|checks| {
            checks
                .iter()
                .filter(|c| c["passed"] == Value::Bool(false))
                .map(|c| {
                    format!(
                        "{} (found {}, required {})",
                        str_of(c, "name"),
                        str_of(c, "found"),
                        str_of(c, "required")
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// In plain words, whether and why the company is (not) trading.
pub fn why(shown: &Shown, mic: &str) -> String {
    let company = &shown.company;
    let check = &company["latest_check"];
    let latest_run = shown.runs.as_ref().and_then(|runs| runs.first());
    let waiting = latest_run.filter(|r| matches!(opt_str(r, "status"), Some("queued" | "running")));
    let paused = shown
        .paused_until
        .as_deref()
        .map(|until| format!("; Claude is paused until {}", local_time(mic, until)))
        .unwrap_or_default();
    match opt_str(company, "state").unwrap_or("") {
        "active" => format!(
            "Trading (simulated) on the agent's limits, version {}.",
            str_of(&company["active"], "version")
        ),
        "override" => format!(
            "Trading (simulated) on the owner's limits, version {}.",
            str_of(&company["active"], "version")
        ),
        "disabled" => format!(
            "Not trading: disabled{}.",
            opt_str(company, "disabled_reason")
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        ),
        "insufficient_history" => {
            let needed = check["checks"]
                .as_array()
                .and_then(|c| c.iter().find(|c| opt_str(c, "name") == Some("past_orders")))
                .map(|c| str_of(c, "required"))
                .unwrap_or_else(|| "more".to_owned());
            format!(
                "Not trading: too few past orders ({} with a readable value; needed {needed}).",
                str_of(check, "orders_with_value")
            )
        }
        "rejected" => {
            let failed = failed_checks(check);
            format!(
                "Not trading: the newest limits failed their checks: {}.",
                if failed.is_empty() {
                    "see below".to_owned()
                } else {
                    failed.join("; ")
                }
            )
        }
        "declined" => format!(
            "Not trading: the agent proposed no limits: {}.",
            opt_str(company, "declined_reason").unwrap_or("no reason given")
        ),
        _ => match (waiting, shown.runs.is_some()) {
            (Some(run), _) => format!(
                "Not trading yet: waiting for setup run {} ({}){paused}.",
                str_of(run, "id"),
                str_of(run, "status")
            ),
            (None, true) if !paused.is_empty() => {
                format!("Not trading yet: no limits{paused}.")
            }
            (None, true) => match latest_run {
                Some(run) => format!(
                    "Not trading: no limits; the last setup run {} ended {}{}. Queue another with: nexus orders refresh {}",
                    str_of(run, "id"),
                    str_of(run, "status"),
                    opt_str(run, "detail")
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default(),
                    str_of(company, "ticker")
                ),
                None => format!(
                    "Not trading: no limits and no setup run. Queue one with: nexus orders refresh {}",
                    str_of(company, "ticker")
                ),
            },
            (None, false) => "Not trading: no limits, and setup runs are off in the analyst (PREP_IMAGE is not set).".to_owned(),
        },
    }
}

fn pct(value: &Value) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return "-".to_owned(),
    };
    let Ok(number) = text.parse::<f64>() else {
        return text;
    };
    format!("{number:+.1} %")
}

fn render_limits(version: &Value, mic: &str, out: &mut String) {
    let limits = &version["limits"];
    let framework = match limit_of(limits, true).as_str() {
        "never" => "never".to_owned(),
        limit => format!("from {limit}"),
    };
    let unit = if in_capacity(limits) {
        "capacity (MW): an order is compared by the capacity it states, never by its value"
    } else {
        "money: an order is compared by its value"
    };
    out.push_str(&format!(
        "  unit {unit}\n  firm orders from {}\n  framework agreements {framework}\n  hold {} trading minutes (closed at the session close at the latest)\n",
        limit_of(limits, false),
        str_of(limits, "hold_minutes")
    ));
    if let Some(rates) = limits["fx_rates"].as_array().filter(|r| !r.is_empty()) {
        for rate in rates {
            out.push_str(&format!(
                "  fixed rate {} → {}: {} (as of {}, {})\n",
                str_of(rate, "from"),
                str_of(limits, "currency"),
                str_of(rate, "rate"),
                str_of(rate, "as_of"),
                str_of(rate, "source")
            ));
        }
    }
    out.push_str(&format!(
        "  set by {} on {}\n",
        set_by(version),
        local_time(mic, &str_of(version, "created_at"))
    ));
    if let Some(why) = opt_str(version, "rationale") {
        out.push_str(&format!("  why: {why}\n"));
    }
    if let Some(sources) = version["sources"].as_array().filter(|s| !s.is_empty()) {
        out.push_str("  sources:\n");
        for source in sources {
            out.push_str(&format!(
                "    - {}\n",
                source.as_str().unwrap_or(&source.to_string())
            ));
        }
    }
}

fn render_check(check: &Value, capacity: bool, out: &mut String) {
    out.push_str(&format!(
        "  outcome {}; {} past orders with a {}, {} bought, mean move {}, median {}, worst {}\n",
        str_of(check, "outcome"),
        str_of(check, "orders_with_value"),
        if capacity { "capacity" } else { "value" },
        str_of(check, "orders_bought"),
        pct(&check["mean_move_pct"]),
        pct(&check["median_move_pct"]),
        pct(&check["worst_move_pct"])
    ));
    if let Some(checks) = check["checks"].as_array() {
        for c in checks {
            let mark = if c["passed"] == Value::Bool(true) {
                "✓"
            } else {
                "✗"
            };
            out.push_str(&format!(
                "  {mark} {}: found {}, required {}\n",
                str_of(c, "name"),
                str_of(c, "found"),
                str_of(c, "required")
            ));
        }
    }
}

fn row_size(row: &Value, capacity: bool) -> String {
    match (capacity, opt_str(&row["capacity"], "mw")) {
        (true, Some(mw)) => megawatts(mw),
        (true, None) => "no capacity".to_owned(),
        (false, _) => amount(&row["value"]),
    }
}

fn amount(value: &Value) -> String {
    if !value.is_object() {
        return "no value".to_owned();
    }
    format!(
        "{} {}",
        grouped(&str_of(value, "amount")),
        str_of(value, "currency")
    )
}

/// `show`'s text.
pub fn render_show(shown: &Shown) -> String {
    let company = &shown.company;
    let mic = str_of(company, "exchange_mic");
    let mut out = format!(
        "{}:{}  simulated order trading  state: {}\n{}\n",
        str_of(company, "ticker"),
        mic,
        str_of(company, "state"),
        why(shown, &mic)
    );
    let active = &company["active"];
    if active.is_object() {
        out.push_str(&format!(
            "\nACTIVE LIMITS (version {})\n",
            str_of(active, "version")
        ));
        render_limits(active, &mic, &mut out);
    }
    let latest = &company["latest"];
    let newer = latest.is_object() && latest["id"] != active["id"];
    if newer {
        out.push_str(&format!(
            "\nNEWEST VERSION {} ({})\n",
            str_of(latest, "version"),
            str_of(latest, "status")
        ));
        render_limits(latest, &mic, &mut out);
    }
    let check = &company["latest_check"];
    if check.is_object() {
        out.push_str(&format!(
            "\nCHECKS of version {} (in-sample: the limits were chosen on this same history, so these numbers describe it and are no forecast)\n",
            str_of(latest, "version")
        ));
        render_check(check, in_capacity(&latest["limits"]), &mut out);
    }
    let capacity =
        in_capacity(&active["limits"]) || (!active.is_object() && in_capacity(&latest["limits"]));
    let history = &company["history"];
    if let Some(rows) = history["rows"].as_array() {
        out.push_str(&format!(
            "\nPAST ORDERS ({} as of {}, newest first; move = the reaction day's close-to-close move)\n",
            rows.len(),
            local_time(&mic, &str_of(history, "as_of"))
        ));
        if rows.is_empty() {
            out.push_str("  (none)\n");
        }
        for row in rows.iter().take(20) {
            out.push_str(&format!(
                "  {}  {:<9} {:>18}  {:>8}  {}{}\n",
                local_time(&mic, &str_of(row, "published_at"))
                    .split(' ')
                    .next()
                    .unwrap_or(""),
                str_of(row, "kind"),
                row_size(row, capacity),
                pct(&row["move_pct"]),
                str_of(row, "title"),
                opt_str(row, "excluded")
                    .map(|e| format!("  [left out: {e}]"))
                    .unwrap_or_default()
            ));
        }
        if rows.len() > 20 {
            out.push_str(&format!(
                "  … {} more (--json shows all)\n",
                rows.len() - 20
            ));
        }
    }
    match &shown.runs {
        Some(runs) => match runs.first() {
            Some(run) => out.push_str(&format!(
                "\nLATEST SETUP RUN\n  run {}  {}  {}  started {}{}\n",
                str_of(run, "id"),
                str_of(run, "trigger"),
                str_of(run, "status"),
                local_time(&mic, &str_of(run, "started_at")),
                opt_str(run, "detail")
                    .map(|d| format!("\n  {d}"))
                    .unwrap_or_default()
            )),
            None => out.push_str("\nLATEST SETUP RUN\n  none yet\n"),
        },
        None => out.push_str("\nLATEST SETUP RUN\n  setup runs are off in the analyst\n"),
    }
    out.push_str("\nLATEST DECISIONS (simulated)\n");
    if shown.decisions.is_empty() {
        out.push_str("  none yet\n");
    }
    for d in &shown.decisions {
        let value = if opt_str(d, "limit_unit") == Some("capacity_mw") {
            opt_str(d, "capacity_mw").map_or_else(|| "no capacity".to_owned(), megawatts)
        } else if d["value_amount"].is_null() {
            "no value".to_owned()
        } else {
            format!(
                "{} {}",
                grouped(&str_of(d, "value_amount")),
                str_of(d, "value_currency")
            )
        };
        out.push_str(&format!(
            "  {}  {:<16} {:>18}  {}{}\n",
            local_time(&mic, &str_of(d, "published_at")),
            str_of(d, "decision"),
            value,
            str_of(d, "title"),
            opt_str(d, "reason")
                .map(|r| format!("  ({r})"))
                .unwrap_or_default()
        ));
    }
    out
}

/// `nexus orders show`.
pub async fn show(
    api: &impl Api,
    ticker: &str,
    mic: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let Some(company) = api.company(ticker, mic).await? else {
        bail!("{ticker}:{mic} was never enabled for simulated order trading; enable it with: nexus orders enable {ticker}");
    };
    let shown = Shown {
        company,
        runs: api.runs(ticker, mic).await?,
        decisions: api.decisions(ticker, mic).await?,
        paused_until: api.paused_until().await?,
    };
    if json {
        let doc = json!({
            "company": shown.company,
            "why": why(&shown, mic),
            "runs": shown.runs,
            "decisions": shown.decisions,
            "paused_until": shown.paused_until,
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
    } else {
        write!(out, "{}", render_show(&shown))?;
    }
    Ok(Outcome::Ok)
}

/// The statuses after which an order-limit run no longer changes.
pub fn is_terminal(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "no_limits" | "rejected" | "failed" | "timed_out" | "cancelled"
    )
}

fn render_run(run: &Value) -> String {
    let mut line = format!(
        "setup run {} of {}:{}  {}  status: {}",
        str_of(run, "id"),
        str_of(run, "ticker"),
        str_of(run, "exchange_mic"),
        str_of(run, "trigger"),
        str_of(run, "status")
    );
    if let Some(detail) = opt_str(run, "detail") {
        line.push_str(&format!("\n  {detail}"));
    }
    line
}

/// `nexus orders refresh`: queues a run and follows it until it ends, unless
/// `follow` is false or `stop` completes (the run goes on).
#[allow(clippy::too_many_arguments)]
pub async fn refresh(
    api: &impl Api,
    ticker: &str,
    mic: &str,
    follow: bool,
    interval: Duration,
    json: bool,
    progress: &mut dyn Write,
    out: &mut dyn Write,
    stop: impl Future<Output = ()>,
) -> Result<Outcome> {
    let mut queued = api.refresh(ticker, mic).await?;
    if queued == Queued::Active(None) {
        queued = api.refresh(ticker, mic).await?;
    }
    let id = match queued {
        Queued::New(id) => {
            writeln!(progress, "queued setup run {id} for {ticker}:{mic}")?;
            id
        }
        Queued::Active(Some(id)) => {
            writeln!(
                progress,
                "setup run {id} of {ticker}:{mic} is already queued or running; following it"
            )?;
            id
        }
        Queued::Active(None) => bail!("a setup run of {ticker}:{mic} is already queued or running"),
    };
    let mut stop = std::pin::pin!(stop);
    let mut last = String::new();
    loop {
        let run = api
            .run(id)
            .await?
            .ok_or_else(|| anyhow!("setup run {id} is gone"))?;
        let status = str_of(&run, "status");
        let done = is_terminal(&status);
        if done || !follow {
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&run)?)?;
            } else {
                writeln!(out, "{}", render_run(&run))?;
                if done {
                    writeln!(
                        out,
                        "see the limits with: nexus orders show {ticker} --mic {mic}"
                    )?;
                }
            }
            return Ok(match status.as_str() {
                "rejected" | "failed" | "timed_out" | "cancelled" => Outcome::Failed,
                _ => Outcome::Ok,
            });
        }
        if status != last {
            writeln!(progress, "{}", render_run(&run))?;
            last = status;
        }
        tokio::select! {
            () = &mut stop => {
                writeln!(progress, "stopped following; setup run {id} goes on. See it with: nexus orders show {ticker} --mic {mic}")?;
                return Ok(Outcome::Interrupted);
            }
            () = tokio::time::sleep(interval) => {}
        }
    }
}

/// What the owner typed for `set`.
#[derive(Debug, Clone, Default)]
pub struct SetArgs {
    /// `--min-value`.
    pub min_value: Option<String>,
    /// `--min-framework-value`.
    pub min_framework_value: Option<String>,
    /// `--currency`.
    pub currency: Option<String>,
    /// `--min-capacity`.
    pub min_capacity: Option<String>,
    /// `--min-framework-capacity`.
    pub min_framework_capacity: Option<String>,
    /// `--hold`.
    pub hold: Option<String>,
    /// `--reason`.
    pub reason: Option<String>,
}

/// The limits `set` sends, and the lines that show them back in full:
/// money with `--min-value` and `--currency`, capacity with
/// `--min-capacity`; never both.
pub fn limits_from(args: &SetArgs) -> Result<(Value, Vec<String>)> {
    let hold = match &args.hold {
        Some(hold) => parse_hold(hold)?,
        None => DEFAULT_HOLD_MINUTES,
    };
    if let Some(min_capacity) = &args.min_capacity {
        if args.currency.is_some() || args.min_value.is_some() || args.min_framework_value.is_some()
        {
            bail!("--min-capacity sets limits in MW: it cannot be combined with --currency, --min-value or --min-framework-value");
        }
        let firm = parse_capacity(min_capacity)?;
        let framework = args
            .min_framework_capacity
            .as_deref()
            .map(parse_capacity)
            .transpose()?;
        let lines = vec![
            "unit capacity (MW): orders are compared by the capacity they state".to_owned(),
            format!("firm orders from {}", megawatts(&firm)),
            match &framework {
                Some(f) => format!("framework agreements from {}", megawatts(f)),
                None => "framework agreements never".to_owned(),
            },
            format!("hold {hold} trading minutes"),
        ];
        let limits = json!({
            "unit": "capacity_mw",
            "min_firm_capacity_mw": firm,
            "min_framework_capacity_mw": framework,
            "hold_minutes": hold,
        });
        return Ok((limits, lines));
    }
    if args.min_framework_capacity.is_some() {
        bail!("--min-framework-capacity needs --min-capacity");
    }
    let (Some(min_value), Some(currency)) = (&args.min_value, &args.currency) else {
        bail!(
            "give --min-value with --currency (limits in money), or --min-capacity (limits in MW)"
        );
    };
    let currency = currency.trim().to_uppercase();
    if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_uppercase()) {
        bail!("'{currency}' is not an ISO currency code like SEK");
    }
    let firm = parse_amount(min_value)?;
    let framework = args
        .min_framework_value
        .as_deref()
        .map(parse_amount)
        .transpose()?;
    let mut lines = vec![
        format!("firm orders from {} {currency}", grouped(&firm.value)),
        match &framework {
            Some(f) => format!("framework agreements from {} {currency}", grouped(&f.value)),
            None => "framework agreements never".to_owned(),
        },
        format!("hold {hold} trading minutes"),
    ];
    for amount in std::iter::once(&firm).chain(framework.as_ref()) {
        if let Some(warning) = small_amount_warning(amount, &currency) {
            lines.push(warning);
        }
    }
    let limits = json!({
        "currency": currency,
        "min_firm_value": firm.value,
        "min_framework_value": framework.map(|f| f.value),
        "hold_minutes": hold,
        "fx_rates": [],
    });
    Ok((limits, lines))
}

fn render_preview(report: &Value) -> String {
    let mut out = format!(
        "in-sample, on the same history the limits are judged on (no forecast): they would have bought {} of {} past orders with a readable {}",
        str_of(report, "orders_bought"),
        str_of(report, "orders_with_value"),
        if opt_str(report, "unit") == Some("capacity_mw") {
            "capacity"
        } else {
            "value"
        }
    );
    if !report["mean_move"].is_null() {
        out.push_str(&format!(
            "; mean move {}, median {}, worst {}",
            pct(&report["mean_move"]),
            pct(&report["median_move"]),
            pct(&report["worst_move"])
        ));
    }
    out
}

/// `nexus orders set`.
pub async fn set(
    api: &impl Api,
    ticker: &str,
    mic: &str,
    args: &SetArgs,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let (limits, lines) = limits_from(args)?;
    if !json {
        writeln!(out, "owner's limits for {ticker}:{mic}:")?;
        for line in &lines {
            writeln!(out, "  {line}")?;
        }
    }
    let preview = api
        .check(ticker, mic, &limits)
        .await
        .context("cannot check the limits")?;
    if !json {
        writeln!(out, "  {}", render_preview(&preview))?;
    }
    let mut body = limits.clone();
    body["rationale"] = json!(args
        .reason
        .clone()
        .unwrap_or_else(|| "set by the owner with nexus orders set".to_owned()));
    body["sources"] = json!([]);
    let stored = api.set_override(ticker, mic, &body).await?;
    if json {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(
                &json!({"limits": limits, "preview": preview, "stored": stored})
            )?
        )?;
    } else {
        writeln!(
            out,
            "✓ {ticker}:{mic} — the owner's limits are active (version {}); they win over the agent's until: nexus orders unset {ticker}",
            str_of(&stored["version"], "version")
        )?;
    }
    Ok(Outcome::Ok)
}

/// `nexus orders unset`.
pub async fn unset(
    api: &impl Api,
    ticker: &str,
    mic: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let answer = api.remove_override(ticker, mic).await?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&answer)?)?;
        return Ok(Outcome::Ok);
    }
    let restored = &answer["restored"];
    if restored.is_object() {
        writeln!(
            out,
            "✓ {ticker}:{mic} — the owner's limits are removed; the agent's version {} is active again (firm orders from {})",
            str_of(restored, "version"),
            limit_of(&restored["limits"], false)
        )?;
    } else {
        writeln!(
            out,
            "✓ {ticker}:{mic} — the owner's limits are removed; no agent limits passed their checks, so nothing is traded until a setup run succeeds (nexus orders refresh {ticker})"
        )?;
    }
    Ok(Outcome::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn amounts_are_exact_decimals_with_their_scale() {
        let parsed = |s: &str| parse_amount(s).unwrap().value;
        assert_eq!(parsed("50m"), "50000000");
        assert_eq!(parsed("50000000"), "50000000");
        assert_eq!(parsed("1.2bn"), "1200000000");
        assert_eq!(parsed("1.2BN"), "1200000000");
        assert_eq!(parsed("0.75m"), "750000");
        assert_eq!(parsed("500k"), "500000");
        assert_eq!(parsed("50 000 000"), "50000000");
        assert_eq!(parsed("1.23456789123bn"), "1234567891.23");
        assert_eq!(parsed("12.50"), "12.5");
        for bad in ["", "m", "fifty", "1,2m", "-5m", "0", "0m", "1.2.3m"] {
            assert!(parse_amount(bad).is_err(), "{bad}");
        }
        assert!(parse_amount("50m").unwrap().scaled);
        assert!(!parse_amount("50").unwrap().scaled);
    }

    #[test]
    fn amounts_are_shown_in_full_and_a_bare_50_warns() {
        assert_eq!(grouped("50000000"), "50 000 000");
        assert_eq!(grouped("1200000000.50"), "1 200 000 000.5");
        assert_eq!(grouped("950"), "950");
        let warning = small_amount_warning(&parse_amount("50").unwrap(), "SEK").unwrap();
        assert!(warning.contains("50 SEK, not 50 million SEK"), "{warning}");
        assert!(small_amount_warning(&parse_amount("50m").unwrap(), "SEK").is_none());
        assert!(small_amount_warning(&parse_amount("50000000").unwrap(), "SEK").is_none());
    }

    #[test]
    fn holds_are_minutes() {
        assert_eq!(parse_hold("90m").unwrap(), 90);
        assert_eq!(parse_hold("90").unwrap(), 90);
        assert_eq!(parse_hold("2h").unwrap(), 120);
        assert_eq!(parse_hold("1h30m").unwrap(), 90);
        for bad in ["", "0", "h", "two hours", "90s"] {
            assert!(parse_hold(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_shows_the_limits_back_before_sending() {
        let (limits, lines) = limits_from(&SetArgs {
            min_value: Some("50".into()),
            min_framework_value: Some("1.2bn".into()),
            currency: Some("sek".into()),
            hold: Some("90m".into()),
            ..SetArgs::default()
        })
        .unwrap();
        assert_eq!(
            limits,
            json!({"currency": "SEK", "min_firm_value": "50", "min_framework_value": "1200000000",
                   "hold_minutes": 90, "fx_rates": []})
        );
        assert_eq!(lines[0], "firm orders from 50 SEK");
        assert_eq!(lines[1], "framework agreements from 1 200 000 000 SEK");
        assert_eq!(lines[2], "hold 90 trading minutes");
        assert!(lines[3].starts_with("warning: 50 means 50 SEK"));
        assert!(limits_from(&SetArgs {
            min_value: Some("5m".into()),
            currency: Some("kronor".into()),
            ..SetArgs::default()
        })
        .is_err());
    }

    #[test]
    fn capacities_are_megawatts() {
        assert_eq!(parse_capacity("300MW").unwrap(), "300");
        assert_eq!(parse_capacity("300 mw").unwrap(), "300");
        assert_eq!(parse_capacity("1.2GW").unwrap(), "1200");
        assert_eq!(parse_capacity("1.25 GW").unwrap(), "1250");
        assert_eq!(parse_capacity("250").unwrap(), "250");
        assert_eq!(parse_capacity("4.5MW").unwrap(), "4.5");
        for bad in [
            "", "MW", "0MW", "-5MW", "300 MWh", "1,2GW", "300kW", "1.2.3MW",
        ] {
            assert!(parse_capacity(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_takes_capacity_limits_and_refuses_a_currency_with_them() {
        let (limits, lines) = limits_from(&SetArgs {
            min_capacity: Some("300MW".into()),
            min_framework_capacity: Some("1GW".into()),
            hold: Some("2h".into()),
            ..SetArgs::default()
        })
        .unwrap();
        assert_eq!(
            limits,
            json!({"unit": "capacity_mw", "min_firm_capacity_mw": "300",
                   "min_framework_capacity_mw": "1000", "hold_minutes": 120})
        );
        assert_eq!(lines[1], "firm orders from 300 MW");
        assert_eq!(lines[2], "framework agreements from 1 000 MW");
        for mixed in [
            SetArgs {
                min_capacity: Some("300MW".into()),
                currency: Some("DKK".into()),
                ..SetArgs::default()
            },
            SetArgs {
                min_capacity: Some("300MW".into()),
                min_value: Some("50m".into()),
                ..SetArgs::default()
            },
            SetArgs {
                min_value: Some("50m".into()),
                currency: Some("DKK".into()),
                min_framework_capacity: Some("1GW".into()),
                ..SetArgs::default()
            },
            SetArgs::default(),
        ] {
            assert!(limits_from(&mixed).is_err(), "{mixed:?}");
        }
    }

    #[test]
    fn show_and_list_print_the_unit_and_megawatts() {
        let now = Utc::now();
        let company = json!({
            "ticker": "VWS", "exchange_mic": "XCSE", "enabled": true, "state": "active",
            "active": {"id": 3, "version": 3, "origin": "override", "created_at": now.to_rfc3339(),
                       "limits": {"unit": "capacity_mw", "min_firm_capacity_mw": "250",
                                  "min_framework_capacity_mw": null, "hold_minutes": 120}},
            "latest": {"id": 3, "version": 3, "status": "active",
                       "limits": {"unit": "capacity_mw", "min_firm_capacity_mw": "250",
                                  "hold_minutes": 120}},
            "history": {"as_of": now.to_rfc3339(), "rows": [
                {"published_at": now.to_rfc3339(), "kind": "firm", "title": "Vestas wins 293 MW order",
                 "value": null, "capacity": {"mw": "293"}, "move_pct": "2", "excluded": null}
            ]}
        });
        let list = render_list(std::slice::from_ref(&company), false, now);
        let row = list.lines().nth(1).unwrap();
        assert!(
            row.contains("capacity (MW)") && row.contains("250 MW"),
            "{list}"
        );
        let mut shown = shown(company);
        shown.decisions = vec![json!({
            "published_at": now.to_rfc3339(), "decision": "buy", "limit_unit": "capacity_mw",
            "capacity_mw": "293.0000", "value_amount": null, "title": "Vestas wins 293 MW order",
            "reason": "at_or_above_limit"})];
        let text = render_show(&shown);
        assert!(text.contains("unit capacity (MW)"), "{text}");
        assert!(text.contains("firm orders from 250 MW"), "{text}");
        assert!(text.contains("293 MW"), "{text}");
        assert!(!text.contains("no value"), "{text}");
    }

    #[derive(Default)]
    struct Fake {
        listings: Vec<(String, String)>,
        fail_enable: Vec<String>,
        company: Option<Value>,
        companies: Vec<Value>,
        runs: Option<Vec<Value>>,
        followed: RefCell<VecDeque<Value>>,
        queued: Option<Queued>,
        first_queued: RefCell<Option<Queued>>,
        refreshes: RefCell<usize>,
        decisions: Vec<Value>,
        paused: Option<String>,
        sent: RefCell<Vec<Value>>,
    }

    impl Api for Fake {
        async fn listings(&self, ticker: &str) -> Result<Vec<(String, String)>> {
            Ok(self
                .listings
                .iter()
                .filter(|(t, _)| t.eq_ignore_ascii_case(ticker))
                .cloned()
                .collect())
        }
        async fn set_enabled(&self, ticker: &str, _: &str, _: bool) -> Result<bool> {
            if self.fail_enable.iter().any(|t| t == ticker) {
                bail!("{ticker}:XSTO is not a registered company")
            }
            Ok(true)
        }
        async fn companies(&self) -> Result<Vec<Value>> {
            Ok(self.companies.clone())
        }
        async fn company(&self, _: &str, _: &str) -> Result<Option<Value>> {
            Ok(self.company.clone())
        }
        async fn runs(&self, _: &str, _: &str) -> Result<Option<Vec<Value>>> {
            Ok(self.runs.clone())
        }
        async fn run(&self, _: i64) -> Result<Option<Value>> {
            let mut runs = self.followed.borrow_mut();
            Ok(if runs.len() > 1 {
                runs.pop_front()
            } else {
                runs.front().cloned()
            })
        }
        async fn refresh(&self, _: &str, _: &str) -> Result<Queued> {
            *self.refreshes.borrow_mut() += 1;
            if let Some(first) = self.first_queued.borrow_mut().take() {
                return Ok(first);
            }
            Ok(self.queued.clone().expect("queued"))
        }
        async fn decisions(&self, _: &str, _: &str) -> Result<Vec<Value>> {
            Ok(self.decisions.clone())
        }
        async fn check(&self, _: &str, _: &str, limits: &Value) -> Result<Value> {
            self.sent.borrow_mut().push(limits.clone());
            Ok(
                json!({"in_sample": true, "orders_with_value": 6, "orders_bought": 5,
                      "mean_move": "2.6", "median_move": "3", "worst_move": "-2"}),
            )
        }
        async fn set_override(&self, _: &str, _: &str, body: &Value) -> Result<Value> {
            self.sent.borrow_mut().push(body.clone());
            Ok(json!({"version": {"version": 4, "status": "active"}}))
        }
        async fn remove_override(&self, _: &str, _: &str) -> Result<Value> {
            Ok(json!({"restored": null}))
        }
        async fn paused_until(&self) -> Result<Option<String>> {
            Ok(self.paused.clone())
        }
    }

    fn listing(t: &str, m: &str) -> (String, String) {
        (t.to_owned(), m.to_owned())
    }

    #[tokio::test]
    async fn a_ticker_on_two_exchanges_asks_for_the_mic_and_names_both() {
        let api = Fake {
            listings: vec![
                listing("AAA", "XCSE"),
                listing("AAA", "XSTO"),
                listing("BBB", "XSTO"),
            ],
            ..Fake::default()
        };
        let error = resolve(&api, "aaa", None).await.unwrap_err().to_string();
        assert_eq!(error, "aaa is listed on XCSE and XSTO; pass --mic");
        assert_eq!(
            resolve(&api, "aaa", Some("xsto")).await.unwrap(),
            listing("AAA", "XSTO")
        );
        assert_eq!(
            resolve(&api, "BBB", None).await.unwrap(),
            listing("BBB", "XSTO")
        );
        assert_eq!(
            resolve(&api, "ZZZ", None).await.unwrap_err().to_string(),
            "ZZZ is not a registered company"
        );
        assert_eq!(
            resolve(&api, "BBB", Some("XCSE"))
                .await
                .unwrap_err()
                .to_string(),
            "BBB is not registered on XCSE"
        );
    }

    #[tokio::test]
    async fn enable_tries_every_ticker_one_line_each_and_fails_if_one_failed() {
        let api = Fake {
            listings: vec![
                listing("AAA", "XSTO"),
                listing("BBB", "XSTO"),
                listing("CCC", "XSTO"),
            ],
            fail_enable: vec!["BBB".into()],
            ..Fake::default()
        };
        let tickers: Vec<String> = ["AAA", "BBB", "ZZZ", "CCC"].map(String::from).to_vec();
        let mut out = Vec::new();
        let outcome = set_enabled(&api, &tickers, None, true, false, &mut out)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Failed);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].starts_with("✓ AAA:XSTO — enabled for simulated order trading"));
        assert_eq!(lines[1], "✗ BBB — BBB:XSTO is not a registered company");
        assert_eq!(lines[2], "✗ ZZZ — ZZZ is not a registered company");
        assert!(lines[3].starts_with("✓ CCC:XSTO"));

        let mut out = Vec::new();
        let ok = set_enabled(&api, &["AAA".into()], None, false, false, &mut out)
            .await
            .unwrap();
        assert_eq!(ok, Outcome::Ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "✓ AAA:XSTO — disabled: no new simulated trades, open ones finish\n"
        );
    }

    fn company(state: &str) -> Value {
        json!({
            "ticker": "AAA", "exchange_mic": "XSTO", "enabled": state != "disabled", "state": state,
            "active": null, "latest": null, "latest_check": null, "disabled_reason": null,
            "declined_reason": null,
            "history": {"as_of": "2026-12-16T10:00:00Z", "rows": [], "exclusions": {}, "not_orders": 0}
        })
    }

    fn version(origin: &str) -> Value {
        json!({"id": 7, "version": 3, "origin": origin, "status": "active",
               "limits": {"currency": "SEK", "min_firm_value": "50000000", "min_framework_value": null,
                          "hold_minutes": 120, "fx_rates": [{"from": "EUR", "rate": "11.42", "as_of": "2026-12-01", "source": "ECB"}]},
               "rationale": "10 % of revenue", "sources": ["https://example.com/ar"],
               "proposed_by": "order-limits run 12", "created_at": "2026-12-10T10:00:00Z"})
    }

    fn shown(company: Value) -> Shown {
        Shown {
            company,
            runs: Some(Vec::new()),
            ..Shown::default()
        }
    }

    #[test]
    fn show_says_in_plain_words_why_a_company_is_not_trading() {
        let mut few = company("insufficient_history");
        few["latest_check"] = json!({"orders_with_value": 2, "checks": [
            {"name": "past_orders", "passed": false, "found": "2", "required": "at least 5"}]});
        assert_eq!(
            why(&shown(few), "XSTO"),
            "Not trading: too few past orders (2 with a readable value; needed at least 5)."
        );

        let mut failed = company("rejected");
        failed["latest_check"] = json!({"checks": [
            {"name": "past_orders", "passed": true, "found": "6", "required": "at least 5"},
            {"name": "mean_move", "passed": false, "found": "-0.4", "required": "above 0"}]});
        assert_eq!(
            why(&shown(failed), "XSTO"),
            "Not trading: the newest limits failed their checks: mean_move (found -0.4, required above 0)."
        );

        let mut declined = company("declined");
        declined["declined_reason"] = json!("orders of every size moved both ways");
        assert_eq!(
            why(&shown(declined), "XSTO"),
            "Not trading: the agent proposed no limits: orders of every size moved both ways."
        );

        let mut waiting = shown(company("no_limits"));
        waiting.runs = Some(vec![
            json!({"id": 12, "status": "queued", "trigger": "enabled"}),
        ]);
        assert_eq!(
            why(&waiting, "XSTO"),
            "Not trading yet: waiting for setup run 12 (queued)."
        );
        waiting.paused_until = Some("2026-12-16T15:00:00Z".into());
        assert_eq!(
            why(&waiting, "XSTO"),
            "Not trading yet: waiting for setup run 12 (queued); Claude is paused until 2026-12-16 16:00:00 Europe/Stockholm."
        );

        let mut ended = shown(company("no_limits"));
        ended.runs = Some(vec![
            json!({"id": 12, "status": "failed", "detail": "the feed was down"}),
        ]);
        assert!(why(&ended, "XSTO").starts_with(
            "Not trading: no limits; the last setup run 12 ended failed (the feed was down)."
        ));

        let mut active = company("active");
        active["active"] = version("agent");
        assert_eq!(
            why(&shown(active), "XSTO"),
            "Trading (simulated) on the agent's limits, version 3."
        );
        let mut off = shown(company("no_limits"));
        off.runs = None;
        assert!(why(&off, "XSTO").contains("setup runs are off"));
    }

    #[test]
    fn show_renders_the_limits_reasons_checks_orders_run_and_decisions() {
        let mut view = company("active");
        view["active"] = version("agent");
        view["latest"] = version("agent");
        view["latest_check"] = json!({"outcome": "passed", "orders_with_value": 6, "orders_bought": 5,
            "mean_move_pct": 2.6, "median_move_pct": 3.0, "worst_move_pct": -2.0,
            "checks": [{"name": "past_orders", "passed": true, "found": "6", "required": "at least 5"}]});
        view["history"]["rows"] = json!([
            {"published_at": "2026-03-09T07:00:00Z", "kind": "firm", "title": "AAA wins an order",
             "value": {"amount": "60000000", "currency": "SEK"}, "move_pct": "6", "excluded": null},
            {"published_at": "2026-03-02T07:00:00Z", "kind": "framework", "title": "AAA signs a framework",
             "value": null, "move_pct": null, "excluded": "report_day"}]);
        let mut s = shown(view);
        s.runs = Some(vec![
            json!({"id": 12, "trigger": "report", "status": "succeeded",
                                  "started_at": "2026-12-10T09:20:00Z", "detail": null}),
        ]);
        s.decisions = vec![
            json!({"published_at": "2026-12-15T08:00:00Z", "decision": "buy",
            "value_amount": "70000000.0000", "value_currency": "SEK", "title": "AAA wins a big order", "reason": null}),
        ];
        let text = render_show(&s);
        for want in [
            "AAA:XSTO  simulated order trading  state: active",
            "ACTIVE LIMITS (version 3)",
            "  firm orders from 50 000 000 SEK",
            "  framework agreements never",
            "  hold 120 trading minutes",
            "  fixed rate EUR → SEK: 11.42 (as of 2026-12-01, ECB)",
            "  set by agent (order-limits run 12) on 2026-12-10 11:00:00 Europe/Stockholm",
            "  why: 10 % of revenue",
            "    - https://example.com/ar",
            "(in-sample: the limits were chosen on this same history",
            "  outcome passed; 6 past orders with a value, 5 bought, mean move +2.6 %, median +3.0 %, worst -2.0 %",
            "  ✓ past_orders: found 6, required at least 5",
            "60 000 000 SEK",
            "+6.0 %  AAA wins an order",
            "[left out: report_day]",
            "  run 12  report  succeeded",
            "LATEST DECISIONS (simulated)",
            "buy",
            "70 000 000 SEK  AAA wins a big order",
        ] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
    }

    #[test]
    fn list_shows_enabled_companies_with_limits_age_and_who_set_them() {
        let mut active = company("override");
        active["active"] = version("override");
        let off = company("disabled");
        let mut waiting = company("no_limits");
        waiting["ticker"] = json!("BBB");
        let now = DateTime::parse_from_rfc3339("2026-12-16T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let text = render_list(&[active, off.clone(), waiting], false, now);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "the disabled one is left out:\n{text}");
        assert!(lines[0].starts_with("COMPANY"));
        assert!(lines[1].contains("AAA:XSTO") && lines[1].contains("override"));
        assert!(lines[1].contains("50 000 000 SEK") && lines[1].contains("120m"));
        assert!(lines[1].contains("6d") && lines[1].ends_with("owner"));
        assert!(lines[2].starts_with("BBB:XSTO") && lines[2].contains("no_limits"));
        assert!(render_list(&[off], false, now).starts_with("no company is enabled"));
    }

    #[tokio::test]
    async fn set_checks_in_sample_then_sends_the_override() {
        let api = Fake::default();
        let args = SetArgs {
            min_value: Some("50m".into()),
            currency: Some("SEK".into()),
            hold: Some("90m".into()),
            reason: Some("my view".into()),
            ..SetArgs::default()
        };
        let mut out = Vec::new();
        set(&api, "AAA", "XSTO", &args, false, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("owner's limits for AAA:XSTO:\n  firm orders from 50 000 000 SEK\n"),
            "{text}"
        );
        assert!(text.contains("in-sample, on the same history the limits are judged on (no forecast): they would have bought 5 of 6 past orders with a readable value; mean move +2.6 %"));
        assert!(text.contains("✓ AAA:XSTO — the owner's limits are active (version 4)"));
        let sent = api.sent.borrow();
        assert_eq!(
            sent[0]["min_firm_value"], "50000000",
            "the check gets the limits"
        );
        assert_eq!(sent[1]["rationale"], "my view");
        assert_eq!(sent[1]["hold_minutes"], 90);
    }

    #[tokio::test]
    async fn unset_says_what_applies_now() {
        let api = Fake::default();
        let mut out = Vec::new();
        unset(&api, "AAA", "XSTO", false, &mut out).await.unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("no agent limits passed their checks, so nothing is traded"));
    }

    fn run(status: &str) -> Value {
        json!({"id": 9, "ticker": "AAA", "exchange_mic": "XSTO", "trigger": "manual", "status": status})
    }

    #[tokio::test]
    async fn refresh_prints_the_run_id_and_follows_it_to_its_end() {
        let api = Fake {
            queued: Some(Queued::New(9)),
            followed: RefCell::new(
                ["queued", "queued", "running", "no_limits"]
                    .iter()
                    .map(|s| run(s))
                    .collect(),
            ),
            ..Fake::default()
        };
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = refresh(
            &api,
            "AAA",
            "XSTO",
            true,
            Duration::from_millis(1),
            false,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Ok);
        let progress = String::from_utf8(progress).unwrap();
        assert!(progress.starts_with("queued setup run 9 for AAA:XSTO\n"));
        assert_eq!(progress.matches("status: queued").count(), 1);
        assert_eq!(progress.matches("status: running").count(), 1);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("status: no_limits"));
    }

    #[tokio::test]
    async fn ctrl_c_stops_following_without_cancelling_and_no_follow_returns_at_once() {
        let api = Fake {
            queued: Some(Queued::Active(Some(9))),
            followed: RefCell::new([run("running")].into_iter().collect()),
            ..Fake::default()
        };
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = refresh(
            &api,
            "AAA",
            "XSTO",
            true,
            Duration::from_secs(3600),
            false,
            &mut progress,
            &mut out,
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Interrupted);
        let progress = String::from_utf8(progress).unwrap();
        assert!(progress.contains("already queued or running; following it"));
        assert!(progress.contains("stopped following; setup run 9 goes on"));

        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = refresh(
            &api,
            "AAA",
            "XSTO",
            false,
            Duration::from_secs(3600),
            true,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Ok);
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap()["status"],
            "running"
        );
    }

    #[tokio::test]
    async fn a_run_that_ended_between_the_two_answers_is_queued_again_once() {
        let api = Fake {
            first_queued: RefCell::new(Some(Queued::Active(None))),
            queued: Some(Queued::New(10)),
            followed: RefCell::new([run("succeeded")].into_iter().collect()),
            ..Fake::default()
        };
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = refresh(
            &api,
            "AAA",
            "XSTO",
            true,
            Duration::from_millis(1),
            false,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Ok);
        assert_eq!(*api.refreshes.borrow(), 2);
        assert!(String::from_utf8(progress)
            .unwrap()
            .starts_with("queued setup run 10"));
    }

    #[tokio::test]
    async fn a_failed_run_fails_the_command() {
        let api = Fake {
            queued: Some(Queued::New(9)),
            followed: RefCell::new([run("rejected")].into_iter().collect()),
            ..Fake::default()
        };
        let (mut progress, mut out) = (Vec::new(), Vec::new());
        let outcome = refresh(
            &api,
            "AAA",
            "XSTO",
            true,
            Duration::from_millis(1),
            false,
            &mut progress,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Failed);
    }

    #[tokio::test]
    async fn the_http_api_maps_the_analysts_answers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/orders/listings/AAA"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"listings": [
                {"ticker": "AAA", "exchange_mic": "XSTO"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders/companies/AAA/XSTO/enable"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"enabled": true, "changed": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders/companies/ZZZ/XSTO/enable"))
            .respond_with(
                ResponseTemplate::new(422)
                    .set_body_json(json!({"error": "ZZZ:XSTO is not a registered company"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders/companies/AAA/XSTO/runs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "already_active", "run_id": 8})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/orders/companies/AAA/XSTO/runs"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": "off"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/orders/companies/AAA/XSTO/decisions"))
            .and(query_param("limit", "10"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"decisions": [{"decision": "buy"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/orders/companies/BBB/XSTO"))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"error": "never enabled"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/orders/companies/AAA/XSTO/check"))
            .and(body_json(json!({"currency": "SEK", "min_firm_value": "1"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"orders_bought": 1})))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/orders/companies/AAA/XSTO/override"))
            .respond_with(ResponseTemplate::new(422).set_body_json(json!({
                "error": "the limits fail the value-range checks",
                "checks": [{"name": "hold_minutes_range", "passed": false, "found": "999", "required": "from 5 to 480"}]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/orders/status"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"paused_until": "2026-12-16T15:00:00Z"})),
            )
            .mount(&server)
            .await;
        let api = HttpApi::new(server.uri());
        assert_eq!(
            api.listings("AAA").await.unwrap(),
            vec![listing("AAA", "XSTO")]
        );
        assert!(api.set_enabled("AAA", "XSTO", true).await.unwrap());
        assert_eq!(
            api.set_enabled("ZZZ", "XSTO", true)
                .await
                .unwrap_err()
                .to_string(),
            "ZZZ:XSTO is not a registered company"
        );
        assert_eq!(
            api.refresh("AAA", "XSTO").await.unwrap(),
            Queued::Active(Some(8))
        );
        assert!(
            api.runs("AAA", "XSTO").await.unwrap().is_none(),
            "503: runs are off"
        );
        assert_eq!(api.decisions("AAA", "XSTO").await.unwrap().len(), 1);
        assert!(api.company("BBB", "XSTO").await.unwrap().is_none());
        assert_eq!(
            api.check(
                "AAA",
                "XSTO",
                &json!({"currency": "SEK", "min_firm_value": "1"})
            )
            .await
            .unwrap()["orders_bought"],
            1
        );
        assert_eq!(
            api.set_override("AAA", "XSTO", &json!({})).await.unwrap_err().to_string(),
            "the limits fail the value-range checks: hold_minutes_range (found 999, required from 5 to 480)"
        );
        assert_eq!(
            api.paused_until().await.unwrap().as_deref(),
            Some("2026-12-16T15:00:00Z")
        );

        let down = HttpApi::new("http://127.0.0.1:1".into());
        let error = down.companies().await.unwrap_err().to_string();
        assert!(
            error.starts_with("the analyst is unreachable") && !error.contains('\n'),
            "{error}"
        );
    }
}
