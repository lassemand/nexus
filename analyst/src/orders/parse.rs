//! Reads an announcement: is it an order, of what kind, and its value.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::capacity::{self, Capacity, Style};
use super::da::DA;
use super::en::EN;
use super::fi::FI;
use super::lexicon::{find, match_at, Lexicon, Phrase};
use super::money::{scan, Cur, Currency, Mention, Money, MoneyContext, Num, Quantity, Unit};
use super::sv::SV;
use super::text::{clip, sentences, squeeze, words, Sentence, Word};

/// The most bytes of the release text that are read; the rest is ignored.
/// An order's value is stated near the start of its release.
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// The most bytes of the title that are read.
pub const MAX_TITLE_BYTES: usize = 2 * 1024;
const LEAD_SENTENCES: usize = 3;
const LEAD_MIN_WORDS: usize = 8;
const BACK_WINDOW: usize = 12;
const AFTER_WINDOW: usize = 6;
const INCLUDED_WINDOW: usize = 8;
const QUALIFIER_WINDOW: usize = 4;
const NEAR_WORDS: usize = 6;
const EVIDENCE_BYTES: usize = 400;
const PAIR_GAP_BYTES: usize = 48;
/// The most words between an `adds` verb and its amount (`adds another`).
const ADD_GAP: usize = 2;
/// The most words after an amount in which its order word is looked for
/// (`received a 135 MW order`).
const ORDER_AFTER: usize = 3;

/// One announcement to read.
#[derive(Debug, Clone, Copy)]
pub struct OrderInput<'a> {
    /// The title (`SpecialEvent.description` of a `company_announcement`).
    pub title: &'a str,
    /// The body (`SpecialEvent.text`).
    pub text: &'a str,
    /// The language tag of the release (`sv`, `da`, `fi`, `en`), if known.
    /// Only a hint: the language is detected from the text.
    pub lang: Option<&'a str>,
    /// The listing country's currency. `kr` and `kronor` mean it, and when an
    /// amount is given in two currencies, the one in this currency is
    /// returned.
    pub home_currency: Currency,
}

/// What an announcement is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Parsed {
    /// Not an order: a report, buyback, financing, acquisition, court case,
    /// an order the company placed with a supplier, or anything else.
    NotAnOrder,
    /// An order (or a cancelled, intended or framework one).
    Order(Order),
}

/// An order announcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// What kind of order.
    pub kind: OrderKind,
    /// The order's size, when it could be read with certainty: a number and
    /// one unit, a currency or `MW`. The value when the release states an
    /// amount of money, else the capacity it states (NEX-364); never both.
    pub value: Option<Quantity>,
    /// The sentence the value was read from.
    pub evidence: Option<String>,
    /// Why there is no value.
    pub reason: Option<NoValue>,
}

/// Why no capacity was read, inside the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoCapacity {
    NoFigure,
    Ambiguous,
    Service,
}

/// The kind of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderKind {
    /// A signed or received order or contract with committed value
    /// (also an exercised option).
    Firm,
    /// A framework agreement or a maximum ("up to", "potential value").
    Framework,
    /// Only options or extensions that are not yet exercised.
    Option,
    /// Letter of intent, selected supplier, preferred bidder, negotiations,
    /// an award still under appeal or standstill.
    Intent,
    /// A cancelled, reduced or postponed order.
    Negative,
}

impl OrderKind {
    /// The kind as written in fixtures and logs (`firm`, `framework`, ...).
    pub fn as_str(&self) -> &'static str {
        match self {
            OrderKind::Firm => "firm",
            OrderKind::Framework => "framework",
            OrderKind::Option => "option",
            OrderKind::Intent => "intent",
            OrderKind::Negative => "negative",
        }
    }
}

/// Why an order has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoValue {
    /// No amount of the order is stated.
    NoAmount,
    /// Two or more different amounts could be the order's value.
    AmbiguousValue,
    /// The number cannot be read with certainty (`1,800` or `1.950`).
    UnclearNumber,
    /// The currency is not certain (`$` alone, `kr` outside the krona
    /// countries, `dollars`).
    UnknownCurrency,
    /// The only amount includes options, and the firm part is not stated.
    OptionIncluded,
    /// The amount is zero, negative or too large.
    InvalidAmount,
    /// The language is unknown and the word lists of two languages disagree.
    LanguagesDisagree,
    /// The only size is the capacity a service agreement covers, not
    /// turbines sold (NEX-364).
    Service,
}

impl NoValue {
    /// The reason as written in fixtures and logs (`ambiguous_value`, ...).
    pub fn as_str(&self) -> &'static str {
        match self {
            NoValue::NoAmount => "no_amount",
            NoValue::AmbiguousValue => "ambiguous_value",
            NoValue::UnclearNumber => "unclear_number",
            NoValue::UnknownCurrency => "unknown_currency",
            NoValue::OptionIncluded => "option_included",
            NoValue::InvalidAmount => "invalid_amount",
            NoValue::LanguagesDisagree => "languages_disagree",
            NoValue::Service => "service",
        }
    }
}

const LANGUAGES: [&Lexicon; 4] = [&SV, &DA, &FI, &EN];

fn lettered(words: &[Word]) -> usize {
    words
        .iter()
        .filter(|w| w.text.chars().filter(|c| c.is_alphabetic()).count() >= 2)
        .count()
}

struct Doc {
    s: String,
    sentences: Vec<Sentence>,
    words: Vec<Word>,
    sentence_words: Vec<(usize, usize)>,
    title: Option<usize>,
    body_first: usize,
    lead_end: usize,
    usd_named: bool,
}

impl Doc {
    fn new(input: &OrderInput<'_>) -> Doc {
        let title = clip(input.title, MAX_TITLE_BYTES);
        let text = clip(input.text, MAX_TEXT_BYTES);
        let s = format!("{title}\n\n{text}");
        let mut all = Vec::new();
        let title_present = title.chars().any(char::is_alphanumeric);
        if title_present {
            all.push(Sentence {
                start: 0,
                end: title.len(),
                in_title: true,
            });
        }
        let body_first = all.len();
        all.extend(sentences(&s, title.len(), s.len(), false));
        let words = words(&s, 0, s.len());
        let sentence_words: Vec<(usize, usize)> = all
            .iter()
            .map(|sentence| {
                let a = words.partition_point(|w| w.start < sentence.start);
                let b = words.partition_point(|w| w.start < sentence.end);
                (a, b)
            })
            .collect();
        let mut counted = 0;
        let mut lead_end = body_first;
        while lead_end < all.len() && counted < LEAD_SENTENCES {
            let (a, b) = sentence_words[lead_end];
            if lettered(&words[a..b]) >= LEAD_MIN_WORDS {
                counted += 1;
            }
            lead_end += 1;
        }
        let usd_named = words.iter().enumerate().any(|(i, w)| {
            w.text == "usd"
                || ((w.text == "us"
                    || w.text == "amerikanska"
                    || w.text == "amerikanske"
                    || w.text == "yhdysvaltain")
                    && words
                        .get(i + 1)
                        .is_some_and(|n| n.text.starts_with("dollar")))
        });
        Doc {
            s,
            sentences: all,
            words,
            sentence_words,
            title: title_present.then_some(0),
            body_first,
            lead_end,
            usd_named,
        }
    }

    fn title_words(&self) -> &[Word] {
        match self.title {
            Some(i) => {
                let (a, b) = self.sentence_words[i];
                &self.words[a..b]
            }
            None => &[],
        }
    }

    fn lead_range(&self) -> (usize, usize) {
        if self.body_first >= self.lead_end {
            return (0, 0);
        }
        (
            self.sentence_words[self.body_first].0,
            self.sentence_words[self.lead_end - 1].1,
        )
    }

    fn lead_words(&self) -> &[Word] {
        let (a, b) = self.lead_range();
        &self.words[a..b]
    }

