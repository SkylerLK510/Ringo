"""Ringo CLI launcher (Python runtime lives under src/ringo/)."""
from __future__ import annotations

import sys
from pathlib import Path

_PACKAGE = Path(__file__).resolve().parent / 'src' / 'ringo'
if str(_PACKAGE) not in sys.path:
    sys.path.insert(0, str(_PACKAGE))

import ringo as ringo_cli

if __name__ == '__main__':
    sys.exit(ringo_cli.main())
