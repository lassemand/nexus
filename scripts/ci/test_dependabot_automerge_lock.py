#!/usr/bin/env python3
"""Tests of scripts/ci/dependabot-automerge-lock.py: real git repositories in a
temporary folder, and a stand-in for cargo, so neither the network nor docker.

    python3 scripts/ci/test_dependabot_automerge_lock.py
"""

from __future__ import annotations

import importlib.util
import io
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("dependabot_automerge_lock", HERE / "dependabot-automerge-lock.py")
assert spec is not None and spec.loader is not None
k = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = k
spec.loader.exec_module(k)

BRANCH = "dependabot/cargo/x"
FILLER = "".join(f"# line {n}\n" for n in range(12))


def lock(syn: str, *users: str) -> str:
    """A lock file whose entries are far enough apart for git to merge them."""
    entries = "".join(f'[[package]]\nname = "{u.split(":")[0]}"\nneeds = "syn {u.split(":")[1]}"\n{FILLER}' for u in users)
    return f'{entries}[[package]]\nname = "syn"\nversion = "{syn}"\n'


def cargo(sources: bytes) -> bytes:
    """Points every entry at the one version of syn there is, as cargo would."""
    with tarfile.open(fileobj=io.BytesIO(sources)) as tar:
        member = tar.extractfile("Cargo.lock")
        assert member is not None
        lines = member.read().decode().splitlines(keepends=True)
    version = next(l.split('"')[1] for l in lines if l.startswith("version"))
    return "".join(f'needs = "syn {version}"\n' if l.startswith("needs") else l for l in lines).encode()


class Repo(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.remote = Path(tmp.name) / "remote"
        self.remote.mkdir()
        isolated = {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull}
        patch = mock.patch.dict(os.environ, isolated)
        patch.start()
        self.addCleanup(patch.stop)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "t")
        self.git("config", "user.email", "t@e")
        self.write(**{"Cargo.lock": lock("3.0.10", "a:3.0.10"), "Cargo.toml": "[workspace]\n", "src/lib.rs": "",
                      "rust-toolchain.toml": "x", ".cargo/config.toml": "x", "README.md": "x"})
        self.calls: list[bytes] = []
        self.keeper = k.LockKeeper(str(self.remote), bot="updater[bot]", bot_id="42", resolve=self.resolve)
        self.addCleanup(self.keeper.close)

    def resolve(self, sources):
        self.calls.append(sources)
        return cargo(sources)

    def git(self, *args) -> str:
        return subprocess.run(["git", *args], cwd=self.remote, check=True, capture_output=True, text=True).stdout.strip()

    def write(self, **files) -> str:
        for path, text in files.items():
            (self.remote / path).parent.mkdir(parents=True, exist_ok=True)
            (self.remote / path).write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "x")
        return self.git("rev-parse", "HEAD")

    def update(self, **files) -> str:
        """A commit on the pull request's branch, from main as it is; main is checked out again."""
        self.git("checkout", "-q", "-b", BRANCH)
        head = self.write(**files)
        self.git("checkout", "-q", "main")
        return head

    def stale(self) -> str:
        """#508 and #509: the pull request moves syn, main gained an entry on the old one."""
        head = self.update(**{"Cargo.lock": lock("3.0.15", "a:3.0.15")})
        self.write(**{"Cargo.lock": lock("3.0.10", "new:3.0.10", "a:3.0.10")})
        return head


