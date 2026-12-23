"""Console entry point for the bundled q2dash CLI and MCP server."""
from __future__ import annotations

import sys

from .dash_python import cli


def main() -> None:
    raise SystemExit(cli(sys.argv[1:]))
