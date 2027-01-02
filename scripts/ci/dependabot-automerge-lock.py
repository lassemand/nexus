"""Keeps `Cargo.lock` right when a pull request is merged into a `main` that moved
(scripts/ci/dependabot-automerge.py, docs/guides/releases.md, "Dependency
updates", NEX-414).

Two updates that are each fine can leave a `Cargo.lock` cargo wants to change once
both are merged, without a conflict in git: one adds an entry that needs `syn
3.0.10`, the other moves `syn` to 3.0.15. CI does not see it, because cargo repairs
the file silently without `--locked`; the image builds use `--locked` and fail.

`LockKeeper.check` merges the head with the current `main` in a bare repository
(`git merge-tree`, nothing is checked out) and lets cargo resolve the result.
`LockKeeper.push` puts a merge of `main` with the corrected file on the branch.

Cargo runs in a container without mounts, environment or tokens: the manifests and
sources go in as a tar on stdin, and the lock file comes back on stdout.

Tests: scripts/ci/test_dependabot_automerge_lock.py.
"""

from __future__ import annotations

import base64
import os
import subprocess
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Callable, Optional

LOCK = "Cargo.lock"
MANIFESTS = (LOCK, ":(glob)**/Cargo.toml")
# Cargo wants each target's source file to exist. Left out on purpose:
# rust-toolchain.toml and .cargo/, which could change what runs in the container.
SOURCES = (*MANIFESTS, ":(glob)**/*.rs")
# The newest stable, as in CI and the image builds.
IMAGE = "rust:slim-bookworm"
RESOLVE = f"mkdir /w && cd /w && tar x && cargo update --workspace >&2 && cat {LOCK}"
TIMEOUT_SECONDS = 300
# Lets Dependabot still rebase the branch over this commit.
SKIP_MARKER = "[dependabot skip]"


class LockError(Exception):
    """Git or cargo failed; nothing is known about the merge."""


class BranchMoved(Exception):
    """The branch has commits the repair was not built on."""


class State(Enum):
    FINE = "fine"
    STALE = "stale"
    CONFLICT = "conflict"


@dataclass(frozen=True)
class Merge:
    """The head merged with `main` as it was at `main`."""

    state: State
    head: str
    main: str
    tree: str = ""
    lock: bytes = b""


def cargo_in_container(sources: bytes) -> bytes:
    """The `Cargo.lock` cargo wants for a tar of the workspace."""
    try:
        done = subprocess.run(["docker", "run", "--rm", "-i", IMAGE, "sh", "-c", RESOLVE],
                              input=sources, capture_output=True, timeout=TIMEOUT_SECONDS)
    except (OSError, subprocess.TimeoutExpired) as e:
        raise LockError(f"cargo did not run: {e}") from e
    if done.returncode != 0:
        raise LockError(f"cargo could not resolve the merge: {done.stderr.decode(errors='replace')[-1000:]}")
    return done.stdout


