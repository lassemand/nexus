#!/usr/bin/env python3
"""Tests of scripts/ci/claude-code-update.py, without the network: the stable
channel, the manifests, the changelog, git and GitHub are fakes.

    python3 scripts/ci/test_claude_code_update.py
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Optional

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("claude_code_update", HERE / "claude-code-update.py")
u = importlib.util.module_from_spec(spec)
assert spec.loader is not None
sys.modules["claude_code_update"] = u
spec.loader.exec_module(u)

CONDUCTOR = """FROM rust:bookworm AS chef
ARG OTHER_VERSION=0.1.73
ARG CLAUDE_CODE_VERSION={version}
ARG ANOTHER_VERSION=1.2.3
FROM debian:bookworm-slim
ARG CLAUDE_CODE_VERSION
ENV CLAUDE_CODE_VERSION=${{CLAUDE_CODE_VERSION}}
"""
PREP = """FROM rust:bookworm
ARG CLAUDE_CODE_VERSION={version}
RUN echo "${{CLAUDE_CODE_VERSION}}"
ARG CLAUDE_CODE_VERSION
"""


def manifest(*platforms: str, checksum: str = "ab" * 32) -> str:
    return json.dumps({"version": "x", "platforms": {p: {"checksum": checksum, "size": 1} for p in platforms}})


CHANGELOG = """# Changelog

## 2.1.360

- Fix

## 2.1.358

- Added a thing

## 2.1.356

- Bug fixes

## 2.1.355

