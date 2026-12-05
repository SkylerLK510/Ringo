"""Put the relocated runtime on sys.path for unittest discovery."""
from __future__ import annotations

import sys
from pathlib import Path

_ROOT = Path(__file__).resolve().parent.parent
_RUNTIME = _ROOT / 'src' / 'ringo'
for _path in (_RUNTIME, _ROOT):
    _s = str(_path)
    if _s not in sys.path:
        sys.path.insert(0, _s)
