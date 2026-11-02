#!/usr/bin/env bash
# Local end-to-end acceptance proof for the middleware against the Compose stack
# (deploy/compose.local.yaml): fixture OIDC issuer, deterministic model provider, no spend.
#
#   scripts/e2e-local.sh [--fresh] [--build] [--stack-dir DIR] [--only a,b,...] [--out FILE]
#
#   --fresh      docker compose down -v, then up -d (seeded) before the checks
#   --build      with --fresh: rebuild the images first
#   --stack-dir  directory holding deploy/compose.local.yaml (default: this middleware directory).
#                Colima shares only $HOME with containers, so it must live under $HOME; an
#                export made with scripts/export.sh --worktree .local/e2e-export works.
#   --only       run a subset (iteration only; the proof is one full run from --fresh)
#   --out        evidence file (default: <repo>/docs/specs/middleware-evidence/e2e-local-<UTC date>.json
#                inside the parent repository, else .local/e2e/e2e-local-<date>.json)
#
# Inputs in .local/e2e/: portfolio.tar.gz (a `middleware pack` release 5.0.0-test1) and policy.json
# (its app record: display_name, asset_visibility, header_policy). Browser checks need Node (the
# exact version in console/.nvmrc, installed with fnm), chrome-headless-shell ($CHROME_PATH),
# playwright-core ($PLAYWRIGHT_CORE, a package directory) and axe-core ($AXE_CORE). Screenshots go
# to .local/e2e-shots/. Exit status: 0 only if every check is PASS.
set -euo pipefail

mw=$(cd "$(dirname "$0")/.." && pwd)
stack=$mw fresh=0 build=0 only="" out=""
while (($#)); do
  case $1 in
    --fresh) fresh=1 ;;
    --build) build=1 ;;
    --stack-dir) stack=$(cd "${2:?}" && pwd); shift ;;
    --only) only=${2:?}; shift ;;
    --out) out=${2:?}; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

# Fail fast on tool drift, before any stack work. Expected versions are the ones this proof was
# last run with; update them together with a passing run.
: "${PLAYWRIGHT_CORE:?set PLAYWRIGHT_CORE to a playwright-core package directory (see the header)}"
: "${AXE_CORE:?set AXE_CORE to an axe-core package directory (see the header)}"
: "${CHROME_PATH:?set CHROME_PATH to chrome-headless-shell (see the header)}"
pkg_version() { sed -n 's/^  "version": "\(.*\)",$/\1/p' "$1/package.json" 2>/dev/null | head -1; }
drift=0
check_tool() { # name expected found
  echo "e2e tool: $1 $3 (expected $2)"
  [[ $3 == "$2" ]] || { echo "e2e tool: $1 version mismatch" >&2; drift=1; }
}
check_tool playwright-core 1.64.1 "$(pkg_version "$PLAYWRIGHT_CORE")"
check_tool axe-core 4.14.0 "$(pkg_version "$AXE_CORE")"
check_tool chrome-headless-shell 156.0.8078.4 "$("$CHROME_PATH" --version 2>/dev/null | awk '{print $NF}')"
node_version=$(<"$mw/console/.nvmrc")
export PATH=$HOME/.local/share/fnm/node-versions/v$node_version/installation/bin:$PATH
unset NODE_USE_SYSTEM_CA
check_tool node "$node_version" "$(node --version 2>/dev/null | sed 's/^v//')"
check_tool python3 3.14 "$(python3 -c 'import sys; print("%d.%d" % sys.version_info[:2])' 2>/dev/null)"
((drift == 0)) || exit 2

work=$mw/.local/e2e
mkdir -p "$work" "$mw/.local/e2e-shots"
for f in portfolio.tar.gz policy.json; do
  [[ -s $work/$f ]] || { echo "missing $work/$f (see the header)" >&2; exit 2; }
done
if [[ -z $out ]]; then
  if top=$(git -C "$mw" rev-parse --show-toplevel 2>/dev/null) && [[ -d $top/docs/specs/middleware-evidence ]]; then
    out=$top/docs/specs/middleware-evidence/e2e-local-$(date -u +%F).json
  else
    out=$work/e2e-local-$(date -u +%F).json
  fi
fi

compose=(docker compose -f "$stack/deploy/compose.local.yaml")
if ((fresh)); then
  "${compose[@]}" --profile e2e down -v --remove-orphans
  ((build)) && "${compose[@]}" build
  "${compose[@]}" up -d
fi

# Wait for the server, then for the one-shot seed to finish successfully.
for _ in $(seq 1 90); do
  curl -fsS -o /dev/null http://console.localhost:8080/readyz 2>/dev/null && break
  sleep 1
done
for _ in $(seq 1 120); do
  state=$("${compose[@]}" ps -a seed --format '{{.State}} {{.ExitCode}}' 2>/dev/null || true)
  [[ $state == "exited 0" ]] && break
  [[ $state == exited* ]] && { echo "seed failed: $state" >&2; "${compose[@]}" logs seed | tail -20 >&2; exit 1; }
  sleep 1
done

export E2E_STACK_DIR=$stack E2E_WORK=$work E2E_SHOTS=$mw/.local/e2e-shots
args=(--out "$out")
[[ -n $only ]] && args+=(--only "$only")
exec python3 "$mw/scripts/e2e/run.py" "${args[@]}"
