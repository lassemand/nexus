#!/usr/bin/env python3
"""Tests for check-argocd-chart-coverage.py, on throwaway git repositories."""

import importlib.util
import io
import subprocess
import tempfile
import unittest
import unittest.mock
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "coverage", Path(__file__).with_name("check-argocd-chart-coverage.py")
)
coverage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(coverage)

TEMPLATE = """
  template:
    metadata:
      name: '{{path[2]}}-{{path.basename}}'
    spec:
      source:
        path: '{{path}}'
"""


def appset(name, entries):
    lines = [
        "apiVersion: argoproj.io/v1alpha1",
        "kind: ApplicationSet",
        "metadata:",
        f"  name: {name}",
        "  namespace: argocd",
        "spec:",
        "  generators:",
        "    - git:",
        "        repoURL: https://example.invalid/repo.git",
        "        directories:",
    ]
    for path, exclude in entries:
        lines.append(f"          # {path}")
        lines.append(f"          - path: {path}")
        if exclude:
            lines.append("            exclude: true")
    return "\n".join(lines) + TEMPLATE


INFRA = [
    ("infra/charts/*/*", False),
    ("infra/charts/signal/*", True),
    ("infra/charts/analyst/*", True),
]
APP = [("infra/charts/signal/*", False)]


class Repo:
    created = []

    def __init__(self, infra=INFRA, app=APP, charts=("nexus/kafka", "signal/signal", "analyst/analyst")):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        Repo.created.append(self.tmp)
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        self.write_appsets(infra, app)
        for chart in charts:
            self.chart(chart)

    def write_appsets(self, infra, app):
        f = self.root / coverage.APPSET_DIR / "nexus-appset.yaml"
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("# header\n---\n" + appset("nexus-infra-charts", infra) + "---\n" + appset("nexus-app-charts", app))

    def chart(self, chart, with_chart_yaml=True):
        d = self.root / coverage.CHARTS_DIR / chart
        (d / "templates").mkdir(parents=True, exist_ok=True)
        (d / "values.yaml").write_text("{}\n")
        (d / "templates" / "x.yaml").write_text("{}\n")
        if with_chart_yaml:
            (d / "Chart.yaml").write_text(f"apiVersion: v2\nname: {chart.split('/')[1]}\n")

    def problems(self, allowlist=None):
        return coverage.evaluate(
            coverage.load_appsets(self.root),
            coverage.repo_directories(self.root),
            coverage.find_charts(self.root),
            {"analyst/analyst": "test"} if allowlist is None else allowlist,
        )

    def generated(self):
        out = {}
        dirs = coverage.repo_directories(self.root)
        for name, entries in coverage.load_appsets(self.root):
            inc, exc = set(), set()
            for path, exclude in entries:
                rx = coverage.go_path_match_regex(path)
                (exc if exclude else inc).update(d for d in dirs if rx.match(d))
            out[name] = inc - exc
        return out


