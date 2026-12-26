#!/usr/bin/env python3
"""Tests of scripts/release/release.py: the version rules, the base (the last
successful release), and ordered versions for merges in quick succession.

    python3 scripts/release/test_release.py

The plan tests run against a throwaway git repository whose history is built
like main's: every change is a pull request merged with a merge commit. moon,
GitHub and Docker Hub are replaced by fakes; the moon selection itself is
proven by scripts/ci/test-affected.sh.
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release as r  # noqa: E402


class Classify(unittest.TestCase):
    def level(self, title, body=""):
        return r.classify(title, body).level

    def test_each_prefix(self):
        self.assertEqual(self.level("feature(events): add OrderShipped"), r.MINOR)
        for prefix in ("bug", "fix", "chore", "migration", "test", "perf", "refactor", "docs"):
            with self.subTest(prefix=prefix):
                self.assertEqual(self.level(f"{prefix}(x): something"), r.PATCH)

    def test_bot_titles_are_patches_without_a_warning(self):
        for title in (
            "chore(deps): bump the cargo-minor-patch group with 12 updates",
            "chore(deps): bump the bench-minor-patch group in /verdict/bench with 3 updates",
            "chore(deps): bump tokio from 1.48.0 to 2.0.0",
            "chore(deps): bump the github-actions group with 4 updates",
            "chore(claude-code): bump Claude Code to 2.1.360",
            "chore(deps): bump moon to 2.6.10",
            "chore(deps): bump loki from 7.5.0 to 8.0.0 in /infra/charts/nexus/loki",
            "chore(deps): bump the docker group in /infra with 3 updates",
            "chore(deps): bump hookdeck/hookdeck-cli from v2.1.1 to v3.1.0 in /infra/charts/conductor/conductor",
            "chore(deps): bump rust-toolchain from 1.100.1 to 1.101.0",
        ):
            with self.subTest(title=title):
                c = r.classify(title, "")
                self.assertEqual(c.level, r.PATCH)
                self.assertIsNone(c.warning)

    def test_quoted_release_notes_in_a_bot_body_are_not_our_breaking_section(self):
        body = (
            "Bumps [tokio](https://github.com/tokio-rs/tokio) from 1.48.0 to 2.0.0.\n"
            "<details>\n<summary>Release notes</summary>\n"
            "<p><em>Sourced from <a href=\"https://github.com/tokio-rs/tokio/releases\">tokio's releases</a>.</em></p>\n"
            "<blockquote>\n<h2>Tokio v2.0.0</h2>\n<h3>Breaking changes</h3>\n<ul>\n<li>removed a thing</li>\n</ul>\n"
            "</blockquote>\n</details>\n"
        )
        self.assertEqual(r.classify("chore(deps): bump tokio from 1.48.0 to 2.0.0", body).level, r.PATCH)

    def test_prefix_without_scope(self):
        self.assertEqual(self.level("feature: add a thing"), r.MINOR)

    def test_bang_is_breaking(self):
        self.assertEqual(self.level("feature(x)!: drop the old topic"), r.BREAKING)
        self.assertEqual(self.level("chore!: rename the binary"), r.BREAKING)

    def test_breaking_changes_section(self):
        body = "## Summary\nstuff\n\n## Breaking changes\nThe `foo` topic is gone.\n\n## Testing\nunit\n"
        self.assertEqual(self.level("chore(x): y", body), r.BREAKING)

    def test_empty_breaking_changes_section_is_not_breaking(self):
        for section in ("", "None", "none.", "N/A", "<!-- anything breaking? -->", "-"):
            with self.subTest(section=section):
                body = f"## Summary\nstuff\n\n## Breaking changes\n{section}\n\n## Testing\nunit\n"
                self.assertEqual(self.level("bug(x): y", body), r.PATCH)

    def test_breaking_section_runs_to_the_end(self):
        self.assertEqual(self.level("bug(x): y", "## Breaking changes\n\nThe API changed."), r.BREAKING)

    def test_unknown_prefix_is_a_patch_with_a_warning(self):
        c = r.classify("wip(x): something", "")
        self.assertEqual(c.level, r.PATCH)
        self.assertIn("unknown prefix", c.warning)
        c = r.classify("Merge stuff", "")
        self.assertEqual(c.level, r.PATCH)
        self.assertIsNotNone(c.warning)

    def test_commit_without_a_pull_request_is_a_patch_with_a_warning(self):
        c = r.classify(None, None)
        self.assertEqual(c.level, r.PATCH)
        self.assertIsNotNone(c.warning)


class Bump(unittest.TestCase):
    def v(self, text):
        return r.Version.parse(text)

    def test_below_one(self):
        self.assertEqual(r.apply_bump(self.v("0.14.0"), r.PATCH), self.v("0.14.1"))
        self.assertEqual(r.apply_bump(self.v("0.14.3"), r.MINOR), self.v("0.15.0"))
        self.assertEqual(r.apply_bump(self.v("0.14.3"), r.BREAKING), self.v("0.15.0"))

    def test_one_point_zero_is_never_reached(self):
        self.assertEqual(r.apply_bump(self.v("0.99.9"), r.BREAKING), self.v("0.100.0"))

    def test_from_one(self):
        self.assertEqual(r.apply_bump(self.v("1.2.3"), r.PATCH), self.v("1.2.4"))
        self.assertEqual(r.apply_bump(self.v("1.2.3"), r.MINOR), self.v("1.3.0"))
        self.assertEqual(r.apply_bump(self.v("1.2.3"), r.BREAKING), self.v("2.0.0"))

    def test_override(self):
        self.assertEqual(r.override_level("minor", self.v("0.1.0")), r.MINOR)
        self.assertEqual(r.override_level("major", self.v("1.1.0")), r.BREAKING)
        with self.assertRaises(r.ReleaseError):
            r.override_level("major", self.v("0.1.0"))

    def test_version_parse(self):
        self.assertIsNone(r.Version.parse("latest"))
        self.assertIsNone(r.Version.parse("0.0.0-dispatch"))
        self.assertIsNone(r.Version.parse("01.2.3"))
        self.assertEqual(str(self.v("0.1.22")), "0.1.22")


class FakeRegistry:
    namespace = "test"

    def __init__(self, tags=()):
        self.by_repo = {"nexus": set(tags)}

    def tags(self, repository):
        return set(self.by_repo.setdefault(repository, set()))

    def push(self, version):
        self.by_repo["nexus"].add(version)


class FakeGitHub:
    """Pull requests by merge commit; a commit not listed has none."""

    def __init__(self):
        self.prs = {}

    def pull_request(self, sha):
        return self.prs.get(sha)


def in_app(image, files):
    """The fake moon: the image is the `app/` folder, docs excluded."""
    return any(f.startswith("app/") and not f.endswith(".md") for f in files)


class Repo:
    def __init__(self, path: Path, github: FakeGitHub):
        self.path, self.github, self.n = path, github, 0
        self.git("init", "-q", "-b", "main")
        self.commit_file("app/main.rs", "fn main() {}\n", "initial")

    def git(self, *args):
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                   GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
        return subprocess.run(["git", *args], cwd=self.path, check=True, capture_output=True, text=True, env=env).stdout.strip()

    def commit_file(self, path, content, message):
        f = self.path / path
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(content)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD")

    def merge_pr(self, title, path, body=""):
        """A pull request merged with a merge commit, as on main."""
        self.n += 1
        branch = f"pr-{self.n}"
        self.git("checkout", "-q", "-b", branch)
        self.commit_file(path, f"change {self.n}\n", f"work on {title}")
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", branch, "-m", f"Merge pull request #{self.n}")
        sha = self.git("rev-parse", "HEAD")
        self.github.prs[sha] = r.PullRequest(self.n, title, body, f"https://example.invalid/pull/{self.n}")
        return sha

    def push_direct(self, path, message):
        return self.commit_file(path, "direct\n", message)

    def tag(self, name, sha="HEAD"):
        self.git("tag", "-a", name, sha, "-m", name)


class PlanTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.github = FakeGitHub()
        self.repo = Repo(Path(self.tmp.name), self.github)
        self.repo.tag("v0.1.0")
        self.registry = FakeRegistry({"0.1.0", "latest"})

    def tearDown(self):
        self.tmp.cleanup()

    def plan(self, head="HEAD", **kw):
        return r.plan_image(r.IMAGES["nexus"], head, registry=self.registry, github=self.github,
                            cwd=self.repo.path, affected=in_app, **kw)

    def release(self, plan):
        """What the workflow does after a successful build: image, then tag."""
        self.registry.push(plan.version)
        self.repo.tag(plan.tag, plan.head)

    def test_unaffected_releases_nothing(self):
        self.repo.merge_pr("docs(app): readme", "app/README.md")
        self.repo.merge_pr("chore(infra): chart", "infra/values.yaml")
        p = self.plan()
        self.assertFalse(p.release)
        self.assertIn("nothing in its inputs changed", p.reason)

    def test_no_change_releases_nothing(self):
        p = self.plan()
        self.assertFalse(p.release)

    def test_highest_bump_wins_and_only_touching_prs_count(self):
        self.repo.merge_pr("bug(app): fix", "app/a.rs")
        feature = self.repo.merge_pr("feature(chart): new chart", "infra/x.yaml")
        self.repo.merge_pr("feature(app): new thing", "app/b.rs")
        self.repo.merge_pr("docs(app): doc comment", "app/c.rs")
        p = self.plan()
        self.assertTrue(p.release)
        self.assertEqual((p.bump, p.version, p.tag), ("minor", "0.2.0", "v0.2.0"))
        self.assertEqual([c.pr.number for c in p.contributions], [1, 3, 4])
        self.assertNotIn(feature, [c.sha for c in p.contributions])
        self.assertIn("#3 feature(app): new thing", p.decided_by)

    def test_docs_only_counts_when_it_touched_the_inputs(self):
        self.repo.merge_pr("docs(app): doc comment in src", "app/lib.rs")
        p = self.plan()
        self.assertEqual((p.bump, p.version), ("patch", "0.1.1"))

    def test_breaking_below_one_is_minor_and_called_out(self):
        self.repo.merge_pr("feature(app)!: drop the old API", "app/a.rs")
        p = self.plan()
        self.assertEqual((p.bump, p.version), ("breaking", "0.2.0"))
        self.assertIn("breaking change", p.notes())

    def test_breaking_from_one_is_major(self):
        self.repo.tag("v1.4.2")
        self.registry.push("1.4.2")
        self.repo.merge_pr("bug(app): y", "app/a.rs", body="## Breaking changes\nConfig key renamed.")
        p = self.plan()
        self.assertEqual(p.version, "2.0.0")

    def test_commit_without_pr_is_a_patch_with_a_warning(self):
        self.repo.push_direct("app/hotfix.rs", "hotfix straight to main")
        p = self.plan()
        self.assertEqual((p.bump, p.version), ("patch", "0.1.1"))
        self.assertTrue(any("without a pull request" in w for w in p.warnings))
        self.assertIn("no pull request", p.notes())

    def test_unknown_prefix_is_a_patch_with_a_warning(self):
        self.repo.merge_pr("Update app", "app/a.rs")
        p = self.plan()
        self.assertEqual(p.bump, "patch")
        self.assertTrue(p.warnings)

    def test_failed_release_is_included_in_the_next(self):
        first = self.repo.merge_pr("feature(app): a", "app/a.rs")
        # A release whose build failed: tagged by hand, no image on Docker Hub.
        self.repo.tag("v0.2.0", first)
        self.repo.merge_pr("bug(app): b", "app/b.rs")
        p = self.plan()
        self.assertEqual(p.base_tag, "v0.1.0")
        self.assertEqual([c.pr.number for c in p.contributions], [1, 2])
        # Above the failed tag, never colliding with it; the feature still counts.
        self.assertEqual(p.version, "0.3.0")
        self.assertTrue(any("v0.2.0" in w for w in p.warnings))

    def test_image_pushed_but_tag_missing_is_skipped_over(self):
        self.repo.merge_pr("bug(app): a", "app/a.rs")
        self.registry.push("0.1.1")
        p = self.plan()
        self.assertEqual((p.base_tag, p.version), ("v0.1.0", "0.1.2"))

    def test_two_merges_in_quick_succession_are_released_in_order(self):
        a = self.repo.merge_pr("bug(app): a", "app/a.rs")
        b = self.repo.merge_pr("feature(app): b", "app/b.rs")
        # CI of A finishes first; B's run waits for the image's lock and then
        # recomputes its base.
        pa = self.plan(a)
        self.assertEqual(pa.version, "0.1.1")
        self.release(pa)
        pb = self.plan(b)
        self.assertEqual((pb.base_tag, pb.version), ("v0.1.1", "0.2.0"))
        self.assertEqual([c.pr.number for c in pb.contributions], [2])
        self.release(pb)
        self.assertFalse(self.plan(b).release)

    def test_out_of_order_runs_never_release_older_code(self):
        a = self.repo.merge_pr("bug(app): a", "app/a.rs")
        b = self.repo.merge_pr("bug(app): b", "app/b.rs")
        # CI of B finishes first: one combined release.
        pb = self.plan(b)
        self.assertEqual([c.pr.number for c in pb.contributions], [1, 2])
        self.assertEqual(pb.version, "0.1.1")
        self.release(pb)
        pa = self.plan(a)
        self.assertFalse(pa.release)
        self.assertIn("older than v0.1.1", pa.reason)

    def test_force_releases_an_unaffected_image_as_a_patch(self):
        self.repo.merge_pr("chore(infra): chart", "infra/values.yaml")
        p = self.plan(force=True)
        self.assertEqual((p.release, p.bump, p.version), (True, "patch", "0.1.1"))

    def test_bump_override(self):
        self.repo.merge_pr("bug(app): a", "app/a.rs")
        p = self.plan(bump="minor")
        self.assertEqual(p.version, "0.2.0")
        self.assertIn("requested bump", p.decided_by)
        with self.assertRaises(r.ReleaseError):
            self.plan(bump="major")

    def test_explicit_base(self):
        a = self.repo.merge_pr("feature(app): a", "app/a.rs")
        self.repo.merge_pr("bug(app): b", "app/b.rs")
        p = self.plan(base_ref=a)
        self.assertEqual(p.bump, "patch")

    def test_no_image_yet_is_a_first_release_above_every_tag(self):
        # Like analyst-prep: its only tag never produced an image.
        self.registry = FakeRegistry(set())
        self.repo.merge_pr("chore(infra): chart", "infra/values.yaml")
        p = self.plan(first_release=True)
        self.assertEqual((p.release, p.version, p.base_tag), (True, "0.1.1", None))
        self.assertTrue(p.warnings)
        self.assertIn("0.1.1", p.notes())

    def test_no_image_without_first_release_fails_closed(self):
        # A wrong namespace or a private repository looks the same: never
        # release every image because of it.
        self.registry = FakeRegistry(set())
        self.repo.merge_pr("chore(infra): chart", "infra/values.yaml")
        with self.assertRaises(r.ReleaseError) as e:
            self.plan()
        self.assertIn("first_release", str(e.exception))

    def test_no_tag_at_all_fails(self):
        self.repo.git("tag", "-d", "v0.1.0")
        with self.assertRaises(r.ReleaseError):
            self.plan()

    def test_unreadable_head_fails(self):
        with self.assertRaises(r.ReleaseError):
            self.plan("does-not-exist")

    def test_json_has_the_notes(self):
        self.repo.merge_pr("bug(app): a", "app/a.rs")
        d = self.plan().to_json()
        self.assertEqual(d["contributions"][0]["pr"]["number"], 1)
        self.assertIn("#1 bug(app): a", d["notes"])


class MoonErrors(unittest.TestCase):
    """A moon failure is an error, never "not affected"."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name)
        subprocess.run(["git", "init", "-q"], cwd=self.path, check=True)

    def tearDown(self):
        self.tmp.cleanup()

    def fake_moon(self, script):
        moon = self.path / "fake-moon"
        moon.write_text("#!/bin/sh\n" + script)
        moon.chmod(0o755)
        return str(moon)

    def test_moon_failure_raises(self):
        moon = self.fake_moon("echo boom >&2\nexit 1\n")
        with self.assertRaises(r.ReleaseError):
            r.moon_affected(r.IMAGES["nexus"], ["chronicle/src/x.rs"], cwd=self.path, moon=moon)

    def test_no_report_without_moons_message_raises(self):
        moon = self.fake_moon("exit 0\n")
        with self.assertRaises(r.ReleaseError):
            r.moon_affected(r.IMAGES["nexus"], ["chronicle/src/x.rs"], cwd=self.path, moon=moon)

    def test_nothing_affected(self):
        moon = self.fake_moon("echo 'No tasks affected by changed files.'\n")
        self.assertFalse(r.moon_affected(r.IMAGES["nexus"], ["docs/x.md"], cwd=self.path, moon=moon))

    def test_ci_and_moon_config_never_reach_moon(self):
        moon = self.fake_moon("exit 1\n")
        self.assertFalse(r.moon_affected(r.IMAGES["nexus"], [".github/workflows/ci.yml", ".moon/workspace.yml"],
                                         cwd=self.path, moon=moon))


if __name__ == "__main__":
    unittest.main(verbosity=1)
