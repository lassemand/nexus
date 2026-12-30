//! What a Dependabot pull request updates, read from its commit messages, and
//! whether its finished checks need a ticket. The rules are those of
//! `scripts/ci/dependabot-automerge.py`, so the auto-merge and the tickets
//! agree on what a major update is.

use serde_json::Value;

use super::github::text;
use super::Kind;

/// Dependabot's GitHub login.
pub const DEPENDABOT: &str = "dependabot[bot]";

/// How far a dependency moves, as Dependabot counts it (0.23 to 0.24 is minor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Update {
    Patch,
    Minor,
    Unknown,
    Major,
}

impl Update {
    /// The name used in the context.
    pub fn as_str(self) -> &'static str {
        match self {
            Update::Patch => "patch",
            Update::Minor => "minor",
            Update::Unknown => "unknown",
            Update::Major => "major",
        }
    }
}

/// One updated dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    pub old: String,
    pub new: String,
    pub update: Update,
}

fn version(text: &str) -> Option<Vec<u64>> {
    let core = text.strip_prefix('v').unwrap_or(text);
    let core = core.split(['-', '+']).next()?;
    core.split('.').map(|p| p.parse().ok()).collect()
}

/// The update type from two versions; unknown unless both are numeric and
/// `new` is higher.
fn update_between(old: &str, new: &str) -> Update {
    let (Some(mut a), Some(mut b)) = (version(old), version(new)) else {
        return Update::Unknown;
    };
    let width = a.len().max(b.len()).max(3);
    a.resize(width, 0);
    b.resize(width, 0);
    if b <= a {
        Update::Unknown
    } else if a[0] != b[0] {
        Update::Major
    } else if a[1] != b[1] {
        Update::Minor
    } else {
        Update::Patch
    }
}

/// `(name, old, new)` of a line like ``Updates `a` from 1 to 2``.
fn from_to(line: &str) -> Option<(String, String, String)> {
    let rest = line
        .strip_prefix("Updates ")
        .or_else(|| line.strip_prefix("Bumps "))?;
    let (name, rest) = if let Some(quoted) = rest.strip_prefix('`') {
        quoted.split_once('`')?
    } else if let Some(linked) = rest.strip_prefix('[') {
        let (name, rest) = linked.split_once("](")?;
        (name, rest.split_once(')')?.1)
    } else {
        let end = rest.find(' ')?;
        rest.split_at(end)
    };
    let mut words = rest.strip_prefix(" from ")?.split_whitespace();
    let old = words.next()?;
    if words.next()? != "to" {
        return None;
    }
    let new = words.next()?.trim_end_matches('.');
    let clean = |v: &str| v.trim_matches('`').to_string();
    Some((name.to_string(), clean(old), clean(new)))
}

/// What a Dependabot commit message says it updates; empty when it has no
/// `updated-dependencies` block.
pub fn dependencies_of(message: &str) -> Vec<Dependency> {
    let lines: Vec<&str> = message.lines().map(|l| l.trim_end()).collect();
    let Some(start) = (1..lines.len())
        .rev()
        .find(|&i| lines[i] == "updated-dependencies:" && lines[i - 1] == "---")
    else {
        return Vec::new();
    };
    let Some(len) = lines[start..].iter().position(|l| *l == "...") else {
        return Vec::new();
    };
    let versions: Vec<_> = lines[..start].iter().filter_map(|l| from_to(l)).collect();

    let mut entries: Vec<Vec<(&str, &str)>> = Vec::new();
    for line in &lines[start + 1..start + len] {
        let field = if let Some(first) = line.strip_prefix("- ") {
            entries.push(Vec::new());
            first
        } else if let Some(next) = line.strip_prefix("  ") {
            next
        } else {
            continue;
        };
        if let (Some(entry), Some((key, value))) = (entries.last_mut(), field.split_once(':')) {
            entry.push((key, value.trim().trim_matches(['\'', '"'])));
        }
    }

    entries
        .iter()
        .filter(|e| !e.is_empty())
        .map(|entry| {
            let get = |key: &str| entry.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
            let name = get("dependency-name").unwrap_or("?");
            let pairs: Vec<_> = versions.iter().filter(|(n, _, _)| n == name).collect();
            let update = match get("update-type") {
                Some(stated) => match stated.rsplit("semver-").next() {
                    Some("major") => Update::Major,
                    Some("minor") => Update::Minor,
                    Some("patch") => Update::Patch,
                    _ => Update::Unknown,
                },
                None => pairs
                    .iter()
                    .map(|(_, old, new)| update_between(old, new))
                    .max()
                    .unwrap_or(Update::Unknown),
            };
            Dependency {
                name: name.to_string(),
                old: pairs.first().map_or("?".into(), |(_, old, _)| old.clone()),
                new: get("dependency-version")
                    .map(str::to_string)
                    .or_else(|| pairs.last().map(|(_, _, new)| new.clone()))
                    .unwrap_or_else(|| "?".into()),
                update,
            }
        })
        .collect()
}

