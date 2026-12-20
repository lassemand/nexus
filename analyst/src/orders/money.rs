//! Amounts of money in release text: numbers in the Nordic and English
//! formats, scale words (`MSEK`, `miljoner`, `mia.`, `milj.`, `billion`) and
//! currencies (codes, symbols, `kr`/`kronor`, `euroa`).
//!
//! The scanner is strict on purpose: a number it cannot read with certainty
//! comes back as [`Num::Unclear`] (both readings kept) or [`Num::Invalid`],
//! never as a guess. A separator followed by exactly three digits is a
//! thousands separator only when the rest of the number agrees (`1.800.000`,
//! `1 800 000`, `1.800,5`); a lone `1,800` or `1.950` is unclear.

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An ISO 4217 currency code, three upper-case ASCII letters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Currency([u8; 3]);

impl Currency {
    /// Swedish krona.
    pub const SEK: Currency = Currency(*b"SEK");
    /// Danish krone.
    pub const DKK: Currency = Currency(*b"DKK");
    /// Norwegian krone.
    pub const NOK: Currency = Currency(*b"NOK");
    /// Icelandic króna.
    pub const ISK: Currency = Currency(*b"ISK");
    /// Euro.
    pub const EUR: Currency = Currency(*b"EUR");
    /// US dollar.
    pub const USD: Currency = Currency(*b"USD");
    /// Pound sterling.
    pub const GBP: Currency = Currency(*b"GBP");

    /// The currency with this code, upper- or lower-case; `None` unless it is
    /// three ASCII letters.
    pub fn new(code: &str) -> Option<Currency> {
        let bytes = code.as_bytes();
        if bytes.len() != 3 || !bytes.iter().all(u8::is_ascii_alphabetic) {
            return None;
        }
        Some(Currency([
            bytes[0].to_ascii_uppercase(),
            bytes[1].to_ascii_uppercase(),
            bytes[2].to_ascii_uppercase(),
        ]))
    }

    /// The code, for example `SEK`.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("built from ASCII letters only")
    }

    /// True for the currencies written `kr`/`kronor`/`kroner`.
    pub fn is_krona(&self) -> bool {
        matches!(
            *self,
            Currency::SEK | Currency::DKK | Currency::NOK | Currency::ISK
        )
    }
}

impl fmt::Debug for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Currency {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Currency {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = String::deserialize(deserializer)?;
        Currency::new(&code)
            .ok_or_else(|| serde::de::Error::custom(format!("not a currency code: {code}")))
    }
}

/// An amount in one currency. Serialised with the amount as a decimal
/// string (`"20000000"`), never a float.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    /// The amount, in whole units of the currency (not millions).
    #[serde(with = "decimal_string")]
    pub amount: Decimal,
    /// The currency.
    pub currency: Currency,
}

/// The unit of an order's size and of a company's limits: a currency, or
/// `MW` for an order that states the rated power sold rather than a value
/// (NEX-364). Written as the currency's ISO code or `MW`. The code treats
/// every unit alike: sizes are compared only in the same unit, or converted
/// between currencies with the limits' fixed rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unit {
    /// A currency.
    Currency(Currency),
    /// Megawatts of capacity.
    Mw,
}

impl Unit {
    /// The unit as stored and shown: `SEK`, `DKK`, ... or `MW`.
    pub fn as_str(&self) -> &str {
        match self {
            Unit::Currency(currency) => currency.as_str(),
            Unit::Mw => "MW",
        }
    }

    /// The unit written `code`: `MW`, or a currency's ISO code.
    pub fn parse(code: &str) -> Option<Unit> {
        if code == "MW" {
            return Some(Unit::Mw);
        }
        Currency::new(code).map(Unit::Currency)
    }

    /// The currency, for a unit that is one.
    pub fn currency(&self) -> Option<Currency> {
        match self {
            Unit::Currency(currency) => Some(*currency),
            Unit::Mw => None,
        }
    }
}

impl std::fmt::Display for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Unit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Unit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Unit, D::Error> {
        let code = String::deserialize(deserializer)?;
        Unit::parse(&code).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "'{code}' is not a unit: an ISO currency code like SEK, or MW"
            ))
        })
    }
}

/// An order's size: a number and its unit, a currency or `MW`. Serialised
/// with the amount as a decimal string (`{"amount": "20000000", "unit":
/// "SEK"}`), never a float.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quantity {
    /// The number, in whole units (not millions).
    #[serde(with = "decimal_string")]
    pub amount: Decimal,
    /// Its unit.
    pub unit: Unit,
}

