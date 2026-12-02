#!/usr/bin/env python3
"""Tests for check-chart-image-compat.py, on throwaway git repositories."""

import importlib.util
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "compat", Path(__file__).with_name("check-chart-image-compat.py")
)
compat = importlib.util.module_from_spec(spec)
spec.loader.exec_module(compat)

OLD_DOCKERFILE = """FROM rust AS builder
COPY . .
FROM debian AS runtime
COPY --from=builder /build/target/release/conductor /usr/local/bin/conductor
COPY deploy/entrypoint.sh /usr/local/bin/conductor-entrypoint
COPY conductor/review-bin/ /usr/local/bin/
"""
NEW_DOCKERFILE = OLD_DOCKERFILE + "COPY deploy/data-init.sh /usr/local/bin/conductor-data-init\n"
TEMPLATE = """containers:
  - command: ["/usr/bin/tini", "--", "/usr/local/bin/conductor-entrypoint"]
initContainers:
  - command: ["/bin/sh", "/usr/local/bin/conductor-data-init"]
"""


def sh(root, *args):
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


class Repo:
    def __init__(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        sh(self.root, "init", "-q")
        sh(self.root, "config", "user.email", "t@t")
        sh(self.root, "config", "user.name", "t")

    def write(self, path, text):
        f = self.root / path
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(text)

    def release(self, tag, dockerfile):
        self.write("conductor/review-bin/tool", "x")
        self.write("infra/Dockerfile.conductor", dockerfile)
        self.write("deploy/entrypoint.sh", "x")
        sh(self.root, "add", "-A")
        sh(self.root, "commit", "-q", "-m", tag)
        sh(self.root, "tag", tag)

    def chart(self, name, repository, tag, template=TEMPLATE):
        self.write(
            f"infra/charts/{name}/{name}/values.yaml",
            f'image:\n  repository: "{repository}"\n  tag: "{tag}"\n',
        )
        self.write(f"infra/charts/{name}/{name}/templates/deployment.yaml", template)


class CompatTest(unittest.TestCase):
    def test_new_script_referenced_before_its_release_fails(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.release("conductor-v0.1.23", NEW_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22")
        errors = compat.check(r.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("/usr/local/bin/conductor-data-init", errors[0])
        self.assertIn("conductor-v0.1.22", errors[0])
        self.assertIn("docs/guides/ci.md", errors[0])

    def test_passes_once_pin_has_the_script(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.release("conductor-v0.1.23", NEW_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.23")
        self.assertEqual(compat.check(r.root), [])

    def test_path_the_pinned_image_has_passes(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22", "command: [/usr/local/bin/conductor]\n")
        self.assertEqual(compat.check(r.root), [])

    def test_base_image_path_is_not_checked(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22", 'command: ["/bin/sh", "/usr/bin/tini"]\n')
        self.assertEqual(compat.check(r.root), [])

    def test_chart_without_a_local_image_is_ignored(self):
        r = Repo()
        r.chart("vault", "hashicorp/vault", "1.0", TEMPLATE)
        self.assertEqual(compat.check(r.root), [])

    def test_pin_without_git_tag_is_an_error(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "9.9.9")
        errors = compat.check(r.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("conductor-v9.9.9", errors[0])

    def test_a_tag_pushed_while_waiting_is_found(self):
        origin = Repo()
        origin.release("conductor-v0.1.22", NEW_DOCKERFILE)
        r = Repo()
        sh(r.root, "remote", "add", "origin", str(origin.root))
        sh(r.root, "fetch", "-q", "origin")
        sh(r.root, "checkout", "-q", "FETCH_HEAD")
        r.chart("conductor", "lmapwns/nexus-conductor", "0.2.0")
        later = threading.Timer(0.5, lambda: sh(origin.root, "tag", "conductor-v0.2.0"))
        later.start()
        try:
            self.assertEqual(compat.check(r.root, tag_wait=10, tag_poll=0.2), [])
        finally:
            later.cancel()

    def test_a_tag_that_never_comes_fails_after_the_wait(self):
        r = Repo()
        r.release("conductor-v0.1.22", NEW_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.2.0")
        start = time.monotonic()
        errors = compat.check(r.root, tag_wait=0.5, tag_poll=0.1)
        self.assertGreaterEqual(time.monotonic() - start, 0.5)
        self.assertEqual(len(errors), 1)
        self.assertIn("tag conductor-v0.2.0 does not exist after waiting 0.5 s", errors[0])

    def test_present_tags_are_not_waited_for(self):
        r = Repo()
        r.release("conductor-v0.1.22", NEW_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22")
        start = time.monotonic()
        self.assertEqual(compat.check(r.root, tag_wait=30, tag_poll=10), [])
        self.assertLess(time.monotonic() - start, 5)

    def test_directory_copy_and_mount_path(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.chart(
            "conductor", "lmapwns/nexus-conductor", "0.1.22",
            "command: [/usr/local/bin/tool]\nmountPath: /usr/local/bin/from-configmap\n",
        )
        self.assertEqual(compat.check(r.root), [])

    def test_directory_copy_into_root_does_not_allow_other_paths(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE)
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22", "command: [/usr/local/bin/not-there]\n")
        self.assertEqual(len(compat.check(r.root)), 1)

    def test_single_file_copy_to_dir_without_slash_does_not_allow_other_paths(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE + "COPY deploy/entrypoint.sh /usr/local/bin\n")
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22", "command: [/usr/local/bin/not-there]\n")
        self.assertEqual(len(compat.check(r.root)), 1)

    def test_single_file_copy_to_checked_root_lands_inside_it(self):
        r = Repo()
        r.release("conductor-v0.1.22", OLD_DOCKERFILE + "COPY deploy/entrypoint.sh /usr/local/bin\n")
        r.chart("conductor", "lmapwns/nexus-conductor", "0.1.22", "command: [/usr/local/bin/entrypoint.sh]\n")
        self.assertEqual(compat.check(r.root), [])


if __name__ == "__main__":
    unittest.main()
