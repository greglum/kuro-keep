#!/usr/bin/env bash
# Local end-to-end verification suite for Kurokeep against the Compose stack
# (deploy/compose.local.yaml): fixture OIDC issuer, deterministic model provider, no spend.
#
#   scripts/e2e-local.sh [--fresh --project NAME] [--build] [--stack-dir DIR]
#                        [--compose-override FILE] [--only a,b,...] [--out FILE]
#
#   --fresh      start a new seeded stack. Refuses any existing resources for --project.
#   --project    explicit Compose project name (required with --fresh)
#   --compose-override  second Compose file, for example to publish alternate fixture ports
#   --build      with --fresh: rebuild the images first
#   --stack-dir  directory holding deploy/compose.local.yaml (default: this repository root).
#                Colima shares only $HOME with containers, so it must live under $HOME.
#   --only       run a subset (iteration only; full verification runs from --fresh). The subset
#                must include each selected check's prerequisites; the run stops before Docker
#                work and names them if not.
#   --out        evidence file (default: .local/e2e/e2e-local-<UTC date>.json)
#
# Optional inputs in .local/e2e/ (inside the project subdirectory if named): demo-site.tar.gz
# and policy.json (otherwise synthesized via `kurokeep pack`). Browser checks need Node
# (console/.nvmrc), chrome-headless-shell ($CHROME_PATH), playwright-core ($PLAYWRIGHT_CORE),
# and axe-core ($AXE_CORE). Screenshots go to .local/e2e-shots/ (same project subdirectory).
# Exit status: 0 only if every check is PASS.
set -euo pipefail

mw=$(cd "$(dirname "$0")/.." && pwd)
stack=$mw fresh=0 build=0 only="" out="" project="" override=""
while (($#)); do
  case $1 in
    --fresh) fresh=1 ;;
    --build) build=1 ;;
    --project) project=${2:?}; shift ;;
    --compose-override) override=$(cd "$(dirname "${2:?}")" && pwd)/$(basename "$2"); shift ;;
    --stack-dir) stack=$(cd "${2:?}" && pwd); shift ;;
    --only) only=${2:?}; shift ;;
    --out) out=${2:?}; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

# Validate --only against check prerequisites before any tool or Docker work.
if [[ -n $only ]]; then
  python3 "$mw/scripts/e2e/run.py" --check-selection --only "$only" || exit 2
fi
if ((fresh)) && [[ -z $project ]]; then
  echo "e2e: --fresh requires --project with a new Compose project name" >&2
  exit 2
fi
if [[ -n $project && ! $project =~ ^[a-z0-9][a-z0-9_-]*$ ]]; then
  echo "e2e: invalid Compose project name: $project" >&2
  exit 2
fi
if [[ -n $override && ! -f $override ]]; then
  echo "e2e: Compose override file not found: $override" >&2
  exit 2
fi

: "${PLAYWRIGHT_CORE:?set PLAYWRIGHT_CORE to a playwright-core package directory (see the header)}"
: "${AXE_CORE:?set AXE_CORE to an axe-core package directory (see the header)}"
: "${CHROME_PATH:?set CHROME_PATH to chrome-headless-shell (see the header)}"
[[ -d $PLAYWRIGHT_CORE ]] || { echo "e2e tool: PLAYWRIGHT_CORE directory not found: $PLAYWRIGHT_CORE" >&2; exit 2; }
[[ -d $AXE_CORE ]] || { echo "e2e tool: AXE_CORE directory not found: $AXE_CORE" >&2; exit 2; }
[[ -x $CHROME_PATH ]] || { echo "e2e tool: CHROME_PATH executable not found: $CHROME_PATH" >&2; exit 2; }
node_version=$(tr -d '[:space:]' < "$mw/console/.nvmrc")
for dir in \
  "$HOME/.local/share/fnm/node-versions/v$node_version/installation/bin" \
  "$HOME/.nvm/versions/node/v$node_version/bin" \
  "$HOME/.volta/bin" \
  "$HOME/.local/share/mise/installs/node/$node_version/bin"; do
  [[ -d $dir ]] && export PATH=$dir:$PATH
done
unset NODE_USE_SYSTEM_CA
command -v node >/dev/null 2>&1 || { echo "e2e tool: node v$node_version (console/.nvmrc) not found" >&2; exit 2; }
node_found=$(node --version)
if [[ $node_found != "v$node_version" ]]; then
  echo "e2e tool: node $node_found found, but console/.nvmrc needs v$node_version" >&2
  exit 2
fi
command -v npm >/dev/null 2>&1 || { echo "e2e tool: npm not found" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "e2e tool: python3 not found" >&2; exit 2; }
# The Workbench release check builds the console, so install its locked dependencies first
# (same freshness check as the Makefile).
if [[ ! -f "$mw/console/node_modules/.package-lock.json" || "$mw/console/package-lock.json" -nt "$mw/console/node_modules/.package-lock.json" ]]; then
  npm --prefix "$mw/console" ci --ignore-scripts --no-audit --no-fund
fi
echo "e2e tools: node $(node --version), python3 $(python3 -c 'import sys; print("%d.%d" % sys.version_info[:2])')"

work=$mw/.local/e2e${project:+/$project}
shots=$mw/.local/e2e-shots${project:+/$project}
mkdir -p "$work" "$shots"
if [[ -z $out ]]; then
  out=$work/e2e-local-$(date -u +%F).json
fi

compose=(docker compose -f "$stack/deploy/compose.local.yaml")
[[ -n $override ]] && compose+=(-f "$override")
[[ -n $project ]] && compose+=(-p "$project")
if ((fresh)); then
  label="label=com.docker.compose.project=$project"
  containers=$(docker container ls -aq --filter "$label")
  volumes=$(docker volume ls -q --filter "$label")
  networks=$(docker network ls -q --filter "$label")
  if [[ -n $containers || -n $volumes || -n $networks ]]; then
    echo "e2e: Compose project $project already has resources. Choose a new name." >&2
    exit 2
  fi
  if ((build)); then
    "${compose[@]}" build
  fi
  "${compose[@]}" up -d
fi

export E2E_PROJECT=$project E2E_COMPOSE_OVERRIDE=$override
export E2E_FRESH=$fresh
export E2E_STACK_DIR=$stack E2E_WORK=$work E2E_SHOTS=$shots
args=(--out "$out")
[[ -n $only ]] && args+=(--only "$only")
exec python3 "$mw/scripts/e2e/run.py" "${args[@]}"