impl From<Money> for Quantity {
    fn from(money: Money) -> Quantity {
        Quantity {
            amount: money.amount,
            unit: Unit::Currency(money.currency),
        }
    }
}

pub(crate) mod decimal_string {
    use std::str::FromStr;

    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.normalize().to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Decimal::from_str(raw.trim()).map_err(serde::de::Error::custom)
    }
}

pub(crate) mod optional_decimal_string {
    use std::str::FromStr;

    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Decimal>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_some(&value.normalize().to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Decimal>, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        raw.map(|raw| Decimal::from_str(raw.trim()).map_err(serde::de::Error::custom))
            .transpose()
    }
}

/// A number as read from the text, already multiplied by its scale word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Num {
    /// Read with certainty; above zero.
    Exact(Decimal),
    /// A lone separator before exactly three digits: the thousands reading
    /// and the decimal reading.
    Unclear(Decimal, Decimal),
    /// Unreadable, zero, negative or too large.
    Invalid,
}

/// The currency of a mention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cur {
    Known(Currency),
    /// Written in a way that does not name one currency (`$` without `USD`
    /// in the text, `kr` for a company outside the krona countries).
    Unknown,
}

/// An amount of money found in one sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mention {
    /// Byte offset of the first token of the mention (currency or number).
    pub start: usize,
    /// Byte offset just past its last token.
    pub end: usize,
    pub num: Num,
    pub currency: Cur,
    /// The lower end of a range (`20 till 40 MSEK`).
    pub range: bool,
}

/// What the scanner needs to know about the release as a whole.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoneyContext {
    /// What `kr`/`kronor` means.
    pub home: Currency,
    /// The text names `USD` (or US dollars), so a bare `$` or `dollar` is USD.
    pub usd_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Num {
        groups: Vec<(usize, usize)>,
        seps: Vec<char>,
    },
    Word(String),
    Sym(char),
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
    space_before: bool,
}

fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{a0}' | '\u{202f}' | '\u{2009}' | '\u{2007}')
}

fn is_group_space(c: char) -> bool {
    matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}' | '\u{2007}')
}

