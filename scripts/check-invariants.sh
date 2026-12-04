#!/usr/bin/env bash
# Compare the working tree with an explicit base, or the branch point with origin/main.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

base=${1:-}
if [[ -z $base ]] && git rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
  base=$(git merge-base HEAD refs/remotes/origin/main)
fi
if [[ -n $base ]]; then
  echo "Checking for edits to existing migrations since $base"
  git diff --exit-code --no-renames --diff-filter=a --name-status "$base" -- migrations/
else
  echo 'No base ref available for migration history'
fi

python3 - <<'PY'
import os
import re
import subprocess
from pathlib import Path

paths = subprocess.check_output(
    ["git", "ls-files", "-z", "--", "migrations/", "crates/", "console/src/", "console/test/"]
)
versions = {}
largest = 0
for name in paths.split(b"\0"):
    if not name:
        continue
    path = Path(os.fsdecode(name))
    if path.parts[0] == "migrations":
        match = re.fullmatch(r"migrations/([012][0-9]{3})_[^/]+\.sql", str(path))
        if not match or not path.is_file() or path.is_symlink():
            raise SystemExit(f"Invalid migration: {path}")
        version = match[1]
        if version in versions:
            raise SystemExit(f"Duplicate migration {version}: {versions[version]} and {path}")
        versions[version] = path
    elif path.suffix in {".rs", ".ts", ".tsx"}:
        size = path.stat().st_size
        if size > 20_000:
            raise SystemExit(f"{path}: {size:,} bytes exceeds 20,000")
        largest = max(largest, size)
print(f"{len(versions)} migration versions checked; largest source is {largest:,} bytes")
PY

dependencies=$(cargo tree -p server -e normal --locked --prefix none --format '{p}')
if grep -E '^fixtures v' <<< "$dependencies"; then
  echo 'server normal dependencies include fixtures' >&2
  exit 1
fi
