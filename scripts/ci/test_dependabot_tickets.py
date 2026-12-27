#!/usr/bin/env python3
"""Tests of dependabot-tickets.py. Run: python3 scripts/ci/test_dependabot_tickets.py"""

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("dependabot_tickets", Path(__file__).with_name("dependabot-tickets.py"))
t = importlib.util.module_from_spec(spec)
sys.modules["dependabot_tickets"] = t
spec.loader.exec_module(t)

REPO = "o/r"


def message(*deps):
    lines = ["chore(deps): bump", "", "---", "updated-dependencies:"]
    for name, update in deps:
        lines += [f"- dependency-name: {name}", "  dependency-version: 2.0.0", "  dependency-type: direct:production",
                  f"  update-type: version-update:semver-{update}"]
    return "\n".join([*lines, "...", "", "Signed-off-by: dependabot[bot] <support@github.com>"])


class FakeGitHub:
    def __init__(self, *deps, author="dependabot[bot]", state="open", head="abc", labels=()):
        self.deps, self.log_error = deps, False
        self.the_pull = {"number": 7, "state": state, "title": "chore(deps): bump\nx", "body": "Release notes",
                         "user": {"login": author}, "labels": [{"name": x} for x in labels], "draft": False,
                         "head": {"sha": head, "repo": {"full_name": REPO}, "ref": "dependabot/cargo/x"},
                         "base": {"ref": "main", "repo": {"full_name": REPO}}}

    def pull(self, number):
        return self.the_pull

    def pulls_of(self, sha):
        return [self.the_pull]

    def commits(self, number):
        return [{"sha": "abc", "author": {"login": "dependabot[bot]"}, "commit": {"message": message(*self.deps)}}]

    def jobs(self, run_id):
        step = {"name": "test", "conclusion": "failure", "started_at": "2026-01-01T00:00:10Z", "completed_at": "2026-01-01T00:00:20Z"}
        return [{"id": 1, "name": "moon ci (crates)", "conclusion": "failure", "html_url": "https://job/1", "steps": [step]},
                {"id": 2, "name": "plan", "conclusion": "success", "html_url": "https://job/2", "steps": []},
                {"id": 3, "name": "ci-ok", "conclusion": "failure", "html_url": "https://job/3", "steps": []}]

    def job_log(self, job_id):
        if self.log_error:
            raise t.automerge.AutomergeError("410")
        return "2026-01-01T00:00:11.0Z error: boom\n"

    def files(self, number):
        return [{"filename": "Cargo.lock", "status": "modified", "additions": 1, "deletions": 1},
                {"filename": "Cargo.toml", "status": "modified", "additions": 1, "deletions": 1, "patch": "-x\n+y"}]


def run(conclusion="success", event="pull_request"):
    return {"id": 9, "conclusion": conclusion, "event": event, "head_sha": "abc", "html_url": "https://run/9",
            "head_branch": "dependabot/cargo/x", "pull_requests": [{"number": 7}],
            "head_repository": {"full_name": REPO}}


class Decide(unittest.TestCase):
    def kind(self, gh, **kw):
        return t.decide(run(**kw), REPO, gh).kind

    def test_red(self):
        self.assertEqual(self.kind(FakeGitHub(("a", "minor")), conclusion="failure"), t.CI_FAILED)
        self.assertEqual(self.kind(FakeGitHub(("a", "major")), conclusion="failure"), t.CI_FAILED)

    def test_green(self):
        self.assertEqual(self.kind(FakeGitHub(("a", "minor"), ("b", "patch"))), "")
        self.assertEqual(self.kind(FakeGitHub(("a", "major"))), t.MAJOR_UPDATE)

    def test_a_group_with_one_major_names_it(self):
        ticket = t.decide(run(), REPO, FakeGitHub(("a", "minor"), ("b", "major")))
        self.assertEqual((ticket.kind, ticket.reason), (t.MAJOR_UPDATE, "major update of b"))

    def test_no_ticket(self):
        for conclusion in ("cancelled", "skipped", "timed_out", None):
            self.assertEqual(self.kind(FakeGitHub(("a", "major")), conclusion=conclusion), "")
        self.assertEqual(self.kind(FakeGitHub(("a", "major")), event="push"), "")
        for other in ({"author": "someone"}, {"state": "closed"}, {"head": "newer"}):
            with self.subTest(other):
                self.assertEqual(self.kind(FakeGitHub(("a", "major"), **other), conclusion="failure"), "")

    def test_no_automerge_does_not_stop_a_ticket(self):
        self.assertEqual(self.kind(FakeGitHub(("a", "major"), labels=["no-automerge"])), t.MAJOR_UPDATE)

    def test_a_rerun_keeps_the_key_so_the_open_ticket_is_found(self):
        gh = FakeGitHub(("a", "major"))
        for conclusion in ("failure", "failure", "success"):
            out = t.outputs(t.decide(run(conclusion), REPO, gh), run(conclusion))
            self.assertIn("\ndedupe_key=dependabot-pr-7\n", out)

    def test_outputs_are_one_line_each(self):
        out = t.outputs(t.decide(run(), REPO, FakeGitHub(("a", "major"))), run())
        self.assertIn("title_hint=chore(deps): bump x\n", out)
        self.assertEqual(len(out.splitlines()), 5)
        self.assertEqual(t.outputs(t.Ticket("", "x"), run()), "kind=\n")


