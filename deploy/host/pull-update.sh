#!/usr/bin/env bash
# Pull-to-deploy watcher for GHCR, Quay, or ECR-backed Kurokeep Compose hosts.
# Resolves a moving image tag to an immutable sha256 digest, optionally verifies
# a Cosign signature, skips no-ops, refuses rejected or failed-schema state, and
# delegates atomic swap + rollback + schema backup to deploy/host/apply-release.sh.
#
#   pull-update.sh [<registry/repo:tag>] [<verify-host>]
#
# Inputs (env overrides site.env keys; legacy MW_* env vars remain accepted):
#   KUROKEEP_IMAGE_REF             tag or digest ref (site.env: IMAGE_REF)
#   KUROKEEP_VERIFY_HOST           TLS verify host (site.env: VERIFY_HOST or CONSOLE_HOST)
#   KUROKEEP_VERIFY_COSIGN         "1" to require Cosign verification before promote (site.env: KUROKEEP_VERIFY_COSIGN or VERIFY_COSIGN)
#   KUROKEEP_COSIGN_KEY            optional static public key for `cosign verify --key` (site.env: KUROKEEP_COSIGN_KEY or COSIGN_KEY)
#   KUROKEEP_COSIGN_IDENTITY_REGEXP / COSIGN_IDENTITY_REGEXP (site.env fallback supported)
#   KUROKEEP_COSIGN_OIDC_ISSUER / COSIGN_OIDC_ISSUER (site.env fallback supported)
#   Unset identity or issuer falls back to the release workflow certificate:
#   greglum/kurokeep and greglum/kuro-keep, issuer token.actions.githubusercontent.com.
#   KUROKEEP_DRY_RUN               "1" to resolve & verify without invoking apply-release (site.env: KUROKEEP_DRY_RUN or DRY_RUN)
#   KUROKEEP_ROOT                  host state root (default /srv/middleware)
#   KUROKEEP_PLATFORM              target os/arch (default host arch)
#   KUROKEEP_APPLY_RELEASE         override path to apply-release.sh
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=${KUROKEEP_ROOT:-${MW_ROOT:-/srv/middleware}}
STATE=$ROOT/state
APPLY=${KUROKEEP_APPLY_RELEASE:-${MW_APPLY_RELEASE:-$HERE/apply-release.sh}}

die() { echo "pull-update: $*" >&2; exit 1; }
log() { echo "pull-update: $*"; }

# Keyless signatures from .github/workflows/release.yml embed the repository
# name. Certificates issued before the rename use greglum/kurokeep; later ones
# use greglum/kuro-keep. The rest of the subject stays pinned to this owner,
# this workflow file, and a version tag.
DEFAULT_COSIGN_IDENTITY_REGEXP='^https://github\.com/greglum/kuro-?keep/\.github/workflows/release\.yml@refs/tags/v'
DEFAULT_COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'

while IFS= read -r name; do
  [[ -z $name ]] || die "retired environment variable $name is no longer supported; rename to KUROKEEP_*"
done < <(compgen -e KUROGATE_ || true)

[[ ! -f $ROOT/.env.failed ]] || die "$ROOT/.env.failed exists after a failed schema promotion; restore before polling"

if [[ -r $ROOT/site.env ]]; then
  retired_setting=$(sed -nE 's/^[[:space:]]*(export[[:space:]]+)?(KUROGATE_[A-Za-z0-9_]*)[[:space:]]*=.*/\2/p' "$ROOT/site.env" | head -n1 || true)
  [[ -z $retired_setting ]] || die "retired site.env setting $retired_setting is no longer supported; rename to KUROKEEP_*"
fi

setting() {
  local val
  [[ -r $ROOT/site.env ]] || return 0
  val=$(sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1)
  val=${val%$'\r'}
  case $val in
    \'*\') val=${val#\'}; val=${val%\'} ;;
    \"*\") val=${val#\"}; val=${val%\"} ;;
  esac
  printf '%s' "$val"
}

image_ref=${1:-${KUROKEEP_IMAGE_REF:-$(setting IMAGE_REF)}}
verify_host=${2:-${KUROKEEP_VERIFY_HOST:-${MW_VERIFY_HOST:-$(setting VERIFY_HOST)}}}
[[ -n $verify_host ]] || verify_host=$(setting CONSOLE_HOST)

