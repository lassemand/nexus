//! The order parser on real announcements (`tests/orders/`), with their
//! hand-checked expected results beside them.
//!
//! Each fixture is `<company>-<id>.release.json` (title, text, MFN language
//! tag, listing currency, taken from MFN's public feed) and
//! `<company>-<id>.expected.json` (kind, the accepted values, whether the
//! release states the order's value, and whether it is in the holdout third,
//! chosen by SHA-256 of the news id before the rules were tuned).
//!
//! Asserted: no value is wrong (a value the parser returns is one of the
//! accepted ones), and at least 80% of the firm orders with a stated value
//! are read. The same for capacity (NEX-364): `capacities` lists the accepted
//! MW figures (none for a fixture without the field, so any capacity read
//! there is wrong), `stated_capacity` whether the release states the order's
//! capacity. The report is printed for the whole set and for the holdout
//! third alone (`cargo test -p analyst --test orders -- --nocapture`).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

use analyst::orders::{parse_order, Currency, Money, OrderInput, OrderKind, Parsed};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Deserialize)]
struct Release {
    news_id: String,
    company: Option<String>,
    lang: Option<String>,
    listing_currency: String,
    title: String,
    text: String,
}

#[derive(Deserialize)]
struct ExpectedValue {
    amount: String,
    currency: String,
}

#[derive(Deserialize)]
struct Expected {
    kind: String,
    values: Vec<ExpectedValue>,
    stated_value: bool,
    #[serde(default)]
    capacities: Vec<String>,
    #[serde(default)]
    stated_capacity: bool,
    holdout: bool,
    note: String,
}

struct Fixture {
    name: String,
    release: Release,
    expected: Expected,
}

fn fixtures() -> Vec<Fixture> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/orders");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .expect("tests/orders exists")
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".release.json"))
                .map(str::to_string)
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let read = |suffix: &str| {
                fs::read_to_string(dir.join(format!("{name}.{suffix}.json")))
                    .unwrap_or_else(|e| panic!("{name}.{suffix}.json: {e}"))
            };
            Fixture {
                release: serde_json::from_str(&read("release")).expect("release json"),
                expected: serde_json::from_str(&read("expected")).expect("expected json"),
                name,
            }
        })
        .collect()
}

fn parse(release: &Release) -> Parsed {
    let home = Currency::new(&release.listing_currency).expect("listing currency");
    parse_order(&OrderInput {
        title: &release.title,
        text: &release.text,
        lang: release.lang.as_deref(),
        home_currency: home,
    })
}

fn accepted(expected: &Expected) -> Vec<Money> {
    expected
        .values
        .iter()
        .map(|v| Money {
            amount: Decimal::from_str(&v.amount).expect("expected amount"),
            currency: Currency::new(&v.currency).expect("expected currency"),
        })
        .collect()
}

#[derive(Default)]
struct Tally {
    total: usize,
    not_orders: usize,
    not_orders_right: usize,
    kinds_right: usize,
    wrong_values: Vec<String>,
    firm_stated: usize,
    firm_read: usize,
    values_read: usize,
    wrong_capacities: Vec<String>,
    capacity_stated: usize,
    capacity_read: usize,
    capacities_read: usize,
}

impl Tally {
    fn recall(&self) -> f64 {
        if self.firm_stated == 0 {
            return 1.0;
        }
        self.firm_read as f64 / self.firm_stated as f64
    }

    fn capacity_recall(&self) -> f64 {
        if self.capacity_stated == 0 {
            return 1.0;
        }
        self.capacity_read as f64 / self.capacity_stated as f64
    }

    fn line(&self, label: &str) -> String {
        format!(
            "{label}: {} releases, kind right {}/{}, not-an-order right {}/{}, values read {}, \
             wrong values {}, firm orders with a stated value read {}/{} ({:.0}%), \
             capacities read {}, wrong capacities {}, firm orders with a stated capacity read \
             {}/{}",
            self.total,
            self.kinds_right,
            self.total,
            self.not_orders_right,
            self.not_orders,
            self.values_read,
            self.wrong_values.len(),
            self.firm_read,
            self.firm_stated,
            self.recall() * 100.0,
            self.capacities_read,
            self.wrong_capacities.len(),
            self.capacity_read,
            self.capacity_stated
        )
    }
}

