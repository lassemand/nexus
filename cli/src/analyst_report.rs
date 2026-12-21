//! Rendering of an analyst test run for the terminal.
//!
//! Everything here is pure: it takes the JSON the analyst's admin API returns
//! (`GET /tests/<id>`, `GET /tests`) and returns text, so the layout is tested
//! from fixtures. A field the API does not (yet) return renders as a dash, never
//! as an error.

use chrono::{DateTime, Utc};
use serde_json::Value;

/// The banner every report starts with.
pub const BANNER: &str = "TEST RUN: emulated past report, not live results";

/// The statuses after which a run no longer changes.
pub fn is_terminal(status: &str) -> bool {
    matches!(status, "rejected" | "failed" | "done")
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A timestamp as the exchange's own wall clock, with the zone's name, e.g.
/// `2026-07-17 08:00:00 Europe/Stockholm`. An unknown MIC falls back to UTC.
pub fn local_time(mic: &str, rfc3339: &str) -> String {
    let Ok(utc) = DateTime::parse_from_rfc3339(rfc3339).map(|t| t.with_timezone(&Utc)) else {
        return rfc3339.to_owned();
    };
    match model::exchange::local_datetime(mic, utc) {
        Some((local, zone)) => format!("{local} {zone}"),
        None => format!("{} UTC", utc.naive_utc()),
    }
}

/// Just the time of day in the exchange's zone, for progress lines.
pub fn local_clock(mic: &str, rfc3339: &str) -> String {
    let full = local_time(mic, rfc3339);
    full.split(' ').nth(1).unwrap_or(&full).to_owned()
}

/// `+2.1` / `-0.4`, rounded for display only.
fn signed(value: &str, decimals: usize) -> String {
    match value.parse::<f64>() {
        Ok(number) => format!("{number:+.decimals$}"),
        Err(_) => value.to_owned(),
    }
}

fn surprise_text(surprise: &str, unit: Option<&str>) -> String {
    let suffix = if unit.map(str::trim) == Some("%") {
        "pp"
    } else {
        "%"
    };
    format!("{} {suffix}", signed(surprise, 1))
}

fn with_unit(value: &str, unit: Option<&str>) -> String {
    match unit.filter(|u| !u.is_empty()) {
        Some(unit) => format!("{value} {unit}"),
        None => value.to_owned(),
    }
}

fn effect_text(effect: &str, verdict: &str) -> String {
    match (effect, verdict) {
        ("supports_buy", _) => "supports buy".into(),
        ("supports_no_buy", _) => "supports no buy".into(),
        ("veto", "missing") => "veto (value missing)".into(),
        ("veto", _) => "veto".into(),
        (_, "missing") => "missing, no effect".into(),
        _ => "no effect".into(),
    }
}

/// One row of "what mattered and why".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricRow {
    /// `primary`, `secondary`, `context` or `-` when the kernel did not declare it.
    pub role: String,
    /// The metric's key.
    pub metric: String,
    /// What was expected, with its source and date.
    pub expected: String,
    /// What the kernel found, or `missing`.
    pub found: String,
    /// Found against expected, or `-`.
    pub surprise: String,
    /// What it did to the decision.
    pub effect: String,
    /// The mechanism, in the agent's words.
    pub why: Option<String>,
}

fn role_rank(role: &str) -> u8 {
    match role {
        "primary" => 0,
        "secondary" => 1,
        "context" => 2,
        _ => 3,
    }
}