- Bug fixes
"""


class FakeHttp:
    def __init__(self, pages: dict[str, Optional[str]]):
        self.pages = pages
        self.seen: list[str] = []

    def get(self, url: str) -> Optional[str]:
        self.seen.append(url)
        if url not in self.pages:
            return None
        page = self.pages[url]
        if isinstance(page, Exception):
            raise page
        return page


class FakeGit:
    def __init__(self, branches=()):
        self.branches = set(branches)
        self.pushed: list[tuple[str, list[str], str]] = []

    def remote_branch_exists(self, branch: str) -> bool:
        return branch in self.branches

    def commit_and_push(self, branch: str, paths: list[str], message: str) -> None:
        self.pushed.append((branch, paths, message))
        self.branches.add(branch)


class FakeGitHub:
    def __init__(self, pulls=(), past=()):
        self.pulls = list(pulls)
        self.past = set(past)
        self.created: list[tuple[str, str, str]] = []
        self.closed: list[tuple[int, str]] = []

    def open_pulls(self):
        return list(self.pulls)

    def has_pull(self, branch):
        return branch in self.past or any(p.branch == branch for p in self.pulls)

    def create_pull(self, branch, title, body):
        self.created.append((branch, title, body))
        return u.OpenPull(500, branch, "https://github.com/o/r/pull/500")

    def close_pull(self, number, comment):
        self.closed.append((number, comment))


def release_pages(version: str, stable: Optional[str] = None, **manifests: str) -> dict:
    pages = {u.STABLE_URL: f"{stable or version}\n", u.CHANGELOG_RAW: CHANGELOG}
    pages[f"{u.RELEASES}/{version}/manifest.json"] = manifests.get("body", manifest(*u.PLATFORMS, "darwin-arm64"))
    return pages


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "infra").mkdir()
        self.pin("2.1.355")

    def tearDown(self):
        self.tmp.cleanup()

    def pin(self, conductor: str, prep: Optional[str] = None):
        (self.root / "infra/Dockerfile.conductor").write_text(CONDUCTOR.format(version=conductor))
        (self.root / "infra/Dockerfile.analyst-prep").write_text(PREP.format(version=prep or conductor))

    def pins(self) -> tuple[str, str]:
        out = []
        for rel in u.DOCKERFILES:
            out.append(u.ARG_LINE.search((self.root / rel).read_text()).group("version"))
        return tuple(out)

    def go(self, http, git=None, github=None, dry_run=False):
        self.git = git or FakeGit()
        self.github = github or FakeGitHub()
        return u.run(self.root, http, self.git, self.github, dry_run=dry_run)


class Versions(unittest.TestCase):
    def test_semver_not_string_order(self):
        v = u.Version.parse
        self.assertLess(v("2.1.99"), v("2.1.100"))
        self.assertLess(v("2.9.0"), v("2.10.0"))
        self.assertLess(v("9.0.0"), v("10.0.0"))
        self.assertEqual(v("2.1.355"), v(" 2.1.355\n"))
        self.assertGreater("2.1.99", "2.1.100")

    def test_rejects_anything_but_x_y_z(self):
        for text in ("", "latest", "2.1", "2.1.355-beta", "v2.1.355", "2.1.355.1", "<html>"):
            with self.subTest(text=text):
                self.assertIsNone(u.Version.parse(text))

    def test_branch_round_trip(self):
        self.assertEqual(u.branch_for(u.Version(2, 1, 356)), "chore/claude-code-2.1.356")
        self.assertEqual(u.version_of_branch("chore/claude-code-2.1.356"), u.Version(2, 1, 356))
        self.assertIsNone(u.version_of_branch("chore/NEX-370-dependabot"))


class Run(Base):
    def test_newer_stable_updates_both_files_and_opens_one_pull(self):
        out = self.go(FakeHttp(release_pages("2.1.360")))
        self.assertEqual(out.action, "opened")
        self.assertEqual(self.pins(), ("2.1.360", "2.1.360"))
        conductor = (self.root / "infra/Dockerfile.conductor").read_text()
        self.assertIn("ARG CLAUDE_CODE_VERSION\nENV CLAUDE_CODE_VERSION=${CLAUDE_CODE_VERSION}", conductor)
        self.assertIn("ARG ANOTHER_VERSION=1.2.3", conductor)
        self.assertEqual(self.git.pushed, [("chore/claude-code-2.1.360", list(u.DOCKERFILES),
                                            "chore(claude-code): bump Claude Code to 2.1.360")])
        [(branch, title, body)] = self.github.created
        self.assertEqual(branch, "chore/claude-code-2.1.360")
        self.assertEqual(title, "chore(claude-code): bump Claude Code to 2.1.360")
        self.assertIn(u.CHANGELOG_PAGE, body)
        self.assertIn("- 2.1.360\n- 2.1.358\n- 2.1.356", body)
        self.assertNotIn("- 2.1.355", body)
        self.assertIn("merges itself once CI is green, `image smoke` included", body)
        self.assertNotIn("Merge it by hand", body)

    def test_equal_stable_changes_nothing(self):
        out = self.go(FakeHttp(release_pages("2.1.355")))
        self.assertEqual(out.action, "none")
        self.assert_untouched()

    def test_older_stable_never_lowers_a_hand_bump(self):
        out = self.go(FakeHttp(release_pages("2.1.352")))
        self.assertEqual(out.action, "none")
        self.assert_untouched()

    def test_numeric_compare_bumps_99_to_100(self):
        self.pin("2.1.99")
        out = self.go(FakeHttp(release_pages("2.1.100")))
        self.assertEqual(out.action, "opened")
        self.assertEqual(self.pins(), ("2.1.100", "2.1.100"))

    def test_numeric_compare_never_lowers_100_to_99(self):
        self.pin("2.1.100")
        self.assertEqual(self.go(FakeHttp(release_pages("2.1.99"))).action, "none")
        self.assert_untouched("2.1.100")

    def test_missing_checksum_for_one_platform_fails_without_a_pull(self):
        for body in (manifest("linux-arm64"), manifest("linux-x64", "darwin-arm64"),
                     manifest(*u.PLATFORMS, checksum=""), "not json", "[]"):
            with self.subTest(body=body):
                with self.assertRaises(u.UpdateError):
                    self.go(FakeHttp(release_pages("2.1.360", body=body)))
                self.assert_untouched()

    def test_missing_manifest_fails_without_a_pull(self):
        pages = release_pages("2.1.360")
        del pages[f"{u.RELEASES}/2.1.360/manifest.json"]
        with self.assertRaises(u.UpdateError):
            self.go(FakeHttp(pages))
        self.assert_untouched()

    def test_existing_branch_is_a_no_op(self):
        branch = "chore/claude-code-2.1.360"
        http = FakeHttp(release_pages("2.1.360"))
        out = self.go(http, git=FakeGit({branch}), github=FakeGitHub(past={branch}))
        self.assertEqual(out.action, "exists")
        self.assert_untouched()
        self.assertNotIn(f"{u.RELEASES}/2.1.360/manifest.json", http.seen)

    def test_branch_without_any_pull_gets_its_pull_and_no_new_push(self):
        branch = "chore/claude-code-2.1.360"
        pulls = [u.OpenPull(7, "chore/claude-code-2.1.356", "u7")]
        out = self.go(FakeHttp(release_pages("2.1.360")), git=FakeGit({branch}), github=FakeGitHub(pulls))
        self.assertEqual(out.action, "opened")
        self.assertIn("had none", out.message)
        self.assertEqual([b for b, _, _ in self.github.created], [branch])
        self.assertEqual(self.git.pushed, [])
        self.assertEqual(self.pins(), ("2.1.355", "2.1.355"))
        self.assertEqual([n for n, _ in self.github.closed], [7])

    def test_branch_without_any_pull_still_needs_the_checksums(self):
        branch = "chore/claude-code-2.1.360"
        with self.assertRaises(u.UpdateError):
            self.go(FakeHttp(release_pages("2.1.360", body=manifest("linux-arm64"))), git=FakeGit({branch}))
        self.assert_untouched()

    def test_open_pull_for_the_version_is_a_no_op(self):
        pull = u.OpenPull(7, "chore/claude-code-2.1.360", "u")
        out = self.go(FakeHttp(release_pages("2.1.360")), github=FakeGitHub([pull]))
        self.assertEqual(out.action, "exists")
        self.assert_untouched()

    def test_older_bump_pulls_are_closed_with_a_pointer(self):
        pulls = [u.OpenPull(7, "chore/claude-code-2.1.356", "u7"), u.OpenPull(8, "chore/claude-code-2.1.358", "u8")]
        self.go(FakeHttp(release_pages("2.1.360")), github=FakeGitHub(pulls))
        self.assertEqual([n for n, _ in self.github.closed], [7, 8])
        self.assertTrue(all("Superseded by #500" in c for _, c in self.github.closed))

    def test_differing_dockerfiles_fail_before_anything(self):
        self.pin("2.1.355", "2.1.352")
        http = FakeHttp(release_pages("2.1.360"))
        with self.assertRaisesRegex(u.UpdateError, "different"):
            self.go(http)
        self.assertEqual(http.seen, [])
        self.assertEqual(self.pins(), ("2.1.355", "2.1.352"))

    def test_unparseable_pin_or_channel_fails(self):
        self.pin("latest")
        with self.assertRaises(u.UpdateError):
            self.go(FakeHttp(release_pages("2.1.360")))
        self.pin("2.1.355")
        with self.assertRaises(u.UpdateError):
            self.go(FakeHttp({u.STABLE_URL: "<html>"}))

    def test_unreadable_changelog_still_opens_the_pull_and_says_so(self):
        pages = release_pages("2.1.360")
        pages[u.CHANGELOG_RAW] = u.UpdateError("500")
        self.assertEqual(self.go(FakeHttp(pages)).action, "opened")
        self.assertIn("could not be read", self.github.created[0][2])

    def test_dry_run_changes_nothing(self):
        out = self.go(FakeHttp(release_pages("2.1.360")), dry_run=True)
        self.assertEqual(out.action, "dry-run")
        self.assert_untouched()

    def assert_untouched(self, version="2.1.355"):
        self.assertEqual(self.pins(), (version, version))
        self.assertEqual(self.git.pushed, [])
        self.assertEqual(self.github.created, [])
        self.assertEqual(self.github.closed, [])


def moon_release(tag: str, assets=u.MOON_ASSETS) -> dict:
    return {u.MOON_LATEST_URL: json.dumps({"tag_name": tag, "assets": [{"name": a} for a in assets]})}


class MoonRun(Base):
    PROTOTOOLS = 'moon = "2.6.5"\nnode = "20.0.0"\n'

    def setUp(self):
        super().setUp()
        self.file = self.root / u.PROTOTOOLS
        self.file.write_text(self.PROTOTOOLS)

    def go(self, http, git=None, github=None, dry_run=False):
        self.git = git or FakeGit()
        self.github = github or FakeGitHub()
        return u.run(self.root, http, self.git, self.github, dry_run=dry_run, tool=u.Moon())

    def assert_no_moon_bump(self):
        self.assertEqual(self.file.read_text(), self.PROTOTOOLS)
        self.assertEqual((self.git.pushed, self.github.created, self.github.closed), ([], [], []))

    def test_newer_release_bumps_only_moon_and_closes_only_moon_pulls(self):
        pulls = [u.OpenPull(7, "chore/moon-2.6.9", "u7"), u.OpenPull(8, "chore/claude-code-2.1.356", "u8")]
        out = self.go(FakeHttp(moon_release("v2.6.10")), github=FakeGitHub(pulls))
        self.assertEqual(out.action, "opened")
        self.assertEqual(self.file.read_text(), 'moon = "2.6.10"\nnode = "20.0.0"\n')
        title = "chore(deps): bump moon to 2.6.10"
        self.assertEqual(self.git.pushed, [("chore/moon-2.6.10", [u.PROTOTOOLS], title)])
        self.assertEqual([t for _, t, _ in self.github.created], [title])
        self.assertEqual([n for n, _ in self.github.closed], [7])

    def test_same_or_older_release_changes_nothing(self):
        for tag in ("v2.6.5", "v2.5.9"):
            with self.subTest(tag=tag):
                self.assertEqual(self.go(FakeHttp(moon_release(tag))).action, "none")
                self.assert_no_moon_bump()

    def test_a_version_that_had_a_pull_is_a_no_op(self):
        branch = "chore/moon-2.6.10"
        out = self.go(FakeHttp(moon_release("v2.6.10")), git=FakeGit({branch}), github=FakeGitHub(past={branch}))
        self.assertEqual(out.action, "exists")
        self.assert_no_moon_bump()

    def test_incomplete_or_odd_release_fails_without_a_pull(self):
        for pages in (moon_release("v2.6.10", u.MOON_ASSETS[:1]), moon_release("nightly"), {},
                      {u.MOON_LATEST_URL: "<html>"}, {u.MOON_LATEST_URL: "[]"}):
            with self.subTest(pages=pages):
                with self.assertRaises(u.UpdateError):
                    self.go(FakeHttp(pages))
                self.assert_no_moon_bump()

    def test_one_failing_tool_does_not_stop_the_other(self):
        pages = moon_release("v2.6.10")
        git, github = FakeGit(), FakeGitHub()
        messages, errors = u.run_all(self.root, FakeHttp(pages), git, github)
        self.assertEqual([b for b, _, _ in github.created], ["chore/moon-2.6.10"])
        self.assertEqual(len(messages), 1)
        [error] = errors
        self.assertTrue(error.startswith("Claude Code: "))


class TwoBranchesFromOneCheckout(unittest.TestCase):
    def test_the_second_bump_does_not_hold_the_first(self):
        with tempfile.TemporaryDirectory() as tmp:
            origin, work = Path(tmp, "origin.git"), Path(tmp, "work")

            def git(*args):
                return subprocess.run(["git", "-C", str(work), *args], check=True, capture_output=True, text=True).stdout

            subprocess.run(["git", "init", "-q", "--bare", str(origin)], check=True)
            subprocess.run(["git", "init", "-q", "-b", "main", str(work)], check=True)
            git("config", "user.name", "t")
            git("config", "user.email", "t@example.invalid")
            git("remote", "add", "origin", str(origin))
            for name in ("a", "b"):
                (work / name).write_text("1\n")
            git("add", ".")
            git("commit", "-q", "-m", "base")
            cli = u.CliGit(work)
            for name in ("a", "b"):
                (work / name).write_text("2\n")
                cli.commit_and_push(f"bump-{name}", [name], f"bump {name}")
            for name in ("a", "b"):
                self.assertTrue(cli.remote_branch_exists(f"bump-{name}"))
                self.assertEqual(git("diff", "--name-only", "main", f"origin/bump-{name}").split(), [name])


class RealPins(unittest.TestCase):
    def test_the_repository_pins_one_version_of_each_tool(self):
        for tool in u.TOOLS:
            self.assertIsNotNone(tool.pinned(HERE.parents[1]))


class MergeNote(unittest.TestCase):
    def test_only_a_major_is_merged_by_hand(self):
        old = u.Version(2, 6, 10)
        for tool in u.TOOLS:
            for new, by_hand in ((u.Version(2, 6, 11), False), (u.Version(2, 7, 0), False), (u.Version(3, 0, 0), True)):
                body = tool.body(FakeHttp({}), old, new)
                self.assertEqual("Merge it by hand" in body, by_hand, (tool.name, new))
                self.assertEqual("merges itself" in body, not by_hand, (tool.name, new))


if __name__ == "__main__":
    unittest.main()
