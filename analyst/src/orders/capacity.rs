//! Capacity figures in an announcement (NEX-364): `1,089 MW`, `1 GW`,
//! `1,38 GW`, `450 megawatts`. A wind turbine order's MW is the total rated
//! power of the turbines sold, a proxy for the order's size.
//!
//! This module only finds the figures and reads their numbers; which one is
//! the order's capacity is decided in `parse.rs`, with the same certainty
//! rules as a value. A figure that is the rating of one turbine (`V150-4.2 MW`,
//! `4.5 MW turbines`, `15 MW platform`) is marked so here and never becomes
//! the order's capacity. `MWh`, `GWh`, `MWp`, `MWac` and `MWe` are never read.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// An order's size in rated power.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capacity {
    /// Megawatts (1 GW = 1,000 MW).
    #[serde(with = "super::money::decimal_string")]
    pub mw: Decimal,
}

/// The largest capacity read as an order's (100 GW): a larger figure is a
/// misreading or a market's total, not an order.
const MAX_MW: i64 = 100_000;

/// How a language writes numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    /// `1,089.5`: a comma groups thousands, a point is the decimal.
    English,
    /// `1.089,5`: a point groups thousands, a comma is the decimal.
    Nordic,
}

impl Style {
    /// The style of a lexicon's language.
    pub(crate) fn of(code: &str) -> Style {
        if code == "en" {
            Style::English
        } else {
            Style::Nordic
        }
    }
}

/// One capacity figure in a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Figure {
    /// Byte offsets of the figure (number and unit) in the scanned text.
    pub start: usize,
    pub end: usize,
    /// The figure in MW; `None` when the number cannot be read with
    /// certainty in the language's style.
    pub mw: Option<Decimal>,
    /// The rating of one turbine or platform, never an order.
    pub rating: bool,
}

/// Words after a figure that make it a turbine's or platform's rating; a
/// word ending in `$` matches only exactly (`møller`, never `møllepark`).
/// Words that also name a whole wind farm (`vindkraftverk`, `voimala`) are
/// left out: `300 MW vindkraftverk` is a project's size.
const RATING_WORDS: &[&str] = &[
    "turbin",
    "turbiini",
    "platform",
    "plattform",
    "variant",
    "class",
    "klass",
    "model",
    "rotor",
    "mølle$",
    "møller$",
    "vindmølle$",
    "vindmøller$",
    "generator",
    "nacelle",
];

fn is_rating_word(word: &str) -> bool {
    RATING_WORDS.iter().any(|r| match r.strip_suffix('$') {
        Some(exact) => word == exact,
        None => word.starts_with(r),
    })
}

/// Words that may stand between two coordinated ratings
/// (`2 MW and 4 MW platform turbines`).
const JOINING: &[&str] = &["and", "or", "og", "och", "eller", "ja", "tai", "&"];

fn unit_scale(word: &str) -> Option<i64> {
    match word {
        "mw" => Some(1),
        "gw" => Some(1_000),
        w if w.starts_with("megawatt") => Some(1),
        w if w.starts_with("gigawatt") => Some(1_000),
        _ => None,
    }
}

fn is_group_space(c: char) -> bool {
    matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}')
}

/// Reads `digits` (digits with `.`, `,` and group spaces) in `style`.
fn read(raw: &str, style: Style) -> Option<Decimal> {
    let text: String = raw.chars().filter(|c| !is_group_space(*c)).collect();
    let (group, decimal) = match style {
        Style::English => (',', '.'),
        Style::Nordic => ('.', ','),
    };
    let mut int = String::new();
    let mut frac = String::new();
    let mut in_frac = false;
    let parts: Vec<&str> = text.split([',', '.']).collect();
    let seps: Vec<char> = text.chars().filter(|c| *c == ',' || *c == '.').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    int.push_str(parts[0]);
    for (sep, part) in seps.iter().zip(&parts[1..]) {
        if in_frac {
            return None;
        }
        if *sep == group {
            if part.len() != 3 {
                return None;
            }
            int.push_str(part);
        } else if *sep == decimal {
            frac.push_str(part);
            in_frac = true;
        } else {
            return None;
        }
    }
    if int.len() > 12 || frac.len() > 6 {
        return None;
    }
    let digits = format!("{int}{frac}");
    let mantissa: i64 = digits.parse().ok()?;
    let scale = u32::try_from(frac.len()).ok()?;
    Some(Decimal::new(mantissa, scale))
}