/// Every dependency Dependabot's own commits update.
pub fn updates(commits: &[Value]) -> Vec<Dependency> {
    commits
        .iter()
        .filter(|c| c["author"]["login"] == DEPENDABOT)
        .flat_map(|c| dependencies_of(text(&c["commit"]["message"])))
        .collect()
}

/// The ticket finished checks need: any failure, or a major update that
/// passed. A minor or patch update that passed needs none.
pub fn decide(failed: bool, updates: &[Dependency]) -> Option<Kind> {
    if failed {
        Some(Kind::DependabotCiFailed)
    } else if updates.iter().any(|d| d.update == Update::Major) {
        Some(Kind::DependabotMajor)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(deps: &[(&str, &str)]) -> String {
        let mut out = String::from("chore(deps): bump\n\n---\nupdated-dependencies:\n");
        for (name, update) in deps {
            out += &format!(
                "- dependency-name: {name}\n  dependency-version: 2.0.0\n  dependency-type: direct:production\n  update-type: version-update:semver-{update}\n"
            );
        }
        out + "...\n\nSigned-off-by: dependabot[bot] <support@github.com>"
    }

    fn commit(author: &str, message: String) -> Value {
        serde_json::json!({ "author": { "login": author }, "commit": { "message": message } })
    }

    fn kind(failed: bool, deps: &[(&str, &str)]) -> Option<Kind> {
        decide(failed, &updates(&[commit(DEPENDABOT, message(deps))]))
    }

    #[test]
    fn red_always_needs_a_ticket() {
        for update in ["minor", "major"] {
            assert_eq!(
                kind(true, &[("a", update)]),
                Some(Kind::DependabotCiFailed),
                "{update}"
            );
        }
        assert_eq!(decide(true, &[]), Some(Kind::DependabotCiFailed));
    }

    #[test]
    fn green_needs_one_only_for_a_major() {
        assert_eq!(kind(false, &[("a", "minor"), ("b", "patch")]), None);
        assert_eq!(kind(false, &[("a", "major")]), Some(Kind::DependabotMajor));
        assert_eq!(
            kind(false, &[("a", "minor"), ("b", "major")]),
            Some(Kind::DependabotMajor)
        );
    }

    #[test]
    fn only_dependabots_own_commits_count() {
        let commits = [commit("someone", message(&[("a", "major")]))];
        assert!(updates(&commits).is_empty());
    }

    #[test]
    fn versions_decide_where_no_type_is_stated() {
        let text = "Bumps the x group\n\nUpdates `a` from 1.2.3 to 2.0.0\nUpdates `b` from 0.23.1 to 0.24.0\n\
                    Bumps [c](https://x) from v1.2.3 to v1.2.4.\n\n---\nupdated-dependencies:\n\
                    - dependency-name: a\n  dependency-type: indirect\n- dependency-name: b\n- dependency-name: c\n\
                    - dependency-name: d\n...\n";
        let found = dependencies_of(text);
        let types: Vec<_> = found.iter().map(|d| d.update).collect();
        assert_eq!(
            types,
            [Update::Major, Update::Minor, Update::Patch, Update::Unknown]
        );
        assert_eq!(
            (found[0].old.as_str(), found[0].new.as_str()),
            ("1.2.3", "2.0.0")
        );
        assert_eq!(found[2].new, "v1.2.4");
    }

    #[test]
    fn a_message_without_the_block_has_no_updates() {
        assert!(dependencies_of("chore: update-type: version-update:semver-major").is_empty());
        assert!(dependencies_of("---\nupdated-dependencies:\n- dependency-name: a").is_empty());
        assert!(dependencies_of("").is_empty());
    }
}
