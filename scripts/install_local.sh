#!/bin/sh
set -eu

usage() {
  cat <<'EOF'
usage: scripts/install_local.sh [OPTIONS]

Build and install Ringo locally in @release mode so the installed binary gets
an atomic managed runtime bundle (~/.local/share/ringo/install/<commit>/) and
continues auto-updating cleanly from future GitHub Releases.

Options:
  --ref <git-ref>       Git commit, branch, or tag to build (default: HEAD)
  --install-dir <dir>   Destination bin directory (default: the dir of your Ringo already on PATH, else ~/.local/bin)
  --state-dir <dir>     Ringo state root (default: $RINGO_RELEASE_HOME or ~/.local/share/ringo)
  -h, --help            Show this help message
EOF
}

REF="HEAD"
INSTALL_DIR="${RINGO_INSTALL_DIR:-}"
STATE="${RINGO_RELEASE_HOME:-$HOME/.local/share/ringo}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --ref)
      [ "$#" -ge 2 ] || { echo "install_local.sh: --ref requires an argument" >&2; exit 2; }
      REF="$2"
      shift 2
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || { echo "install_local.sh: --install-dir requires an argument" >&2; exit 2; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    --state-dir)
      [ "$#" -ge 2 ] || { echo "install_local.sh: --state-dir requires an argument" >&2; exit 2; }
      STATE="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "install_local.sh: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || {
  echo "install_local.sh: run from inside a Ringo git checkout" >&2
  exit 1
}
COMMIT="$(git -C "$REPO_ROOT" rev-parse --verify --end-of-options "${REF}^{commit}" 2>/dev/null)" || {
  echo "install_local.sh: could not resolve git ref '${REF}'" >&2
  exit 1
}
SHORT="${COMMIT%"${COMMIT#???????}"}"

if [ -z "$INSTALL_DIR" ]; then
  # A ringo already on PATH in a writable bin dir (for example ~/.cargo/bin from an earlier `cargo install`) is
  # updated in place so it does not shadow ~/.local/bin/ringo, but only when it is Ringo's own binary and this
  # user's: a regular file (not a package manager's symlink), owned by this user, not as root, with Ringo's marker
  # in it (read, never run). Anything else keeps its place, the install goes to ~/.local/bin, and the shadow
  # warning at the end names it.
  EXISTING_BIN="$(command -v ringo 2>/dev/null || true)"
  EXISTING_DIR=""
  case "$EXISTING_BIN" in
    /*)
      if command -v python3 >/dev/null 2>&1 && python3 - "$EXISTING_BIN" <<'PYOWN'
import os, stat, sys
from pathlib import Path

path = Path(sys.argv[1])
try:
    st = os.lstat(path)
    uid = os.getuid()
    if uid == 0 or not stat.S_ISREG(st.st_mode) or st.st_uid != uid:
        sys.exit(1)
    if b"RINGO_RELEASE_HOME" not in path.read_bytes():
        sys.exit(1)
except OSError:
    sys.exit(1)
PYOWN
      then
        EXISTING_DIR="$(dirname "$EXISTING_BIN")"
      fi
      ;;
  esac
  case "$EXISTING_DIR" in
    "${STATE}/install"|"${STATE}/install/"*) EXISTING_DIR="" ;;
  esac
  if [ -n "$EXISTING_DIR" ] && [ -w "$EXISTING_DIR" ]; then
    INSTALL_DIR="$EXISTING_DIR"
  else
    INSTALL_DIR="$HOME/.local/bin"
  fi
fi

SCRATCH="$(mktemp -d)"
WORKTREE=""
cleanup() {
  if [ -n "$WORKTREE" ]; then
    git -C "$REPO_ROOT" -c core.fsmonitor=false worktree remove --force "$WORKTREE" >/dev/null 2>&1 || true
  fi
  rm -rf "$SCRATCH"
}
trap cleanup EXIT

WORKTREE="$SCRATCH/src"
echo "Checking out clean commit ${SHORT} into temporary worktree..."
git -C "$REPO_ROOT" -c core.hooksPath=/dev/null -c core.fsmonitor=false worktree add --detach --quiet "$WORKTREE" "$COMMIT"

echo "Building Ringo ${SHORT} in @release mode..."
TARGET_DIR="${CARGO_TARGET_DIR:-${STATE}/install/target}"
case "$TARGET_DIR" in /*) ;; *) TARGET_DIR="$(pwd)/$TARGET_DIR" ;; esac
python3 - "$WORKTREE" "$TARGET_DIR" "${STATE}/install" "$COMMIT" "$INSTALL_DIR" <<'PYLOCAL'
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

src, target, install_root, commit, install_dir = sys.argv[1:]
src, target, install_root, install_dir = map(Path, (src, target, install_root, install_dir))

manifest_file = src / "runtime-manifest.json"
rt = (
    json.loads(manifest_file.read_text(encoding="utf-8"))
    if manifest_file.is_file()
    else {
        "runtime_files": ["ringo.py", "scripts/bench_latency.py"],
        "runtime_dirs": ["src", "prompts", "plans", "local_worker"],
        "required_files": ["ringo.py"],
        "required_dirs": [],
    }
)
manifest_paths = [*rt["runtime_files"], *(f"{d}/" for d in rt["runtime_dirs"])]
file_set, dir_set = set(rt["runtime_files"]), set(rt["runtime_dirs"])
tracked = subprocess.check_output(
    ["git", "-c", "core.fsmonitor=false", "-C", str(src), "ls-files", "-z", "--", *manifest_paths]
)
runtime = [Path(os.fsdecode(name)) for name in tracked.split(b"\0") if name]
runtime = [
    p for p in runtime
    if p.as_posix() in file_set
    or p.parts[0] in dir_set
]

install_root.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix="local-stage-", dir=install_root) as tmp:
    bundle = Path(tmp) / "bundle"
    bundle.mkdir()
    for rel in runtime:
        dst = bundle / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src / rel, dst)
    missing = [f for f in rt["required_files"] if not (bundle / f).is_file()]
    missing += [d for d in rt["required_dirs"] if not (bundle / d).is_dir()]
    if missing:
        sys.exit(f"install_local.sh: this commit is missing runtime files: {', '.join(missing)}")
    # Cargo drops its target lock before returning. Hold an installer lock through the
    # copy so concurrent installs can share dependency builds without swapping binaries.
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".ringo-install.lock").open("a") as build_lock:
        fcntl.flock(build_lock, fcntl.LOCK_EX)
        # From inside the clean checkout: cargo and rustup read .cargo/config.toml and rust-toolchain.toml from the
        # directory they run in and its parents, so the caller's (possibly dirty) working tree must not be that one.
        cargo = subprocess.run(["cargo", "build", "--release", "--locked"], cwd=src / "cli",
                               env=dict(os.environ, RINGO_COMMIT=commit, RINGO_BUILD_HOME="@release",
                                        CARGO_TARGET_DIR=str(target)))
        if cargo.returncode:
            sys.exit(cargo.returncode)
        built = target / "release" / "ringo"
        if not built.is_file():
            sys.exit(f"install_local.sh: expected binary at {built}")
        shutil.copy2(built, bundle / "ringo")
    (bundle / "ringo").chmod(0o755)
    # Use this build's private binary copy even if another installer replaces
    # the runtime directory after we publish it.
    install_binary = Path(tmp) / "ringo"
    os.link(bundle / "ringo", install_binary)
    (bundle / ".ringo-commit").write_text(commit + "\n")
    (bundle / ".used").write_text("")

    dest = install_root / commit
    lock = os.open(install_root / f"{commit}.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        previous = Path(tmp) / "replaced"
        if dest.exists() or dest.is_symlink():
            dest.rename(previous)
        try:
            bundle.rename(dest)
        except OSError:
            if previous.exists() or previous.is_symlink():
                previous.rename(dest)
            raise
    finally:
        os.close(lock)

    install_dir.mkdir(parents=True, exist_ok=True)
    fd, staged = tempfile.mkstemp(prefix=".ringo-", dir=install_dir)
    os.close(fd)
    try:
        shutil.copyfile(install_binary, staged)
        os.chmod(staged, 0o755)
        os.replace(staged, install_dir / "ringo")
    finally:
        Path(staged).unlink(missing_ok=True)
PYLOCAL

INSTALLED_BIN="${INSTALL_DIR}/ringo"
INSTALLED_VER="$("$INSTALLED_BIN" --version 2>/dev/null || true)"
echo "Installed ${INSTALLED_VER:-ringo (${SHORT})} to ${INSTALLED_BIN} (@release bundle at ${STATE}/install/${COMMIT})."

ACTIVE_BIN="$(command -v ringo 2>/dev/null || true)"
if [ -n "$ACTIVE_BIN" ]; then
  ACTIVE_REAL="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$ACTIVE_BIN" 2>/dev/null || printf '%s' "$ACTIVE_BIN")"
  INSTALLED_REAL="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$INSTALLED_BIN" 2>/dev/null || printf '%s' "$INSTALLED_BIN")"
  if [ "$ACTIVE_REAL" != "$INSTALLED_REAL" ]; then
    echo "Warning: '${ACTIVE_BIN}' appears earlier on PATH and will shadow '${INSTALLED_BIN}'." >&2
    echo "Remove '${ACTIVE_BIN}' or put '${INSTALL_DIR}' earlier on PATH." >&2
  fi
fi
