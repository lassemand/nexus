//! Sentences and words of a release.
//!
//! MFN texts are hard-wrapped at about 80 characters, so a single line break
//! is not a boundary; a blank line, a bullet and a full stop before an
//! upper-case letter are. Abbreviations that end in a full stop inside a
//! sentence (`mio.`, `mia.`, `milj.`, `kr.`, `ca.`, `approx.`) and ordinal
//! dates (`30. juni`) do not end it.

/// Abbreviations whose full stop does not end a sentence.
const ABBREVIATIONS: &[&str] = &[
    "mio", "mia", "milj", "mdr", "md", "mrd", "kr", "ca", "approx", "appr", "inkl", "incl", "nr",
    "no", "st", "bl", "t", "ex", "fr", "o", "jf", "jfr", "e", "g", "i", "dvs", "mm", "resp", "vs",
    "etc", "abt", "oy", "ab", "a", "s", "asa", "co", "inc", "ltd", "plc", "dr", "mr", "ms", "nok",
    "sek", "dkk", "eur", "usd", "kl", "klo", "esim", "ns", "mrd", "m",
];

/// A sentence: its byte range in the text and whether it is the title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sentence {
    pub start: usize,
    pub end: usize,
    pub in_title: bool,
}

/// A word: lower-case letters and digits, with its byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

fn last_word_before(s: &str, at: usize) -> &str {
    let head = &s[..at];
    let start = head
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphanumeric())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    &head[start..]
}

/// Splits `s[from..to]` into sentences.
pub(crate) fn sentences(s: &str, from: usize, to: usize, in_title: bool) -> Vec<Sentence> {
    let mut out = Vec::new();
    let mut start = from;
    let push = |start: usize, end: usize, out: &mut Vec<Sentence>| {
        let piece = &s[start..end];
        if piece.chars().any(char::is_alphanumeric) {
            out.push(Sentence {
                start,
                end,
                in_title,
            });
        }
    };
    let mut iter = s[from..to]
        .char_indices()
        .map(|(i, c)| (i + from, c))
        .peekable();
    while let Some((i, c)) = iter.next() {
        match c {
            '\n' => {
                let rest = &s[i + 1..to];
                let trimmed = rest.trim_start_matches([' ', '\t', '\u{a0}', '\r']);
                let blank = trimmed.starts_with('\n');
                let bullet = trimmed.starts_with("* ")
                    || trimmed.starts_with("- ")
                    || trimmed.starts_with('•')
                    || trimmed.starts_with('|')
                    || trimmed.starts_with("──");
                if blank || bullet {
                    push(start, i, &mut out);
                    start = i + 1;
                }
            }
            '.' | '!' | '?' => {
                let next = iter.peek().map(|(_, n)| *n);
                if !matches!(next, Some(n) if n.is_whitespace()) {
                    continue;
                }
                let rest = s[i + 1..to].trim_start();
                let next_char = rest.chars().next();
                let starts_upper = next_char.is_some_and(|n| {
                    n.is_uppercase() || matches!(n, '"' | '”' | '“' | '«' | '(' | '[' | '*' | '-')
                });
                if !starts_upper {
                    continue;
                }
                if c == '.' {
                    let word = last_word_before(s, i);
                    let lower = word.to_lowercase();
                    let numeric = !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
                    let abbreviation = ABBREVIATIONS.contains(&lower.as_str());
                    if abbreviation || (numeric && word.len() <= 2) {
                        continue;
                    }
                }
                push(start, i + 1, &mut out);
                start = i + 1;
            }
            _ => {}
        }
    }
    push(start, to, &mut out);
    out
}

/// The words of `s[from..to]`, lower-cased, at most `limit` of them.
pub(crate) fn words(s: &str, from: usize, to: usize) -> Vec<Word> {
    let mut out = Vec::new();
    let mut current: Option<usize> = None;
    for (i, c) in s[from..to].char_indices() {
        let i = i + from;
        if c.is_alphanumeric() {
            if current.is_none() {
                current = Some(i);
            }
        } else if let Some(start) = current.take() {
            out.push(Word {
                text: s[start..i].to_lowercase(),
                start,
                end: i,
            });
        }
    }
    if let Some(start) = current {
        out.push(Word {
            text: s[start..to].to_lowercase(),
            start,
            end: to,
        });
    }
    out
}

/// At most `max` bytes of `s` from its start, cut at a character boundary.
pub(crate) fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `s` with runs of white space as one space, trimmed.
pub(crate) fn squeeze(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<&str> {
        sentences(s, 0, s.len(), false)
            .into_iter()
            .map(|x| s[x.start..x.end].trim())
            .collect()
    }

    #[test]
    fn abbreviations_and_dates_do_not_end_a_sentence() {
        let s = "Kontrakten er på 1,95 mia. kr. Den løber til 30. juni 2027. Næste sætning.";
        assert_eq!(
            split(s),
            vec![
                "Kontrakten er på 1,95 mia. kr. Den løber til 30. juni 2027.",
                "Næste sætning."
            ]
        );
        let s = "Värd ca. 20 MSEK. Leverans\nsker 2027.\n\nNy del";
        assert_eq!(
            split(s),
            vec!["Värd ca. 20 MSEK.", "Leverans\nsker 2027.", "Ny del"]
        );
    }

    #[test]
    fn bullets_end_a_sentence() {
        let s = "Highlights\n* Revenue SEK 10m\n* Orders SEK 20m";
        assert_eq!(
            split(s),
            vec!["Highlights", "* Revenue SEK 10m", "* Orders SEK 20m"]
        );
    }

    #[test]
    fn clip_respects_char_boundaries() {
        assert_eq!(clip("åäö", 3), "å");
        assert_eq!(clip("abc", 10), "abc");
    }
}
