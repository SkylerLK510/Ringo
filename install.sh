#!/bin/sh
set -eu
umask 077

# A truncated pipe cannot start a partial installation.
install_ringo() {

REPO="${RINGO_RELEASE_REPO:-SkylerLK510/Ringo}"
TAG="${RINGO_RELEASE_TAG:-latest}"
STATE="${RINGO_RELEASE_HOME:-$HOME/.local/share/ringo}"

if [ -n "${RINGO_INSTALL_DIR:-}" ]; then
  INSTALL_DIR="$RINGO_INSTALL_DIR"
else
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

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Darwin:arm64|Darwin:aarch64) TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64)               TARGET="x86_64-apple-darwin" ;;
  Linux:x86_64|Linux:amd64)    TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64)   TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "ringo install: unsupported platform ${OS}/${ARCH}" >&2
    exit 1
    ;;
esac

GITHUB_DEFAULT_URL="https://github.com/${REPO}/releases/download/${TAG}"
BASE_URL="${RINGO_RELEASE_URL:-$GITHUB_DEFAULT_URL}"
BASE_URL="${BASE_URL%/}"
SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

fetch_https() {
  url="$1"
  dest="$2"
  asset_name="${url##*/}"
  # Retry short-lived network/server failures. -o lets curl restart a partial download cleanly.
  set -- -q --globoff -fSL --proto '=https' --proto-redir '=https' --connect-timeout 10 \
    --max-time 120 --retry 2 --retry-max-time 30
  case "$asset_name" in
    manifest.json|manifest-*.jsonl) set -- "$@" --max-filesize 1048576 ;;
  esac
  if [ -t 2 ] && [ "$asset_name" != manifest.json ]; then
    set -- "$@" --progress-bar
  else
    set -- "$@" --silent
  fi
  token=""
  case "$url" in
    https://github.com/*|https://api.github.com/*)
      token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
      ;;
  esac
  if [ -n "$token" ]; then
    escaped="$(printf '%s' "$token" | tr -d '\r\n' | sed 's/\\/\\\\/g; s/"/\\"/g')"
    if printf 'header = "Authorization: Bearer %s"\n' "$escaped" \
      | curl "$@" --config - "$url" -o "$dest"; then
      return 0
    fi
  else
    if curl "$@" "$url" -o "$dest"; then
      return 0
    fi
  fi
  if [ "$BASE_URL" = "$GITHUB_DEFAULT_URL" ] && command -v gh >/dev/null 2>&1; then
    rm -f "$dest"
    GH_PROMPT_DISABLED=1 gh release download "$TAG" -R "$REPO" -p "$asset_name" -O "$dest"
    return $?
  fi
  return 1
}

case "$BASE_URL" in
  https://*) fetch() { fetch_https "$1" "$2"; } ;;
  file://*) fetch() { cp "${1#file://}" "$2"; } ;;
  *) echo "ringo install: release URL must start with https:// or file://" >&2; exit 1 ;;
esac

command -v python3 >/dev/null 2>&1 || {
  echo "ringo install: python3 (3.11 or newer) is needed, for the install and for Ringo's pipelines" >&2
  exit 1
}
python3 -I - <<'PYINSTALL'
import sys

if sys.version_info < (3, 11):
    sys.exit("ringo install: Ringo needs Python 3.11 or newer, and python3 here is %d.%d; "
             "install a newer python3 first" % sys.version_info[:2])
PYINSTALL
echo "Checking for Ringo (${TARGET})..."
fetch "${BASE_URL}/manifest.json" "$SCRATCH/manifest.json" || {
  echo "ringo install: could not download the release manifest from ${BASE_URL}. Check your connection and retry." >&2
  exit 1
}
manifest_entry="$(python3 -I - "$SCRATCH/manifest.json" "$TARGET" <<'PYINSTALL'
import hashlib
import json
import pathlib
import re
import sys

path, target = sys.argv[1:]
try:
    raw = pathlib.Path(path).read_bytes()
    manifest = json.loads(raw)
    commit = manifest["commit"]
    asset = manifest["assets"].get(target)
    if asset is None:
        available = ", ".join(sorted(manifest["assets"])) or "none"
        sys.exit(f"ringo install: no prebuilt for {target} (available: {available}); build from source with "
                 "cargo install --locked --path cli in a checkout")
    name, digest = asset["name"], asset["sha256"]
    if (not re.fullmatch("[0-9a-f]{40}", commit)
            or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*[.]tar[.]gz", name)
            or not re.fullmatch("[0-9a-fA-F]{64}", digest)):
        raise ValueError("invalid commit, archive name, or SHA-256")
