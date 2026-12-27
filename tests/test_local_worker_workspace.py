"""Git-worktree workspace lifecycle, including failed-entry cleanup."""

import subprocess
import tempfile
import unittest
from pathlib import Path

from local_worker.schemas import Assignment, digest_bytes
from local_worker.workspace import GitWorktreeWorkspace, WorkspaceError

from local_worker_support import make_config


def _git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
    )


class GitWorktreeWorkspaceTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        _git(self.repo, "init", "-q")
        _git(self.repo, "config", "core.autocrlf", "false")
        (self.repo / "notes.txt").write_bytes(b"repo content\n")
        _git(self.repo, "add", "notes.txt")
        _git(
            self.repo, "-c", "user.name=Test", "-c", "user.email=test@example.com",
            "commit", "-q", "-m", "init",
        )
        self.commit = _git(self.repo, "rev-parse", "HEAD").stdout.strip()
        self.private = self.root / "private"
        self.config = make_config()

    def _assignment(self, *, content: str, base_revision: str | None = None) -> Assignment:
        raw = {
            "schema_version": 1,
            "assignment_id": "assignment-1",
            "task_id": "task-1",
            "base_revision": base_revision if base_revision is not None else self.commit,
            "objective": "Draft a replacement for notes.txt.",
            "constraints": [],
            "allowed_paths": ["notes.txt"],
            "file_slices": [
                {
                    "path": "notes.txt",
                    "content": content,
                    "digest": digest_bytes(content.encode("utf-8")),
                }
            ],
            "checks": [],
            "routing_policy": "local",
        }
        return Assignment.from_dict(raw)

    def _worktrees(self) -> list[str]:
        listing = _git(self.repo, "worktree", "list", "--porcelain").stdout
        return [line for line in listing.splitlines() if line.startswith("worktree ")]

    def test_stale_preimage_cleans_up_the_worktree(self):
        # A slice whose digest does not match the file at the base revision
        # makes verification raise after Git has registered the worktree.
        assignment = self._assignment(content="stale content\n")
        before = self._worktrees()
        workspace = GitWorktreeWorkspace(assignment, self.config, self.repo, self.private)
        with self.assertRaises(WorkspaceError):
            with workspace:
                self.fail("workspace should not have been prepared")
        self.assertEqual(
            self._worktrees(), before, "a git worktree leaked after failed preimage verification"
        )
        self.assertIsNone(workspace.root)
        self.assertEqual(list(self.private.glob("lw-worktree-*")), [], "a checkout directory leaked")

    def test_option_shaped_base_revision_is_refused(self):
        for revision in ("-f", "--lock", "-B"):
            with self.assertRaises(WorkspaceError):
                GitWorktreeWorkspace(
                    self._assignment(content="repo content\n", base_revision=revision),
                    self.config, self.repo, self.private,
                )
        self.assertEqual(list(self.private.glob("lw-worktree-*")), [], "nothing was created")

    def test_valid_worktree_is_prepared_and_cleaned_up(self):
        assignment = self._assignment(content="repo content\n")
        before = self._worktrees()
        workspace = GitWorktreeWorkspace(assignment, self.config, self.repo, self.private)
        with workspace as root:
            self.assertEqual((root / "notes.txt").read_text(encoding="utf-8"), "repo content\n")
            self.assertEqual(len(self._worktrees()), len(before) + 1)
        self.assertEqual(self._worktrees(), before)
        self.assertFalse(root.exists())

    def test_snapshot_workspace_rejects_duplicate_conflicting_slices(self):
        import dataclasses
        from local_worker.schemas import FileSlice
        from local_worker.workspace import SnapshotWorkspace

        base = self._assignment(content="alpha\n")
        first = FileSlice(path="notes.txt", content="alpha\n", digest=digest_bytes(b"alpha\n"))
        second = FileSlice(path="notes.txt", content="beta\n", digest=digest_bytes(b"beta\n"))
        assignment = dataclasses.replace(base, file_slices=(first, second))
        workspace = SnapshotWorkspace(assignment, self.config, self.private)
        with self.assertRaises(WorkspaceError):
            with workspace:
                self.fail("conflicting duplicate slices should have been rejected")
        self.assertIsNone(workspace.root)
        self.assertEqual(list(self.private.glob("lw-snapshot-*")), [])
