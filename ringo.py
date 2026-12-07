"""Ringo CLI launcher (Python runtime lives under src/ringo/)."""
from __future__ import annotations

import sys
from pathlib import Path

_PACKAGE = Path(__file__).resolve().parent / 'src' / 'ringo'
_s = str(_PACKAGE)
if _s in sys.path:
    sys.path.remove(_s)
sys.path.insert(0, _s)

import ringo as ringo_cli  # src/ringo/ringo.py (this file is __main__, not `ringo`)

if __name__ == '__main__':
    sys.exit(ringo_cli.main())
