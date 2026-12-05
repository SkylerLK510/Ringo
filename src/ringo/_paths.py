"""Checkout and package roots for the relocated runtime."""
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent
# src/ringo -> parent[0]=src, parent[1]=checkout root
REPO = PACKAGE.parents[1]
