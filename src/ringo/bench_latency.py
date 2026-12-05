"""Shim so `import bench_latency` keeps working after the script moved to scripts/."""
from __future__ import annotations

import importlib.util
from pathlib import Path

_SCRIPT = Path(__file__).resolve().parents[2] / 'scripts' / 'bench_latency.py'
_SPEC = importlib.util.spec_from_file_location('bench_latency_impl', _SCRIPT)
_MOD = importlib.util.module_from_spec(_SPEC)
assert _SPEC.loader is not None
_SPEC.loader.exec_module(_MOD)
globals().update({k: v for k, v in vars(_MOD).items() if not k.startswith('_')})