class Check(Repo):
    def test_two_good_updates_that_are_wrong_together(self):
        head = self.stale()
        merge = self.keeper.check(head)
        self.assertEqual(merge.state, k.State.STALE)
        self.assertEqual(merge.lock.decode(), lock("3.0.15", "new:3.0.15", "a:3.0.15"))
        self.assertEqual((merge.head, merge.main), (head, self.keeper.main()))

    def test_two_good_updates_that_are_right_together(self):
        head = self.update(**{"Cargo.lock": lock("3.0.10", "a:3.0.10", "b:3.0.10")})
        self.write(**{"Cargo.toml": "[workspace]\n# more\n"})
        self.assertEqual(self.keeper.check(head).state, k.State.FINE)
        self.assertEqual(len(self.calls), 1)

    def test_cargo_does_not_run_when_only_one_side_changed_its_files(self):
        head = self.update(**{"Cargo.lock": lock("3.0.15", "a:3.0.15")})
        self.assertEqual(self.keeper.check(head).state, k.State.FINE)
        self.write(**{"README.md": "y", "src/lib.rs": "// y"})
        self.assertEqual(self.keeper.check(head).state, k.State.FINE)
        self.assertEqual(self.calls, [])

    def test_a_conflict(self):
        head = self.update(**{"Cargo.lock": lock("3.0.15", "a:3.0.15")})
        self.write(**{"Cargo.lock": lock("3.0.12", "a:3.0.12")})
        self.assertEqual(self.keeper.check(head).state, k.State.CONFLICT)
        self.assertEqual(self.calls, [])

    def test_what_cargo_gets(self):
        self.keeper.check(self.stale())
        with tarfile.open(fileobj=io.BytesIO(self.calls[0])) as tar:
            files = {m.name for m in tar if m.isfile()}
        self.assertEqual(files, {"Cargo.lock", "Cargo.toml", "src/lib.rs"})

    def test_an_empty_answer_is_an_error(self):
        self.keeper.resolve = lambda _: b""
        with self.assertRaises(k.LockError):
            self.keeper.check(self.stale())

    def test_an_unreachable_repository_is_an_error(self):
        with self.assertRaises(k.LockError):
            k.LockKeeper(str(self.remote / "none")).check("a" * 40)


class Push(Repo):
    def test_the_corrected_merge(self):
        head = self.stale()
        merge = self.keeper.check(head)
        commit = self.keeper.push(merge, BRANCH)
        self.assertEqual(self.git("rev-parse", BRANCH), commit)
        self.assertEqual(self.git("log", "-1", "--format=%P", commit), f"{head} {merge.main}")
        self.assertEqual(self.git("log", "-1", "--format=%an <%ae> %cn <%ce>", commit),
                         " ".join(["updater[bot] <42+updater[bot]@users.noreply.github.com>"] * 2))
        self.assertIn("[dependabot skip]", self.git("log", "-1", "--format=%B", commit))
        self.assertEqual(self.git("show", f"{commit}:Cargo.lock") + "\n", merge.lock.decode())
        self.assertEqual(self.git("diff", "--name-only", merge.main, commit), "Cargo.lock")
        self.assertEqual(self.keeper.check(commit).state, k.State.FINE)

    def test_a_branch_that_moved_is_never_overwritten(self):
        merge = self.keeper.check(self.stale())
        self.git("checkout", "-q", BRANCH)
        newer = self.write(**{"README.md": "newer"})
        self.git("checkout", "-q", "main")
        with self.assertRaises(k.BranchMoved):
            self.keeper.push(merge, BRANCH)
        self.assertEqual(self.git("rev-parse", BRANCH), newer)


class Secrets(unittest.TestCase):
    def test_a_token_is_in_no_command_line(self):
        seen = []

        def run(args, **kwargs):
            seen.append((args, kwargs.get("env", {})))
            return subprocess.CompletedProcess(args, 0, b"abc\trefs/heads/main\n", b"")

        with mock.patch.object(k.subprocess, "run", run):
            k.LockKeeper("https://e/r.git", read_token="s3cret").main()
        self.assertFalse(any("s3cret" in a or "basic" in a for args, _ in seen for a in args))
        self.assertIn("GIT_CONFIG_VALUE_0", seen[-1][1])

    def test_cargo_gets_no_environment_and_no_mount(self):
        with mock.patch.object(k.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0, b"lock", b"")
            self.assertEqual(k.cargo_in_container(b"tar"), b"lock")
        args = run.call_args.args[0]
        self.assertEqual(args[:4], ["docker", "run", "--rm", "-i"])
        self.assertFalse({"-e", "--env", "--env-file", "-v", "--volume", "--mount"} & set(args))

    def test_cargo_failing_is_an_error(self):
        with mock.patch.object(k.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 101, b"", b"boom")
            with self.assertRaisesRegex(k.LockError, "boom"):
                k.cargo_in_container(b"tar")


if __name__ == "__main__":
    unittest.main()
