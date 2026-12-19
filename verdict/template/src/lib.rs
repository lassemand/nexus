//! Kernel for one company's report. Rules: `infra/agents/analyst.md`.
//!
//! Two halves:
//!
//! * `find` reads the metrics from the release. Write the lookup for this
//!   company's layout, using the cheapest rung of the guide's lookup ladder
//!   that its previous reports prove stable. Verify what the lookup found,
//!   fall back to a broader lookup you also wrote, and leave out a metric you
//!   could not verify.
//! * `decide` applies your written decision rule to those metrics only; it
//!   never sees the text. A metric it needs that is missing means `Abstain`.
//!   It returns one [`Driver`] per metric it used (`Driver::compare` against
//!   the expectation, the same value as `expected.value` in `kernel.json`,
//!   then `with_effect`), and a reason that names a driver's key.
//!
//! # The worked example: guidance
//!
//! What is here is an **example** to replace with this company's own metrics,
//! wording and expectations. It shows the one metric every kernel has: the
//! **new guidance** in the report (`kernel.json`: `"guidance": true`, role
//! `primary`; the analyst rejects a kernel without one, check `guidance`).
//! Declare it also for a company that has given no guidance so far: the metric
//! is then simply missing.
//!
//! The example reads an English outlook sentence such as "we expect revenue in
//! the lower part of our SEK 540–600 million range". The previous guidance was
//! SEK 540–640 million (point 590); the new one gives 555, a change of
//! −5.93%, a cut beyond the 1% band, so a `Veto`: `no_buy` however good the
//! quarter. Read the figures and the wording in the release's own language,
//! with the company's own phrases from its previous reports, and turn them
//! into one point:
//!
//! | Wording | Point |
//! | -- | -- |
//! | "lower part / lower end of" the range | 25% into the range |
//! | "around the middle / mid" | 50% |
//! | "upper part / higher end / top end of" | 75% |
//! | A range with no such wording | the midpoint |
//! | A single figure, or "approximately X" | X |
//! | "At least X", "above X", "more than X" | X |
//! | "At most X", "below X" | X |
//! | "Unchanged", "reiterated", "maintained" | the old point, so the change is 0 |
//!
//! A range written high to low is read the same way. All arithmetic is
//! `Decimal`.
//!
//! `expected` is the point of the guidance in force before the cutoff for the
//! **same period**. For guidance for a **new period** (next year's, in a
//! year-end report), `find` instead returns the growth from this year's actual
//! figure in the same release to the new point, in `%`, and `expected` is the
//! growth that counts as neutral (without a better source, the last completed
//! year's growth from the previous annual report). Only guidance for a fiscal
//! year or a quarter counts; long-term targets do not.
//!
//! | What was found | Effect |
//! | -- | -- |
//! | Lowered by more than 1% (0.5 pp for a margin or growth) | `Veto`: no buy |
//! | Raised by more than that | `SupportsBuy` |
//! | Within the band, or explicitly unchanged | `None` |
//! | Not found in the release | `missing`, effect `None` |
//!
//! **Missing is missing, not unchanged**: when the guidance is not found,
//! `find` leaves the metric out and never makes up a value, so a misread shows
//! as `missing` and the decision is the same as without the metric.

use std::str::FromStr;

use verdict_sdk::{
    export_kernel, Decided, Decimal, Decision, Driver, DriverVerdict, Effect, Metric, Report,
};

/// The new revenue guidance, a point in MSEK (the guidance metric).
pub const GUIDANCE: &str = "revenue_guidance";
/// The quarter's EBITDA in MSEK (an example of the quarter's own figures).
pub const EBITDA: &str = "ebitda";

/// Metric keys this kernel returns; the same keys as `metrics` in `kernel.json`.
pub const KEYS: [&str; 2] = [GUIDANCE, EBITDA];

/// The unit of both example metrics.
const UNIT: &str = "MSEK";

/// The point of the guidance in force before the cutoff: SEK 540–640 million,
/// so 590. The same value as the guidance metric's `expected.value`.
pub fn previous_guidance_point() -> Decimal {
    Decimal::new(590, 0)
}

/// The expected EBITDA, the same value as its `expected.value`.
fn expected_ebitda() -> Decimal {
    Decimal::new(10, 0)
}

/// The guidance band: a change within 1% either way is unchanged. Use 0.5 (pp)
/// for a margin or growth, with unit `%`.
fn guidance_band() -> Decimal {
    Decimal::new(1, 0)
}

/// The EBITDA band, in percent of the expectation.
fn ebitda_band() -> Decimal {
    Decimal::new(5, 0)
}

