#!/usr/bin/env bash
# Local end-to-end verification suite for KuroGate against the Compose stack
# (deploy/compose.local.yaml): fixture OIDC issuer, deterministic model provider, no spend.
#
#   scripts/e2e-local.sh [--fresh] [--build] [--stack-dir DIR] [--only a,b,...] [--out FILE]
#
#   --fresh      docker compose down -v, then up -d (seeded) before the checks
#   --build      with --fresh: rebuild the images first
#   --stack-dir  directory holding deploy/compose.local.yaml (default: this repository root).
#                Colima shares only $HOME with containers, so it must live under $HOME.
#   --only       run a subset (iteration only; full verification runs from --fresh)
#   --out        evidence file (default: .local/e2e/e2e-local-<UTC date>.json)
#
# Optional inputs in .local/e2e/: demo-site.tar.gz and policy.json (otherwise synthesized via
# `kurogate pack`). Browser checks need Node (console/.nvmrc), chrome-headless-shell ($CHROME_PATH),
# playwright-core ($PLAYWRIGHT_CORE), and axe-core ($AXE_CORE). Screenshots go to .local/e2e-shots/.
# Exit status: 0 only if every check is PASS.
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

: "${PLAYWRIGHT_CORE:?set PLAYWRIGHT_CORE to a playwright-core package directory (see the header)}"
: "${AXE_CORE:?set AXE_CORE to an axe-core package directory (see the header)}"
: "${CHROME_PATH:?set CHROME_PATH to chrome-headless-shell (see the header)}"
[[ -d $PLAYWRIGHT_CORE ]] || { echo "e2e tool: PLAYWRIGHT_CORE directory not found: $PLAYWRIGHT_CORE" >&2; exit 2; }
[[ -d $AXE_CORE ]] || { echo "e2e tool: AXE_CORE directory not found: $AXE_CORE" >&2; exit 2; }
[[ -x $CHROME_PATH ]] || { echo "e2e tool: CHROME_PATH executable not found: $CHROME_PATH" >&2; exit 2; }
node_version=$(<"$mw/console/.nvmrc")
for dir in \
  "$HOME/.local/share/fnm/node-versions/v$node_version/installation/bin" \
  "$HOME/.nvm/versions/node/v$node_version/bin" \
  "$HOME/.volta/bin" \
  "$HOME/.local/share/mise/installs/node/$node_version/bin"; do
  [[ -d $dir ]] && export PATH=$dir:$PATH
done
unset NODE_USE_SYSTEM_CA
command -v node >/dev/null 2>&1 || { echo "e2e tool: node not found" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "e2e tool: python3 not found" >&2; exit 2; }
echo "e2e tools: node $(node --version), python3 $(python3 -c 'import sys; print("%d.%d" % sys.version_info[:2])')"

work=$mw/.local/e2e
mkdir -p "$work" "$mw/.local/e2e-shots"
if [[ -z $out ]]; then
  out=$work/e2e-local-$(date -u +%F).json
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