fn describe(parsed: &Parsed) -> String {
    match parsed {
        Parsed::NotAnOrder => "not_an_order".to_string(),
        Parsed::Order(order) => {
            let value = order
                .value
                .map(|m| format!("{} {}", m.amount.normalize(), m.currency))
                .unwrap_or_else(|| {
                    format!(
                        "no value ({})",
                        order.reason.map(|r| r.as_str()).unwrap_or("?")
                    )
                });
            let capacity = order
                .capacity
                .map(|c| format!("{} MW", c.mw.normalize()))
                .unwrap_or_else(|| {
                    format!(
                        "no capacity ({})",
                        order.capacity_reason.map(|r| r.as_str()).unwrap_or("?")
                    )
                });
            format!("{} {value}, {capacity}", order.kind.as_str())
        }
    }
}

fn evaluate(fixture: &Fixture, parsed: &Parsed, tally: &mut Tally) -> bool {
    let expected = &fixture.expected;
    tally.total += 1;
    let accepted = accepted(expected);
    let (kind, value, capacity) = match parsed {
        Parsed::NotAnOrder => ("not_an_order", None, None),
        Parsed::Order(order) => (
            order.kind.as_str(),
            order.value,
            order.capacity.map(|c| c.mw),
        ),
    };
    let capacities: Vec<Decimal> = expected
        .capacities
        .iter()
        .map(|c| Decimal::from_str(c).expect("expected capacity"))
        .collect();
    if expected.kind == "not_an_order" {
        tally.not_orders += 1;
        if kind == "not_an_order" {
            tally.not_orders_right += 1;
        }
    }
    if kind == expected.kind {
        tally.kinds_right += 1;
    }
    let mut ok = kind == expected.kind;
    if let Some(value) = value {
        tally.values_read += 1;
        if !accepted.contains(&value) {
            tally.wrong_values.push(format!(
                "{}: read {} {}, accepted {:?}",
                fixture.name,
                value.amount.normalize(),
                value.currency,
                accepted
                    .iter()
                    .map(|m| format!("{} {}", m.amount.normalize(), m.currency))
                    .collect::<Vec<_>>()
            ));
            ok = false;
        }
    }
    if let Some(mw) = capacity {
        tally.capacities_read += 1;
        if !capacities.contains(&mw) {
            tally.wrong_capacities.push(format!(
                "{}: read {} MW, accepted {:?}",
                fixture.name,
                mw.normalize(),
                expected.capacities
            ));
            ok = false;
        }
    }
    if expected.kind == OrderKind::Firm.as_str() && expected.stated_capacity {
        tally.capacity_stated += 1;
        if capacity.is_some_and(|c| capacities.contains(&c)) {
            tally.capacity_read += 1;
        }
    }
    if expected.kind == OrderKind::Firm.as_str() && expected.stated_value {
        tally.firm_stated += 1;
        if value.is_some_and(|v| accepted.contains(&v)) {
            tally.firm_read += 1;
        } else {
            ok = false;
        }
    }
    ok
}

#[test]
fn accuracy_on_real_announcements() {
    let all = fixtures();
    let mut whole = Tally::default();
    let mut holdout = Tally::default();
    let mut tuned = Tally::default();
    let mut rows = Vec::new();
    let mut companies = BTreeMap::new();
    for fixture in &all {
        let parsed = parse(&fixture.release);
        let ok = evaluate(fixture, &parsed, &mut whole);
        let part = if fixture.expected.holdout {
            &mut holdout
        } else {
            &mut tuned
        };
        evaluate(fixture, &parsed, part);
        *companies
            .entry(fixture.release.company.clone().unwrap_or_default())
            .or_insert(0) += 1;
        rows.push(format!(
            "{} {:<5} {:<44} expected {:<13} got {}{}",
            if ok { "  " } else { "✗ " },
            if fixture.expected.holdout {
                "hold"
            } else {
                "tune"
            },
            fixture.name,
            fixture.expected.kind,
            describe(&parsed),
            if ok {
                String::new()
            } else {
                format!("   [{}]", fixture.expected.note)
            }
        ));
        let _ = &fixture.release.news_id;
    }
    println!("{}", rows.join("\n"));
    println!("{}", whole.line("all"));
    println!("{}", tuned.line("tuned on"));
    println!("{}", holdout.line("holdout"));
    assert!(all.len() >= 60, "at least 60 fixtures");
    assert!(companies.len() >= 12, "at least 12 companies");
    assert!(
        whole.wrong_values.is_empty(),
        "wrong values:\n{}",
        whole.wrong_values.join("\n")
    );
    assert!(
        whole.wrong_capacities.is_empty(),
        "wrong capacities:\n{}",
        whole.wrong_capacities.join("\n")
    );
    assert!(
        whole.capacity_recall() >= 0.8,
        "firm orders with a stated capacity read: {}/{}",
        whole.capacity_read,
        whole.capacity_stated
    );
    assert!(
        whole.recall() >= 0.8,
        "firm orders with a stated value read: {}/{}",
        whole.firm_read,
        whole.firm_stated
    );
}

