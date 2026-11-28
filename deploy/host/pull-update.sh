#!/usr/bin/env bash
# Pull-to-deploy watcher for GHCR, Quay, or ECR-backed KuroGate Compose hosts.
# Resolves a moving image tag to an immutable sha256 digest, optionally verifies
# a Cosign signature, skips no-ops, refuses rejected or failed-schema state, and
# delegates atomic swap + rollback + schema backup to deploy/host/apply-release.sh.
#
#   pull-update.sh [<registry/repo:tag>] [<verify-host>]
#
# Inputs (env overrides site.env keys):
#   KUROGATE_IMAGE_REF             tag or digest ref (site.env: IMAGE_REF)
#   MW_VERIFY_HOST                 TLS verify host (site.env: VERIFY_HOST or CONSOLE_HOST)
#   KUROGATE_VERIFY_COSIGN         "1" to require Cosign verification before promote
#   KUROGATE_COSIGN_KEY            optional static public key for `cosign verify --key`
#   KUROGATE_COSIGN_IDENTITY_REGEXP / COSIGN_IDENTITY_REGEXP
#   KUROGATE_COSIGN_OIDC_ISSUER / COSIGN_OIDC_ISSUER
#   KUROGATE_DRY_RUN               "1" to resolve & verify without invoking apply-release
#   MW_ROOT                        host state root (default /srv/middleware)
#   MW_PLATFORM                    target os/arch (default host arch)
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=${MW_ROOT:-/srv/middleware}
STATE=$ROOT/state
APPLY=${MW_APPLY_RELEASE:-$HERE/apply-release.sh}

die() { echo "pull-update: $*" >&2; exit 1; }
log() { echo "pull-update: $*"; }

[[ ! -f $ROOT/.env.failed ]] || die "$ROOT/.env.failed exists after a failed schema promotion; restore before polling"

setting() {
  [[ -r $ROOT/site.env ]] || return 0
  sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1
}

image_ref=${1:-${KUROGATE_IMAGE_REF:-$(setting IMAGE_REF)}}
verify_host=${2:-${MW_VERIFY_HOST:-$(setting VERIFY_HOST)}}
[[ -n $verify_host ]] || verify_host=$(setting CONSOLE_HOST)

[[ -n $image_ref ]] || die "set KUROGATE_IMAGE_REF (or IMAGE_REF in site.env)"
[[ $verify_host =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] \
  || die "verify host must be a DNS name, got: ${verify_host:-<empty>}"

TAG_OR_DIGEST_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+(:[A-Za-z0-9_.-]+|@sha256:[0-9a-f]{64})$'
DIGEST_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+@sha256:[0-9a-f]{64}$'
[[ $image_ref =~ $TAG_OR_DIGEST_RE ]] || die "invalid image reference: $image_ref"

host_arch() {
  case $(uname -m) in
    arm64|aarch64) echo linux/arm64 ;;
    x86_64|amd64) echo linux/amd64 ;;
    *) die "unsupported host architecture: $(uname -m); set MW_PLATFORM" ;;
  esac
}
platform=${MW_PLATFORM:-$(host_arch)}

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

if [[ ${KUROGATE_VERIFY_COSIGN:-0} == 1 ]]; then
  command -v cosign >/dev/null 2>&1 || die "KUROGATE_VERIFY_COSIGN=1 requires cosign in PATH"
  if [[ -n ${KUROGATE_COSIGN_KEY:-} ]]; then
    cosign verify --key "$KUROGATE_COSIGN_KEY" "$target_image" >/dev/null \
      || die "cosign key verification failed for $target_image"
  else
    id_re=${KUROGATE_COSIGN_IDENTITY_REGEXP:-$(setting COSIGN_IDENTITY_REGEXP)}
    issuer=${KUROGATE_COSIGN_OIDC_ISSUER:-$(setting COSIGN_OIDC_ISSUER)}
    [[ -n $id_re && -n $issuer ]] || die "KUROGATE_VERIFY_COSIGN=1 requires KUROGATE_COSIGN_KEY or identity+issuer"
    cosign verify \
      --certificate-identity-regexp "$id_re" \
      --certificate-oidc-issuer "$issuer" \
      "$target_image" >/dev/null || die "cosign OIDC verification failed for $target_image"
  fi
fi

if [[ ${KUROGATE_DRY_RUN:-0} == 1 ]]; then
  log "dry-run: would promote $target_image (verify_host=$verify_host)"
  exit 0
fi

log "promoting $target_image (previous=${current:-none})"
exec env MW_PLATFORM="$platform" bash "$APPLY" promote "$target_image" "$verify_host"
