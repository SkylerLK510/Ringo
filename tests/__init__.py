"""Ensure the relocated Python runtime on src/ringo is importable for the suite."""
from pathlib import Path
import sys

_TESTS = Path(__file__).resolve().parent
_RUNTIME = _TESTS.parent / 'src' / 'ringo'
for _path in (_RUNTIME, _TESTS):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))