fn tokenize(s: &str) -> Vec<Tok> {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let byte_at = |i: usize| chars.get(i).map(|(b, _)| *b).unwrap_or(s.len());
    let digit_run = |from: usize| {
        let mut j = from;
        while j < chars.len() && chars[j].1.is_ascii_digit() {
            j += 1;
        }
        j
    };
    let mut toks = Vec::new();
    let mut i = 0;
    let mut space_before = true;
    while i < chars.len() {
        let c = chars[i].1;
        if is_space(c) {
            space_before = true;
            i += 1;
            continue;
        }
        let start = byte_at(i);
        if c.is_ascii_digit() {
            let mut groups = vec![(i, digit_run(i))];
            let mut seps = Vec::new();
            let mut j = groups[0].1;
            while j + 1 < chars.len() && chars[j + 1].1.is_ascii_digit() {
                let sep = chars[j].1;
                let next_end = digit_run(j + 1);
                if matches!(sep, '.' | ',') {
                    groups.push((j + 1, next_end));
                    seps.push(sep);
                    j = next_end;
                } else if is_group_space(sep) {
                    let first_len = groups[0].1 - groups[0].0;
                    let grouped_so_far = seps.iter().all(|s| is_group_space(*s));
                    if next_end - (j + 1) == 3 && first_len <= 3 && grouped_so_far {
                        groups.push((j + 1, next_end));
                        seps.push(' ');
                        j = next_end;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            let groups = groups
                .into_iter()
                .map(|(a, b)| (byte_at(a), byte_at(b)))
                .collect();
            toks.push(Tok {
                kind: TokKind::Num { groups, seps },
                start,
                end: byte_at(j),
                space_before,
            });
            i = j;
        } else if c.is_alphabetic() {
            let mut j = i;
            while j < chars.len() && chars[j].1.is_alphabetic() {
                j += 1;
            }
            let word = s[start..byte_at(j)].to_lowercase();
            toks.push(Tok {
                kind: TokKind::Word(word),
                start,
                end: byte_at(j),
                space_before,
            });
            i = j;
        } else {
            toks.push(Tok {
                kind: TokKind::Sym(c),
                start,
                end: byte_at(i + 1),
                space_before,
            });
            i += 1;
        }
        space_before = false;
    }
    toks
}

const MAX_DIGITS: usize = 28;

fn decimal_of(int_digits: &str, frac_digits: &str) -> Option<Decimal> {
    if int_digits.len() + frac_digits.len() > MAX_DIGITS {
        return None;
    }
    let mut mantissa: i128 = 0;
    for b in int_digits.bytes().chain(frac_digits.bytes()) {
        mantissa = mantissa
            .checked_mul(10)?
            .checked_add(i128::from(b - b'0'))?;
    }
    let scale = u32::try_from(frac_digits.len()).ok()?;
    Decimal::try_from_i128_with_scale(mantissa, scale).ok()
}

/// Reads the digits of a number token; amounts are not scaled yet.
fn read_number(s: &str, groups: &[(usize, usize)], seps: &[char]) -> Num {
    let digits: Vec<&str> = groups.iter().map(|(a, b)| &s[*a..*b]).collect();
    let first = digits[0];
    if first.len() > 1 && first.starts_with('0') && !seps.is_empty() && seps[0] == ' ' {
        return Num::Invalid;
    }
    let exact = |d: Option<Decimal>| d.map(Num::Exact).unwrap_or(Num::Invalid);
    let thousands_ok = |gs: &[&str]| {
        !gs.is_empty() && (1..=3).contains(&gs[0].len()) && gs[1..].iter().all(|g| g.len() == 3)
    };
    if seps.is_empty() {
        if first.len() > 1 && first.starts_with('0') {
            return Num::Invalid;
        }
        return exact(decimal_of(first, ""));
    }
    let last = *seps.last().expect("checked non-empty");
    let all_same = seps.iter().all(|c| *c == last);
    if all_same {
        if last == ' ' {
            return exact(decimal_of(&digits.concat(), ""));
        }
        if seps.len() >= 2 {
            if thousands_ok(&digits) {
                return exact(decimal_of(&digits.concat(), ""));
            }
            return Num::Invalid;
        }
        let frac = digits[1];
        if frac.len() == 3 && (1..=3).contains(&first.len()) && first != "0" {
            let thousands = decimal_of(&digits.concat(), "");
            let decimal = decimal_of(first, frac);
            return match (thousands, decimal) {
                (Some(t), Some(d)) => Num::Unclear(t, d),
                _ => Num::Invalid,
            };
        }
        if first.len() > 1 && first.starts_with('0') {
            return Num::Invalid;
        }
        return exact(decimal_of(first, frac));
    }
    let (body, frac) = digits.split_at(digits.len() - 1);
    let others = &seps[..seps.len() - 1];
    let other = others[0];
    if !others.iter().all(|c| *c == other) || !thousands_ok(body) || frac[0].len() == 3 {
        return Num::Invalid;
    }
    exact(decimal_of(&body.concat(), frac[0]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurWord {
    Code(Currency),
    Krona,
    Dollar,
}

const MILLION: i64 = 1_000_000;
const BILLION: i64 = 1_000_000_000;
const THOUSAND: i64 = 1_000;

/// A scale word, a currency word, or both in one (`MSEK`, `mkr`, `Me`).
fn unit_word(word: &str) -> Option<(Option<i64>, Option<CurWord>)> {
    let code = |c: &str| Currency::new(c).map(CurWord::Code);
    let scale = match word {
        "m" | "mn" | "mln" | "mio" | "mill" | "million" | "millions" | "miljon" | "miljoner"
        | "miljonen" | "millioner" | "millionen" | "milj" | "miljoonaa" | "miljoonan"
        | "miljoona" | "miljoonaan" | "miljoonalla" | "miljoonasta" => Some(MILLION),
        "bn" | "billion" | "billions" | "miljard" | "miljarder" | "miljarden" | "milliard"
        | "milliarder" | "mia" | "mdr" | "md" | "mrd" | "miljardia" | "miljardin"
        | "miljardiin" | "miljardi" => Some(BILLION),
        "t" | "tusen" | "tusind" | "thousand" | "thousands" | "tuhatta" | "tuhannen" => {
            Some(THOUSAND)
        }
        _ => None,
    };
    if let Some(scale) = scale {
        return Some((Some(scale), None));
    }
    if let Some(cur) = currency_word(word) {
        return Some((None, Some(cur)));
    }
    match word {
        "mkr" => return Some((Some(MILLION), Some(CurWord::Krona))),
        "mdkr" | "mdrkr" => return Some((Some(BILLION), Some(CurWord::Krona))),
        "tkr" => return Some((Some(THOUSAND), Some(CurWord::Krona))),
        "me" => return Some((Some(MILLION), code("EUR"))),
        _ => {}
    }
    if word.len() == 4 && word.is_ascii() {
        let (head, tail) = word.split_at(1);
        let scale = match head {
            "m" => Some(MILLION),
            "t" | "k" => Some(THOUSAND),
            "b" => Some(BILLION),
            _ => None,
        };
        if let (Some(scale), Some(cur)) = (scale, known_code(tail)) {
            return Some((Some(scale), Some(CurWord::Code(cur))));
        }
        let (head, tail) = word.split_at(3);
        if tail == "m" {
            if let Some(cur) = known_code(head) {
                return Some((Some(MILLION), Some(CurWord::Code(cur))));
            }
        }
    }
    if word.len() == 5 && word.is_ascii() {
        let (head, tail) = word.split_at(3);
        if tail == "bn" {
            if let Some(cur) = known_code(head) {
                return Some((Some(BILLION), Some(CurWord::Code(cur))));
            }
        }
        let (head, tail) = word.split_at(2);
        if head == "md" {
            if let Some(cur) = known_code(tail) {
                return Some((Some(BILLION), Some(CurWord::Code(cur))));
            }
        }
    }
    None
}

const CODES: &[&str] = &[
    "sek", "nok", "dkk", "isk", "eur", "usd", "gbp", "chf", "aud", "cad", "pln", "jpy", "cny",
    "nzd", "sgd", "inr", "brl", "zar", "hkd",
];

fn known_code(word: &str) -> Option<Currency> {
    CODES.contains(&word).then(|| Currency::new(word)).flatten()
}

fn currency_word(word: &str) -> Option<CurWord> {
    if let Some(cur) = known_code(word) {
        return Some(CurWord::Code(cur));
    }
    match word {
        "kr" | "kronor" | "kroner" | "kronur" | "krona" | "krone" | "kronen" => {
            Some(CurWord::Krona)
        }
        "euro" | "euros" | "euroa" | "euron" | "euroon" | "eurolla" => {
            Some(CurWord::Code(Currency::EUR))
        }
        "dollar" | "dollars" | "dollaria" | "dollarin" | "dollareita" => Some(CurWord::Dollar),
        "pund" | "pound" | "pounds" | "punta" => Some(CurWord::Code(Currency::GBP)),
        _ => None,
    }
}

fn symbol_currency(c: char) -> Option<CurWord> {
    match c {
        '€' => Some(CurWord::Code(Currency::EUR)),
        '£' => Some(CurWord::Code(Currency::GBP)),
        '$' => Some(CurWord::Dollar),
        _ => None,
    }
}

fn word_number(word: &str) -> Option<i64> {
    Some(match word {
        "en" | "ett" | "et" | "one" | "yksi" | "yhden" => 1,
        "två" | "two" | "kaksi" | "kahden" => 2,
        "tre" | "three" | "kolme" | "kolmen" => 3,
        "fyra" | "fire" | "four" | "neljä" | "neljän" => 4,
        "fem" | "five" | "viisi" | "viiden" => 5,
        "sex" | "seks" | "six" | "kuusi" | "kuuden" => 6,
        "sju" | "syv" | "seven" | "seitsemän" => 7,
        "åtta" | "otte" | "eight" | "kahdeksan" => 8,
        "nio" | "ni" | "nine" | "yhdeksän" => 9,
        "tio" | "ti" | "ten" | "kymmenen" => 10,
        _ => return None,
    })
}

fn scale_num(num: Num, scale: i64) -> Num {
    let factor = Decimal::from(scale);
    let positive = |d: Decimal| d > Decimal::ZERO;
    match num {
        Num::Exact(d) => match d.checked_mul(factor) {
            Some(v) if positive(v) => Num::Exact(v),
            _ => Num::Invalid,
        },
        Num::Unclear(a, b) => match (a.checked_mul(factor), b.checked_mul(factor)) {
            (Some(a), Some(b)) if positive(a) && positive(b) => Num::Unclear(a, b),
            _ => Num::Invalid,
        },
        Num::Invalid => Num::Invalid,
    }
}

fn word_at(toks: &[Tok], i: usize) -> Option<&str> {
    match toks.get(i).map(|t| &t.kind) {
        Some(TokKind::Word(w)) => Some(w.as_str()),
        _ => None,
    }
}

fn sym_at(toks: &[Tok], i: usize) -> Option<char> {
    match toks.get(i).map(|t| &t.kind) {
        Some(TokKind::Sym(c)) => Some(*c),
        _ => None,
    }
}

/// The scale and currency written after a number starting at token `k`, and
/// the index just past them.
fn units_after(toks: &[Tok], mut k: usize) -> (Option<i64>, Option<CurWord>, usize) {
    let mut scale = None;
    let mut cur = None;
    for _ in 0..2 {
        let Some(word) = word_at(toks, k) else {
            if cur.is_none() {
                if let Some(c) = sym_at(toks, k).and_then(symbol_currency) {
                    cur = Some(c);
                    k += 1;
                }
            }
            break;
        };
        let national = match word {
            "svenska" | "swedish" => Some(Currency::SEK),
            "danske" | "danish" | "danska" => Some(Currency::DKK),
            "norske" | "norska" | "norwegian" => Some(Currency::NOK),
            _ => None,
        };
        if let (Some(national), None) = (national, cur) {
            if matches!(
                word_at(toks, k + 1).and_then(currency_word),
                Some(CurWord::Krona)
            ) {
                cur = Some(CurWord::Code(national));
                k += 2;
                break;
            }
        }
        let Some((s, c)) = unit_word(word) else { break };
        if (s.is_some() && scale.is_some()) || (c.is_some() && cur.is_some()) {
            break;
        }
        if s.is_some() && cur.is_some() {
            break;
        }
        scale = scale.or(s);
        cur = cur.or(c);
        k += 1;
        if sym_at(toks, k) == Some('.') && !toks[k].space_before {
            k += 1;
        }
        if cur.is_some() {
            break;
        }
    }
    (scale, cur, k)
}

/// The currency (and scale, for `MSEK 280`) written just before token `i`,
/// and the index of its first token.
fn units_before(toks: &[Tok], i: usize) -> (Option<i64>, Option<CurWord>, usize) {
    if i == 0 {
        return (None, None, i);
    }
    if let Some(c) = sym_at(toks, i - 1).and_then(symbol_currency) {
        if c == CurWord::Dollar && i >= 2 {
            if let Some(word) = word_at(toks, i - 2) {
                let code = match word {
                    "us" | "usd" => Some(Currency::USD),
                    "c" | "cad" => Currency::new("CAD"),
                    "a" | "aud" => Currency::new("AUD"),
                    _ => None,
                };
                if let Some(code) = code {
                    return (None, Some(CurWord::Code(code)), i - 2);
                }
            }
        }
        return (None, Some(c), i - 1);
    }
    if let Some(word) = word_at(toks, i - 1) {
        if let Some(cur) = known_code(word) {
            return (None, Some(CurWord::Code(cur)), i - 1);
        }
        if let Some((Some(scale), Some(CurWord::Code(cur)))) = unit_word(word) {
            return (Some(scale), Some(CurWord::Code(cur)), i - 1);
        }
    }
    (None, None, i)
}

fn resolve(cur: CurWord, ctx: &MoneyContext) -> Cur {
    match cur {
        CurWord::Code(c) => Cur::Known(c),
        CurWord::Krona if ctx.home.is_krona() => Cur::Known(ctx.home),
        CurWord::Krona => Cur::Unknown,
        CurWord::Dollar if ctx.usd_named => Cur::Known(Currency::USD),
        CurWord::Dollar => Cur::Unknown,
    }
}

fn number_at(s: &str, toks: &[Tok], i: usize) -> Option<Num> {
    match &toks[i].kind {
        TokKind::Num { groups, seps } => Some(read_number(s, groups, seps)),
        TokKind::Word(w) => {
            let n = word_number(w)?;
            let next_is_scale = matches!(
                word_at(toks, i + 1).and_then(unit_word),
                Some((Some(scale), _)) if scale >= MILLION
            );
            next_is_scale.then(|| Num::Exact(Decimal::from(n)))
        }
        TokKind::Sym(_) => None,
    }
}

fn is_negative(toks: &[Tok], i: usize) -> bool {
    let Some(sign) = sym_at(toks, i.wrapping_sub(1)).filter(|_| i >= 1) else {
        return false;
    };
    if !matches!(sign, '-' | '−' | '–') || toks[i].space_before {
        return false;
    }
    match toks.get(i.wrapping_sub(2)).filter(|_| i >= 2) {
        None => true,
        Some(prev) => {
            !matches!(prev.kind, TokKind::Num { .. })
                && (toks[i - 1].space_before
                    || prev.end < toks[i - 1].start
                    || matches!(prev.kind, TokKind::Sym('(')))
        }
    }
}

const RANGE_WORDS: &[&str] = &["till", "to", "and", "och", "og", "ja", "til"];

/// Every amount of money in `s`, in order.
pub(crate) fn scan(s: &str, ctx: &MoneyContext) -> Vec<Mention> {
    let toks = tokenize(s);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let Some(num) = number_at(s, &toks, i) else {
            i += 1;
            continue;
        };
        if sym_at(&toks, i + 1) == Some('%') {
            i += 1;
            continue;
        }
        let negative = is_negative(&toks, i);
        let (pre_scale, pre_cur, first) = units_before(&toks, i);
        let (mut scale, mut cur, mut next) = units_after(&toks, i + 1);
        let mut range = false;
        let mut end_tok = next.saturating_sub(1).max(i);
        if scale.is_none() && cur.is_none() && pre_scale.is_none() {
            let connector = matches!(sym_at(&toks, i + 1), Some('-' | '–' | '—'))
                || word_at(&toks, i + 1).is_some_and(|w| RANGE_WORDS.contains(&w));
            if connector && matches!(toks.get(i + 2).map(|t| &t.kind), Some(TokKind::Num { .. })) {
                let (s2, c2, n2) = units_after(&toks, i + 3);
                if s2.is_some() || c2.is_some() {
                    let upper = number_at(s, &toks, i + 2);
                    let lower_ok = match (num, upper) {
                        (Num::Exact(a), Some(Num::Exact(b))) => a < b,
                        _ => true,
                    };
                    if lower_ok {
                        scale = s2;
                        cur = c2;
                        next = n2;
                        range = true;
                        end_tok = n2.saturating_sub(1);
                    }
                }
            }
        }
        let currency = cur.or(pre_cur);
        let Some(currency) = currency else {
            i += 1;
            continue;
        };
        let scale = scale.or(pre_scale).unwrap_or(1);
        let num = if negative {
            Num::Invalid
        } else {
            scale_num(num, scale)
        };
        out.push(Mention {
            start: toks[first].start,
            end: toks[end_tok].end,
            num,
            currency: resolve(currency, ctx),
            range,
        });
        i = next.max(i + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn ctx(home: Currency) -> MoneyContext {
        MoneyContext {
            home,
            usd_named: false,
        }
    }

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("test decimal")
    }

    fn one(s: &str, home: Currency) -> (Num, Cur) {
        let found = scan(s, &ctx(home));
        assert_eq!(found.len(), 1, "{s}: {found:?}");
        (found[0].num, found[0].currency)
    }

    fn exact(s: &str, home: Currency) -> (Decimal, Currency) {
        match one(s, home) {
            (Num::Exact(v), Cur::Known(c)) => (v, c),
            other => panic!("{s}: {other:?}"),
        }
    }

    #[test]
    fn reads_the_number_formats() {
        let sek = Currency::SEK;
        assert_eq!(exact("värd 1,8 MSEK", sek), (d("1800000"), sek));
        assert_eq!(exact("worth SEK 1.8 million", sek), (d("1800000"), sek));
        assert_eq!(exact("1 800 000 SEK", sek), (d("1800000"), sek));
        assert_eq!(exact("1\u{a0}800\u{a0}000 SEK", sek), (d("1800000"), sek));
        assert_eq!(
            exact("1\u{202f}800\u{202f}000 kr", sek),
            (d("1800000"), sek)
        );
        assert_eq!(exact("DKK 1.800.000", sek), (d("1800000"), Currency::DKK));
        assert_eq!(exact("USD 1,800,000", sek), (d("1800000"), Currency::USD));
        assert_eq!(exact("1 351,4 MSEK", sek), (d("1351400000"), sek));
        assert_eq!(exact("1.800,5 TSEK", sek), (d("1800500"), sek));
    }

    #[test]
    fn a_lone_separator_before_three_digits_is_unclear() {
        let (num, _) = one("1.950 mio. kr.", Currency::DKK);
        assert_eq!(num, Num::Unclear(d("1950000000"), d("1950000")));
        let (num, _) = one("EUR 1,800 million", Currency::EUR);
        assert!(matches!(num, Num::Unclear(..)));
        assert!(matches!(one("1.80.000 SEK", Currency::SEK).0, Num::Invalid));
    }

    #[test]
    fn reads_the_units() {
        let sek = Currency::SEK;
        let dkk = Currency::DKK;
        let eur = Currency::EUR;
        assert_eq!(exact("20 MSEK", sek), (d("20000000"), sek));
        assert_eq!(exact("MSEK 280", sek), (d("280000000"), sek));
        assert_eq!(exact("20 SEKm", sek), (d("20000000"), sek));
        assert_eq!(exact("SEK 150m", sek), (d("150000000"), sek));
        assert_eq!(exact("20 mkr", sek), (d("20000000"), sek));
        assert_eq!(exact("1,5 mdkr", sek), (d("1500000000"), sek));
        assert_eq!(exact("20 miljoner kronor", sek), (d("20000000"), sek));
        assert_eq!(
            exact("1,1 miljarder svenska kronor", dkk),
            (d("1100000000"), sek)
        );
        assert_eq!(exact("20 mio. kr.", dkk), (d("20000000"), dkk));
        assert_eq!(exact("EUR 2,2 mia.", dkk), (d("2200000000"), eur));
        assert_eq!(exact("10 milj. euroa", eur), (d("10000000"), eur));
        assert_eq!(
            exact("10,4 miljoonan euron arvosta", eur),
            (d("10400000"), eur)
        );
        assert_eq!(exact("53 Me", eur), (d("53000000"), eur));
        assert_eq!(exact("8 MEUR", sek), (d("8000000"), eur));
        assert_eq!(exact("1 MUSD", sek), (d("1000000"), Currency::USD));
        assert_eq!(exact("SEK 10.1 billion", sek), (d("10100000000"), sek));
        assert_eq!(exact("1,2 miljard kronor", sek), (d("1200000000"), sek));
        assert_eq!(exact("500 TSEK", sek), (d("500000"), sek));
        assert_eq!(exact("€527 million", sek), (d("527000000"), eur));
        assert_eq!(exact("GBP 297M", sek), (d("297000000"), Currency::GBP));
        assert_eq!(exact("en milliard kroner", dkk), (d("1000000000"), dkk));
    }

    #[test]
    fn krona_and_dollar_need_context() {
        assert_eq!(one("20 mio. kr.", Currency::EUR).1, Cur::Unknown);
        assert_eq!(one("$ 228 000", Currency::SEK).1, Cur::Unknown);
        assert_eq!(
            one("51,2 miljoonaa dollaria", Currency::EUR).1,
            Cur::Unknown
        );
        assert_eq!(exact("USD $228 000", Currency::SEK).1, Currency::USD);
        let named = MoneyContext {
            home: Currency::SEK,
            usd_named: true,
        };
        assert_eq!(
            scan("$228 000", &named)[0].currency,
            Cur::Known(Currency::USD)
        );
    }

    #[test]
    fn ranges_take_the_unit_of_their_upper_end() {
        let found = scan("värt 20 till 40 MSEK", &ctx(Currency::SEK));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].num, Num::Exact(d("20000000")));
        assert!(found[0].range);
        let found = scan("between EUR 50 and 80 million", &ctx(Currency::NOK));
        assert_eq!(found[0].num, Num::Exact(d("50000000")));
        assert_eq!(found[0].currency, Cur::Known(Currency::EUR));
        let found = scan("400–600 miljoner kronor", &ctx(Currency::SEK));
        assert_eq!(found[0].num, Num::Exact(d("400000000")));
    }

    #[test]
    fn zero_negative_and_overflow_are_invalid() {
        assert_eq!(one("0 MSEK", Currency::SEK).0, Num::Invalid);
        assert_eq!(one("resultat -3,2 MSEK", Currency::SEK).0, Num::Invalid);
        assert_eq!(
            one("99999999999999999999999 billion SEK", Currency::SEK).0,
            Num::Invalid
        );
        assert_eq!(
            one("999999999999999999999999999999999 SEK", Currency::SEK).0,
            Num::Invalid
        );
    }

    #[test]
    fn ignores_numbers_without_a_currency() {
        assert!(scan("2025 och 15 procent, 1 500 anställda", &ctx(Currency::SEK)).is_empty());
        assert!(scan("ökade med 40 %", &ctx(Currency::SEK)).is_empty());
    }
}
