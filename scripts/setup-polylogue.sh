#!/usr/bin/env bash
# Create vendor/deepiri-polylogue/.venv and install the MCP extra so Ringo's built-in
# deepiri-polylogue MCP client can spawn without a system-wide pip install.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VENDOR="$ROOT/vendor/deepiri-polylogue"

if [[ ! -f "$VENDOR/pyproject.toml" ]]; then
  echo "ringo: missing $VENDOR (run: git submodule update --init --recursive)" >&2
  exit 1
fi

PYTHON="${RINGO_PYTHON:-python3}"
if [[ ! -x "$VENDOR/.venv/bin/python" ]]; then
  echo "Creating $VENDOR/.venv ..."
  "$PYTHON" -m venv "$VENDOR/.venv"
fi

echo "Installing deepiri-polylogue[mcp] into the vendor venv ..."
"$VENDOR/.venv/bin/python" -m pip install -U pip
"$VENDOR/.venv/bin/python" -m pip install -e "$VENDOR[mcp]"

if [[ ! -x "$VENDOR/.venv/bin/deepiri-polylogue-mcp" ]]; then
  echo "ringo: deepiri-polylogue-mcp was not installed into the venv" >&2
  exit 1
fi

echo "Polylogue MCP ready: $VENDOR/.venv/bin/deepiri-polylogue-mcp"
echo "In the Ringo shell: /mcp   and   /message @claude hello"