class Context(unittest.TestCase):
    def context(self, conclusion, gh):
        with tempfile.TemporaryDirectory() as tmp:
            t.write_context(t.decide(run(conclusion), REPO, gh), run(conclusion), gh, Path(tmp))
            return {p.name: p.read_text() for p in sorted(Path(tmp).iterdir())}

    def test_red(self):
        files = self.context("failure", FakeGitHub(("a", "minor")))
        self.assertEqual(list(files), ["1-dependencies.txt", "2-failed-checks.txt", "3-log-1-moon-ci-crates.txt",
                                       "4-diff.txt", "5-pull-request.txt"])
        self.assertIn("https://job/1", files["2-failed-checks.txt"])
        self.assertNotIn("https://job/3", files["2-failed-checks.txt"])
        self.assertIn("error: boom", files["3-log-1-moon-ci-crates.txt"])
        self.assertLess(files["4-diff.txt"].index("Cargo.toml"), files["4-diff.txt"].index("Cargo.lock"))

    def test_major_puts_the_release_notes_first(self):
        files = self.context("success", FakeGitHub(("a", "major")))
        self.assertEqual(list(files), ["1-dependencies.txt", "4-pull-request.txt", "5-diff.txt"])
        self.assertIn("Release notes", files["4-pull-request.txt"])

    def test_an_unreadable_log_still_gives_a_ticket(self):
        gh = FakeGitHub(("a", "minor"))
        gh.log_error = True
        self.assertIn("could not be read", self.context("failure", gh)["3-log-1-moon-ci-crates.txt"])


class TrimLog(unittest.TestCase):
    STEP = [{"started_at": "2026-01-01T00:01:00Z", "completed_at": "2026-01-01T00:02:00Z"}]

    def test_the_failing_steps_end_and_every_distinct_error_line(self):
        log = ["2026-01-01T00:00:01.0Z setup", "2026-01-01T00:01:01.0Z thread 'x' panicked at y"]
        log += [f"2026-01-01T00:01:02.0Z line {n}" for n in range(300)]
        log[50] = log[60] = "2026-01-01T00:01:02.0Z a:test | \x1b[31merror: boom\x1b[0m"
        log[70] = "2026-01-01T00:01:02.0Z PASS [ 0.1s] tests::an_error_is_retried"
        log += ["2026-01-01T00:02:00.1Z ##[error]Process completed with exit code 1.", "2026-01-01T00:02:00.2Z next step"]
        text = t.trim_log("\n".join(log), self.STEP)
        self.assertIn("thread 'x' panicked at y", text)
        self.assertEqual(text.count("error: boom"), 1)
        self.assertNotIn("\x1b", text)
        for absent in ("setup", "an_error_is_retried", "next step", "line 100\n"):
            self.assertNotIn(absent, text)
        self.assertIn("line 299\n##[error]Process completed with exit code 1.\n== other error lines", text)

    def test_a_small_limit_keeps_the_end_of_the_step(self):
        log = [f"2026-01-01T00:01:02.0Z error {n} " + "x" * 400 for n in range(400)] + ["2026-01-01T00:01:03.0Z root cause"]
        text = t.trim_log("\n".join(log), self.STEP, 9_000)
        self.assertIn("root cause\n== other error lines of the log (251, the first 7)\nerror 0 ", text)
        self.assertLess(len(text.encode()), 9_200)

    def test_without_step_times_the_end_of_the_whole_log(self):
        self.assertIn("last words", t.trim_log("a\nlast words", []))
        self.assertIn("last words", t.trim_log("2026-01-01T09:00:00Z last words", self.STEP))


if __name__ == "__main__":
    unittest.main()