/// The metric rows of a run: every metric the kernel declared, joined with the
/// decision's metrics and drivers, primary first. A driver the kernel did not
/// declare is still listed, with role `-`.
pub fn metric_rows(run: &Value) -> Vec<MetricRow> {
    let kernel = run.get("kernel").cloned().unwrap_or(Value::Null);
    let decision = run.get("decision").cloned().unwrap_or(Value::Null);
    let declared = array(&kernel, "metrics");
    let drivers = array(&decision, "drivers");
    let found_metrics = array(&decision, "metrics");

    let mut keys: Vec<String> = declared
        .iter()
        .filter_map(|m| text(m, "key").map(str::to_owned))
        .collect();
    for driver in drivers {
        if let Some(key) = text(driver, "key") {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_owned());
            }
        }
    }
    let by_key = |items: &'_ [Value], key: &str| -> Option<Value> {
        items.iter().find(|i| text(i, "key") == Some(key)).cloned()
    };

    let mut rows: Vec<MetricRow> = keys
        .into_iter()
        .map(|key| {
            let declared = by_key(declared, &key).unwrap_or(Value::Null);
            let driver = by_key(drivers, &key).unwrap_or(Value::Null);
            let metric = by_key(found_metrics, &key).unwrap_or(Value::Null);
            let expectation = declared.get("expected").cloned().unwrap_or(Value::Null);
            let unit = text(&expectation, "unit").or_else(|| text(&metric, "unit"));

            let expected_value = text(&driver, "expected")
                .or_else(|| text(&expectation, "value"))
                .map(str::to_owned);
            let expected = match expected_value {
                None => "-".to_owned(),
                Some(value) => {
                    let source = match (
                        text(&expectation, "source"),
                        text(&expectation, "source_date"),
                    ) {
                        (Some(s), Some(d)) => format!(" ({s}, {d})"),
                        (Some(s), None) => format!(" ({s})"),
                        (None, Some(d)) => format!(" ({d})"),
                        (None, None) => String::new(),
                    };
                    format!("{}{source}", with_unit(&value, unit))
                }
            };
            let found = text(&driver, "found")
                .or_else(|| text(&metric, "current"))
                .map_or_else(|| "missing".to_owned(), |v| with_unit(v, unit));
            let surprise_unit = text(&metric, "unit").or(unit);
            let surprise = text(&driver, "surprise")
                .map_or_else(|| "-".to_owned(), |s| surprise_text(s, surprise_unit));
            let effect = if driver.is_null() {
                "not used".to_owned()
            } else {
                effect_text(
                    text(&driver, "effect").unwrap_or("none"),
                    text(&driver, "verdict").unwrap_or(""),
                )
            };
            MetricRow {
                role: text(&declared, "role").unwrap_or("-").to_owned(),
                metric: key,
                expected,
                found,
                surprise,
                effect,
                why: text(&declared, "why").map(str::to_owned),
            }
        })
        .collect();
    rows.sort_by_key(|row| role_rank(&row.role));
    rows
}

fn table(rows: &[MetricRow]) -> String {
    let header = [
        "ROLE",
        "METRIC",
        "EXPECTED (source, date)",
        "FOUND",
        "SURPRISE",
        "EFFECT",
    ];
    let cells: Vec<[&str; 6]> = rows
        .iter()
        .map(|r| {
            [
                r.role.as_str(),
                r.metric.as_str(),
                r.expected.as_str(),
                r.found.as_str(),
                r.surprise.as_str(),
                r.effect.as_str(),
            ]
        })
        .collect();
    let mut widths = header.map(|h| h.chars().count());
    for row in &cells {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |row: &[&str; 6]| {
        let mut out = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == row.len() {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}  ", width = widths[i]));
            }
        }
        out
    };
    let mut out = String::new();
    out.push_str(&line(&header));
    out.push('\n');
    for (row, source) in cells.iter().zip(rows) {
        out.push_str(&line(row));
        out.push('\n');
        if let Some(why) = &source.why {
            out.push_str(&format!("         why: {why}\n"));
        }
    }
    out
}

/// One failed acceptance check as a line.
pub fn failure_line(failure: &Value) -> String {
    let get = |key| text(failure, key);
    let mut line = format!("✗ {}", get("check").unwrap_or("check"));
    let place: Vec<&str> = [get("subject"), get("key")].into_iter().flatten().collect();
    if !place.is_empty() {
        line.push_str(&format!(" [{}]", place.join(" / ")));
    }
    if let Some(detail) = get("detail") {
        line.push_str(&format!(": {detail}"));
    }
    if let (Some(expected), Some(got)) = (get("expected"), get("got")) {
        line.push_str(&format!(" (expected {expected}, got {got})"));
    }
    line
}

