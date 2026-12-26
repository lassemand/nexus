#!/usr/bin/env python3
"""Tests of scripts/ci/check-helm-vendored.py on charts made in a temp folder.

    python3 scripts/ci/test_helm_vendored.py
"""

import importlib.util
import io
import tarfile
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_helm_vendored", HERE / "check-helm-vendored.py")
c = importlib.util.module_from_spec(spec)
spec.loader.exec_module(c)


class Vendored(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.chart = self.root / "infra/charts/nexus/loki"
        (self.chart / "charts").mkdir(parents=True)

    def lock(self, *deps):
        entries = "".join(f"- name: {n}\n  repository: https://example.invalid\n  version: {v}\n" for n, v in deps)
        (self.chart / "Chart.lock").write_text(f'dependencies:\n{entries}digest: sha256:00\ngenerated: "2026-01-01"\n')

    def archive(self, name, version, file=None, nested=()):
        path = self.chart / "charts" / (file or f"{name}-{version}.tgz")
        with tarfile.open(path, "w:gz") as tar:
            for sub, v in nested:
                self.add(tar, f"{name}/charts/{sub}/Chart.yaml", f"name: {sub}\nversion: {v}\n")
            self.add(tar, f"{name}/Chart.yaml",
                     f"apiVersion: v2\ndependencies:\n- name: other\n  version: 9.9.9\nname: {name}\nversion: \"{version}\"\n")

    @staticmethod
    def add(tar, name, text):
        info = tarfile.TarInfo(name)
        info.size = len(text)
        tar.addfile(info, io.BytesIO(text.encode()))

    def problems(self):
        return c.check(self.root)[1]

    def test_match(self):
        self.lock(("loki", "7.5.0"), ("crds", "1.0.0"))
        self.archive("loki", "7.5.0", nested=[("minio", "5.0.0")])
        self.archive("crds", "1.0.0")
        self.assertEqual(c.check(self.root), (1, []))

    def test_the_archive_name_does_not_matter(self):
        self.lock(("strimzi-kafka-operator", "1.0.0"))
        self.archive("strimzi-kafka-operator", "1.0.0", file="strimzi-kafka-operator-helm-3-chart-1.0.0.tgz")
        self.assertEqual(self.problems(), [])

    def test_version_mismatch(self):
        self.lock(("loki", "8.0.0"))
        self.archive("loki", "7.5.0", file="loki-8.0.0.tgz")
        missing, extra = self.problems()
        self.assertIn("Chart.lock has loki 8.0.0", missing)
        self.assertIn("found 7.5.0", missing)
        self.assertIn("(loki 7.5.0) is not in Chart.lock", extra)

    def test_missing_archive(self):
        self.lock(("loki", "7.5.0"), ("crds", "1.0.0"))
        self.archive("loki", "7.5.0")
        [problem] = self.problems()
        self.assertIn("crds 1.0.0, but charts/ has no archive", problem)

    def test_extra_archive(self):
        self.lock(("loki", "7.5.0"))
        self.archive("loki", "7.5.0")
        self.archive("loki", "7.4.0")
        [problem] = self.problems()
        self.assertIn("charts/loki-7.4.0.tgz (loki 7.4.0) is not in Chart.lock", problem)

    def test_the_same_chart_twice(self):
        self.lock(("loki", "7.5.0"))
        self.archive("loki", "7.5.0")
        self.archive("loki", "7.5.0", file="copy.tgz")
        [problem] = self.problems()
        self.assertIn("more than once", problem)

    def test_archive_without_a_lock(self):
        self.archive("loki", "7.5.0")
        [problem] = self.problems()
        self.assertIn("not in Chart.lock", problem)

    def test_unreadable_files_fail(self):
        self.lock(("loki", "7.5.0"))
        (self.chart / "charts/loki-7.5.0.tgz").write_bytes(b"not a tarball")
        self.assertTrue(any("not a readable chart archive" in p for p in self.problems()))
        (self.chart / "Chart.lock").write_text("dependencies: []\n")
        self.assertEqual(self.problems(), ["infra/charts/nexus/loki: no readable dependencies in Chart.lock"])


if __name__ == "__main__":
    unittest.main()