class CoverageTest(unittest.TestCase):
    def tearDown(self):
        while Repo.created:
            Repo.created.pop().cleanup()

    def test_baseline_passes(self):
        self.assertEqual(Repo().problems(), [])

    def test_new_folder_is_picked_up_by_the_wildcard(self):
        repo = Repo()
        repo.chart("newns/newchart")
        self.assertEqual(repo.problems(), [])
        self.assertIn("infra/charts/newns/newchart", repo.generated()["nexus-infra-charts"])
        self.assertNotIn("infra/charts/newns/newchart", repo.generated()["nexus-app-charts"])

    def test_wildcard_does_not_reach_nested_folders(self):
        repo = Repo()
        (repo.root / "infra/charts/nexus/kafka/charts/sub").mkdir(parents=True)
        (repo.root / "infra/charts/nexus/kafka/charts/sub/Chart.yaml").write_text("name: sub\n")
        self.assertEqual(repo.problems(), [])
        self.assertNotIn("infra/charts/nexus/kafka/charts", repo.generated()["nexus-infra-charts"])

    def test_exclude_wins_whatever_the_order(self):
        repo = Repo(infra=[("infra/charts/analyst/*", True), ("infra/charts/signal/*", True), ("infra/charts/*/*", False)])
        self.assertEqual(repo.problems(), [])
        self.assertNotIn("infra/charts/signal/signal", repo.generated()["nexus-infra-charts"])

    def test_uncovered_chart_fails_naming_the_folder(self):
        repo = Repo(infra=INFRA + [("infra/charts/lonely/*", True)])
        repo.chart("lonely/lonely")
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("infra/charts/lonely/lonely/ is deployed by no ApplicationSet", problems[0])

    def test_allowlisted_uncovered_chart_passes_but_fails_without_the_allowlist(self):
        problems = Repo().problems(allowlist={})
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("infra/charts/analyst/analyst/ is deployed by no ApplicationSet", problems[0])

    def test_stale_allowlist_entry_fails(self):
        repo = Repo(infra=[("infra/charts/*/*", False), ("infra/charts/signal/*", True)])
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("infra/charts/analyst/analyst/ is in ALLOWLIST", problems[0])
        problems = Repo(charts=("nexus/kafka", "signal/signal")).problems()
        self.assertTrue(any("generator exclude infra/charts/analyst/* matches no folder" in p for p in problems), problems)
        self.assertTrue(any("ALLOWLIST entry analyst/analyst is not a chart folder" in p for p in problems), problems)

    def test_doubly_covered_chart_fails_naming_the_folder(self):
        repo = Repo(infra=[("infra/charts/*/*", False), ("infra/charts/analyst/*", True)])
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("infra/charts/signal/signal/ is generated by more than one ApplicationSet", problems[0])
        self.assertIn("nexus-infra-charts", problems[0])
        self.assertIn("nexus-app-charts", problems[0])

    def test_dead_path_fails_naming_the_folder(self):
        repo = Repo(infra=INFRA + [("infra/charts/scanner/*", False)])
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("generator path infra/charts/scanner/* matches no folder", problems[0])

    def test_include_that_is_entirely_excluded_is_dead(self):
        repo = Repo(app=APP + [("infra/charts/nexus/*", False), ("infra/charts/nexus/*", True)])
        problems = repo.problems()
        self.assertTrue(any("infra/charts/nexus/* generates nothing" in p for p in problems), problems)

    def test_generated_folder_without_chart_yaml_fails(self):
        repo = Repo()
        repo.chart("nexus/notachart", with_chart_yaml=False)
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("generates infra/charts/nexus/notachart/, which has no Chart.yaml", problems[0])

    def test_application_name_collision_fails(self):
        repo = Repo()
        repo.chart("a-b/c")
        repo.chart("a/b-c")
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("Application name a-b-c", problems[0])

    def test_hidden_and_ignored_folders_are_not_candidates(self):
        repo = Repo(infra=INFRA + [("infra/charts/.hidden/*", False)])
        (repo.root / "infra/charts/.hidden/x").mkdir(parents=True)
        (repo.root / "infra/charts/.hidden/x/Chart.yaml").write_text("name: x\n")
        problems = repo.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("infra/charts/.hidden/* matches no folder", problems[0])

    def test_ignored_folders_are_not_candidates(self):
        repo = Repo(infra=INFRA + [("infra/charts/ignored/*", False)])
        (repo.root / ".gitignore").write_text("infra/charts/ignored/\n")
        repo.chart("ignored/x")
        problems = repo.problems()
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("generator path infra/charts/ignored/* matches no folder", problems[0])
        self.assertIn("infra/charts/ignored/x/ is deployed by no ApplicationSet", problems[1])

    def test_main_exit_codes(self):
        # main() reads the module's ALLOWLIST; the fixture still leaves analyst uncovered.
        patcher = unittest.mock.patch.dict(coverage.ALLOWLIST, {"analyst/analyst": "test"})
        patcher.start()
        self.addCleanup(patcher.stop)
        repo = Repo()
        with redirect_stdout(io.StringIO()):
            self.assertEqual(coverage.main(["x", str(repo.root)]), 0)
        repo.chart("lonely/lonely")
        repo.write_appsets(INFRA + [("infra/charts/lonely/*", True)], APP)
        err = io.StringIO()
        with redirect_stderr(err):
            self.assertEqual(coverage.main(["x", str(repo.root)]), 1)
        self.assertIn("FAIL infra/charts/lonely/lonely/", err.getvalue())

    def test_unsupported_directories_key_is_an_error(self):
        text = appset("x", [("infra/charts/*/*", False)]).replace(
            "          - path: infra/charts/*/*", "          - path: infra/charts/*/*\n            recurse: true"
        )
        with self.assertRaises(coverage.ParseError):
            coverage.parse_appsets(text)

    def test_second_directories_generator_is_an_error(self):
        text = appset("x", [("infra/charts/*/*", False)])
        second = text[text.index("    - git:"):text.index("\n  template:")]
        text = text.replace("\n  template:", "\n" + second + "\n  template:", 1)
        with self.assertRaisesRegex(coverage.ParseError, "more than one git directories generator"):
            coverage.parse_appsets(text)

    def test_go_path_match(self):
        rx = coverage.go_path_match_regex
        self.assertTrue(rx("infra/charts/*/*").match("infra/charts/nexus/kafka"))
        self.assertFalse(rx("infra/charts/*/*").match("infra/charts/nexus/kafka/charts"))
        self.assertFalse(rx("infra/charts/*").match("infra/charts/nexus/kafka"))
        self.assertTrue(rx("infra/charts/sig?al/*").match("infra/charts/signal/signal"))
        self.assertTrue(rx("infra/charts/[mn]*/*").match("infra/charts/nexus/kafka"))
        self.assertFalse(rx("infra/charts/[^mn]*/*").match("infra/charts/nexus/kafka"))
        self.assertTrue(rx("a\\*b").match("a*b"))
        self.assertFalse(rx("a\\*b").match("axb"))

    def test_the_real_appsets_parse(self):
        root = Path(__file__).resolve().parents[2]
        names = [name for name, _ in coverage.load_appsets(root)]
        self.assertEqual(names, ["nexus-infra-charts", "nexus-app-charts"])


if __name__ == "__main__":
    unittest.main()
