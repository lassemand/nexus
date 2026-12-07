//! A tiny kernel for the analyst's acceptance tests, built on the SDK like any
//! real kernel. `find` reads lines `<key>: <current> (<prior>)` for the keys
//! in [`KEYS`] (a prior of `n/a` is absent); `decide` buys when `alpha` rose,
//! does not buy when it fell, and abstains when it is missing or unchanged.
//! Its expectation for `alpha` is the prior figure, and `alpha` is its only
//! driver.

use std::str::FromStr;

use verdict_sdk::{export_kernel, Decided, Decimal, Decision, Driver, Effect, Metric, Report};

/// The keys `find` reads.
pub const KEYS: [&str; 2] = ["alpha", "beta"];

fn read_line(line: &str) -> Option<Metric> {
    let (key, rest) = line.split_once(": ")?;
    let key = KEYS.iter().find(|known| **known == key.trim())?;
    let (current, prior) = match rest.split_once(" (") {
        Some((current, prior)) => (current, prior.strip_suffix(')')),
        None => (rest, None),
    };
    let current = Decimal::from_str(current.trim()).ok()?;
    let prior = prior
        .map(str::trim)
        .filter(|prior| *prior != "n/a")
        .and_then(|prior| Decimal::from_str(prior).ok());
    let mut metric = Metric::new(*key);
    metric.current = Some(current.to_string());
    metric.prior = prior.map(|prior| prior.to_string());
    Some(metric)
}

/// Reads every known key's line.
pub fn find(report: &Report) -> Vec<Metric> {
    let mut metrics: Vec<Metric> = Vec::new();
    for metric in report.text.lines().filter_map(read_line) {
        if metrics.iter().all(|known| known.key != metric.key) {
            metrics.push(metric);
        }
    }
    metrics
}

fn decimal(value: Option<&String>) -> Option<Decimal> {
    value.and_then(|value| Decimal::from_str(value).ok())
}

/// `alpha` up is `buy`, down is `no_buy`, missing or unchanged abstains.
pub fn decide(metrics: &[Metric]) -> Decided {
    let Some(alpha) = metrics.iter().find(|metric| metric.key == "alpha") else {
        return Decided::abstain(
            "alpha missing",
            vec![Driver::missing("alpha", None, Effect::Veto)],
        );
    };
    let current = decimal(alpha.current.as_ref());
    let prior = decimal(alpha.prior.as_ref());
    let driver = Driver::compare("alpha", prior, current, "", Decimal::ZERO, true);
    let (Some(current), Some(prior)) = (current, prior) else {
        return Decided::abstain(
            "alpha has no current or prior figure",
            vec![driver.with_effect(Effect::Veto)],
        );
    };
    let (decision, reason, effect) = if current > prior {
        (Decision::Buy, "alpha rose", Effect::SupportsBuy)
    } else if current < prior {
        (Decision::NoBuy, "alpha fell", Effect::SupportsNoBuy)
    } else {
        (Decision::Abstain, "alpha unchanged", Effect::None)
    };
    Decided::new(decision, reason, vec![driver.with_effect(effect)])
}

export_kernel!(crate::find, crate::decide);
