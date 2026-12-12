"""Enforce the per-file code line limit for tracked Rust sources."""

import json
import os
from pathlib import Path
import subprocess
import sys


LIMIT = 500


def code_lines(path):
    if path.stat().st_size == 0:
        return 0

    # A fixed stdin name lets cloc recognize Rust regardless of the Git path.
    with path.open("rb") as source:
        report = subprocess.check_output(
            ["cloc", "--quiet", "--stdin-name=source.rs", "--json", "-"],
            stdin=source,
        )
    rust = json.loads(report).get("Rust")
    if rust is None:
        raise SystemExit(f"{str(path)!r}: missing Rust code-line count from cloc")
    return rust["code"]


def main():
    root = Path(__file__).resolve().parents[2]
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", "*.rs"], cwd=root)
    paths = [os.fsdecode(name) for name in tracked.split(b"\0") if name]
    oversized = []
    for path in paths:
        count = code_lines(root / path)
        if count > LIMIT:
            oversized.append((path, count))

    if oversized:
        for path, count in oversized:
            print(f"{path!r}: {count} code lines (limit {LIMIT})", file=sys.stderr)
        return 1

    print(f"All {len(paths)} tracked Rust files have at most {LIMIT} code lines.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
