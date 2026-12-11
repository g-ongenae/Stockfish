"""Enforce the per-file code line limit for tracked Rust sources."""

import json
from pathlib import Path
import subprocess
import sys


LIMIT = 500


def main():
    report = subprocess.check_output(
        ["cloc", "--quiet", "--by-file", "--vcs", "git", "--include-lang=Rust",
         "--skip-uniqueness", "--json", "."],
        cwd=Path(__file__).resolve().parents[2],
    )
    counts = {
        path: entry["code"]
        for path, entry in json.loads(report).items()
        if entry.get("language") == "Rust"
    }
    oversized = [(path, count) for path, count in sorted(counts.items()) if count > LIMIT]
    if oversized:
        for path, count in oversized:
            print(f"{path}: {count} code lines (limit {LIMIT})", file=sys.stderr)
        return 1

    print(f"All {len(counts)} tracked Rust files have at most {LIMIT} code lines.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