/// The failed acceptance checks of a run, one line each; the rejection reason
/// when the validator left no structured failure.
pub fn failure_lines(run: &Value) -> Vec<String> {
    let kernel = run.get("kernel").cloned().unwrap_or(Value::Null);
    let failures = array(&kernel, "failures");
    if failures.is_empty() {
        return text(&kernel, "rejection_reason")
            .map(|reason| vec![format!("✗ {reason}")])
            .unwrap_or_default();
    }
    failures.iter().map(failure_line).collect()
}

fn describe_trade_status(trade: &Value) -> String {
    let status = text(trade, "status").unwrap_or("unknown");
    let meaning = match status {
        "no_history" => "no 1-minute bars reach back that far, so no trade could be simulated",
        "no_bar" => "no bar near the entry or exit minute",
        "calendar_unknown" => "the exchange calendar does not cover that day",
        "invalid_entry" => "the entry price was not usable",
        "bars_error" => "the bars could not be read",
        other => other,
    };
    match text(trade, "detail") {
        Some(detail) => format!("{status}: {meaning} ({detail})"),
        None => format!("{status}: {meaning}"),
    }
}

fn price_note(trade: &Value) -> &'static str {
    if text(trade, "price_kind") == Some("bid_ask") {
        "1-minute bid/ask bar high/low, not real quotes"
    } else {
        "1-minute bar high/low, not real quotes"
    }
}

fn trade_section(mic: &str, decision: &str, trade: &Value) -> String {
    let mut out = String::from("WHAT THE SHARE DID\n");
    if decision != "buy" {
        out.push_str(&format!(
            "  shadow decision ({decision}): no position is taken live; this shows what a buy would have done\n"
        ));
    }
    if text(trade, "status") != Some("closed") {
        out.push_str(&format!("  {}\n", describe_trade_status(trade)));
        return out;
    }
    let at = |key| text(trade, key).map_or_else(|| "-".to_owned(), |t| local_time(mic, t));
    let price = |key| text(trade, key).unwrap_or("-");
    out.push_str(&format!(
        "  entry  {}  at {}\n",
        at("entry_at"),
        price("entry_price")
    ));
    out.push_str(&format!(
        "  exit   {}  at {}\n",
        at("exit_at"),
        price("exit_price")
    ));
    out.push_str(&format!("  ({})\n", price_note(trade)));
    let pnl =
        text(trade, "pnl_pct").map_or_else(|| "-".to_owned(), |p| format!("{} %", signed(p, 2)));
    out.push_str(&format!("  pnl_pct  {pnl}\n"));
    let observations = array(trade, "observations");
    if !observations.is_empty() {
        out.push_str("  observation horizons:\n");
        for o in observations {
            let horizon = text(o, "horizon").unwrap_or("-");
            let observed = text(o, "observed_at")
                .or_else(|| text(o, "planned_at"))
                .map_or_else(|| "-".to_owned(), |t| local_time(mic, t));
            let pnl = text(o, "pnl_pct")
                .map_or_else(|| "-".to_owned(), |p| format!("{} %", signed(p, 2)));
            let status = text(o, "status").unwrap_or("-");
            out.push_str(&format!(
                "    {horizon:<6} {observed}  price {}  {pnl}  [{status}]\n",
                text(o, "price").unwrap_or("-")
            ));
        }
    }
    out
}

fn call_label(call: &Value) -> String {
    let target = text(call, "url")
        .or_else(|| text(call, "query"))
        .unwrap_or("-");
    match text(call, "reason") {
        Some(reason) => format!("{target} ({reason})"),
        None => target.to_owned(),
    }
}

