//! The word lists of one language and how a word is matched against them.
//!
//! Each list holds phrases; a phrase is a sequence of patterns, one per word.
//! A pattern matches a lower-case word:
//!
//! * `~stem`: the word contains `stem` (compounds: `ordervärdet`,
//!   `kääntöpuominosturitilaus`, `rammeaftale`);
//! * `word$`: the word is exactly `word`;
//! * a pattern of three letters or fewer: the word is exactly the pattern;
//! * otherwise: the word starts with the pattern (`utse` matches `utsett`).

use super::text::Word;

/// A phrase: one pattern per word.
pub(crate) type Phrase = &'static [&'static str];

/// How a title says that new orders are added to a period's order intake
/// (`adds 860 MW to Q4 order intake`), and how the body then says that those
/// orders were received.
pub(crate) struct IntakeAdd {
    /// The verb before the amount (`adds`).
    pub verbs: &'static [Phrase],
    /// The word right after the amount (`to`); empty when the language says it
    /// with the case of the intake word (`tilauskertymään`).
    pub to: &'static [Phrase],
    /// The period (`Q4`, `fourth quarter`).
    pub period: &'static [Phrase],
    /// The intake the amount is added to, never a backlog.
    pub intake: &'static [Phrase],
    /// The period may also follow the intake (`ordreindgangen i 4. kvartal`).
    pub period_may_follow: bool,
    /// In the body: received (an order).
    pub received: &'static [Phrase],
}

/// The word lists of one language. Nothing in it names a company.
pub(crate) struct Lexicon {
    /// The language's code (`sv`, `da`, `fi`, `en`).
    pub code: &'static str,
    /// Frequent short words that tell the language apart.
    pub stopwords: &'static [&'static str],
    /// In the title: the release is about something else (a report, a
    /// buyback, financing, an acquisition, a court case, shares).
    pub not_order: &'static [Phrase],
    /// In the title: order intake or backlog figures.
    pub intake: &'static [Phrase],
    /// New orders added to a period's order intake: the exception to `intake`.
    pub intake_add: IntakeAdd,
    /// In the title, without a strong order word: a partnership or licence.
    pub cooperation: &'static [Phrase],
    /// The company buys (supply security, its own charter).
    pub buyer_side: &'static [Phrase],
    /// Words that name an order or contract.
    pub order_strong: &'static [Phrase],
    /// Words that may name one (agreement, deal).
    pub order_weak: &'static [Phrase],
    /// Words that name a received order (not a framework or a contract).
    pub firm_order: &'static [Phrase],
    /// Cancelled, reduced or postponed.
    pub cancel: &'static [Phrase],
    /// In the title: a conditional agreement or order, never a firm order
    /// (`conditional agreement`, `betinget aftale`). Only the title counts: a
    /// firm order's lead may say its conditional order became unconditional.
    pub conditional: &'static [Phrase],
    /// Letter of intent, selected supplier, negotiations, standstill.
    pub intent: &'static [Phrase],
    /// Read anywhere in the text: the award can still be appealed.
    pub standstill: &'static [Phrase],
    /// The final contract is signed (overrides a standstill).
    pub final_contract: &'static [Phrase],
    /// A framework agreement or a potential, not committed, value.
    pub framework: &'static [Phrase],
    /// An option or extension is expected, not exercised yet.
    pub pending: &'static [Phrase],
    /// Words of an option or extension.
    pub extension: &'static [Phrase],
    /// An option was exercised, or the contract continues.
    pub exercised: &'static [Phrase],
    /// Option words next to an amount.
    pub option: &'static [Phrase],
    /// Including (an option).
    pub including: &'static [Phrase],
    /// Words that join a second amount (`7 MSEK with an option of 15 MSEK`).
    pub joining: &'static [&'static str],
    /// Revenue and sales.
    pub revenue: &'static [Phrase],
    /// Order intake and backlog next to an amount.
    pub backlog: &'static [Phrase],
    /// Earlier, original, previously announced.
    pub earlier: &'static [Phrase],
    /// Profit, prices, costs, budgets, investments, loans, damages.
    pub financial: &'static [Phrase],
    /// The company's own share of a joint contract.
    pub own_share: &'static [Phrase],
    /// A yearly rate (`per year`, `årsvolym`), not an order's value.
    pub rate: &'static [Phrase],
    /// Up to.
    pub up_to: &'static [Phrase],
    /// Value, worth.
    pub value: &'static [Phrase],
}

/// True if `pattern` matches the lower-case `word`.
pub(crate) fn word_matches(pattern: &str, word: &str) -> bool {
    if let Some(stem) = pattern.strip_prefix('~') {
        word.contains(stem)
    } else if let Some(whole) = pattern.strip_suffix('$') {
        word == whole
    } else if pattern.chars().count() <= 3 {
        word == pattern
    } else {
        word.starts_with(pattern)
    }
}

/// True if `phrase` matches the words starting at `at`.
pub(crate) fn phrase_at(phrase: Phrase, words: &[Word], at: usize) -> bool {
    at + phrase.len() <= words.len()
        && phrase
            .iter()
            .enumerate()
            .all(|(offset, pattern)| word_matches(pattern, &words[at + offset].text))
}

/// The length of the first of `phrases` that matches at `at`.
pub(crate) fn match_at(phrases: &[Phrase], words: &[Word], at: usize) -> Option<usize> {
    phrases
        .iter()
        .find(|phrase| phrase_at(phrase, words, at))
        .map(|phrase| phrase.len())
}

/// The first position in `words` where one of `phrases` matches.
pub(crate) fn find(phrases: &[Phrase], words: &[Word]) -> Option<usize> {
    (0..words.len()).find(|at| match_at(phrases, words, *at).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(word_matches("~order", "ordervärdet"));
        assert!(word_matches("~order", "avropsorder"));
        assert!(word_matches("join$", "join"));
        assert!(!word_matches("join$", "joint"));
        assert!(word_matches("upp", "upp"));
        assert!(!word_matches("upp", "uppgår"));
        assert!(word_matches("kontrakt", "kontraktsvärde"));
        assert!(!word_matches("kontrakt", "säkerhetskontrakt"));
    }
}