except (AttributeError, KeyError, TypeError, ValueError) as error:
    sys.exit(f"ringo install: invalid manifest ({error})")
print(commit, name, digest.lower(), hashlib.sha256(raw).hexdigest())
PYINSTALL
)"
# The manifest parser emits only four validated, shell-safe fields.
set -- $manifest_entry
COMMIT="$1"
ASSET="$2"
EXPECTED="$3"
# GitHub takes a repository name in any case, so any spelling of the official one is verified.
case "$(printf '%s' "$BASE_URL" | tr '[:upper:]' '[:lower:]')" in
  https://github.com/skylerlk510/ringo/releases/download/*)
    release_tag="${BASE_URL##*/}"
    if [ "$release_tag" = latest ]; then
      source_ref=refs/heads/main
    else
      source_ref="refs/tags/$release_tag"
    fi
    if command -v gh >/dev/null 2>&1; then
      echo "Verifying the Ringo release signature..."
      fetch "${BASE_URL}/manifest-$4.jsonl" "$SCRATCH/manifest.jsonl" &&
        GH_PROMPT_DISABLED=1 gh attestation verify "$SCRATCH/manifest.json" --bundle "$SCRATCH/manifest.jsonl" \
          --repo SkylerLK510/Ringo --signer-workflow SkylerLK510/Ringo/.github/workflows/release.yml \
          --source-ref "$source_ref" --source-digest "$COMMIT" --deny-self-hosted-runners </dev/null || {
        echo "ringo install: release signature verification failed. Check your connection and GitHub CLI version." >&2
        exit 1
      }
    else
      echo "GitHub CLI unavailable. Checking SHA-256 only." >&2
    fi
    ;;
esac
echo "Downloading Ringo (${TARGET}) from ${BASE_URL}..."
fetch "${BASE_URL}/${ASSET}" "$SCRATCH/$ASSET" || {
  echo "ringo install: could not download ${ASSET}. Run the installer again to retry." >&2
  exit 1
}

python3 -I - "$SCRATCH/$ASSET" "$EXPECTED" "$STATE/install" "$COMMIT" "$INSTALL_DIR" "$SCRATCH/manifest.json" <<'PYINSTALL'
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile

archive, expected, state, commit, install, manifest_path = sys.argv[1:]
archive, state, install, manifest_path = map(Path, (archive, state, install, manifest_path))
manifest_data = json.loads(manifest_path.read_text())
required_files = tuple(manifest_data.get("runtime_files") or ("ringo.py", "scripts/bench_latency.py"))
required_dirs = tuple(manifest_data.get("runtime_dirs") or ("src", "prompts", "plans", "local_worker"))
with archive.open("rb") as source:
    if hashlib.file_digest(source, "sha256").hexdigest() != expected:
        sys.exit(f"ringo install: SHA-256 mismatch for {archive.name}")

