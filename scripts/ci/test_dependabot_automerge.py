#!/usr/bin/env python3
"""Tests of scripts/ci/dependabot-automerge.py, without the network: GitHub is a
fake, and the commit messages are Dependabot's own from this repository.

    python3 scripts/ci/test_dependabot_automerge.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import sys
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("dependabot_automerge", HERE / "dependabot-automerge.py")
d = importlib.util.module_from_spec(spec)
assert spec.loader is not None
sys.modules["dependabot_automerge"] = d
spec.loader.exec_module(d)

REPO = "o/r"
SHA = "a" * 40
APP = "updater[bot]"

GROUPED = """chore(deps): bump the cargo-minor-patch group across 1 directory with 2 updates

Bumps the cargo-minor-patch group with 2 updates in the / directory: [tokio](https://github.com/tokio-rs/tokio) and [clap](https://github.com/clap-rs/clap).


Updates `tokio` from 1.54.2 to 1.55.0
- [Release notes](https://github.com/tokio-rs/tokio/releases)
- [Commits](https://github.com/tokio-rs/tokio/compare/tokio-1.54.2...tokio-1.55.0)

Updates `clap` from 4.6.7 to 4.6.10
- [Release notes](https://github.com/clap-rs/clap/releases)

---
updated-dependencies:
- dependency-name: clap
  dependency-version: 4.6.10
  dependency-type: direct:production
  update-type: version-update:semver-patch
  dependency-group: cargo-minor-patch
- dependency-name: tokio
  dependency-version: 1.55.0
  dependency-type: direct:production
  update-type: version-update:semver-minor
  dependency-group: cargo-minor-patch
...

Signed-off-by: dependabot[bot] <support@github.com>"""

GROUPED_MAJOR = """chore(deps): bump the github-actions group with 2 updates

Bumps the github-actions group with 2 updates: [actions/checkout](https://github.com/actions/checkout) and [moonrepo/setup-toolchain](https://github.com/moonrepo/setup-toolchain).


Updates `actions/checkout` from 6 to 7
- [Commits](https://github.com/actions/checkout/compare/v6...v7)

Updates `moonrepo/setup-toolchain` from 0.6.4 to 0.6.5

---
updated-dependencies:
- dependency-name: actions/checkout
  dependency-version: '7'
  dependency-type: direct:production
  update-type: version-update:semver-major
  dependency-group: github-actions
- dependency-name: moonrepo/setup-toolchain
  dependency-version: 0.6.5
  dependency-type: direct:production
  update-type: version-update:semver-patch
  dependency-group: github-actions
...

Signed-off-by: dependabot[bot] <support@github.com>"""

INDIRECT = """chore(deps): bump rustls from 0.23.38 to 0.23.49

Bumps [rustls](https://github.com/rustls/rustls) from 0.23.38 to 0.23.49.
- [Release notes](https://github.com/rustls/rustls/releases)

---
updated-dependencies:
- dependency-name: rustls
  dependency-version: 0.23.49
  dependency-type: indirect
...

Signed-off-by: dependabot[bot] <support@github.com>"""


def single(update: str, old: str = "1.0.0", new: str = "1.0.1") -> str:
    return (f"chore(deps): bump x from {old} to {new}\n\nBumps [x](https://e/x) from {old} to {new}.\n\n"
            f"---\nupdated-dependencies:\n- dependency-name: x\n  dependency-version: {new}\n"
            f"  dependency-type: direct:production\n  update-type: version-update:semver-{update}\n...\n")


def commit(message: str = "fix", author: str = d.DEPENDABOT, committer: str = "web-flow", verified: bool = True):
    return {"sha": "c" * 40, "author": {"login": author} if author else None, "committer": {"login": committer},
            "commit": {"message": message, "verification": {"verified": verified}}}


class FakeGitHub:
    def __init__(self, message: str = GROUPED, extra: list | None = None, states: list[str] | None = None, **pull):
        self.commit_list = [commit(message)] + (extra or [])
        self.states = states or ["clean"]
        self.fields = {"number": 7, "state": "open", "title": "chore(deps): bump things",
                       "html_url": "https://e/7", "user": {"login": d.DEPENDABOT}, "labels": [],
                       "head": {"sha": SHA, "repo": {"full_name": REPO}}, "commits": len(self.commit_list), **pull}
        self.later: dict = {}
        self.checks = [{"status": "completed", "conclusion": "success"}]
        self.posted: list[str] = []
        self.merged: list[tuple] = []
        self.refuse: list[Exception] = []
        self.reads = 0

    def pull(self, number):
        state = self.states[min(max(self.reads - 1, 0), len(self.states) - 1)]
        later = self.later if self.reads else {}
        self.reads += 1
        return {**self.fields, **later, "mergeable_state": state}

    def pulls_of(self, sha):
        return [{**self.fields, "number": 6, "state": "closed"}, self.fields]

    def commits(self, number):
        return self.commit_list

    def check_runs(self, sha, name):
        assert (sha, name) == (SHA, "ci-ok")
        return self.checks

    def comments(self, number):
        return [{"body": b} for b in self.posted]

    def comment(self, number, body):
        self.posted.append(body)

    def merge(self, number, sha, title):
        if self.refuse:
            raise self.refuse.pop(0)
        self.merged.append((number, sha, title))


def ci_run(**fields) -> dict:
    return {"event": "pull_request", "conclusion": "success", "head_sha": SHA,
            "pull_requests": [{"number": 7}], **fields}


class Base(unittest.TestCase):
    def go(self, gh, run=None):
        self.slept, self.summaries = [], []
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            merged = d.run_merge(run or ci_run(), REPO, APP, gh, self.summaries.append, self.slept.append)
        self.log = out.getvalue()
        return merged

    def assertMerges(self, gh, run=None):
        self.assertTrue(self.go(gh, run), self.log if hasattr(self, "log") else "")
        self.assertEqual(gh.merged, [(7, SHA, "chore(deps): bump things")])

    def assertSkips(self, gh, reason, run=None):
        self.assertFalse(self.go(gh, run))
        self.assertEqual(gh.merged, [])
        self.assertEqual(self.summaries, [])
        self.assertIn(reason, self.log)
        self.assertEqual(self.log.count("\n"), 1)


class Merges(Base):
    def test_green_minor(self):
        self.assertMerges(FakeGitHub(single("minor", "1.0.0", "1.1.0")))

    def test_green_patch(self):
        self.assertMerges(FakeGitHub(single("patch")))

    def test_grouped_minor_and_patch_with_a_summary(self):
        self.assertMerges(FakeGitHub())
        self.assertIn("#7", self.summaries[0])
        self.assertIn("| tokio | 1.54.2 | 1.55.0 | minor |", self.summaries[0])
        self.assertIn("| clap | 4.6.7 | 4.6.10 | patch |", self.summaries[0])

    def test_indirect_dependency_without_an_update_type(self):
        self.assertMerges(FakeGitHub(INDIRECT))
        self.assertIn("| rustls | 0.23.38 | 0.23.49 | patch |", self.summaries[0])

    def test_a_fix_up_commit_of_the_app(self):
        self.assertMerges(FakeGitHub(extra=[commit(author=APP, committer=APP, verified=False)]))

    def test_the_pull_request_is_found_by_its_head_when_the_event_names_none(self):
        self.assertMerges(FakeGitHub(), ci_run(pull_requests=[]))

    def test_unknown_then_clean(self):
        self.assertMerges(FakeGitHub(states=["unknown", "unknown", "clean"]))
        self.assertEqual(self.slept, [5, 5])

    def test_main_moved_during_the_merge(self):
        gh = FakeGitHub()
        gh.refuse = [d.BaseMoved("405"), d.BaseMoved("405")]
        self.assertMerges(gh)
        self.assertEqual(self.slept, [5, 5])
        self.assertEqual(len(self.summaries), 1)

    def test_main_keeps_moving(self):
        gh = FakeGitHub()
        gh.refuse = [d.BaseMoved("405") for _ in range(9)]
        with self.assertRaises(d.AutomergeError):
            self.go(gh)
        self.assertEqual(len(gh.refuse), 9 - d.MERGE_ATTEMPTS)
        self.assertEqual(gh.merged, [])

    def test_another_refusal_is_not_retried(self):
        gh = FakeGitHub()
        gh.refuse = [d.AutomergeError("403"), d.AutomergeError("403")]
        with self.assertRaises(d.AutomergeError):
            self.go(gh)
        self.assertEqual(len(gh.refuse), 1)


class Skips(Base):
    def test_major_comments_once_per_head(self):
        gh = FakeGitHub(single("major", "1.0.0", "2.0.0"))
        self.assertSkips(gh, "major update of x")
        self.assertSkips(gh, "major update of x")
        self.assertEqual(len(gh.posted), 1)
        self.assertTrue(gh.posted[0].startswith("Not auto-merged: major update of `x`."))
        gh.fields["head"] = {"sha": "b" * 40, "repo": {"full_name": REPO}}
        self.assertSkips(gh, "major update of x", ci_run(head_sha="b" * 40))
        self.assertEqual(len(gh.posted), 2)

    def test_grouped_with_one_major(self):
        gh = FakeGitHub(GROUPED_MAJOR)
        self.assertSkips(gh, "major update of actions/checkout")
        self.assertNotIn("setup-toolchain", gh.posted[0])

    def test_only_a_major_update_is_commented_on(self):
        gh = FakeGitHub(states=["dirty"])
        self.assertSkips(gh, "mergeable_state is dirty")
        self.assertEqual(gh.posted, [])

    def test_red_ci(self):
        self.assertSkips(FakeGitHub(), "conclusion is failure", ci_run(conclusion="failure"))

    def test_a_push_run(self):
        self.assertSkips(FakeGitHub(), "event is push", ci_run(event="push"))

    def test_ci_ok_is_read_again(self):
        for checks, reason in (([], "has not run"),
                               ([{"status": "completed", "conclusion": "failure"}], "is failure"),
                               ([{"status": "in_progress", "conclusion": None}], "is in_progress"),
                               ([{"status": "completed", "conclusion": "success"},
                                 {"status": "completed", "conclusion": "cancelled"}], "is cancelled")):
            gh = FakeGitHub()
            gh.checks = checks
            self.assertSkips(gh, reason)

    def test_stale_head(self):
        self.assertSkips(FakeGitHub(), "but CI ran on", ci_run(head_sha="b" * 40))

    def test_changes_while_it_waits(self):
        for later, reason in (({"head": {"sha": "b" * 40, "repo": {"full_name": REPO}}}, "but CI ran on"),
                              ({"labels": [{"name": "no-automerge"}]}, "no-automerge"),
                              ({"state": "closed"}, "not open")):
            gh = FakeGitHub()
            gh.later = later
            self.assertSkips(gh, reason)

    def test_head_moved_at_the_merge(self):
        gh = FakeGitHub()
        gh.refuse = [d.HeadMoved()]
        self.assertSkips(gh, "the head moved")

    def test_main_moved_and_now_it_conflicts(self):
        gh = FakeGitHub(states=["clean", "dirty"])
        gh.refuse = [d.BaseMoved("405")]
        self.assertFalse(self.go(gh))
        self.assertEqual(gh.merged, [])
        self.assertIn("mergeable_state is dirty", self.log)

    def test_no_open_pull_request(self):
        self.assertSkips(FakeGitHub(state="closed"), "no open pull request", ci_run(pull_requests=[]))

    def test_another_author(self):
        self.assertSkips(FakeGitHub(user={"login": "someone"}), "the author is someone")

    def test_fork_head(self):
        for repo in ({"full_name": "fork/r"}, None):
            self.assertSkips(FakeGitHub(head={"sha": SHA, "repo": repo}), "the head is in")

    def test_label(self):
        self.assertSkips(FakeGitHub(labels=[{"name": "no-automerge"}]), "label no-automerge")

    def test_other_commits(self):
        for extra, reason in ((commit(author="human", committer="human"), "authored by human"),
                              (commit(author="other[bot]"), "authored by other[bot]"),
                              (commit(author=""), "an unknown user"),
                              (commit(GROUPED, committer="human"), "committed by human"),
                              (commit(GROUPED, verified=False), "not verified")):
            self.assertSkips(FakeGitHub(extra=[extra]), reason)

    def test_not_every_commit_was_read(self):
        self.assertSkips(FakeGitHub(commits=300), "read 1 of its 300 commits")

    def test_unknown_update_type(self):
        self.assertSkips(FakeGitHub("chore(deps): bump x"), "does not list")
        self.assertSkips(FakeGitHub(single("strange")), "update type of x is unknown")
        self.assertSkips(FakeGitHub(INDIRECT.replace("0.23.38", "bookworm")), "update type of rustls is unknown")

    def test_mergeable_state(self):
        self.assertSkips(FakeGitHub(states=["dirty"]), "mergeable_state is dirty")
        self.assertEqual(self.slept, [])
        self.assertSkips(FakeGitHub(states=["unknown"]), "mergeable_state is unknown")
        self.assertEqual(self.slept, [5] * 5)


class Rest(unittest.TestCase):
    def merge(self, code: int, body: bytes = b"why"):
        error = urllib.error.HTTPError("u", code, "m", None, io.BytesIO(body))
        with mock.patch.object(d.urllib.request, "urlopen", side_effect=error):
            d.RestGitHub(REPO, "read", "app").merge(7, SHA, "t")

    def test_a_conflict_is_a_moved_head_and_any_other_refusal_fails(self):
        with self.assertRaises(d.HeadMoved):
            self.merge(409)
        for code in (403, 405):
            with self.assertRaisesRegex(d.AutomergeError, "why") as refused:
                self.merge(code)
            self.assertNotIsInstance(refused.exception, d.BaseMoved)

    def test_a_moved_base_is_told_apart(self):
        with self.assertRaises(d.BaseMoved):
            self.merge(405, b'{"message":"Base branch was modified. Review and try the merge again."}')

    def test_a_timeout_fails_with_a_message(self):
        with mock.patch.object(d.urllib.request, "urlopen", side_effect=TimeoutError("timed out")):
            gh = d.RestGitHub(REPO, "read", "app")
            for call in (lambda: gh.pull(7), lambda: gh.merge(7, SHA, "t")):
                with self.assertRaisesRegex(d.AutomergeError, "timed out"):
                    call()

    def test_the_merge_is_a_squash_of_the_checked_head_with_the_app_token(self):
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = b"{}"
        with mock.patch.object(d.urllib.request, "urlopen", return_value=response) as urlopen:
            d.RestGitHub(REPO, "read", "app").merge(7, SHA, "t")
        req = urlopen.call_args.args[0]
        self.assertEqual((req.method, req.full_url), ("PUT", "https://api.github.com/repos/o/r/pulls/7/merge"))
        self.assertEqual(d.json.loads(req.data), {"merge_method": "squash", "sha": SHA, "commit_title": "t"})
        self.assertEqual(req.get_header("Authorization"), "Bearer app")


class Versions(unittest.TestCase):
    def test_update_between(self):
        for old, new, want in (("1.2.3", "1.2.4", "patch"), ("1.2.3", "1.3.0", "minor"), ("1.9", "2", "major"),
                               ("6", "7", "major"), ("v4", "v4.1", "minor"), ("0.23.38", "0.24.0", "minor"),
                               ("1.2.4", "1.2.3", "unknown"), ("1.2.3", "1.2.3", "unknown"),
                               ("bookworm", "trixie", "unknown")):
            self.assertEqual(d.update_between(old, new), want, (old, new))


if __name__ == "__main__":
    unittest.main()
