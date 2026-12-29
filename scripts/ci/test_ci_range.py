#!/usr/bin/env python3
"""Tests for ci-range.py, on throwaway git repositories and a canned API answer."""

import importlib.util
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("ci_range", Path(__file__).with_name("ci-range.py"))
ci_range = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_range)

REPO = "lassemand/nexus"


def sh(cwd, *args):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Repo:
    def __init__(self, path):
        self.path = path
        os.makedirs(path)
        sh(path, "git", "init", "-q", "-b", "main")
        self.commits = []

    def commit(self, *files):
        for name in files:
            p = Path(self.path, name)
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(p.read_text() + "x\n" if p.exists() else "x\n")
        sh(self.path, "git", "add", "-A")
        sh(self.path, "git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "-m", "c")
        sha = sh(self.path, "git", "rev-parse", "HEAD")
        self.commits.append(sha)
        return sha


def run(sha, number, event="push", conclusion="success", branch="main", repo=REPO, run_id=None):
    return {
        "id": run_id or number,
        "run_number": number,
        "html_url": f"https://github.com/{repo}/actions/runs/{number}",
        "event": event,
        "conclusion": conclusion,
        "head_branch": branch,
        "head_sha": sha,
        "head_repository": {"full_name": repo},
    }


class CiRangeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Repo(os.path.join(self.tmp.name, "repo"))
        self.old = os.getcwd()
        os.chdir(self.repo.path)
        self.addCleanup(os.chdir, self.old)

    def push_env(self, runs, head, before=None):
        runs_file = os.path.join(self.tmp.name, "runs.json")
        Path(runs_file).write_text(json.dumps({"workflow_runs": runs}))
        event_file = os.path.join(self.tmp.name, "event.json")
        Path(event_file).write_text(json.dumps({"before": before or ""}))
        return {
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_SHA": head,
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_RUN_ID": "999",
            "GITHUB_EVENT_PATH": event_file,
            "CI_RANGE_RUNS_FILE": runs_file,
        }

    def pull_request(self, *files, on_main=()):
        """The decision for a pull request of `files`, on GitHub's merge commit
        with a main that meanwhile got `on_main`."""
        path = self.repo.path
        self.repo.commit("a")
        sh(path, "git", "checkout", "-q", "-B", "pr")
        self.repo.commit(*files)
        sh(path, "git", "checkout", "-q", "main")
        if on_main:
            self.repo.commit(*on_main)
        sh(path, "git", "update-ref", "refs/remotes/origin/main", "main")
        sh(path, "git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", "m", "pr")
        head = sh(path, "git", "rev-parse", "HEAD")
        decision = ci_range.decide({"GITHUB_EVENT_NAME": "pull_request", "GITHUB_BASE_REF": "main", "GITHUB_SHA": head})
        sh(path, "git", "reset", "-q", "--hard", "origin/main")
        return decision

    def test_pull_request_compares_with_its_base_branch(self):
        self.assertEqual(self.pull_request("signal/src/b.rs", "verdict/bench/Cargo.lock"), ("origin/main", None, ""))

    def test_pull_request_with_a_run_everything_file_runs_everything(self):
        for path in ("Cargo.lock", "rust-toolchain.toml", ".prototools", ".moon/workspace.yml", ".github/workflows/ci.yml"):
            with self.subTest(path=path):
                self.assertEqual(self.pull_request("docs/x.md", path),
                                 (None, f"the pull request changes {path}, a run-everything file", ""))

    def test_a_run_everything_file_changed_only_on_main_does_not_count(self):
        self.assertEqual(self.pull_request("docs/x.md", on_main=[".prototools"]), ("origin/main", None, ""))

    def test_pull_request_without_a_merge_base_runs_everything(self):
        self.repo.commit("a")
        base, reason, _ = ci_range.decide({"GITHUB_EVENT_NAME": "pull_request", "GITHUB_BASE_REF": "main"})
        self.assertIsNone(base)
        self.assertIn("no merge base", reason)

    def test_manual_and_nightly_runs_run_everything(self):
        for event in ("workflow_dispatch", "schedule"):
            base, reason, _ = ci_range.decide({"GITHUB_EVENT_NAME": event, "GITHUB_REF": "refs/heads/main"})
            self.assertIsNone(base)
            self.assertIn(event, reason)

    def test_push_compares_with_the_last_green_commit_not_before(self):
        green = self.repo.commit("chronicle/src/a.rs")
        dropped = self.repo.commit("signal/src/b.rs")
        head = self.repo.commit("docs/x.md")
        env = self.push_env([run(green, 10)], head, before=dropped)
        base, reason, note = ci_range.decide(env)
        self.assertEqual(base, green)
        self.assertIsNone(reason)
        self.assertIn("#10", note)

    def test_failed_cancelled_and_pr_runs_do_not_count(self):
        green = self.repo.commit("a")
        failed = self.repo.commit("b")
        cancelled = self.repo.commit("c")
        head = self.repo.commit("d")
        runs = [
            run(head, 14, event="pull_request"),
            run(cancelled, 13, conclusion="cancelled"),
            run(failed, 12, conclusion="failure"),
            run(failed, 11, branch="feature"),
            run(failed, 15, repo="someone/fork"),
            run(green, 10),
        ]
        self.assertEqual(ci_range.decide(self.push_env(runs, head))[0], green)

    def test_the_nearest_green_ancestor_wins_whatever_the_order(self):
        older = self.repo.commit("a")
        newer = self.repo.commit("b")
        head = self.repo.commit("c")
        runs = [run(older, 21, event="schedule"), run(newer, 20)]
        self.assertEqual(ci_range.decide(self.push_env(runs, head))[0], newer)

    def test_a_green_commit_outside_the_history_is_skipped(self):
        green = self.repo.commit("a")
        sh(self.repo.path, "git", "checkout", "-q", "-b", "other")
        stray = self.repo.commit("b")
        sh(self.repo.path, "git", "checkout", "-q", "main")
        head = self.repo.commit("c")
        runs = [run(stray, 31), run("f" * 40, 32), run(green, 30)]
        self.assertEqual(ci_range.decide(self.push_env(runs, head))[0], green)

    def test_no_green_run_in_history_runs_everything(self):
        head = self.repo.commit("a")
        base, reason, _ = ci_range.decide(self.push_env([run("f" * 40, 1)], head))
        self.assertIsNone(base)
        self.assertIn("no successful main CI run", reason)

    def test_its_own_run_never_counts(self):
        head = self.repo.commit("a")
        base, reason, _ = ci_range.decide(self.push_env([run(head, 5, run_id=999)], head))
        self.assertIsNone(base)
        self.assertIsNotNone(reason)

    def test_before_all_zeros_runs_everything(self):
        green = self.repo.commit("a")
        head = self.repo.commit("b")
        base, reason, _ = ci_range.decide(self.push_env([run(green, 1)], head, before="0" * 40))
        self.assertIsNone(base)
        self.assertIn("all zeros", reason)

    def test_an_unreadable_api_runs_everything(self):
        head = self.repo.commit("a")
        env = self.push_env([], head)
        env["CI_RANGE_RUNS_FILE"] = os.path.join(self.tmp.name, "missing.json")
        base, reason, _ = ci_range.decide(env)
        self.assertIsNone(base)
        self.assertIn("could not read", reason)

    def test_a_shallow_clone_runs_everything(self):
        green = self.repo.commit("a")
        head = self.repo.commit("b")
        shallow = os.path.join(self.tmp.name, "shallow")
        sh(self.tmp.name, "git", "clone", "-q", "--depth", "1", f"file://{self.repo.path}", shallow)
        os.chdir(shallow)
        base, reason, _ = ci_range.decide(self.push_env([run(green, 1)], head))
        self.assertIsNone(base)
        self.assertIn("shallow", reason)

    def test_run_everything_files_run_everything(self):
        for path in ("Cargo.lock", "rust-toolchain.toml", ".prototools", ".moon/workspace.yml", ".github/workflows/release.yml"):
            with self.subTest(path=path):
                green = self.repo.commit("src/a.rs")
                head = self.repo.commit(path)
                base, reason, _ = ci_range.decide(self.push_env([run(green, 1)], head))
                self.assertIsNone(base)
                self.assertIn(path, reason)

    def test_image_updater_values_change_is_affected_only(self):
        green = self.repo.commit("a")
        head = self.repo.commit("infra/charts/conductor/conductor/values.yaml")
        base, reason, _ = ci_range.decide(self.push_env([run(green, 1)], head))
        self.assertEqual(base, green)
        self.assertIsNone(reason)

    def test_main_writes_env_output_and_summary(self):
        green = self.repo.commit("a")
        head = self.repo.commit("b")
        env = self.push_env([run(green, 1)], head)
        files = {name: os.path.join(self.tmp.name, name) for name in ("GITHUB_ENV", "GITHUB_OUTPUT", "GITHUB_STEP_SUMMARY")}
        subprocess.run(
            ["python3", str(Path(__file__).with_name("ci-range.py"))],
            env={**os.environ, **env, **files},
            check=True,
            capture_output=True,
        )
        self.assertIn(f"MOON_BASE={green}\nMOON_CI_ALL=\n", Path(files["GITHUB_ENV"]).read_text())
        self.assertIn(f"base={green}\nall=\n", Path(files["GITHUB_OUTPUT"]).read_text())
        self.assertIn("affected since", Path(files["GITHUB_STEP_SUMMARY"]).read_text())


if __name__ == "__main__":
    unittest.main()
