"""install.sh against a release on disk (file://): what it installs, and a version folder it finds there already."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
# as install.sh names them from `uname -s` and `uname -m`
TARGETS = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
}
TARGET = TARGETS.get((platform.system(), platform.machine()))
COMMIT = "b19799a17c4c8de0c3333b1123d57d846f564006"
BINARY = "#!/bin/sh\necho release ringo\n"
# a ringo of an earlier install: the installers know Ringo's binary by this string in it, read and never run
EARLIER_RINGO = "#!/bin/sh\n# RINGO_RELEASE_HOME\necho old ringo\n"
AS_ROOT = hasattr(os, "geteuid") and os.geteuid() == 0


@unittest.skipUnless(TARGET and shutil.which("sh") and shutil.which("python3"), "install.sh is for macOS and Linux")
class InstallScriptTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.root = root
        self.feed, self.state, self.bin = root / "feed", root / "state", root / "bin"
        self.dest = self.state / "install" / COMMIT
        payload = root / "payload"
        for folder in ("prompts", "plans", "local_worker", "src", "scripts"):
            (payload / folder).mkdir(parents=True)
        (payload / "ringo").write_text(BINARY)
        (payload / "ringo.py").write_text("# runtime\n")
        (payload / "scripts" / "bench_latency.py").write_text("# latency bench\n")
        (payload / "prompts" / "p.md").write_text("prompt\n")
        (payload / "src" / "backend.py").write_text("# bundled backend\n")
        (payload / ".ringo-commit").write_text(COMMIT + "\n")
        self.feed.mkdir()
        name = f"ringo-{TARGET}-{COMMIT[:7]}.tar.gz"
        with tarfile.open(self.feed / name, "w:gz") as archive:
            for path in sorted(payload.rglob("*")):
                archive.add(path, arcname=path.relative_to(payload).as_posix(), recursive=False)
        digest = hashlib.sha256((self.feed / name).read_bytes()).hexdigest()
        (self.feed / "manifest.json").write_text(json.dumps(
            {"tag": "latest", "commit": COMMIT, "assets": {TARGET: {"name": name, "sha256": digest}}}))

    def install(self, **overrides):
        env = dict(os.environ, RINGO_RELEASE_URL=f"file://{self.feed}", RINGO_RELEASE_HOME=str(self.state),
                   RINGO_INSTALL_DIR=str(self.bin))
        env.update(overrides)
        with (ROOT / "install.sh").open() as script:
            return subprocess.run(["sh"], stdin=script, cwd=self.root, env=env, capture_output=True,
                                  text=True, timeout=60)

    def assert_installed(self, result):
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.bin / "ringo").read_text(), BINARY)
        self.assertEqual((self.dest / "ringo").read_text(), BINARY)
        self.assertEqual((self.dest / "prompts" / "p.md").read_text(), "prompt\n")
        self.assertEqual((self.dest / "src" / "backend.py").read_text(), "# bundled backend\n")
        self.assertTrue((self.dest / "ringo.py").is_file() and (self.dest / "local_worker").is_dir())
        self.assertEqual(json.loads((self.dest / ".prebuilt.json").read_text())["commit"], COMMIT)
        self.assertEqual(list(self.dest.parent.glob("unpack-*")), [], "nothing left half-done")

    def test_installs_the_runtime_with_the_binary_and_keeps_it_on_a_second_install(self):
        self.assert_installed(self.install())
        kept = self.dest / "kept"
        kept.write_text("")
        self.assert_installed(self.install())
        self.assertTrue(kept.exists(), "a whole bundle is kept, not unpacked again")

    def test_a_binary_an_older_ringo_staged_alone_is_replaced_with_the_whole_bundle(self):
        self.dest.mkdir(parents=True)
        (self.dest / "ringo").write_text("staged by Ringo before #126\n")
        self.assert_installed(self.install())

    def test_a_damaged_bundle_is_replaced(self):
        self.assert_installed(self.install())
        (self.dest / "ringo").write_text("tampered\n")
        self.assert_installed(self.install())

    def test_cached_binary_must_match_the_archive_even_if_its_receipt_matches(self):
        self.assert_installed(self.install())
        modified = b"#!/bin/sh\necho modified\n"
        (self.dest / "ringo").write_bytes(modified)
        receipt_path = self.dest / ".prebuilt.json"
        receipt = json.loads(receipt_path.read_text())
        receipt["binary_sha256"] = hashlib.sha256(modified).hexdigest()
        receipt_path.write_text(json.dumps(receipt))
        self.assert_installed(self.install())

    def test_an_install_with_modified_nested_runtime_is_repaired(self):
        self.assert_installed(self.install())
        (self.dest / "src" / "backend.py").write_text("# changed backend\n")
        self.assert_installed(self.install())

    def test_an_install_with_missing_nested_runtime_is_repaired(self):
        self.assert_installed(self.install())
        (self.dest / "src" / "backend.py").unlink()
        self.assert_installed(self.install())

    def test_github_cli_fallback_replaces_a_partial_curl_download(self):
        tools = self.root / "tools"
        tools.mkdir()
        for name, source in {
            "curl": '''#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = -o ]; then
    printf partial > "$2"
    exit 1
  fi
  shift
done
exit 2
''',
            "gh": '''#!/bin/sh
test "$1" = release && test "$2" = download && test "$3" = latest || exit 2
test "$6" = -p && test "$8" = -O && test ! -e "$9" || exit 2
cp "$FIXTURE_RELEASE/$7" "$9"
''',
        }.items():
            stub = tools / name
            stub.write_text(source)
            stub.chmod(0o755)
        self.assert_installed(self.install(
            PATH=f"{tools}:{os.environ.get('PATH', '')}",
            RINGO_RELEASE_REPO="SkylerLK510/Ringo",
            RINGO_RELEASE_TAG="latest",
            RINGO_RELEASE_URL="",
            FIXTURE_RELEASE=str(self.feed),
            GH_TOKEN="",
            GITHUB_TOKEN="",
        ))

    def install_with_ringo_first_on_path(self, existing_dir):
        env = dict(
            os.environ,
            RINGO_RELEASE_URL=f"file://{self.feed}",
            RINGO_RELEASE_HOME=str(self.state),
            HOME=str(self.root / "home"),
            PATH=f"{existing_dir}:{os.environ.get('PATH', '')}",
        )
        env.pop("RINGO_INSTALL_DIR", None)
        with (ROOT / "install.sh").open() as script:
            return subprocess.run(["sh"], stdin=script, cwd=self.root, env=env, capture_output=True,
                                  text=True, timeout=60)

    @unittest.skipIf(AS_ROOT, "as root the installer never takes over a ringo on PATH")
    def test_updates_existing_ringo_on_path_when_install_dir_not_set(self):
        existing_dir = self.root / "cargo-bin"
        existing_dir.mkdir()
        existing_bin = existing_dir / "ringo"
        existing_bin.write_text(EARLIER_RINGO)
        existing_bin.chmod(0o755)
        result = self.install_with_ringo_first_on_path(existing_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(existing_bin.read_text(), BINARY)
        self.assertIn("release ringo", result.stdout)
        self.assertEqual(result.stderr, "")
        self.assertFalse((self.root / "home" / ".local" / "bin" / "ringo").exists())

    def test_a_ringo_on_path_that_is_not_this_users_ringo_binary_is_left_alone(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        cases = {
            "another program called ringo": ("#!/bin/sh\necho some other ringo\n", False),
            "a package manager's symlink to Ringo": (EARLIER_RINGO, True),
        }
        if AS_ROOT:
            cases["Ringo's binary, installing as root"] = (EARLIER_RINGO, False)
        for number, (case, (text, linked)) in enumerate(cases.items()):
            with self.subTest(case):
                existing_dir = self.root / f"bin-{number}"
                existing_dir.mkdir()
                existing_bin = existing_dir / "ringo"
                target = elsewhere / f"ringo-{number}" if linked else existing_bin
                target.write_text(text)
                target.chmod(0o755)
                if linked:
                    existing_bin.symlink_to(target)
                installed = self.root / "home" / ".local" / "bin" / "ringo"
                installed.unlink(missing_ok=True)
                result = self.install_with_ringo_first_on_path(existing_dir)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(existing_bin.is_symlink(), linked)
                self.assertEqual(target.read_text(), text)
                self.assertEqual(sorted(path.name for path in existing_dir.iterdir()), ["ringo"])
                self.assertEqual(installed.read_text(), BINARY)
                self.assertIn("shadow", result.stderr)
                self.assertIn(str(existing_bin), result.stderr)

    def test_warns_when_earlier_ringo_on_path_shadows_explicit_install_dir(self):
        shadow_dir = self.root / "shadow-bin"
        shadow_dir.mkdir()
        shadow_bin = shadow_dir / "ringo"
        shadow_bin.write_text("#!/bin/sh\necho stale ringo\n")
        shadow_bin.chmod(0o755)
        env = dict(
            os.environ,
            RINGO_RELEASE_URL=f"file://{self.feed}",
            RINGO_RELEASE_HOME=str(self.state),
            RINGO_INSTALL_DIR=str(self.bin),
            PATH=f"{shadow_dir}:{self.bin}:{os.environ.get('PATH', '')}",
        )
        with (ROOT / "install.sh").open() as script:
            result = subprocess.run(["sh"], stdin=script, cwd=self.root, env=env, capture_output=True,
                                    text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.bin / "ringo").read_text(), BINARY)
        self.assertIn("shadow", result.stderr)
        self.assertIn(str(shadow_bin), result.stderr)


    def test_rejects_archive_missing_src_or_bench_latency(self):
        for omitted in ("src", "scripts/bench_latency.py"):
            with self.subTest(omitted=omitted):
                payload = self.root / f"incomplete-{omitted.replace('/', '_')}"
                for folder in ("prompts", "plans", "local_worker", "src", "scripts"):
                    if folder != omitted:
                        (payload / folder).mkdir(parents=True)
                (payload / "ringo").write_text(BINARY)
                (payload / "ringo.py").write_text("# runtime\n")
                if omitted != "scripts/bench_latency.py":
                    (payload / "scripts" / "bench_latency.py").write_text("# bench\n")
                if omitted != "src":
                    (payload / "src" / "backend.py").write_text("# backend\n")
                name = f"ringo-{TARGET}-bad.tar.gz"
                with tarfile.open(self.feed / name, "w:gz") as archive:
                    for path in sorted(payload.rglob("*")):
                        archive.add(path, arcname=path.relative_to(payload).as_posix(), recursive=False)
                digest = hashlib.sha256((self.feed / name).read_bytes()).hexdigest()
                (self.feed / "manifest.json").write_text(json.dumps(
                    {"tag": "latest", "commit": COMMIT, "assets": {TARGET: {"name": name, "sha256": digest}}}))
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("missing its binary or runtime files", result.stderr)

    def test_unsupported_target_error_lists_available_targets(self):
        (self.feed / "manifest.json").write_text(json.dumps({
            "tag": "latest",
            "commit": COMMIT,
            "assets": {"aarch64-apple-darwin": {"name": "ringo.tar.gz", "sha256": "0" * 64}},
        }))
        if TARGET == "aarch64-apple-darwin":
            (self.feed / "manifest.json").write_text(json.dumps({
                "tag": "latest",
                "commit": COMMIT,
                "assets": {"x86_64-unknown-linux-gnu": {"name": "ringo.tar.gz", "sha256": "0" * 64}},
            }))
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("available:", result.stderr)

    def test_respects_xdg_data_home_when_release_home_unset(self):
        xdg = self.root / "xdg-data"
        env = dict(os.environ, RINGO_RELEASE_URL=f"file://{self.feed}",
                   RINGO_INSTALL_DIR=str(self.bin), XDG_DATA_HOME=str(xdg))
        env.pop("RINGO_RELEASE_HOME", None)
        with (ROOT / "install.sh").open() as script:
            result = subprocess.run(["sh"], stdin=script, cwd=self.root, env=env, capture_output=True,
                                    text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((xdg / "ringo" / "install" / COMMIT / "ringo.py").is_file())



@unittest.skipUnless(TARGET and shutil.which("sh") and shutil.which("git"), "install_local.sh is for macOS and Linux")
class InstallLocalScriptTest(unittest.TestCase):
    def test_builds_inside_the_clean_checkout_and_never_runs_the_repos_fsmonitor(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        repo, tools, bin_dir = root / "repo", root / "tools", root / "bin"
        for rel in ("ringo.py", "src/backend.py", "prompts/p.md", "plans/p.json", "local_worker/w.py",
                    "cli/Cargo.toml"):
            (repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (repo / rel).write_text(f"# {rel}\n")
        git = ["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
               "-c", "commit.gpgsign=false"]
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        subprocess.run([*git, "add", "-A"], check=True)
        subprocess.run([*git, "commit", "-qm", "fixture"], check=True)
        fsmonitor = root / "fsmonitor"
        fsmonitor.write_text(f"#!/bin/sh\ntouch '{root / 'fsmonitor-ran'}'\nexit 1\n")
        fsmonitor.chmod(0o755)
        subprocess.run([*git, "config", "core.fsmonitor", str(fsmonitor)], check=True)
        # cargo reads .cargo/config.toml and rust-toolchain.toml where it runs: that must be the clean checkout
        tools.mkdir()
        (tools / "cargo").write_text(
            '#!/bin/sh\n'
            '{ pwd; test -f ../ringo.py && echo checkout; } > "$CARGO_LOG"\n'
            'mkdir -p "$CARGO_TARGET_DIR/release"\n'
            'printf "#!/bin/sh\\necho built ringo\\n" > "$CARGO_TARGET_DIR/release/ringo"\n'
        )
        (tools / "cargo").chmod(0o755)
        env = dict(os.environ, PATH=f"{tools}:{os.environ.get('PATH', '')}", HOME=str(root / "home"),
                   RINGO_RELEASE_HOME=str(root / "state"), RINGO_INSTALL_DIR=str(bin_dir),
                   CARGO_LOG=str(root / "cargo.log"))
        env.pop("CARGO_TARGET_DIR", None)
        result = subprocess.run(["sh", str(ROOT / "scripts" / "install_local.sh")], cwd=repo, env=env,
                                capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr)
        cwd, *where = (root / "cargo.log").read_text().split()
        self.assertEqual((Path(cwd).name, where), ("cli", ["checkout"]), f"cargo ran in {cwd}")
        self.assertNotEqual(Path(cwd).parent.resolve(), repo.resolve())
        self.assertFalse((root / "fsmonitor-ran").exists(), "the repository's fsmonitor ran")
        self.assertEqual((bin_dir / "ringo").read_text(), "#!/bin/sh\necho built ringo\n")


if __name__ == "__main__":
    unittest.main()