/// The report of a run. `show_failures` is false when the progress output
/// already listed the rejection's failed checks.
pub fn render_report(run: &Value, show_failures: bool) -> String {
    let company = run.get("company").cloned().unwrap_or(Value::Null);
    let report = run.get("report").cloned().unwrap_or(Value::Null);
    let ticker = text(&company, "ticker").unwrap_or("?");
    let mic = text(&company, "exchange_mic").unwrap_or("?");
    let status = text(run, "status").unwrap_or("?");
    let flags = array(run, "lookahead_flags");

    let mut out = String::new();
    out.push_str(&format!("*** {BANNER} ***\n"));
    if run
        .get("web_allowed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.push_str(&format!(
            "web allowed: may contain look-ahead ({} flagged URL{})\n",
            flags.len(),
            if flags.len() == 1 { "" } else { "s" }
        ));
    }
    out.push('\n');
    out.push_str(&format!(
        "Test run {} of {ticker}:{mic}   status: {status}\n",
        run.get("test_id").and_then(Value::as_i64).unwrap_or(0)
    ));
    out.push_str(&format!(
        "model version: {}\n",
        text(run, "model_version").unwrap_or("unknown")
    ));
    out.push_str(&report_lines(mic, &report, run));

    if let Some(error) = text(run, "error") {
        out.push_str(&format!("\nERROR\n  {error}\n"));
    }
    if status == "rejected" {
        out.push_str("\nKERNEL REJECTED\n");
        if show_failures {
            for line in failure_lines(run) {
                out.push_str(&format!("  {line}\n"));
            }
        } else {
            out.push_str("  the failed checks are listed above\n");
        }
    }

    let kernel = run.get("kernel").cloned().unwrap_or(Value::Null);
    if let Some(rule) = text(&kernel, "decision_rule") {
        out.push_str(&format!("\nDECISION RULE (the agent's words)\n  {rule}\n"));
    }

    let rows = metric_rows(run);
    if !rows.is_empty() {
        out.push_str("\nWHAT MATTERED AND WHY\n");
        out.push_str(&table(&rows));
    }

    let decision = run.get("decision").cloned().unwrap_or(Value::Null);
    if let Some(label) = text(&decision, "decision") {
        out.push_str(&format!("\nDECISION  {label}\n"));
        if let Some(reason) = text(&decision, "reason") {
            out.push_str(&format!("  {reason}\n"));
        }
        if let Some(error) = text(&decision, "error") {
            out.push_str(&format!("  kernel error: {error}\n"));
        }
        let trade = run.get("trade").cloned().unwrap_or(Value::Null);
        if !trade.is_null() {
            out.push('\n');
            out.push_str(&trade_section(mic, label, &trade));
        }
    }

    out.push_str("\nLOOK-AHEAD AUDIT\n");
    if flags.is_empty() {
        out.push_str(&format!(
            "  no URL flagged ({} web call{} made; an undated page cannot be flagged)\n",
            array(run, "web_urls").len(),
            if array(run, "web_urls").len() == 1 {
                ""
            } else {
                "s"
            }
        ));
    } else {
        for call in flags {
            out.push_str(&format!("  ! {}\n", call_label(call)));
        }
    }
    out
}

fn report_lines(mic: &str, report: &Value, run: &Value) -> String {
    let mut out = String::new();
    let title = text(report, "title").unwrap_or("(title not recorded)");
    let kind = text(report, "kind").unwrap_or("?");
    let period = text(report, "fiscal_period").unwrap_or("-");
    out.push_str(&format!("  report   {title}\n"));
    out.push_str(&format!(
        "           {kind}, fiscal period {period}, news id {}\n",
        text(report, "news_id").unwrap_or("-")
    ));
    if let Some(published) = text(report, "published_at") {
        out.push_str(&format!("  published {}\n", local_time(mic, published)));
    }
    if let Some(cutoff) = text(run, "cutoff") {
        out.push_str(&format!(
            "  cutoff   {}  (nothing published after it may be used)\n",
            local_time(mic, cutoff)
        ));
    }
    out
}

/// The lines printed right after a run starts: the target report and the cutoff.
pub fn render_target(run: &Value) -> String {
    let company = run.get("company").cloned().unwrap_or(Value::Null);
    let mic = text(&company, "exchange_mic").unwrap_or("?");
    let report = run.get("report").cloned().unwrap_or(Value::Null);
    format!(
        "Test run {} of {}:{mic}\n{}",
        run.get("test_id").and_then(Value::as_i64).unwrap_or(0),
        text(&company, "ticker").unwrap_or("?"),
        report_lines(mic, &report, run)
    )
}