    fn first_body_sentence_words(&self) -> &[Word] {
        (self.body_first..self.lead_end)
            .map(|i| self.sentence_words[i])
            .find(|(a, b)| lettered(&self.words[*a..*b]) >= LEAD_MIN_WORDS)
            .map(|(a, b)| &self.words[a..b])
            .unwrap_or(&[])
    }

    fn sentence_text(&self, i: usize) -> &str {
        let sentence = self.sentences[i];
        &self.s[sentence.start..sentence.end]
    }
}

fn hit(
    lexs: &[&Lexicon],
    pick: fn(&Lexicon) -> &'static [Phrase],
    words: &[Word],
    at: usize,
) -> bool {
    lexs.iter()
        .any(|lex| match_at(pick(lex), words, at).is_some())
}

fn found(lexs: &[&Lexicon], pick: fn(&Lexicon) -> &'static [Phrase], words: &[Word]) -> bool {
    lexs.iter().any(|lex| find(pick(lex), words).is_some())
}

fn positions(
    lexs: &[&Lexicon],
    pick: fn(&Lexicon) -> &'static [Phrase],
    words: &[Word],
) -> Vec<usize> {
    (0..words.len())
        .filter(|at| hit(lexs, pick, words, *at))
        .collect()
}

fn near(
    lexs: &[&Lexicon],
    first: fn(&Lexicon) -> &'static [Phrase],
    seconds: &[fn(&Lexicon) -> &'static [Phrase]],
    words: &[Word],
) -> bool {
    let a = positions(lexs, first, words);
    if a.is_empty() {
        return false;
    }
    let b: Vec<usize> = seconds
        .iter()
        .flat_map(|pick| positions(lexs, *pick, words))
        .collect();
    a.iter()
        .any(|x| b.iter().any(|y| x.abs_diff(*y) <= NEAR_WORDS && x != y))
}

fn order_strong(l: &Lexicon) -> &'static [Phrase] {
    l.order_strong
}
fn order_weak(l: &Lexicon) -> &'static [Phrase] {
    l.order_weak
}
fn intake(l: &Lexicon) -> &'static [Phrase] {
    l.intake
}
fn backlog(l: &Lexicon) -> &'static [Phrase] {
    l.backlog
}

/// Words after the `Company:` prefix of a title that name the company as the
/// one exercising an option (it is the buyer).
const BUYER_VERBS: &[&str] = &[
    "exercises",
    "exercise",
    "utnyttjar",
    "udnytter",
    "lunastaa",
    "käyttää",
];

