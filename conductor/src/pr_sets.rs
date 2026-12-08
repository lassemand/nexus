//! Closing per-pull-request sets (`gh-<repo>-pr-<n>`, NEX-325).
//!
//! A comment on a pull request no set owns makes such a set. It has no Linear
//! issues, so the Linear completeness check never closes it. The close sweep
//! instead asks GitHub, through the author app, whether its pull request is
//! merged or closed, and closes the set through the same [`crate::closing`]
//! path once it has been idle for the grace period.

use async_trait::async_trait;

use crate::github_api::GithubApiError;
use crate::registry::GroupKey;
use crate::resolve::{fallback_key, is_pr_fallback_name};

/// What the close sweep needs to know about a pull request.
#[async_trait]
pub trait PullRequestState: Send + Sync {
    /// Whether the pull request is still open (not merged, not closed). Any
    /// error means "unknown", and the set is left alone.
    async fn is_open(&self, repo: &str, number: u64) -> Result<bool, GithubApiError>;
}

/// A per-pull-request set the sweep may close: idle past the grace period,
/// nothing queued, not blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSetCandidate {
    /// The set's key.
    pub key: GroupKey,
    /// The repository recorded when the set was made, if it was.
    pub pr_repo: Option<String>,
    /// The pull request number recorded when the set was made, if it was.
    pub pr_number: Option<i64>,
}

impl PrSetCandidate {
    /// The pull request this set belongs to: the recorded one, else (a set
    /// made before it was recorded) the number in the slug, but only when
    /// `known_repo` with that number gives back exactly this slug. `None`
    /// when it cannot be told, which leaves the set to a manual close.
    pub fn pull_request(&self, known_repo: Option<&str>) -> Option<(String, u64)> {
        if let (Some(repo), Some(number)) = (&self.pr_repo, self.pr_number) {
            return u64::try_from(number).ok().map(|n| (repo.clone(), n));
        }
        let slug = self.key.slug();
        if !is_pr_fallback_name(&slug) {
            return None;
        }
        let number: u64 = slug.rsplit_once("-pr-")?.1.parse().ok()?;
        let repo = known_repo?;
        (fallback_key(repo, number).slug() == slug).then(|| (repo.to_string(), number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(slug: &str, repo: Option<&str>, number: Option<i64>) -> PrSetCandidate {
        PrSetCandidate {
            key: GroupKey::Named(slug.into()),
            pr_repo: repo.map(str::to_string),
            pr_number: number,
        }
    }

    #[test]
    fn the_recorded_pull_request_wins() {
        let c = candidate("gh-a-b-pr-1", Some("Other/Repo"), Some(7));
        assert_eq!(
            c.pull_request(Some("lassemand/nexus")),
            Some(("Other/Repo".into(), 7))
        );
    }

    #[test]
    fn an_older_set_is_matched_against_the_known_repo() {
        let c = candidate("gh-lassemand-nexus-pr-153", None, None);
        assert_eq!(
            c.pull_request(Some("lassemand/nexus")),
            Some(("lassemand/nexus".into(), 153))
        );
    }

    #[test]
    fn an_older_set_of_another_repo_is_not_guessed() {
        let c = candidate("gh-someone-else-pr-153", None, None);
        assert_eq!(c.pull_request(Some("lassemand/nexus")), None);
        assert_eq!(c.pull_request(None), None);
    }

    #[test]
    fn a_named_set_that_only_looks_like_one_is_not_a_pr_set() {
        let c = candidate("gh-tools", None, None);
        assert_eq!(c.pull_request(Some("lassemand/nexus")), None);
    }
}
