"""Put the relocated runtime on sys.path for unittest discovery."""
from __future__ import annotations

import sys
from pathlib import Path

_ROOT = Path(__file__).resolve().parent.parent
_RUNTIME = _ROOT / 'src' / 'ringo'
_RUNTIME_S = str(_RUNTIME)
_ROOT_S = str(_ROOT)

# Prefer src/ringo over the thin root launcher (ringo.py).
for _s in (_ROOT_S, _RUNTIME_S):
    while _s in sys.path:
        sys.path.remove(_s)
sys.path.insert(0, _ROOT_S)
sys.path.insert(0, _RUNTIME_S)

_mod = sys.modules.get('ringo')
if _mod is not None:
    _file = (getattr(_mod, '__file__', '') or '').replace('\\', '/')
    if _file.endswith('/ringo.py') and '/src/ringo/' not in _file:
        del sys.modules['ringo']
