#!/usr/bin/env python3
"""Print a compact line/function coverage table from an LCOV file."""
import sys
from pathlib import Path

if len(sys.argv) != 2:
    raise SystemExit("usage: lcov_summary.py <lcov.info>")

files = {}
current = None
for raw in Path(sys.argv[1]).read_text().splitlines():
    if raw.startswith("SF:"):
        name = raw[3:].strip()
        current = files.setdefault(name, {"lf": 0, "lh": 0, "fnf": 0, "fnh": 0})
    elif current is not None and ":" in raw:
        key, value = raw.split(":", 1)
        if key in ("LF", "LH", "FNF", "FNH"):
            current[key.lower()] = int(value or 0)

def pct(hit, total):
    return f"{100.0 * hit / total:5.1f}%" if total else "  n/a"

def short(path):
    marker = "/crates/"
    return "crates/" + path.split(marker, 1)[1] if marker in path else path

totals = {"lf": 0, "lh": 0, "fnf": 0, "fnh": 0}
print(f"{'File':<55} {'Lines':>20} {'Funcs':>8}")
print("-" * 85)
for path in sorted(files):
    data = files[path]
    for key in totals:
        totals[key] += data[key]
    print(
        f"{short(path):<55} {pct(data['lh'], data['lf']):>6} ({data['lh']:>4}/{data['lf']:<4}) "
        f"{pct(data['fnh'], data['fnf']):>8}"
    )
print("-" * 85)
print(
    f"{'TOTAL':<55} {pct(totals['lh'], totals['lf']):>6} ({totals['lh']:>4}/{totals['lf']:<4}) "
    f"{pct(totals['fnh'], totals['fnf']):>8}"
)
