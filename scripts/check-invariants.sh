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

python3 scripts/invariants_repo.py

dependencies=$(cargo tree -p server -e normal --locked --prefix none --format '{p}')
if grep -E '^fixtures v' <<< "$dependencies"; then
  echo 'server normal dependencies include fixtures' >&2
  exit 1
fi

if [[ -n $base ]] && command -v squawk >/dev/null 2>&1; then
  added_migrations=()
  while IFS= read -r -d '' m; do
    added_migrations+=("$m")
  done < <(git diff --no-renames --diff-filter=A --name-only -z "$base" -- migrations/)
  if ((${#added_migrations[@]} > 0)); then
    squawk --assume-in-transaction "${added_migrations[@]}"
  fi
fi