/// The lower-case letter runs after `at`, with their end offsets, skipping
/// anything that is not a letter or a digit; digits make a run of their own.
fn following_words(text: &str, at: usize, count: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in text[at..].chars() {
        if c.is_alphanumeric() {
            current.extend(c.to_lowercase());
        } else {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
                if out.len() >= count {
                    return out;
                }
            }
            if c == '&' {
                out.push("&".to_owned());
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out.truncate(count);
    out
}

/// True if the words after a figure make it a rating: a rating word, possibly
/// after coordinated figures (`2 MW and 4 MW platform`), before anything else.
fn rating_follows(text: &str, at: usize) -> bool {
    for word in following_words(text, at, 8) {
        if is_rating_word(&word) {
            return true;
        }
        let number = word.chars().all(|c| c.is_ascii_digit());
        if number || unit_scale(&word).is_some() || JOINING.contains(&word.as_str()) {
            continue;
        }
        return false;
    }
    false
}

/// Every capacity figure in `text`.
pub(crate) fn scan(text: &str, style: Style) -> Vec<Figure> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let start = i;
        let before = text[..start].chars().next_back();
        let joined_to_word = before.is_some_and(|c| c.is_alphanumeric());
        let mut end = i;
        let mut j = i;
        let mut group = 0usize;
        let mut groups = 0usize;
        while j < bytes.len() {
            let c = text[j..].chars().next().unwrap_or(' ');
            let next = &text[j + c.len_utf8()..];
            if c.is_ascii_digit() {
                end = j + 1;
                j += 1;
                group += 1;
            } else if ((c == ',' || c == '.')
                && next.chars().next().is_some_and(|n| n.is_ascii_digit()))
                || (is_group_space(c)
                    && (if groups == 0 { group <= 3 } else { group == 3 })
                    && next.len() >= 3
                    && next.as_bytes()[..3].iter().all(u8::is_ascii_digit)
                    && !next.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
            {
                j += c.len_utf8();
                group = 0;
                groups += 1;
            } else {
                break;
            }
        }
        let number = &text[start..end];
        let mut k = end;
        if text[k..].starts_with('+') {
            k += 1;
        }
        while let Some(c) = text[k..].chars().next() {
            if is_group_space(c) {
                k += c.len_utf8();
            } else {
                break;
            }
        }
        let unit_end = text[k..]
            .char_indices()
            .find(|(_, c)| !c.is_alphabetic())
            .map_or(text.len(), |(o, _)| k + o);
        let unit = text[k..unit_end].to_lowercase();
        i = end.max(start + 1);
        if joined_to_word {
            continue;
        }
        let Some(scale) = unit_scale(&unit) else {
            continue;
        };
        let model = matches!(before, Some('-'))
            && text[..start]
                .chars()
                .rev()
                .nth(1)
                .is_some_and(|c| c.is_alphanumeric());
        let mw = read(number, style)
            .and_then(|n| n.checked_mul(Decimal::from(scale)))
            .filter(|mw| *mw > Decimal::ZERO && *mw <= Decimal::from(MAX_MW))
            .map(|mw| mw.normalize());
        out.push(Figure {
            start,
            end: unit_end,
            mw,
            rating: model || rating_follows(text, unit_end),
        });
        i = unit_end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mw(text: &str, style: Style) -> Vec<(Option<String>, bool)> {
        scan(text, style)
            .into_iter()
            .map(|f| (f.mw.map(|d| d.to_string()), f.rating))
            .collect()
    }

    fn one(value: &str) -> Vec<(Option<String>, bool)> {
        vec![(Some(value.to_owned()), false)]
    }

    #[test]
    fn units_and_numbers_by_language() {
        assert_eq!(
            mw("receives 1,089 MW onshore order", Style::English),
            one("1089")
        );
        assert_eq!(mw("får 1.089 MW-ordre", Style::Nordic), one("1089"));
        assert_eq!(mw("a 1.38 GW order", Style::English), one("1380"));
        assert_eq!(mw("en 1,38 GW-ordre", Style::Nordic), one("1380"));
        assert_eq!(mw("1 GW order in Norway", Style::English), one("1000"));
        assert_eq!(mw("får 1 GW-ordre i Norge", Style::Nordic), one("1000"));
        assert_eq!(mw("for 450 megawatts", Style::English), one("450"));
        assert_eq!(mw("yhteensä 230 megawattia", Style::Nordic), one("230"));
        assert_eq!(
            mw("two orders for a total of 97 MW", Style::English),
            one("97")
        );
    }

    #[test]
    fn energy_and_other_kinds_of_capacity_are_never_read() {
        for text in [
            "produce 400 MWh a year",
            "3.2 GWh of storage",
            "a 50 MWp solar park",
            "40 MWac and 52 MWe",
        ] {
            assert!(scan(text, Style::English).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_turbine_rating_is_marked() {
        assert_eq!(
            mw("113 MW order with V150-4.2 MW turbines", Style::English),
            vec![(Some("113".into()), false), (Some("4.2".into()), true)]
        );
        assert_eq!(
            mw("25 V150-4.5 MW turbines", Style::English),
            vec![(Some("4.5".into()), true)]
        );
        assert_eq!(
            mw("4.5 MW turbines", Style::English),
            vec![(Some("4.5".into()), true)]
        );
        assert_eq!(
            mw("the 15 MW platform", Style::English),
            vec![(Some("15".into()), true)]
        );
        assert_eq!(
            mw(
                "37 MW order in Italy for 2 MW and 4 MW platform turbines",
                Style::English
            ),
            vec![
                (Some("37".into()), false),
                (Some("2".into()), true),
                (Some("4".into()), true)
            ]
        );
        assert_eq!(
            mw("onshore 7+ MW variants", Style::English),
            vec![(Some("7".into()), true)]
        );
        assert_eq!(
            mw("V164-8.0 MW", Style::English),
            vec![(Some("8".into()), true)]
        );
    }

    #[test]
    fn a_wind_farm_is_not_a_rating() {
        assert_eq!(mw("ett 300 MW vindkraftverk", Style::Nordic), one("300"));
        assert_eq!(mw("en 300 MW møllepark", Style::Nordic), one("300"));
        assert_eq!(
            mw("216 stk. 2,0 MW-møller", Style::Nordic),
            vec![(Some("2".into()), true)]
        );
    }

    #[test]
    fn a_year_before_a_figure_is_not_a_thousands_group() {
        assert_eq!(
            mw("in 2023 450 MW were ordered", Style::English),
            one("450")
        );
        assert_eq!(mw("i alt 1 200 MW", Style::Nordic), one("1200"));
    }

    #[test]
    fn an_unclear_number_has_no_figure() {
        assert_eq!(mw("1,5 MW", Style::English), vec![(None, false)]);
        assert_eq!(mw("1.5.3 MW", Style::English), vec![(None, false)]);
        assert_eq!(mw("0 MW", Style::English), vec![(None, false)]);
        assert_eq!(mw("200000 MW", Style::English), vec![(None, false)]);
    }
}
