#!/usr/bin/env bash
# Export the middleware subtree into an empty directory that builds and runs on its own.
#
#   scripts/export.sh <target-dir>               committed files at HEAD (git archive)
#   scripts/export.sh --ref <rev> <target-dir>   committed files at <rev>
#   scripts/export.sh --worktree <target-dir>    tracked and untracked files in the working tree,
#                                                honoring .gitignore (for checking uncommitted work)
#
# Nothing from outside the subtree is copied. The export is then checked for references to the
# parent repository: relative paths that climb above the export root, the parent's apps, and the
# parent project's name. Any hit fails the export.
set -euo pipefail

die() { echo "export: $*" >&2; exit 1; }

mode=ref; rev=HEAD
case ${1:-} in
  --ref) rev=${2:?--ref needs a revision}; shift 2 ;;
  --worktree) mode=worktree; shift ;;
esac
target=${1:?usage: scripts/export.sh [--ref <rev> | --worktree] <target-dir>}

here=$(cd "$(dirname "$0")/.." && pwd)
top=$(git -C "$here" rev-parse --show-toplevel)
prefix=$(git -C "$here" rev-parse --show-prefix); prefix=${prefix%/}
[[ -n $prefix ]] || die "run from a subtree of a larger repository"

mkdir -p "$target"
[[ -z $(ls -A "$target") ]] || die "$target is not empty"
target=$(cd "$target" && pwd)

if [[ $mode == ref ]]; then
  git -C "$top" archive --format=tar "$rev:$prefix" | tar -x -C "$target"
  echo "export: $prefix at $(git -C "$top" rev-parse --short "$rev") -> $target"
else
  # Paths relative to the subtree; deleted-but-tracked files are skipped, and so are local build
  # outputs that .gitignore may not list (target*/, node_modules/, dist/).
  (cd "$here" && git ls-files -z -co --exclude-standard -- . \
    | while IFS= read -r -d '' f; do
        case /$f in */target*/*|*/node_modules/*|*/dist/*) continue ;; esac
        [[ -e $f ]] && printf '%s\0' "$f"
      done \
    | tar --null -T - -cf -) \
    | tar -x -C "$target"
  echo "export: $prefix working tree (tracked + untracked, .gitignore honored) -> $target"
fi

# --- Reference checks ---
fail=0
cd "$target"

# 1. Relative paths that climb above the export root.
while IFS=: read -r file _ match; do
  depth=$(awk -F/ '{print NF-1}' <<<"${file#./}")
  ups=$(grep -o '\.\./' <<<"$match" | wc -l | tr -d ' ')
  if (( ups > depth )); then
    echo "export: $file climbs $ups levels from depth $depth: $match" >&2; fail=1
  fi
done < <(grep -rIno -E '(\.\./){2,}' . || true)

# 2. The parent repository's apps and name (split so this script does not match itself).
if grep -rIn -i -e 'apps/''portfolio' -e 'greg''lum' . ; then
  echo "export: the lines above name the parent repository" >&2; fail=1
fi

(( fail == 0 )) || die "reference check failed; fix the files above in the subtree"
files=$(find . -type f | wc -l | tr -d ' ')
echo "export: reference check clean ($files files)"
cat <<EOF

Next steps in $target:
  Build:   docker build --platform linux/arm64 -f deploy/Dockerfile -t middleware:dev .
  Local:   docker compose -f deploy/compose.local.yaml up --build
           then open http://console.localhost:8080 and http://portfolio.localhost:8080
  Rust:    cargo build --release --locked -p server
EOF