state.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix="unpack-", dir=state) as tmp:
    bundle = Path(tmp) / "bundle"
    with tarfile.open(archive, "r:gz") as source:
        members = source.getmembers()
        for member in members:
            name = member.name
            if (name.startswith("/") or ".." in name.split("/") or "\\" in name
                    or ":" in name or not (member.isfile() or member.isdir())):
                sys.exit(f"ringo install: refused archive member {name!r}")
        if hasattr(tarfile, "data_filter"):
            source.extractall(bundle, members, filter="data")
        else:  # Python 3.11.0 to 3.11.3, before extraction filters: the members were checked above
            source.extractall(bundle, members)

    binary = bundle / "ringo"
    if not (binary.is_file()
            and all((bundle / name).is_file() for name in required_files)
            and all((bundle / name).is_dir() for name in required_dirs)):
        sys.exit("ringo install: archive is missing its binary or runtime files")
    if not (bundle / ".ringo-commit").is_file() or (bundle / ".ringo-commit").read_text().strip() != commit:
        sys.exit("ringo install: archive commit does not match the release")
    binary.chmod(0o755)
    binary_digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    (bundle / ".prebuilt.json").write_text(json.dumps({
        "commit": commit, "asset": archive.name, "archive_sha256": expected,
        "binary_sha256": binary_digest,
    }))
    dest = state / commit
    runtime = [path.relative_to(bundle) for path in bundle.rglob("*")
               if path.is_file() and path.relative_to(bundle).as_posix() not in {"ringo", ".prebuilt.json"}]

    def same_runtime(folder, *, source=False):
        # Only packaged runtimes carry the archive's commit marker.
        paths = [p for p in runtime if not source or p != Path(".ringo-commit")]
        return not folder.is_symlink() and all(not (folder / parent).is_symlink()
                   for path in paths for parent in (path, *path.parents)) and all((folder / path).is_file()
                   and (folder / path).read_bytes() == (bundle / path).read_bytes()
                   for path in paths)

    def whole(folder):
        # Compare cached content to the verified archive, not to the cache's own claims.
        try:
            allowed = set(runtime) | {Path("ringo"), Path(".prebuilt.json"), Path(".used")}
            if folder.is_symlink() or any(path.is_symlink() or (not path.is_dir() and
                    (not path.is_file() or path.relative_to(folder) not in allowed)) for path in folder.rglob("*")):
                return False
            meta = json.loads((folder / ".prebuilt.json").read_text())
            return (meta.get("archive_sha256") == expected
                    and all((folder / name).is_file() for name in required_files)
                    and all((folder / name).is_dir() for name in required_dirs)
                    and same_runtime(folder)
                    and hashlib.sha256((folder / "ringo").read_bytes()).hexdigest() == binary_digest)
        except (OSError, ValueError, AttributeError):
            return False

    # The updater's lock for this version (state_file::lock in the CLI): a shell staging it meanwhile waits.
    lock = os.open(state / f"{commit}.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if whole(dest):
            pass  # installed before: the binary below is the same
        elif not dest.is_symlink() and (dest / ".git").exists():
            # a version Ringo built from source: kept only when its runtime is this bundle's
            if not same_runtime(dest, source=True):
                sys.exit(f"ringo install: existing runtime at {dest} differs from the verified bundle")
        else:
            # missing, damaged, or the binary alone (Ringo before #126 staged a release that way): replaced
            previous = Path(tmp) / "replaced"
            if dest.exists() or dest.is_symlink():
                dest.rename(previous)
            try:
                bundle.rename(dest)
            except OSError:
                if previous.exists() or previous.is_symlink():
                    previous.rename(dest)
                raise
            # Copy the verified binary while its version directory is locked.
            binary = Path(tmp) / "ringo"
            shutil.copyfile(dest / "ringo", binary)
    finally:
        os.close(lock)

    install.mkdir(parents=True, exist_ok=True)
    fd, staged = tempfile.mkstemp(prefix=".ringo-", dir=install)
    os.close(fd)
    try:
        shutil.copyfile(binary, staged)
        with open(staged, "rb") as check:
            if hashlib.file_digest(check, "sha256").hexdigest() != binary_digest:
                sys.exit("ringo install: binary changed before installation")
        os.chmod(staged, 0o755)
        os.replace(staged, install / "ringo")
    finally:
        Path(staged).unlink(missing_ok=True)
PYINSTALL

INSTALLED_BIN="${INSTALL_DIR}/ringo"
INSTALLED_VER="$("$INSTALLED_BIN" --version 2>/dev/null || true)"
if [ -n "$INSTALLED_VER" ]; then
  echo "Installed ${INSTALLED_VER} to ${INSTALLED_BIN} (SHA-256 verified)."
else
  echo "Installed ringo (${COMMIT%%${COMMIT#???????}}) to ${INSTALLED_BIN} (SHA-256 verified)."
fi

NEEDS_PATH=0
ACTIVE_BIN="$(command -v ringo 2>/dev/null || true)"
if [ -n "$ACTIVE_BIN" ]; then
  ACTIVE_REAL="$(python3 -I -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$ACTIVE_BIN" 2>/dev/null || printf '%s' "$ACTIVE_BIN")"
  INSTALLED_REAL="$(python3 -I -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$INSTALLED_BIN" 2>/dev/null || printf '%s' "$INSTALLED_BIN")"
  if [ "$ACTIVE_REAL" != "$INSTALLED_REAL" ]; then
    echo "Warning: '${ACTIVE_BIN}' appears earlier on PATH and will shadow '${INSTALLED_BIN}'." >&2
    NEEDS_PATH=1
  fi
fi

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) NEEDS_PATH=1 ;;
esac

if [ "$NEEDS_PATH" = 1 ]; then
  quoted_dir="$(python3 -I -c 'import shlex,sys; print(shlex.quote(sys.argv[1]))' "$INSTALL_DIR")"
  printf 'To use this install in your current shell, run:\n  export PATH=%s:"$PATH"\n' "$quoted_dir"
  echo "Add the same line to your shell profile to keep it for new terminals."
fi
echo "Run ringo to get started. Future releases download in the background."
}

install_ringo
