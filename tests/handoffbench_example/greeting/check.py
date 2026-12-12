import importlib.util, json, sys
from pathlib import Path

checks = {}
try:
    spec = importlib.util.spec_from_file_location('greet', Path(sys.argv[1]) / 'greet.py')
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    out = m.greet('  ada lovelace ')
except Exception:
    out = None
checks['formal_greeting'] = out == 'Good morning, Ada Lovelace.'
checks['returns_text'] = isinstance(out, str)
print(json.dumps({'checks': checks}))