#[test]
fn the_accuracy_set_covers_every_kind_and_language() {
    let all = fixtures();
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for fixture in &all {
        *kinds.entry(fixture.expected.kind.clone()).or_default() += 1;
    }
    assert!(
        kinds.get("not_an_order").copied().unwrap_or(0) >= 20,
        "{kinds:?}"
    );
    for kind in ["firm", "framework", "intent", "negative"] {
        assert!(
            kinds.get(kind).copied().unwrap_or(0) >= 3,
            "{kind}: {kinds:?}"
        );
    }
    assert!(kinds.get("option").copied().unwrap_or(0) >= 1, "{kinds:?}");
}

#[test]
fn a_wrong_capacity_fails() {
    let mut fixture = fixtures()
        .into_iter()
        .find(|f| f.expected.capacities == ["113"])
        .expect("the 113 MW fixture");
    let parsed = parse(&fixture.release);
    assert!(evaluate(&fixture, &parsed, &mut Tally::default()));
    fixture.expected.capacities = vec!["4.2".to_owned()];
    let mut tally = Tally::default();
    assert!(!evaluate(&fixture, &parsed, &mut tally));
    assert_eq!(
        tally.wrong_capacities.len(),
        1,
        "{:?}",
        tally.wrong_capacities
    );
    fixture.expected.capacities.clear();
    assert!(!evaluate(&fixture, &parsed, &mut Tally::default()));
}

fn twenty_kb_release() -> (String, String) {
    let all = fixtures();
    let longest = all
        .iter()
        .max_by_key(|f| f.release.text.len())
        .expect("fixtures");
    let mut text = String::new();
    while text.len() < 20 * 1024 {
        text.push_str(&longest.release.text);
        text.push('\n');
    }
    let mut end = 20 * 1024;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (longest.release.title.clone(), text)
}

/// Under 5 ms on a 20 KB release in a release build
/// (`cargo test --release -p analyst --test orders -- --nocapture`); a debug
/// build is only held to a loose bound.
#[test]
fn a_20_kb_release_is_read_within_the_budget() {
    let (title, text) = twenty_kb_release();
    let input = OrderInput {
        title: &title,
        text: &text,
        lang: Some("sv"),
        home_currency: Currency::SEK,
    };
    let _ = parse_order(&input);
    let runs = 20;
    let mut worst = Duration::ZERO;
    for _ in 0..runs {
        let started = Instant::now();
        std::hint::black_box(parse_order(std::hint::black_box(&input)));
        worst = worst.max(started.elapsed());
    }
    println!("20 KB release: worst of {runs} runs {worst:?}");
    let budget = if cfg!(debug_assertions) {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(5)
    };
    assert!(worst < budget, "worst {worst:?}, budget {budget:?}");
}

const ALPHABET: &[&str] = &[
    "0",
    "1",
    "2",
    "3",
    "9",
    ",",
    ".",
    " ",
    "\u{a0}",
    "\u{202f}",
    "-",
    "–",
    "(",
    ")",
    "%",
    "\n",
    "\n\n",
    "MSEK",
    "SEK",
    "kr",
    "kr.",
    "mio.",
    "mia.",
    "milj.",
    "miljoner",
    "billion",
    "EUR",
    "€",
    "$",
    "USD",
    "£",
    "order",
    "ordre",
    "tilaus",
    "kontrakt",
    "option",
    "up to",
    "upp till",
    "ramavtal",
    "cancelled",
    "* ",
    "å",
    "ö",
    "ä",
    "😀",
    "\u{0}",
    "Ä",
    "ß",
    "İ",
    "Q4",
    "värd",
    "worth",
    "99999999999999999999999999999",
    "0,000",
    "1.800",
    "1,800,000",
];

/// Arbitrary strings never panic.
#[test]
fn arbitrary_text_never_panics() {
    let mut rng = StdRng::seed_from_u64(0x4e45_5833_3438);
    for _ in 0..3000 {
        let mut pieces = |n: usize| {
            let mut s = String::new();
            for _ in 0..n {
                if rng.random_bool(0.2) {
                    let c = char::from_u32(rng.random_range(0..0x2_0000)).unwrap_or('x');
                    s.push(c);
                } else {
                    s.push_str(ALPHABET[rng.random_range(0..ALPHABET.len())]);
                }
            }
            s
        };
        let title = pieces(12);
        let text = pieces(120);
        for home in [Currency::SEK, Currency::EUR, Currency::DKK] {
            for lang in [None, Some("sv"), Some("xx")] {
                let _ = parse_order(&OrderInput {
                    title: &title,
                    text: &text,
                    lang,
                    home_currency: home,
                });
            }
        }
    }
}
