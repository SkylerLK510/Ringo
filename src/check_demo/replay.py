"""The demo's reviewer: prints the bundled example reply. It is not a live model's review."""
import sys
from pathlib import Path

sys.stdin.read()
sys.stdout.write((Path(__file__).resolve().parent / 'reply.md').read_text(encoding='utf-8'))