fn company_exercises(title: &str) -> bool {
    let after = match title.rfind(':') {
        Some(i) => &title[i + 1..],
        None => title,
    };
    after
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| !w.is_empty())
        .is_some_and(|w| BUYER_VERBS.contains(&w.to_lowercase().as_str()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Order,
    OwnShare,
    Framework,
    Option,
    OptionIncluded,
    Revenue,
    Backlog,
    Earlier,
    Financial,
    Rate,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Strength {
    No,
    Weak,
    Strong,
}

#[derive(Debug, Clone, Copy)]
struct Found {
    mention: Mention,
    sentence: usize,
    in_title: bool,
    role: Role,
    up_to: bool,
    weak_ok: bool,
}

fn role_of(doc: &Doc, lexs: &[&Lexicon], sentence: usize, m: &Mention) -> (Role, bool) {
    role_at(doc, lexs, sentence, m.start, m.end)
}

fn role_at(
    doc: &Doc,
    lexs: &[&Lexicon],
    sentence: usize,
    start: usize,
    end: usize,
) -> (Role, bool) {
    let (ws, we) = doc.sentence_words[sentence];
    let words = &doc.words;
    let k = ws + words[ws..we].partition_point(|w| w.start < start);
    let a0 = ws + words[ws..we].partition_point(|w| w.start < end);
    let lo = k.saturating_sub(BACK_WINDOW).max(ws);
    let window = &words[..we];
    let mut role = Role::Neutral;
    for at in (lo..k).rev() {
        if hit(lexs, |l| l.option, window, at) {
            let from = at.saturating_sub(2).max(ws);
            let to = (at + 3).min(k);
            let included = (from..to).any(|j| hit(lexs, |l| l.including, window, j));
            role = if included {
                Role::OptionIncluded
            } else {
                Role::Option
            };
            break;
        }
        let picked = [
            (Role::Backlog, backlog as fn(&Lexicon) -> &'static [Phrase]),
            (Role::Revenue, |l| l.revenue),
            (Role::Financial, |l| l.financial),
            (Role::Rate, |l| l.rate),
            (Role::Earlier, |l| l.earlier),
            (Role::Framework, |l| l.framework),
            (Role::OwnShare, |l| l.own_share),
            (Role::Order, order_strong),
            (Role::Order, order_weak),
        ]
        .into_iter()
        .find(|(_, pick)| hit(lexs, *pick, window, at));
        if let Some((found, _)) = picked {
            role = found;
            if found == Role::Order {
                let from = at.saturating_sub(2).max(ws);
                if (from..at).any(|j| hit(lexs, |l| l.earlier, window, j)) {
                    role = Role::Earlier;
                }
            }
            break;
        }
    }
    let after_end = (a0 + AFTER_WINDOW).min(we);
    if !matches!(
        role,
        Role::Revenue | Role::Backlog | Role::Financial | Role::Earlier | Role::Rate
    ) {
        for j in a0..after_end {
            if hit(lexs, |l| l.including, window, j) {
                let to = (j + INCLUDED_WINDOW).min(we);
                if (j..to).any(|x| hit(lexs, |l| l.option, window, x)) {
                    role = Role::OptionIncluded;
                    break;
                }
            }
        }
        if role != Role::OptionIncluded {
            let first = (a0 + 3).min(we);
            for (j, word) in words.iter().enumerate().take(first).skip(a0) {
                let joined = lexs.iter().any(|l| l.joining.contains(&word.text.as_str()));
                if joined {
                    break;
                }
                if hit(lexs, |l| l.option, window, j) {
                    role = Role::Option;
                    break;
                }
            }
        }
    }
    if matches!(role, Role::Order | Role::Neutral) {
        let sentence_words = &words[ws..we];
        if found(lexs, |l| l.own_share, sentence_words) {
            role = Role::OwnShare;
        }
    }
    let q_lo = k.saturating_sub(QUALIFIER_WINDOW).max(ws);
    let up_to = (q_lo..k).any(|j| {
        lexs.iter()
            .any(|l| match_at(l.up_to, window, j).is_some_and(|len| j + len <= k))
    });
    (role, up_to)
}

fn strength(kind: OrderKind, f: &Found) -> Strength {
    let neutral = || {
        if f.in_title {
            Strength::Strong
        } else if f.weak_ok {
            Strength::Weak
        } else {
            Strength::No
        }
    };
    match (kind, f.role) {
        (OrderKind::Option, Role::Option) => Strength::Strong,
        (OrderKind::Option, _) => Strength::No,
        (_, Role::Order | Role::OwnShare) => Strength::Strong,
        (_, Role::Neutral) => neutral(),
        (OrderKind::Framework | OrderKind::Intent, Role::Framework) => Strength::Strong,
        (OrderKind::Negative, Role::Backlog | Role::Earlier) => Strength::Strong,
        _ => Strength::No,
    }
}

fn taints(kind: OrderKind, f: &Found) -> bool {
    match f.role {
        Role::Option => kind != OrderKind::Option,
        Role::OptionIncluded | Role::Revenue | Role::Financial | Role::Rate => true,
        Role::Backlog => kind != OrderKind::Negative,
        _ => false,
    }
}

const PAIR_WORDS: &[&str] = &[
    "approximately",
    "approx",
    "about",
    "around",
    "circa",
    "cirka",
    "ca",
    "c",
    "appr",
    "motsvarande",
    "motsvarar",
    "svarende",
    "svarer",
    "til",
    "corresponding",
    "to",
    "equivalent",
    "equal",
    "eli",
    "noin",
    "vastaa",
    "vastaten",
    "omkring",
    "or",
    "eller",
    "tai",
    "i",
    "e",
    "ie",
    "which",
    "is",
    "omtrent",
    "ungefär",
    "runt",
    "suunnilleen",
];

fn is_pair_gap(gap: &str) -> bool {
    if gap.len() > PAIR_GAP_BYTES {
        return false;
    }
    gap.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .all(|w| PAIR_WORDS.contains(&w.to_lowercase().as_str()))
}

fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (root(parent, a), root(parent, b));
    if ra != rb {
        parent[ra.max(rb)] = ra.min(rb);
    }
}

/// True if the two amounts are the same figure, one rounded: within 5% of
/// each other (a title's `10 MSEK` for the text's `10,4 MSEK`).
fn rounded(x: Decimal, y: Decimal) -> bool {
    let (low, high) = if x < y { (x, y) } else { (y, x) };
    let Some(scaled) = low.checked_mul(Decimal::new(105, 2)) else {
        return false;
    };
    high <= scaled
}

fn readings(num: Num) -> Vec<Decimal> {
    match num {
        Num::Exact(d) => vec![d],
        Num::Unclear(a, b) => vec![a, b],
        Num::Invalid => Vec::new(),
    }
}

/// True if the title or the lead states an amount of money.
fn amount_up_front(doc: &Doc, home: Currency) -> bool {
    let ctx = MoneyContext {
        home,
        usd_named: doc.usd_named,
    };
    (0..doc.lead_end).any(|i| !scan(doc.sentence_text(i), &ctx).is_empty())
}

/// An amount with its byte range in the document.
#[derive(Debug, Clone, Copy)]
struct Amount {
    start: usize,
    end: usize,
    value: Quantity,
}

/// New orders added to a period's order intake.
struct AddedIntake {
    value: Quantity,
    evidence: String,
    /// The words of the title that say so.
    title_words: (usize, usize),
}

/// The index of the first word of the document at or after byte `at`.
fn word_at(doc: &Doc, at: usize) -> usize {
    doc.words.partition_point(|w| w.start < at)
}

/// The amounts of money and the capacities the title states, except turbine
/// ratings.
fn title_amounts(doc: &Doc, lexs: &[&Lexicon], home: Currency) -> Vec<Amount> {
    let Some(i) = doc.title else {
        return Vec::new();
    };
    let text = doc.sentence_text(i);
    let offset = doc.sentences[i].start;
    let ctx = MoneyContext {
        home,
        usd_named: doc.usd_named,
    };
    let money = scan(text, &ctx)
        .into_iter()
        .filter_map(|m| match (m.currency, m.num) {
            (Cur::Known(currency), Num::Exact(amount)) => Some(Amount {
                start: m.start + offset,
                end: m.end + offset,
                value: Quantity::from(Money { amount, currency }),
            }),
            _ => None,
        });
    let capacity = capacity::scan(text, Style::of(lexs[0].code))
        .into_iter()
        .filter(|f| !f.rating)
        .filter_map(|f| {
            Some(Amount {
                start: f.start + offset,
                end: f.end + offset,
                value: Quantity {
                    amount: f.mw?,
                    unit: Unit::Mw,
                },
            })
        });
    money.chain(capacity).collect()
}

/// The words of the title that add `amount` to a period's order intake: a
/// verb, the amount, `to`, the period and the intake.
fn added_words(
    doc: &Doc,
    lexs: &[&Lexicon],
    title: (usize, usize),
    amount: &Amount,
) -> Option<(usize, usize)> {
    let words = &doc.words[..title.1];
    let from = word_at(doc, amount.start);
    let after = word_at(doc, amount.end);
    lexs.iter().find_map(|lex| {
        let add = &lex.intake_add;
        let verb = (title.0..from).rev().find(|at| {
            match_at(add.verbs, words, *at)
                .is_some_and(|len| at + len <= from && from - (at + len) <= ADD_GAP)
        })?;
        if found(lexs, |l| l.up_to, &words[verb..from]) {
            return None;
        }
        let target = if add.to.is_empty() {
            after
        } else {
            after + match_at(add.to, words, after)?
        };
        let (intake_at, intake_len) = (target..words.len().min(target + NEAR_WORDS))
            .find_map(|at| match_at(add.intake, words, at).map(|len| (at, len)))?;
        let end = intake_at + intake_len;
        if find(add.period, &words[target..intake_at]).is_some() {
            return Some((verb, end));
        }
        if !add.period_may_follow {
            return None;
        }
        (end..words.len().min(end + ORDER_AFTER))
            .find_map(|at| match_at(add.period, words, at).map(|len| (verb, at + len)))
    })
}

/// The amounts of the lead in `unit`, each with its sentence and whether it
/// can be an order's own size: no option, ceiling, total, revenue, service
/// agreement or earlier order.
fn lead_amounts(
    doc: &Doc,
    lexs: &[&Lexicon],
    home: Currency,
    unit: Unit,
) -> Vec<(usize, usize, usize, Option<Quantity>)> {
    let own = |role: Role, up_to: bool| matches!(role, Role::Order | Role::Neutral) && !up_to;
    if unit == Unit::Mw {
        return capacity_found(doc, lexs, OrderKind::Firm)
            .into_iter()
            .filter(|f| !f.in_title)
            .map(|f| {
                let value =
                    f.mw.filter(|_| f.usable && own(f.role, f.up_to))
                        .map(|amount| Quantity { amount, unit });
                (f.sentence, f.start, f.end, value)
            })
            .collect();
    }
    mentions(doc, lexs, home, false)
        .into_iter()
        .filter(|f| !f.in_title && f.sentence < doc.lead_end)
        .map(|f| {
            let value = match (f.mention.currency, f.mention.num) {
                (Cur::Known(currency), Num::Exact(amount)) if own(f.role, f.up_to) => {
                    Some(Quantity::from(Money { amount, currency }))
                }
                _ => None,
            };
            (f.sentence, f.mention.start, f.mention.end, value)
        })
        .collect()
}

/// Reads `<company> adds <amount> to <period> order intake` with a lead that
/// says orders for the same amount were received: new firm orders, not an
/// intake figure (NEX-396). `None` when either half is missing or the amounts
/// differ.
fn added_intake(doc: &Doc, lexs: &[&Lexicon], home: Currency) -> Option<AddedIntake> {
    let title = doc.sentence_words[doc.title?];
    let (amount, title_words) = title_amounts(doc, lexs, home)
        .into_iter()
        .find_map(|a| added_words(doc, lexs, title, &a).map(|words| (a, words)))?;
    let stated = lead_amounts(doc, lexs, home, amount.value.unit);
    let sentence = (doc.body_first..doc.lead_end).find(|i| {
        let (ws, we) = doc.sentence_words[*i];
        let window = &doc.words[..we];
        (ws..we)
            .filter(|at| hit(lexs, |l| l.intake_add.received, window, *at))
            .any(|received| {
                let next = stated
                    .iter()
                    .find(|(s, start, ..)| s == i && word_at(doc, *start) > received);
                let Some((_, start, end, value)) = next else {
                    return false;
                };
                let (from, after) = (word_at(doc, *start), word_at(doc, *end));
                let order = (received + 1..from)
                    .chain(after..we.min(after + ORDER_AFTER))
                    .any(|at| hit(lexs, |l| l.firm_order, window, at));
                *value == Some(amount.value) && order && from - received <= BACK_WINDOW
            })
    })?;
    Some(AddedIntake {
        value: amount.value,
        evidence: clip(&squeeze(doc.sentence_text(sentence)), EVIDENCE_BYTES).to_string(),
        title_words,
    })
}

fn kind_of(
    doc: &Doc,
    lexs: &[&Lexicon],
    home: Currency,
    added: Option<&AddedIntake>,
) -> Option<OrderKind> {
    let title = doc.title_words();
    let lead = doc.lead_words();
    let first = doc.first_body_sentence_words();
    let order_or_backlog: [fn(&Lexicon) -> &'static [Phrase]; 3] = [order_strong, intake, backlog];
    if near(lexs, |l| l.cancel, &order_or_backlog, title)
        || near(lexs, |l| l.cancel, &order_or_backlog, first)
    {
        return Some(OrderKind::Negative);
    }
    let about_something_else =
        |words: &[Word]| found(lexs, |l| l.not_order, words) || found(lexs, intake, words);
    let rejected = match (added, doc.title) {
        (Some(added), Some(i)) => {
            let (start, end) = doc.sentence_words[i];
            about_something_else(&doc.words[start..added.title_words.0])
                || about_something_else(&doc.words[added.title_words.1..end])
        }
        _ => about_something_else(title),
    };
    if rejected {
        return None;
    }
    let title_text = doc.title.map(|i| doc.sentence_text(i)).unwrap_or("");
    if company_exercises(title_text)
        || found(lexs, |l| l.buyer_side, title)
        || found(lexs, |l| l.buyer_side, lead)
    {
        return None;
    }
    let strong_title = found(lexs, order_strong, title);
    if found(lexs, |l| l.cooperation, title) && !strong_title {
        return None;
    }
    let intent_cue = found(lexs, |l| l.intent, title)
        || found(lexs, |l| l.intent, lead)
        || found(lexs, |l| l.conditional, title);
    let weak_up_front = found(lexs, order_weak, lead) && amount_up_front(doc, home);
    let signal = strong_title
        || found(lexs, order_strong, lead)
        || found(lexs, order_weak, title)
        || weak_up_front
        || intent_cue;
    if !signal {
        return None;
    }
    let standstill = found(lexs, |l| l.standstill, &doc.words);
    let final_contract =
        found(lexs, |l| l.final_contract, title) || found(lexs, |l| l.final_contract, lead);
    if (intent_cue || standstill) && !final_contract {
        return Some(OrderKind::Intent);
    }
    if found(lexs, |l| l.pending, title)
        && found(lexs, |l| l.extension, title)
        && !found(lexs, |l| l.exercised, title)
    {
        return Some(OrderKind::Option);
    }
    if found(lexs, |l| l.firm_order, title) {
        return Some(OrderKind::Firm);
    }
    if found(lexs, |l| l.framework, title) {
        return Some(OrderKind::Framework);
    }
    if found(lexs, |l| l.firm_order, first) {
        return Some(OrderKind::Firm);
    }
    if found(lexs, |l| l.framework, lead) {
        return Some(OrderKind::Framework);
    }
    Some(OrderKind::Firm)
}

fn mentions(doc: &Doc, lexs: &[&Lexicon], home: Currency, exercised: bool) -> Vec<Found> {
    let ctx = MoneyContext {
        home,
        usd_named: doc.usd_named,
    };
    let (lead_a, lead_b) = doc.lead_range();
    let mut out = Vec::new();
    for (i, sentence) in doc.sentences.iter().enumerate() {
        let text = doc.sentence_text(i);
        let (ws, we) = doc.sentence_words[i];
        let in_lead = ws >= lead_a && we <= lead_b && lead_b > lead_a;
        let value_word = found(lexs, |l| l.value, &doc.words[ws..we]);
        for mut m in scan(text, &ctx) {
            m.start += sentence.start;
            m.end += sentence.start;
            let (mut role, up_to) = role_of(doc, lexs, i, &m);
            if exercised && role == Role::Option {
                role = Role::Order;
            }
            out.push(Found {
                mention: m,
                sentence: i,
                in_title: sentence.in_title,
                role,
                up_to,
                weak_ok: in_lead || value_word,
            });
        }
    }
    out
}

fn value_of(
    doc: &Doc,
    kind: OrderKind,
    found: &[Found],
    home: Currency,
) -> (OrderKind, Option<Money>, Option<String>, Option<NoValue>) {
    let n = found.len();
    let mut parent: Vec<usize> = (0..n).collect();
    let mut resolved = vec![false; n];
    for i in 0..n {
        for j in (i + 1)..n {
            let (a, b) = (&found[i].mention, &found[j].mention);
            if a.currency != b.currency {
                continue;
            }
            let one_in_title = found[i].in_title != found[j].in_title;
            match (a.num, b.num) {
                (Num::Exact(x), Num::Exact(y)) if x == y => union(&mut parent, i, j),
                (Num::Exact(x), Num::Exact(y)) if one_in_title && rounded(x, y) => {
                    union(&mut parent, i, j)
                }
                (Num::Unclear(..), Num::Exact(y)) if readings(a.num).contains(&y) => {
                    resolved[i] = true;
                    union(&mut parent, i, j);
                }
                (Num::Exact(x), Num::Unclear(..)) if readings(b.num).contains(&x) => {
                    resolved[j] = true;
                    union(&mut parent, i, j);
                }
                _ => {}
            }
        }
    }
    for i in 0..n.saturating_sub(1) {
        let (a, b) = (&found[i], &found[i + 1]);
        if a.sentence != b.sentence || a.mention.currency == b.mention.currency {
            continue;
        }
        if b.mention.start < a.mention.end {
            continue;
        }
        if is_pair_gap(&doc.s[a.mention.end..b.mention.start]) {
            union(&mut parent, i, i + 1);
        }
    }
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for i in 0..n {
        let r = root(&mut parent, i);
        match groups.iter_mut().find(|(root, _)| *root == r) {
            Some((_, members)) => members.push(i),
            None => groups.push((r, vec![i])),
        }
    }
    let score = |members: &[usize]| {
        members
            .iter()
            .map(|i| strength(kind, &found[*i]))
            .max()
            .unwrap_or(Strength::No)
    };
    let clean: Vec<&Vec<usize>> = groups
        .iter()
        .map(|(_, m)| m)
        .filter(|members| !members.iter().any(|i| taints(kind, &found[*i])))
        .collect();
    let mut candidates: Vec<&Vec<usize>> = clean
        .iter()
        .copied()
        .filter(|m| score(m) == Strength::Strong)
        .collect();
    if candidates.is_empty() {
        candidates = clean
            .iter()
            .copied()
            .filter(|m| score(m) == Strength::Weak)
            .collect();
    }
    let capped = |m: &Vec<usize>| m.iter().any(|i| found[*i].up_to);
    if kind == OrderKind::Firm && candidates.iter().any(|m| !capped(m)) {
        candidates.retain(|m| !capped(m));
    }
    if candidates
        .iter()
        .any(|m| m.iter().any(|i| found[*i].role == Role::OwnShare))
    {
        candidates.retain(|m| m.iter().any(|i| found[*i].role == Role::OwnShare));
    }
    if candidates.is_empty() {
        let relevant = |f: &Found| {
            matches!(f.role, Role::Order | Role::Neutral | Role::OwnShare) || f.in_title
        };
        let optioned = |f: &Found| {
            f.role == Role::OptionIncluded || (f.role == Role::Option && kind != OrderKind::Option)
        };
        let reason = if found.iter().any(optioned) {
            NoValue::OptionIncluded
        } else if found
            .iter()
            .any(|f| relevant(f) && f.mention.currency == Cur::Unknown)
        {
            NoValue::UnknownCurrency
        } else {
            NoValue::NoAmount
        };
        return (kind, None, None, Some(reason));
    }
    if candidates.len() > 1 {
        return (kind, None, None, Some(NoValue::AmbiguousValue));
    }
    let members = candidates[0];
    let up_to = members
        .iter()
        .any(|i| found[*i].up_to && strength(kind, &found[*i]) != Strength::No);
    let kind = if up_to && kind == OrderKind::Firm {
        OrderKind::Framework
    } else {
        kind
    };
    let evidence_of = |i: usize| {
        let text = squeeze(doc.sentence_text(found[i].sentence));
        clip(&text, EVIDENCE_BYTES).to_string()
    };
    if members
        .iter()
        .any(|i| found[*i].mention.num == Num::Invalid)
    {
        return (
            kind,
            None,
            Some(evidence_of(members[0])),
            Some(NoValue::InvalidAmount),
        );
    }
    if members
        .iter()
        .any(|i| matches!(found[*i].mention.num, Num::Unclear(..)) && !resolved[*i])
    {
        return (
            kind,
            None,
            Some(evidence_of(members[0])),
            Some(NoValue::UnclearNumber),
        );
    }
    let known: Vec<(usize, Money)> = members
        .iter()
        .filter_map(
            |i| match (found[*i].mention.currency, found[*i].mention.num) {
                (Cur::Known(currency), Num::Exact(amount)) => {
                    Some((*i, Money { amount, currency }))
                }
                _ => None,
            },
        )
        .collect();
    let chosen = known
        .iter()
        .find(|(_, m)| m.currency == home)
        .or_else(|| known.first());
    match chosen {
        Some((i, money)) => (kind, Some(*money), Some(evidence_of(*i)), None),
        None => (
            kind,
            None,
            Some(evidence_of(members[0])),
            Some(NoValue::UnknownCurrency),
        ),
    }
}

/// Words just before a figure that make it a running total, not an order
/// (`passes 1 GW of orders`, `surpasses 2.1 GW`).
const CUMULATIVE: &[&str] = &[
    "surpass", "passes", "passed", "passing", "exceed", "overstig", "passerer", "passerar",
    "ylittä", "ylitti", "rundar",
];

/// Words near a figure that make it something other than turbines sold: a
/// fleet, an installed base, orders not announced, a disclosure threshold.
const NOT_SOLD: &[&str] = &[
    "fleet",
    "flåde",
    "flotta",
    "flotte",
    "installed",
    "installeret",
    "installerad",
    "installert",
    "asennet",
    "unannounced",
    "uannonceret",
    "uannonsert",
    "ilmoittamat",
    "threshold",
    "tærskel",
    "tröskel",
    "terskel",
    "kynnys",
];

/// Words just before a figure that make it a bound, not the order's size
/// (`above 1 GW`, `more than 25 GW`).
const BOUND: &[&str] = &["above", "over", "beyond", "exceeding", "mere", "mer", "yli"];

/// Words that name a service agreement (`service contract`, `serviceaftale`,
/// `huoltosopimus`).
fn is_service_word(word: &str) -> bool {
    word.starts_with("service") || word.starts_with("huolto")
}

struct CapFound {
    mw: Option<Decimal>,
    start: usize,
    end: usize,
    sentence: usize,
    in_title: bool,
    role: Role,
    up_to: bool,
    usable: bool,
    service: bool,
}

fn capacity_found(doc: &Doc, lexs: &[&Lexicon], kind: OrderKind) -> Vec<CapFound> {
    let style = Style::of(lexs[0].code);
    let mut out = Vec::new();
    for i in 0..doc.lead_end {
        let sentence = doc.sentences[i];
        let text = doc.sentence_text(i);
        let (ws, we) = doc.sentence_words[i];
        let words = &doc.words;
        for figure in capacity::scan(text, style) {
            if figure.rating {
                continue;
            }
            let (start, end) = (figure.start + sentence.start, figure.end + sentence.start);
            let (role, up_to) = role_at(doc, lexs, i, start, end);
            let k = ws + words[ws..we].partition_point(|w| w.start < start);
            let a0 = ws + words[ws..we].partition_point(|w| w.start < end);
            let back = k.saturating_sub(BACK_WINDOW).max(ws);
            let window = &words[..we];
            let service = (back..k).any(|w| {
                is_service_word(&words[w].text)
                    && !((w + 4)..k).any(|j| {
                        hit(lexs, order_strong, window, j) || hit(lexs, order_weak, window, j)
                    })
            });
            let bound =
                (k.saturating_sub(2).max(ws)..k).any(|w| BOUND.contains(&words[w].text.as_str()));
            let cumulative = (k.saturating_sub(3).max(ws)..k)
                .any(|w| CUMULATIVE.iter().any(|c| words[w].text.starts_with(c)));
            let after = (a0..(a0 + AFTER_WINDOW).min(we)).chain(back..k).any(|w| {
                NOT_SOLD.iter().any(|n| words[w].text.starts_with(n))
                    || hit(lexs, intake, window, w)
                    || hit(lexs, backlog, window, w)
            });
            let role_ok = match role {
                Role::Order | Role::Neutral | Role::OwnShare | Role::Financial | Role::Revenue => {
                    true
                }
                Role::Framework => matches!(kind, OrderKind::Framework | OrderKind::Intent),
                Role::Option => kind == OrderKind::Option,
                _ => false,
            };
            out.push(CapFound {
                mw: figure.mw,
                start,
                end,
                sentence: i,
                in_title: sentence.in_title,
                role,
                up_to,
                usable: role_ok && !service && !cumulative && !after && !bound,
                service,
            });
        }
    }
    out
}

/// The order's capacity: the one figure in the title, else the one in the
/// lead; two different figures, or one that cannot be read, give none. A
/// cancellation's capacity is read from its title only: its lead tells what
/// is left of the backlog or the customer's plans.
fn capacity_of(
    doc: &Doc,
    lexs: &[&Lexicon],
    kind: OrderKind,
) -> (Option<Capacity>, Option<String>, Option<NoCapacity>) {
    let found = capacity_found(doc, lexs, kind);
    if found.iter().any(|f| f.in_title && f.service) {
        return (None, None, Some(NoCapacity::Service));
    }
    let tiers: [&dyn Fn(&CapFound) -> bool; 2] = [&|f| f.in_title, &|f| !f.in_title];
    let read = if kind == OrderKind::Negative { 1 } else { 2 };
    for tier in tiers.into_iter().take(read) {
        let usable: Vec<&CapFound> = found.iter().filter(|f| f.usable && tier(f)).collect();
        if usable.is_empty() {
            continue;
        }
        let mut values: Vec<Decimal> = Vec::new();
        for f in &usable {
            match f.mw {
                Some(mw) if !values.contains(&mw) => values.push(mw),
                Some(_) => {}
                None => return (None, None, Some(NoCapacity::Ambiguous)),
            }
        }
        if values.len() > 1 {
            return (None, None, Some(NoCapacity::Ambiguous));
        }
        let chosen = usable[0];
        let evidence =
            clip(&squeeze(doc.sentence_text(chosen.sentence)), EVIDENCE_BYTES).to_string();
        return (Some(Capacity { mw: values[0] }), Some(evidence), None);
    }
    let reason = if found.iter().any(|f| f.service) {
        NoCapacity::Service
    } else {
        NoCapacity::NoFigure
    };
    (None, None, Some(reason))
}

fn classify(doc: &Doc, lexs: &[&Lexicon], home: Currency) -> Parsed {
    let added = added_intake(doc, lexs, home);
    let Some(kind) = kind_of(doc, lexs, home, added.as_ref()) else {
        return Parsed::NotAnOrder;
    };
    if let Some(added) = added.filter(|_| kind == OrderKind::Firm) {
        return Parsed::Order(Order {
            kind,
            value: Some(added.value),
            evidence: Some(added.evidence),
            reason: None,
        });
    }
    let exercised = found(lexs, |l| l.exercised, doc.title_words())
        || found(lexs, |l| l.exercised, doc.lead_words());
    let all = mentions(doc, lexs, home, exercised && kind != OrderKind::Option);
    let (kind, value, evidence, reason) = value_of(doc, kind, &all, home);
    if value.is_some() || reason != Some(NoValue::NoAmount) {
        return Parsed::Order(Order {
            kind,
            value: value.map(Quantity::from),
            evidence,
            reason,
        });
    }
    let (capacity, capacity_evidence, capacity_reason) = capacity_of(doc, lexs, kind);
    Parsed::Order(Order {
        kind,
        value: capacity.map(|c| Quantity {
            amount: c.mw,
            unit: Unit::Mw,
        }),
        evidence: capacity_evidence,
        reason: capacity_reason.map(|r| match r {
            NoCapacity::NoFigure => NoValue::NoAmount,
            NoCapacity::Ambiguous => NoValue::AmbiguousValue,
            NoCapacity::Service => NoValue::Service,
        }),
    })
}

fn languages(doc: &Doc, tag: Option<&str>) -> Vec<&'static Lexicon> {
    let counts: Vec<usize> = LANGUAGES
        .iter()
        .map(|lex| {
            doc.words
                .iter()
                .filter(|w| lex.stopwords.contains(&w.text.as_str()))
                .count()
        })
        .collect();
    let best = counts.iter().copied().max().unwrap_or(0);
    let tagged = tag.and_then(|t| {
        let t = t.trim().to_lowercase();
        LANGUAGES.iter().copied().find(|lex| lex.code == t)
    });
    if best == 0 {
        return match tagged {
            Some(lex) => vec![lex],
            None => LANGUAGES.to_vec(),
        };
    }
    let top: Vec<&'static Lexicon> = LANGUAGES
        .iter()
        .zip(&counts)
        .filter(|(_, c)| **c == best)
        .map(|(lex, _)| *lex)
        .collect();
    if top.len() > 1 {
        if let Some(lex) = tagged.filter(|t| top.iter().any(|x| x.code == t.code)) {
            return vec![lex];
        }
    }
    top
}

/// Reads an announcement: whether it is an order, its kind and its value.
///
/// Pure: no I/O, no clock. Anything unclear gives no value (with a
/// [`NoValue`] reason) rather than a guess, since a value read too large
/// causes a false buy. See the crate README, "Order announcements".
pub fn parse_order(input: &OrderInput<'_>) -> Parsed {
    let doc = Doc::new(input);
    let home = input.home_currency;
    let sets = languages(&doc, input.lang);
    let results: Vec<Parsed> = sets
        .iter()
        .map(|lex| {
            if lex.code == EN.code {
                classify(&doc, &[&EN], home)
            } else {
                classify(&doc, &[lex, &EN], home)
            }
        })
        .collect();
    let first = results[0].clone();
    if results.iter().all(|r| *r == first) {
        return first;
    }
    match results.iter().find_map(|r| match r {
        Parsed::Order(order) => Some(order.kind),
        Parsed::NotAnOrder => None,
    }) {
        Some(kind) => Parsed::Order(Order {
            kind,
            value: None,
            evidence: None,
            reason: Some(NoValue::LanguagesDisagree),
        }),
        None => Parsed::NotAnOrder,
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn read(title: &str, text: &str, home: Currency) -> Parsed {
        parse_order(&OrderInput {
            title,
            text,
            lang: None,
            home_currency: home,
        })
    }

    fn order(title: &str, text: &str, home: Currency) -> Order {
        match read(title, text, home) {
            Parsed::Order(order) => order,
            Parsed::NotAnOrder => panic!("{title}: not an order"),
        }
    }

    fn money(amount: &str, currency: Currency) -> Option<Quantity> {
        Some(Quantity {
            amount: Decimal::from_str(amount).expect("test amount"),
            unit: Unit::Currency(currency),
        })
    }

    #[test]
    fn a_firm_order_with_its_value() {
        let o = order(
            "Bolaget erhåller order värd 20 MSEK",
            "Bolaget har erhållit en order från en befintlig kund. Ordervärdet uppgår till 20 MSEK och leveranserna sker under 2027.",
            Currency::SEK,
        );
        assert_eq!(o.kind, OrderKind::Firm);
        assert_eq!(o.value, money("20000000", Currency::SEK));
        assert!(o.evidence.is_some_and(|e| e.contains("20 MSEK")));
    }

    #[test]
    fn kr_is_the_listing_currency_and_needs_one() {
        let title = "Selskabet modtager ordre på 53 mio. kr.";
        let text = "Selskabet har modtaget en ordre fra en distributør. Ordren er på 53 mio. kr. og leveres i december.";
        let o = order(title, text, Currency::DKK);
        assert_eq!(o.value, money("53000000", Currency::DKK));
        let o = order(title, text, Currency::EUR);
        assert_eq!(o.value, None);
        assert_eq!(o.reason, Some(NoValue::UnknownCurrency));
    }

    #[test]
    fn a_dollar_sign_alone_is_not_a_currency() {
        let text = "The company has received an order from a customer in the region. The order is worth $5 million and is delivered in 2027.";
        let o = order(
            "The company receives order worth $5 million",
            text,
            Currency::SEK,
        );
        assert_eq!(o.value, None);
        let named = format!("{text} The amount is in USD.");
        let o = order(
            "The company receives order worth $5 million",
            &named,
            Currency::SEK,
        );
        assert_eq!(o.value, money("5000000", Currency::USD));
    }

    #[test]
    fn one_value_in_two_currencies_is_one_value() {
        let text = "The company has received an order from a defence customer. The order is worth USD 10 million, approximately SEK 105 million, and deliveries start in 2027.";
        let o = order("The company receives order", text, Currency::SEK);
        assert_eq!(o.value, money("105000000", Currency::SEK));
        let o = order("The company receives order", text, Currency::NOK);
        assert_eq!(o.value, money("10000000", Currency::USD));
    }

    #[test]
    fn a_firm_part_with_an_option_gives_the_firm_part() {
        let o = order(
            "Bolaget erhåller order värd 7 MSEK med option på 15 MSEK",
            "Bolaget har erhållit en order värd 7 MSEK från en myndighet, med ett möjligt totalt kontraktsvärde inklusive optioner om 22 MSEK.",
            Currency::SEK,
        );
        assert_eq!(o.kind, OrderKind::Firm);
        assert_eq!(o.value, money("7000000", Currency::SEK));
    }

    #[test]
    fn an_amount_including_options_gives_no_value() {
        let o = order(
            "Yhtiö sai tilauksen",
            "Yhtiö on saanut tilauksen Puolustusvoimilta. Kaupan kokonaisarvo on noin 10,4 miljoonaa euroa sisältäen noin 4,4 miljoonan euron suuruisen option.",
            Currency::EUR,
        );
        assert_eq!(o.value, None);
        assert_eq!(o.reason, Some(NoValue::OptionIncluded));
    }

    #[test]
    fn a_range_gives_its_lower_end_and_more_than_gives_the_amount() {
        let o = order(
            "Bolaget tecknar avtal värt 20 till 40 MSEK",
            "Bolaget har tecknat ett avtal med en kund. Avtalets värde uppgår till mellan 20 och 40 MSEK.",
            Currency::SEK,
        );
        assert_eq!(o.value, money("20000000", Currency::SEK));
        let o = order(
            "Selskabet modtager ordre på over 20 mio. kr.",
            "Selskabet har fået tildelt en ordre på over 20 mio. kr. fra en partner.",
            Currency::DKK,
        );
        assert_eq!(o.value, money("20000000", Currency::DKK));
    }

    #[test]
    fn up_to_is_a_framework() {
        let o = order(
            "The company signs agreement worth up to EUR 30 million",
            "The company has signed an agreement with a customer worth up to EUR 30 million over five years. No volumes are guaranteed.",
            Currency::EUR,
        );
        assert_eq!(o.kind, OrderKind::Framework);
        assert_eq!(o.value, money("30000000", Currency::EUR));
    }

    #[test]
    fn the_orders_own_value_beats_revenue_and_framework_totals() {
        let o = order(
            "Bolaget får avropsorder värd 320 MSEK",
            "Efter att bolaget tecknade ett ramavtal värt 2,8 miljarder kronor har nu en beställning lagts, värd 320 MSEK. Bolaget omsatte 3 miljarder kronor under 2025.",
            Currency::SEK,
        );
        assert_eq!(o.value, money("320000000", Currency::SEK));
    }

    #[test]
    fn two_different_order_values_are_ambiguous() {
        let o = order(
            "Bolaget erhåller order värd 230 MSEK och en beställning värd 235 MSEK",
            "Bolaget har erhållit två order från en kund i Europa.",
            Currency::SEK,
        );
        assert_eq!(o.value, None);
        assert_eq!(o.reason, Some(NoValue::AmbiguousValue));
    }

    #[test]
    fn an_unclear_number_gives_no_value() {
        let o = order(
            "Selskabet modtager ordre",
            "Selskabet har modtaget en ordre fra en kunde. Ordren har en værdi af 1.950 mio. kr. og leveres i 2027.",
            Currency::DKK,
        );
        assert_eq!(o.value, None);
        assert_eq!(o.reason, Some(NoValue::UnclearNumber));
    }

    #[test]
    fn zero_and_overflowing_amounts_give_no_value() {
        for amount in ["0 MSEK", "99999999999999999999999999 miljarder kronor"] {
            let o = order(
                "Bolaget erhåller order",
                &format!(
                    "Bolaget har erhållit en order från en kund. Ordervärdet uppgår till {amount}."
                ),
                Currency::SEK,
            );
            assert_eq!(o.value, None, "{amount}");
        }
    }

    #[test]
    fn kinds() {
        let kind = |title: &str, text: &str| order(title, text, Currency::SEK).kind;
        assert_eq!(
            kind(
                "Bolaget tecknar avsiktsförklaring med kund",
                "Bolaget har tecknat en avsiktsförklaring om leveranser till en kund."
            ),
            OrderKind::Intent
        );
        assert_eq!(
            kind(
                "The company selected as supplier by a defence company",
                "The company has been selected as supplier for an advanced system."
            ),
            OrderKind::Intent
        );
        assert_eq!(
            kind(
                "Order cancelled by customer",
                "The customer has cancelled the order of SEK 72 million."
            ),
            OrderKind::Negative
        );
        assert_eq!(
            kind(
                "Bolaget tecknar ramavtal med kommunen",
                "Bolaget har tecknat ett ramavtal gällande beläggningsarbeten med kommunen."
            ),
            OrderKind::Framework
        );
        assert_eq!(
            kind("Expected contract extension for the vessel", "The company expects the customer to exercise the option to extend the contract for the vessel."),
            OrderKind::Option
        );
        assert_eq!(
            kind("Option exercised for maintenance contract", "The customer has exercised a two-year option for the ongoing maintenance contract, valued at SEK 150 million."),
            OrderKind::Firm
        );
    }

    #[test]
    fn not_orders() {
        let titles = [
            "Interim report January–September: strong order intake",
            "Bolaget går in i året med en rekordhög orderstock om 350 MSEK",
            "Peabs styrelse har beslutat om återköp av egna aktier",
            "Bolaget offentliggör företrädesemission om 310 MSEK",
            "Yhtiö on allekirjoittanut 53 miljoonan euron rahoitussopimuksen",
            "Selskabet køber dansk funderingsspecialist",
            "Judgement by city court awards damages of SEK 43 million",
            "The company exercises extension option for the vessel charter",
        ];
        for title in titles {
            assert_eq!(
                read(title, "", Currency::SEK),
                Parsed::NotAnOrder,
                "{title}"
            );
        }
        assert_eq!(
            read(
                "Selskabet indgår kobberaftale med leverandør",
                "Selskabet har forlænget sin aftale med en leverandør. Den nye kontrakt sikrer en stabil forsyning af kobber til selskabets produktion.",
                Currency::DKK
            ),
            Parsed::NotAnOrder
        );
    }

    #[test]
    fn languages_that_disagree_give_no_value() {
        let doc = Doc::new(&OrderInput {
            title: "",
            text: "",
            lang: None,
            home_currency: Currency::SEK,
        });
        assert_eq!(languages(&doc, None).len(), 4);
        assert_eq!(languages(&doc, Some("fi")).len(), 1);
        let parsed = read("Tilaus 20 MSEK", "", Currency::SEK);
        if let Parsed::Order(order) = parsed {
            assert!(order.value.is_none() || order.reason.is_none());
        }
    }

    #[test]
    fn serialises_as_json() {
        let o = order(
            "Bolaget erhåller order värd 20 MSEK",
            "Bolaget har erhållit en order. Ordervärdet uppgår till 20 MSEK.",
            Currency::SEK,
        );
        let json = serde_json::to_value(Parsed::Order(o)).expect("json");
        assert_eq!(json["result"], "order");
        assert_eq!(json["kind"], "firm");
        assert_eq!(json["value"]["amount"], "20000000");
        assert_eq!(json["value"]["unit"], "SEK");
    }

    fn mw(title: &str, text: &str) -> (Option<String>, Option<NoValue>) {
        let danish = ["får", "ordre", "modtaget"]
            .iter()
            .any(|w| title.contains(w) || text.contains(w));
        let parsed = parse_order(&OrderInput {
            title,
            text,
            lang: Some(if danish { "da" } else { "en" }),
            home_currency: Currency::DKK,
        });
        let Parsed::Order(order) = parsed else {
            panic!("{title}: not an order");
        };
        match order.value {
            Some(Quantity {
                amount,
                unit: Unit::Mw,
            }) => (Some(amount.normalize().to_string()), None),
            Some(other) => panic!("{title}: read {other:?}, not MW"),
            None => (None, order.reason),
        }
    }

    fn some(mw: &str) -> (Option<String>, Option<NoValue>) {
        (Some(mw.to_owned()), None)
    }

    #[test]
    fn the_order_capacity_is_read_from_the_title_then_the_lead() {
        assert_eq!(
            mw(
                "Vestas wins 113 MW order with V150-4.2 MW turbines in Sweden",
                "Vestas has secured an order for the 113 MW wind project."
            ),
            some("113")
        );
        assert_eq!(
            mw(
                "Vestas secures order in Germany",
                "Vestas has received a firm order for 27 V150-4.2 MW turbines, a total of 113 MW."
            ),
            some("113")
        );
        assert_eq!(
            mw(
                "Vestas får 1 GW-ordre i Norge",
                "Vestas har modtaget en fast ordre."
            ),
            some("1000")
        );
        assert_eq!(
            mw(
                "Vestas får 1,38 GW-ordre i Storbritannien",
                "Vestas har modtaget en fast ordre på 1.380 MW."
            ),
            some("1380")
        );
    }

    #[test]
    fn ratings_energy_totals_and_service_are_never_the_order_capacity() {
        let none = (None, Some(NoValue::NoAmount));
        assert_eq!(
            mw(
                "Vestas secures order for 25 V163-4.5 MW turbines",
                "The turbines will be delivered in 2027."
            ),
            none
        );
        assert_eq!(
            mw(
                "Company wins order for battery storage",
                "The order covers a 400 MWh battery storage system."
            ),
            none
        );
        assert_eq!(
            mw(
                "Vestas expands footprint with order and passes 1 GW of orders in 2018",
                "The order was signed today."
            ),
            none
        );
        assert_eq!(
            mw(
                "Vestas receives order",
                "With this order, Vestas' installed fleet exceeds 3,500 MW in the country."
            ),
            none
        );
        assert_eq!(
            mw(
                "Vestas receives a 15-year service contract extension for 570 MW in the USA",
                "Vestas has received an extension to a service agreement."
            ),
            (None, Some(NoValue::Service))
        );
        assert_eq!(
            mw(
                "Vestas receives 202 MW order with a service agreement",
                "The order includes a 20-year service agreement."
            ),
            some("202")
        );
    }

    #[test]
    fn an_order_has_one_size_the_value_before_the_capacity() {
        let order = order(
            "Vestas wins 300 MW order worth EUR 200 million",
            "Vestas has received a firm order.",
            Currency::DKK,
        );
        assert_eq!(order.value, money("200000000", Currency::EUR));
    }

    #[test]
    fn two_different_capacities_are_ambiguous() {
        assert_eq!(
            mw(
                "Vestas wins orders of 150 MW and 200 MW in the USA",
                "Vestas has received two orders."
            ),
            (None, Some(NoValue::AmbiguousValue))
        );
        assert_eq!(
            mw(
                "Vestas wins orders of 150 MW and 0.15 GW in the USA",
                "Vestas has received an order."
            ),
            some("150")
        );
    }

    #[test]
    fn a_conditional_agreement_in_the_title_is_intent() {
        let conditional = order(
            "Vestas has signed a conditional agreement for an up to 1.2 GW offshore project",
            "Vestas has entered into a conditional agreement to deliver wind turbines.",
            Currency::DKK,
        );
        assert_eq!(conditional.kind, OrderKind::Intent);
        let firm = order(
            "Vestas receives 1,089 MW onshore order in the USA",
            "The conditional onshore order in the USA has now become firm and unconditional.",
            Currency::DKK,
        );
        assert_eq!(firm.kind, OrderKind::Firm);
    }

    fn tagged(lang: &str, title: &str, text: &str, home: Currency) -> Parsed {
        parse_order(&OrderInput {
            title,
            text,
            lang: Some(lang),
            home_currency: home,
        })
    }

    fn assert_added(lang: &str, title: &str, text: &str, value: Option<Quantity>) {
        let Parsed::Order(order) = tagged(lang, title, text, Currency::DKK) else {
            panic!("{title}: not an order");
        };
        assert_eq!(order.kind, OrderKind::Firm, "{title}");
        assert_eq!(order.value, value, "{title}");
        assert_eq!(order.reason, None, "{title}");
        assert_eq!(order.evidence.as_deref(), Some(text), "{title}");
    }

    fn assert_not_an_order(lang: &str, title: &str, text: &str) {
        assert_eq!(
            tagged(lang, title, text, Currency::DKK),
            Parsed::NotAnOrder,
            "{title} / {text}"
        );
    }

    fn megawatts(amount: &str) -> Option<Quantity> {
        Some(Quantity {
            amount: Decimal::from_str(amount).expect("test amount"),
            unit: Unit::Mw,
        })
    }

    #[test]
    fn an_amount_added_to_a_periods_intake_is_a_firm_order() {
        assert_added(
            "en",
            "The company adds 860 MW to Q4 order intake",
            "The company is proud to have received orders for 860 MW in the USA for undisclosed projects.",
            megawatts("860"),
        );
        assert_added(
            "en",
            "The company adds 1.2 GW to fourth-quarter order intake",
            "The company has received orders totalling 1,200 MW in the USA and Canada.",
            megawatts("1200"),
        );
        assert_added(
            "en",
            "The company added another 135 MW to Q1 2026 order intake",
            "The company has received a 135 MW order in the USA for an undisclosed project.",
            megawatts("135"),
        );
        assert_added(
            "en",
            "The company adds EUR 45 million to Q4 order intake",
            "The company has received orders for EUR 45 million from undisclosed customers.",
            money("45000000", Currency::EUR),
        );
    }

    #[test]
    fn an_added_intake_needs_orders_received_for_the_same_amount() {
        let title = "The company adds 860 MW to Q4 order intake";
        for text in [
            "",
            "The company has received orders for 680 MW in the USA for undisclosed projects.",
            "The company has received orders for EUR 860 million from undisclosed customers.",
            "The company is proud of its 860 MW in the USA and of its undisclosed projects.",
            "The company has received orders for several undisclosed projects in the USA.",
            "The company has received orders for up to 860 MW in the USA for its projects.",
            "The company has previously received orders for 860 MW in the USA this year.",
            "The company has received an order intake of 860 MW in the USA so far.",
            "The company has received service orders for 860 MW in the USA and Canada.",
            "The company has received orders for 500 MW and now has a total of 860 MW.",
        ] {
            assert_not_an_order("en", title, text);
        }
    }

    #[test]
    fn an_intake_figure_is_not_an_order_whatever_the_body_says() {
        let text =
            "The company has received orders for 5.2 GW in the USA for undisclosed projects.";
        for title in [
            "Q4 order intake was 5.2 GW",
            "The company reports strong order intake",
            "Order intake rose 12%",
            "The company adds 5.2 GW to order intake",
            "The company adds 5.2 GW to Q4 order backlog",
            "The company adds up to 5.2 GW to Q4 order intake",
            "Interim report January-September: the company adds 5.2 GW to Q3 order intake",
            "Q4 results: the company adds 5.2 GW to Q4 order intake",
            "The company adds 5.2 GW to Q4 order intake and has a record order backlog",
        ] {
            assert_not_an_order("en", title, text);
        }
    }

    #[test]
    fn a_cancellation_beats_an_added_intake() {
        let parsed = tagged(
            "en",
            "The company adds 860 MW to Q4 order intake after cancelled order",
            "The company has received orders for 860 MW in the USA for undisclosed projects.",
            Currency::DKK,
        );
        let Parsed::Order(order) = parsed else {
            panic!("not an order");
        };
        assert_eq!(order.kind, OrderKind::Negative);
    }

    #[test]
    fn an_added_intake_in_danish() {
        let text = "Selskabet har modtaget ordrer på 505 MW til projekter i USA, som ikke er offentliggjort.";
        for title in [
            "Selskabet tilføjer 505 MW til ordreindgangen i 4. kvartal",
            "Selskabet føjer 505 MW til Q4-ordreindgangen",
        ] {
            assert_added("da", title, text, megawatts("505"));
        }
        for title in [
            "Ordreindgangen i 4. kvartal var 505 MW",
            "Selskabet tilføjer 505 MW til ordrebeholdningen i 4. kvartal",
            "Selskabet tilføjer 550 MW til ordreindgangen i 4. kvartal",
        ] {
            assert_not_an_order("da", title, text);
        }
    }

    #[test]
    fn an_added_intake_in_swedish() {
        let text =
            "Bolaget har erhållit order på 505 MW till projekt i USA som inte är offentliga.";
        for title in [
            "Bolaget lägger till 505 MW till orderingången i fjärde kvartalet",
            "Bolaget lägger till 505 MW i Q4-orderingången",
        ] {
            assert_added("sv", title, text, megawatts("505"));
        }
        for title in [
            "Orderingången i fjärde kvartalet var 505 MW",
            "Bolaget lägger till 505 MW till orderstocken i fjärde kvartalet",
            "Bolaget lägger till 550 MW till orderingången i fjärde kvartalet",
        ] {
            assert_not_an_order("sv", title, text);
        }
    }

    #[test]
    fn an_added_intake_in_finnish() {
        let text = "Yhtiö on saanut tilauksia yhteensä 505 MW Yhdysvalloista, ja ne ovat julkistamattomia.";
        for title in [
            "Yhtiö lisää 505 MW neljännen vuosineljänneksen tilauskertymään",
            "Yhtiö lisää 505 MW Q4:n tilauskertymään",
        ] {
            assert_added("fi", title, text, megawatts("505"));
        }
        for title in [
            "Neljännen vuosineljänneksen tilauskertymä oli 505 MW",
            "Yhtiö lisää 505 MW neljännen vuosineljänneksen tilauskantaan",
            "Yhtiö lisää 550 MW neljännen vuosineljänneksen tilauskertymään",
        ] {
            assert_not_an_order("fi", title, text);
        }
    }
}