/// Where the company states its guidance, in its own wording.
const GUIDANCE_ANCHOR: &str = "we expect revenue";
/// Where the company states its EBITDA, in its own wording.
const EBITDA_ANCHOR: &str = "EBITDA was SEK ";
/// The currency before a guidance figure.
const CURRENCY: &str = "SEK ";
/// The word after a guidance figure.
const MILLION: &str = " million";
/// The longest a guidance sentence may be, in bytes.
const WINDOW: usize = 400;

/// What the wording says about where in a range the point is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wording {
    /// A fraction into the range (0.25, 0.5, 0.75).
    Into(Decimal),
    /// "Unchanged", "reiterated", "maintained".
    Unchanged,
    /// Nothing that moves the point: a bare range or a single figure.
    Plain,
}

/// The company's phrases and the point each gives. Longer phrases first, so a
/// short one never hides a longer one. "Unchanged" phrases name the guidance,
/// so an unrelated "maintain" or "unchanged" in the sentence never turns into
/// the old point: missing is missing, not unchanged.
fn wording(sentence: &str) -> Wording {
    const LOWER: [&str; 3] = ["lower part of", "lower end of", "low end of"];
    const MIDDLE: [&str; 3] = ["middle of", "midpoint of", "mid-point of"];
    const UPPER: [&str; 5] = [
        "upper part of",
        "upper end of",
        "higher end of",
        "high end of",
        "top end of",
    ];
    const UNCHANGED: [&str; 6] = [
        "unchanged from our earlier guidance",
        "guidance is unchanged",
        "unchanged guidance",
        "reiterate our guidance",
        "maintain our guidance",
        "guidance is maintained",
    ];
    let has = |phrases: &[&str]| phrases.iter().any(|phrase| sentence.contains(phrase));
    if has(&LOWER) {
        Wording::Into(Decimal::new(25, 2))
    } else if has(&UPPER) {
        Wording::Into(Decimal::new(75, 2))
    } else if has(&MIDDLE) {
        Wording::Into(Decimal::new(50, 2))
    } else if has(&UNCHANGED) {
        Wording::Unchanged
    } else {
        Wording::Plain
    }
}

/// Reads a number at the start of `text` (an optional minus sign, digits, an
/// optional decimal point and digits), and returns it with its length in bytes.
fn read_number(text: &str) -> Option<(Decimal, usize)> {
    let (negative, sign) = if let Some(rest) = text.strip_prefix('−') {
        (true, text.len() - rest.len())
    } else if text.starts_with('-') {
        (true, 1)
    } else {
        (false, 0)
    };
    let body = text.get(sign..)?;
    let mut end = 0;
    let mut point = false;
    for (index, byte) in body.bytes().enumerate() {
        match byte {
            b'0'..=b'9' => end = index + 1,
            b'.' if !point && end == index && index > 0 => point = true,
            _ => break,
        }
    }
    let value = Decimal::from_str(body.get(..end)?).ok()?;
    Some((if negative { -value } else { value }, sign + end))
}

/// Reads the second figure of a range (`–600`, ` - 600`, ` to SEK 600`) at the
/// start of `text`, with the bytes it took.
fn read_range_end(text: &str) -> Option<(Decimal, usize)> {
    let trimmed = text.trim_start();
    let rest = ["–", "—", "-", "to "]
        .iter()
        .find_map(|separator| trimmed.strip_prefix(separator))?
        .trim_start();
    let rest = rest.strip_prefix(CURRENCY).unwrap_or(rest);
    let (value, length) = read_number(rest)?;
    Some((value, text.len() - rest.len() + length))
}

/// The guidance sentence: from the anchor to the end of the sentence, at most
/// [`WINDOW`] bytes.
fn guidance_sentence(text: &str) -> Option<&str> {
    let start = text.find(GUIDANCE_ANCHOR)?;
    let mut end = text.len().min(start + WINDOW);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let window = text.get(start..end)?;
    let stop = [". ", ".\n", "\n\n"]
        .iter()
        .filter_map(|mark| window.find(mark))
        .min()
        .unwrap_or(window.len());
    window.get(..stop)
}

/// The new guidance as one point, or `None` when it cannot be verified.
fn read_guidance(text: &str) -> Option<Decimal> {
    let sentence = guidance_sentence(text)?;
    let wording = wording(sentence);
    let Some(at) = sentence.find(CURRENCY) else {
        return (wording == Wording::Unchanged).then(previous_guidance_point);
    };
    let figures = sentence.get(at + CURRENCY.len()..)?;
    let (first, length) = read_number(figures)?;
    let rest = figures.get(length..)?;
    let (second, rest) = match read_range_end(rest) {
        Some((second, used)) => (Some(second), rest.get(used..)?),
        None => (None, rest),
    };
    if !rest.starts_with(MILLION) {
        return None;
    }
    let point = match second {
        None => first,
        Some(second) => {
            let (low, high) = (first.min(second), first.max(second));
            let into = match wording {
                Wording::Into(fraction) => fraction,
                Wording::Unchanged | Wording::Plain => Decimal::new(5, 1),
            };
            low.checked_add(high.checked_sub(low)?.checked_mul(into)?)?
        }
    };
    Some(point.normalize())
}