class LockKeeper:
    """`bot` is the login of the App and `bot_id` its user id: GitHub attributes the
    commit by the address made of them, and the auto-merge accepts only the App's."""

    def __init__(self, url: str, read_token: str = "", push_token: str = "", bot: str = "", bot_id: str = "",
                 resolve: Callable[[bytes], bytes] = cargo_in_container):
        self.url, self.read_token, self.push_token = url, read_token, push_token
        self.bot, self.bot_id, self.resolve = bot, bot_id, resolve
        self._dir: Optional[tempfile.TemporaryDirectory] = None

    def close(self) -> None:
        if self._dir is not None:
            self._dir.cleanup()
            self._dir = None

    def _git(self, *args: str, token: str = "", env: Optional[dict] = None, stdin: Optional[bytes] = None,
             codes: tuple[int, ...] = (0,)) -> subprocess.CompletedProcess:
        if self._dir is None:
            self._dir = tempfile.TemporaryDirectory(prefix="automerge-lock-")
            self._git("init", "--quiet", "--bare")
        full = {**os.environ, "GIT_TERMINAL_PROMPT": "0", **(env or {})}
        if token:
            # By environment, so the token is in no command line and no file.
            basic = base64.b64encode(f"x-access-token:{token}".encode()).decode()
            full |= {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "http.extraheader",
                     "GIT_CONFIG_VALUE_0": f"AUTHORIZATION: basic {basic}"}
        try:
            done = subprocess.run(["git", *args], cwd=self._dir.name, env=full, input=stdin,
                                  capture_output=True, timeout=TIMEOUT_SECONDS)
        except (OSError, subprocess.TimeoutExpired) as e:
            raise LockError(f"git {args[0]} did not run: {e}") from e
        if done.returncode not in codes:
            raise LockError(f"git {args[0]} failed: {done.stderr.decode(errors='replace')[-1000:]}")
        return done

    def _line(self, *args: str, **kwargs) -> str:
        return self._git(*args, **kwargs).stdout.decode().split("\n", 1)[0].strip()

    def main(self) -> str:
        """Where `main` is now."""
        return self._line("ls-remote", "--exit-code", self.url, "refs/heads/main", token=self.read_token).split()[0]

    def _changed(self, old: str, new: str, *paths: str) -> bool:
        return self._git("diff", "--quiet", old, new, "--", *paths, codes=(0, 1)).returncode == 1

    def check(self, head: str) -> Merge:
        """Whether merging `head` into the current `main` leaves `Cargo.lock` as cargo
        wants it. Cargo runs only when both sides changed what it reads."""
        self._git("fetch", "--quiet", "--no-tags", self.url, "+refs/heads/main:refs/heads/main", head,
                  token=self.read_token)
        main = self._line("rev-parse", "refs/heads/main")
        base = self._line("merge-base", main, head)
        if not (self._changed(base, head, *MANIFESTS) and self._changed(base, main, *MANIFESTS)):
            return Merge(State.FINE, head, main)
        merged = self._git("merge-tree", "--write-tree", "--no-messages", main, head, codes=(0, 1))
        if merged.returncode == 1:
            return Merge(State.CONFLICT, head, main)
        tree = merged.stdout.decode().split("\n", 1)[0].strip()
        lock = self.resolve(self._git("archive", "--format=tar", tree, "--", *SOURCES).stdout)
        if b"[[package]]" not in lock:
            raise LockError("cargo returned no lock file")
        if lock == self._git("cat-file", "blob", f"{tree}:{LOCK}").stdout:
            return Merge(State.FINE, head, main)
        return Merge(State.STALE, head, main, tree, lock)

    def push(self, merge: Merge, branch: str) -> str:
        """Pushes `merge` with its corrected lock file to `branch`; never forced."""
        assert merge.state is State.STALE and self._dir is not None
        index = {"GIT_INDEX_FILE": str(Path(self._dir.name) / "repair.index")}
        blob = self._line("hash-object", "-w", "--stdin", stdin=merge.lock)
        self._git("read-tree", merge.tree, env=index)
        self._git("update-index", "--cacheinfo", f"100644,{blob},{LOCK}", env=index)
        tree = self._line("write-tree", env=index)
        who = {f"GIT_{role}_{key}": value for role in ("AUTHOR", "COMMITTER") for key, value in
               (("NAME", self.bot), ("EMAIL", f"{self.bot_id}+{self.bot}@users.noreply.github.com"))}
        message = (f"chore(deps): merge main and correct {LOCK}\n\n"
                   f"Merging this into main as it is would leave {LOCK} out of date, and the\n"
                   f"image builds, which use --locked, would fail (NEX-414).\n\n{SKIP_MARKER}\n")
        commit = self._line("commit-tree", tree, "-p", merge.head, "-p", merge.main, "-F", "-",
                            env=who, stdin=message.encode())
        done = self._git("push", "--quiet", self.url, f"{commit}:refs/heads/{branch}",
                         token=self.push_token, codes=(0, 1))
        if done.returncode == 1:
            answer = done.stderr.decode(errors="replace")
            if "non-fast-forward" in answer or "fetch first" in answer:
                raise BranchMoved()
            raise LockError(f"git push failed: {answer[-1000:]}")
        return commit