[[ -n $image_ref ]] || die "set KUROKEEP_IMAGE_REF (or IMAGE_REF in site.env)"
[[ $verify_host =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] \
  || die "verify host must be a DNS name, got: ${verify_host:-<empty>}"

TAG_OR_DIGEST_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+(:[A-Za-z0-9_.-]+|@sha256:[0-9a-f]{64})$'
DIGEST_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+@sha256:[0-9a-f]{64}$'
[[ $image_ref =~ $TAG_OR_DIGEST_RE ]] || die "invalid image reference: $image_ref"

registry=${image_ref%%/*}
if [[ $registry == *.dkr.ecr.*.amazonaws.com ]]; then
  export DOCKER_CONFIG=${DOCKER_CONFIG:-/etc/middleware/docker}
  install -d -m 0700 "$DOCKER_CONFIG"
  (umask 077; printf '{"credHelpers":{"%s":"ecr-login"}}\n' "$registry" > "$DOCKER_CONFIG/config.json")
fi

host_arch() {
  case $(uname -m) in
    arm64|aarch64) echo linux/arm64 ;;
    x86_64|amd64) echo linux/amd64 ;;
    *) die "unsupported host architecture: $(uname -m); set KUROKEEP_PLATFORM" ;;
  esac
}
platform=${KUROKEEP_PLATFORM:-${MW_PLATFORM:-$(host_arch)}}

resolve_digest() {
  local ref=$1 repo digest line
  if [[ $ref =~ $DIGEST_RE ]]; then
    printf '%s' "$ref"
    return 0
  fi

  repo=${ref%:*}
  # Prefer registry index inspection before downloading layers when buildx is present.
  if digest=$(docker buildx imagetools inspect "$ref" 2>/dev/null \
      | sed -n 's/^[[:space:]]*Digest:[[:space:]]*\(sha256:[0-9a-f]\{64\}\).*/\1/p' | head -n1) \
      && [[ -n $digest ]]; then
    printf '%s@%s' "$repo" "$digest"
    return 0
  fi

  docker pull --quiet --platform "$platform" "$ref" >/dev/null || die "failed to pull $ref"
  while IFS= read -r line; do
    if [[ $line == "${repo}@sha256:"* ]]; then
      printf '%s' "$line"
      return 0
    fi
  done < <(docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' "$ref" 2>/dev/null)
  return 1
}

target_image=$(resolve_digest "$image_ref") || die "could not resolve sha256 digest for $image_ref"
[[ $target_image =~ $DIGEST_RE ]] || die "resolved invalid digest reference: $target_image"

current=$(cat "$STATE/current" 2>/dev/null || true)
if [[ -n $current && $current == "$target_image" ]]; then
  log "up to date ($target_image)"
  exit 0
fi

if [[ -f $STATE/rejected ]] && grep -qxF "$target_image" "$STATE/rejected"; then
  die "$target_image is listed in $STATE/rejected; promote manually if intentional"
fi

verify_cosign=${KUROKEEP_VERIFY_COSIGN:-$(setting KUROKEEP_VERIFY_COSIGN)}
[[ -n $verify_cosign ]] || verify_cosign=$(setting VERIFY_COSIGN)
verify_cosign=${verify_cosign:-0}
[[ $verify_cosign == 0 || $verify_cosign == 1 ]] || die "KUROKEEP_VERIFY_COSIGN must be 0 or 1, got: $verify_cosign"

cosign_key=${KUROKEEP_COSIGN_KEY:-$(setting KUROKEEP_COSIGN_KEY)}
[[ -n $cosign_key ]] || cosign_key=$(setting COSIGN_KEY)

dry_run=${KUROKEEP_DRY_RUN:-$(setting KUROKEEP_DRY_RUN)}
[[ -n $dry_run ]] || dry_run=$(setting DRY_RUN)
dry_run=${dry_run:-0}
[[ $dry_run == 0 || $dry_run == 1 ]] || die "KUROKEEP_DRY_RUN must be 0 or 1, got: $dry_run"

if [[ $verify_cosign == 1 ]]; then
  command -v cosign >/dev/null 2>&1 || die "KUROKEEP_VERIFY_COSIGN=1 requires cosign in PATH"
  if [[ -n $cosign_key ]]; then
    cosign verify --key "$cosign_key" "$target_image" >/dev/null \
      || die "cosign key verification failed for $target_image"
  else
    id_re=${KUROKEEP_COSIGN_IDENTITY_REGEXP:-${COSIGN_IDENTITY_REGEXP:-$(setting KUROKEEP_COSIGN_IDENTITY_REGEXP)}}
    [[ -n $id_re ]] || id_re=$(setting COSIGN_IDENTITY_REGEXP)
    [[ -n $id_re ]] || id_re=$DEFAULT_COSIGN_IDENTITY_REGEXP
    issuer=${KUROKEEP_COSIGN_OIDC_ISSUER:-${COSIGN_OIDC_ISSUER:-$(setting KUROKEEP_COSIGN_OIDC_ISSUER)}}
    [[ -n $issuer ]] || issuer=$(setting COSIGN_OIDC_ISSUER)
    [[ -n $issuer ]] || issuer=$DEFAULT_COSIGN_OIDC_ISSUER
    [[ -n $id_re && -n $issuer ]] || die "KUROKEEP_VERIFY_COSIGN=1 requires KUROKEEP_COSIGN_KEY or identity+issuer"
    cosign verify \
      --certificate-identity-regexp "$id_re" \
      --certificate-oidc-issuer "$issuer" \
      "$target_image" >/dev/null || die "cosign OIDC verification failed for $target_image"
  fi
fi

if [[ $dry_run == 1 ]]; then
  log "dry-run: would promote $target_image (verify_host=$verify_host)"
  exit 0
fi

log "promoting $target_image (previous=${current:-none})"
exec env KUROKEEP_AUTO_UPDATE=1 KUROKEEP_PLATFORM="$platform" MW_PLATFORM="$platform" bash "$APPLY" promote "$target_image" "$verify_host"