/// The quarter's EBITDA and the prior year's, from `EBITDA was SEK 12.3
/// million (8.1)`.
fn read_ebitda(text: &str) -> Option<(Decimal, Option<Decimal>)> {
    let at = text.find(EBITDA_ANCHOR)?;
    let figures = text.get(at + EBITDA_ANCHOR.len()..)?;
    let (current, length) = read_number(figures)?;
    let rest = figures.get(length..)?.strip_prefix(MILLION)?;
    let prior = rest
        .strip_prefix(" (")
        .and_then(read_number)
        .map(|(value, _)| value);
    Some((current, prior))
}

fn metric(key: &'static str, current: Decimal, prior: Option<Decimal>) -> Metric {
    let mut metric = Metric::new(key);
    metric.current = Some(current.to_string());
    metric.prior = prior.map(|value| value.to_string());
    metric.unit = Some(UNIT.to_owned());
    metric
}

/// Reads the metrics from the release.
pub fn find(report: &Report) -> Vec<Metric> {
    let mut metrics = Vec::with_capacity(KEYS.len());
    if let Some(point) = read_guidance(report.text) {
        metrics.push(metric(GUIDANCE, point, None));
    }
    if let Some((current, prior)) = read_ebitda(report.text) {
        metrics.push(metric(EBITDA, current, prior));
    }
    metrics
}

fn value(metrics: &[Metric], key: &str) -> Option<Decimal> {
    metrics
        .iter()
        .find(|metric| metric.key == key)
        .and_then(|metric| metric.current.as_deref())
        .and_then(|text| Decimal::from_str(text.trim()).ok())
}

/// Decides from the metrics alone, and says which metrics drove it.
///
/// The rule: a guidance cut beyond the band rules out a buy; otherwise
/// EBITDA above its expectation is a buy and below it a no-buy, and in line
/// it is a buy only when the guidance was raised. Without EBITDA the kernel
/// abstains. Missing guidance changes nothing.
pub fn decide(metrics: &[Metric]) -> Decided {
    let guidance = Driver::compare(
        GUIDANCE,
        Some(previous_guidance_point()),
        value(metrics, GUIDANCE),
        UNIT,
        guidance_band(),
        true,
    );
    let ebitda = Driver::compare(
        EBITDA,
        Some(expected_ebitda()),
        value(metrics, EBITDA),
        UNIT,
        ebitda_band(),
        true,
    );
    let change = guidance.surprise.clone().unwrap_or_default();
    match (guidance.verdict, ebitda.verdict) {
        (DriverVerdict::Miss, _) => Decided::new(
            Decision::NoBuy,
            format!("{GUIDANCE} cut by {change}% against the previous guidance"),
            vec![guidance.with_effect(Effect::Veto), ebitda],
        ),
        (_, DriverVerdict::Missing) => Decided::abstain(
            format!("{EBITDA} not found"),
            vec![guidance, ebitda.with_effect(Effect::Veto)],
        ),
        (verdict, DriverVerdict::Beat) => Decided::new(
            Decision::Buy,
            format!("{EBITDA} beat the expectation"),
            vec![
                raised(guidance, verdict),
                ebitda.with_effect(Effect::SupportsBuy),
            ],
        ),
        (_, DriverVerdict::Miss) => Decided::new(
            Decision::NoBuy,
            format!("{EBITDA} missed the expectation"),
            vec![guidance, ebitda.with_effect(Effect::SupportsNoBuy)],
        ),
        (DriverVerdict::Beat, _) => Decided::new(
            Decision::Buy,
            format!("{GUIDANCE} raised by {change}% with {EBITDA} in line"),
            vec![guidance.with_effect(Effect::SupportsBuy), ebitda],
        ),
        _ => Decided::new(
            Decision::NoBuy,
            format!("{EBITDA} in line and {GUIDANCE} not raised"),
            vec![guidance, ebitda],
        ),
    }
}

fn raised(guidance: Driver, verdict: DriverVerdict) -> Driver {
    match verdict {
        DriverVerdict::Beat => guidance.with_effect(Effect::SupportsBuy),
        _ => guidance,
    }
}

export_kernel!(crate::find, crate::decide);