/// The table of recent runs.
pub fn render_list(runs: &[Value]) -> String {
    if runs.is_empty() {
        return "no test runs yet\n".to_owned();
    }
    let header = [
        "ID", "COMPANY", "REPORT", "MODEL", "DECISION", "PNL %", "STATUS",
    ];
    let rows: Vec<[String; 7]> = runs
        .iter()
        .map(|run| {
            let mic = text(run, "exchange_mic").unwrap_or("?");
            let published = text(run, "published_at").map_or_else(String::new, |t| {
                local_time(mic, t)
                    .split(' ')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            });
            let report = [
                text(run, "fiscal_period"),
                Some(published.as_str()).filter(|p| !p.is_empty()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
            [
                run.get("test_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .to_string(),
                format!("{}:{mic}", text(run, "ticker").unwrap_or("?")),
                if report.is_empty() {
                    "-".into()
                } else {
                    report
                },
                text(run, "model_version").unwrap_or("unknown").to_owned(),
                text(run, "decision").unwrap_or("-").to_owned(),
                text(run, "pnl_pct").map_or_else(|| "-".to_owned(), |p| signed(p, 2)),
                text(run, "status").unwrap_or("?").to_owned(),
            ]
        })
        .collect();
    let mut widths = header.map(|h| h.chars().count());
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut out = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}  ", width = widths[i]));
            }
        }
        out.push('\n');
        out
    };
    let mut out = line(header.to_vec());
    for row in &rows {
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kernel() -> Value {
        json!({
            "decision_rule": "Buy when organic order growth beats the outlook by 1 pp or more; abstain when it is missing.",
            "rejection_reason": null,
            "failures": [],
            "metrics": [
                {"key": "net_sales", "role": "context", "why": "", "expected": null},
                {"key": "organic_order_growth", "role": "primary",
                 "why": "orders lead revenue by 2–3 quarters; the market prices the share on order momentum",
                 "expected": {"value": "3.0", "unit": "%", "source": "Q2 outlook", "source_date": "2026-07-17"}},
                {"key": "ebit_margin", "role": "secondary", "why": "margin shows operating leverage on volume",
                 "expected": {"value": "8.0", "unit": "%", "source": "analyst note", "source_date": "2026-09-30"}}
            ]
        })
    }

    fn accepted_buy() -> Value {
        json!({
            "test_id": 7,
            "status": "done",
            "company": {"ticker": "ABC", "exchange_mic": "XSTO"},
            "report": {"title": "Interim report Q3 2026", "kind": "interim", "fiscal_period": "2026-Q3",
                       "news_id": "n-1", "published_at": "2026-10-20T05:30:00Z"},
            "cutoff": "2026-10-19T17:30:00Z",
            "web_allowed": true,
            "web_urls": [{"url": "https://a.example/x"}, {"url": "https://b.example/y"}],
            "lookahead_flags": [{"url": "https://b.example/y", "reason": "dated 2026-10-21"}],
            "error": null,
            "kernel": kernel(),
            "decision": {
                "decision": "buy", "reason": "primary metric beat the outlook",
                "metrics": [
                    {"key": "organic_order_growth", "current": "5.1", "unit": "%"},
                    {"key": "ebit_margin", "current": null, "unit": "%"}
                ],
                "drivers": [
                    {"key": "organic_order_growth", "expected": "3.0", "found": "5.1", "surprise": "2.1",
                     "verdict": "beat", "effect": "supports_buy"},
                    {"key": "ebit_margin", "expected": "8.0", "found": null, "surprise": null,
                     "verdict": "missing", "effect": "none"}
                ]
            },
            "trade": {
                "decision": "buy", "status": "closed", "price_kind": "trade",
                "entry_at": "2026-10-20T07:00:00Z", "entry_price": "101.50",
                "exit_at": "2026-10-20T08:00:00Z", "exit_price": "103.10",
                "pnl_pct": "1.5764",
                "observations": [
                    {"horizon": "5m", "observed_at": "2026-10-20T07:05:00Z", "price": "102.00", "pnl_pct": "0.4926", "status": "ok"}
                ]
            }
        })
    }

    #[test]
    fn an_accepted_run_lists_what_mattered_primary_first() {
        let out = render_report(&accepted_buy(), true);
        assert!(out.contains(BANNER));
        assert!(out.contains("web allowed: may contain look-ahead (1 flagged URL)"));
        assert!(out.contains("Buy when organic order growth beats"));
        let primary = out.find("primary").unwrap();
        let secondary = out.find("secondary").unwrap();
        let context = out.find("context").unwrap();
        assert!(primary < secondary && secondary < context);
        assert!(out.contains("3.0 % (Q2 outlook, 2026-07-17)"));
        assert!(out.contains("5.1 %"));
        assert!(out.contains("+2.1 pp"));
        assert!(out.contains("supports buy"));
        assert!(out.contains("why: orders lead revenue by 2–3 quarters"));
        assert!(out.contains("DECISION  buy"));
        assert!(out.contains("2026-10-20 09:00:00 Europe/Stockholm"));
        assert!(out.contains("1-minute bar high/low, not real quotes"));
        assert!(out.contains("+1.58 %"));
        assert!(out.contains("5m"));
        assert!(!out.contains("shadow decision"));
        assert!(out.contains("! https://b.example/y (dated 2026-10-21)"));
    }

    #[test]
    fn the_report_shows_the_publish_time_in_the_exchange_zone_and_the_cutoff() {
        let out = render_report(&accepted_buy(), true);
        assert!(out.contains("published 2026-10-20 07:30:00 Europe/Stockholm"));
        assert!(out.contains("cutoff   2026-10-19 19:30:00 Europe/Stockholm"));
        assert!(out.contains("Interim report Q3 2026"));
    }

    #[test]
    fn a_missing_metric_is_shown_as_missing() {
        let rows = metric_rows(&accepted_buy());
        let margin = rows.iter().find(|r| r.metric == "ebit_margin").unwrap();
        assert_eq!(margin.found, "missing");
        assert_eq!(margin.surprise, "-");
        assert_eq!(margin.effect, "missing, no effect");
        assert_eq!(margin.expected, "8.0 % (analyst note, 2026-09-30)");
        let sales = rows.iter().find(|r| r.metric == "net_sales").unwrap();
        assert_eq!(sales.effect, "not used");
        assert_eq!(sales.expected, "-");
    }

    #[test]
    fn a_padded_percent_unit_is_still_percentage_points() {
        let mut run = accepted_buy();
        run["decision"]["metrics"][0]["unit"] = json!(" % ");
        run["kernel"]["metrics"][1]["expected"]["unit"] = json!("pct");
        let rows = metric_rows(&run);
        let row = rows
            .iter()
            .find(|r| r.metric == "organic_order_growth")
            .unwrap();
        assert_eq!(row.surprise, "+2.1 pp");
    }

    #[test]
    fn a_veto_for_a_missing_value_is_named() {
        let mut run = accepted_buy();
        run["decision"]["drivers"][1]["effect"] = json!("veto");
        let rows = metric_rows(&run);
        let margin = rows.iter().find(|r| r.metric == "ebit_margin").unwrap();
        assert_eq!(margin.effect, "veto (value missing)");
    }

    #[test]
    fn a_shadow_decision_is_labelled() {
        let mut run = accepted_buy();
        run["decision"]["decision"] = json!("no_buy");
        run["trade"]["decision"] = json!("no_buy");
        let out = render_report(&run, true);
        assert!(out.contains("shadow decision (no_buy)"));
        assert!(out.contains("pnl_pct"));
    }

    #[test]
    fn no_history_says_why_there_is_no_trade() {
        let mut run = accepted_buy();
        run["trade"] = json!({"decision": "buy", "status": "no_history", "detail": "bars start 2026-11-01", "observations": []});
        let out = render_report(&run, true);
        assert!(out.contains("no_history: no 1-minute bars reach back that far"));
        assert!(out.contains("bars start 2026-11-01"));
        assert!(!out.contains("pnl_pct"));
        assert!(!out.contains("entry  "));
    }

    #[test]
    fn a_rejected_run_lists_every_failed_check() {
        let run = json!({
            "test_id": 8, "status": "rejected",
            "company": {"ticker": "ABC", "exchange_mic": "XSTO"},
            "report": {"kind": "annual", "fiscal_period": "2025", "news_id": "n-2", "published_at": "2026-02-10T06:00:00Z"},
            "cutoff": "2026-02-09T18:00:00Z",
            "web_allowed": true, "web_urls": [], "lookahead_flags": [],
            "kernel": {
                "metrics": [], "failures": [
                    {"check": "mechanism", "subject": "metric", "key": "net_sales", "detail": "why must say how a deviation moves the price"},
                    {"check": "fixtures", "subject": "own", "key": "n-9", "expected": "100", "got": "90"}
                ],
                "rejection_reason": "2 checks failed"
            },
            "decision": null, "trade": null
        });
        let out = render_report(&run, true);
        assert!(out.contains("KERNEL REJECTED"));
        assert!(out.contains("✗ mechanism [metric / net_sales]: why must say"));
        assert!(out.contains("✗ fixtures [own / n-9] (expected 100, got 90)"));
        assert!(out.contains("(title not recorded)"));
        assert!(!out.contains("WHAT MATTERED"));
        assert!(!out.contains("DECISION  "));
        let quiet = render_report(&run, false);
        assert!(quiet.contains("listed above"));
        assert!(!quiet.contains("✗ mechanism"));
    }

    #[test]
    fn a_rejection_without_structured_failures_shows_the_reason() {
        let run = json!({"status": "rejected", "kernel": {"rejection_reason": "kernel.json declares no metric"}});
        assert_eq!(
            failure_lines(&run),
            vec!["✗ kernel.json declares no metric"]
        );
    }

    #[test]
    fn an_old_api_without_the_kernel_block_still_renders() {
        let mut run = accepted_buy();
        run.as_object_mut().unwrap().remove("kernel");
        run["report"].as_object_mut().unwrap().remove("title");
        let out = render_report(&run, true);
        assert!(out.contains("organic_order_growth"));
        assert!(out.contains("3.0 %"));
        assert!(!out.contains("DECISION RULE"));
    }

    #[test]
    fn a_failed_run_shows_its_error() {
        let run = json!({"status": "failed", "error": "preparation Job ended without an upload",
            "company": {"ticker": "ABC", "exchange_mic": "XSTO"}});
        let out = render_report(&run, true);
        assert!(out.contains("ERROR\n  preparation Job ended without an upload"));
        assert!(out.contains("model version: unknown"));
    }

    #[test]
    fn the_list_shows_decision_and_pnl() {
        let runs = vec![
            json!({"test_id": 7, "status": "done", "ticker": "ABC", "exchange_mic": "XSTO",
                   "fiscal_period": "2026-Q3", "published_at": "2026-10-20T05:30:00Z",
                   "decision": "buy", "pnl_pct": "1.5764", "model_version": "2026-12-20.a1b2c3d/i1"}),
            json!({"test_id": 6, "status": "preparing", "ticker": "DEF", "exchange_mic": "XCSE"}),
        ];
        let out = render_list(&runs);
        let first = out.lines().nth(1).unwrap();
        assert!(first.contains("ABC:XSTO") && first.contains("2026-Q3 2026-10-20"));
        assert!(first.contains("buy") && first.contains("+1.58") && first.contains("done"));
        assert!(first.contains("2026-12-20.a1b2c3d/i1"));
        let second = out.lines().nth(2).unwrap();
        assert!(second.contains("DEF:XCSE") && second.contains("preparing"));
        assert!(
            second.contains("unknown"),
            "a run without a version is unknown"
        );
        assert_eq!(render_list(&[]), "no test runs yet\n");
    }
}
