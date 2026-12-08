"""Test package bootstrap: make `src/`, `scripts/`, and `tests/` importable for `python -m unittest discover -s tests -t .`."""
from pathlib import Path
import sys

_ROOT = Path(__file__).resolve().parent.parent
for _sub in (_ROOT / 'src', _ROOT / 'scripts', _ROOT / 'tests'):
    _path = str(_sub)
    if _path not in sys.path:
        sys.path.insert(0, _path)
