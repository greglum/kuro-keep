#!/usr/bin/env bash
# Build, smoke-check and publish the middleware image. Two separate steps:
#
#   deploy/publish.sh build          # no AWS credentials in the environment
#   deploy/publish.sh push           # assumes the publisher role, pushes, records the digest
#
# Run from the repository root. Tags are unique and immutable:
#   src-<gitsha>                     source revision
#   rel-<version>-<gitsha>           workspace version + source revision
# Never `latest`. Deploy by the digest this script records, not by tag.
#
# Environment for `push`:
#   MW_REGISTRY        e.g. 123456789012.dkr.ecr.us-west-2.amazonaws.com
#   MW_REPOSITORY      repository name, e.g. kurokeep
#   MW_PUBLISHER_ROLE  ARN of the scoped publisher role (ECR push to one repository)
#   AWS_PROFILE        a profile allowed to assume that role (only used to call sts:AssumeRole)
#   MW_RELEASES_LOCK   digest lock file (default deploy/releases.lock)
# Optional: MW_SOURCE_SHA when building outside a Git checkout (e.g. from a source tarball).
set -euo pipefail

cd "$(dirname "$0")/.."
step=${1:-}
lock=${MW_RELEASES_LOCK:-deploy/releases.lock}
default_platform() {
  case $(uname -m) in
    arm64|aarch64) echo linux/arm64 ;;
    x86_64|amd64) echo linux/amd64 ;;
    *) echo "publish: unsupported host architecture: $(uname -m); set MW_PLATFORM" >&2; exit 1 ;;
  esac
}
platform=${MW_PLATFORM:-$(default_platform)}

die() { echo "publish: $*" >&2; exit 1; }

source_sha() {
  if [[ -n ${MW_SOURCE_SHA:-} ]]; then echo "$MW_SOURCE_SHA"; return; fi
  git rev-parse --is-inside-work-tree >/dev/null 2>&1 || die "not a Git checkout; set MW_SOURCE_SHA"
  # Local build outputs (target*/, node_modules/, dist/) do not count as source changes.
  [[ -z $(git status --porcelain -- . ':!target*' ':!**/node_modules' ':!**/dist') ]] || die "uncommitted changes under $(pwd); commit first so the tag names the source"
  git rev-parse --short=12 HEAD
}
version() { sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1; }

sha=$(source_sha)
ver=$(version)
[[ $sha =~ ^[0-9a-f]{7,40}$ ]] || die "bad source sha: $sha"
[[ $ver =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]] || die "bad workspace version: $ver"
local_ref="kurokeep:src-$sha"
# Identifies the migration set; the host takes a recovery set before any promotion that changes it.
schema=$(find migrations -type f -name '*.sql' | LC_ALL=C sort | xargs shasum -a 256 | shasum -a 256 | cut -c1-16)

case $step in
build)
  # Build with a scrubbed environment: no AWS or registry credentials can reach the build.
  env -i PATH="$PATH" HOME="$HOME" ${DOCKER_HOST:+DOCKER_HOST="$DOCKER_HOST"} \
    docker build --pull --platform "$platform" -f deploy/Dockerfile \
      --build-arg "OCI_REVISION=$sha" \
      --build-arg "OCI_VERSION=$ver" \
      --build-arg "OCI_SCHEMA=$schema" \
      --label "io.kurokeep.schema=$schema" \
      --label "io.kurogate.schema=$schema" \
      --label "io.middleware.schema=$schema" \
      -t "$local_ref" .

  # Smoke check, no network or credentials: platform, the example config, no PostgreSQL
  # client (the host runs it in the postgres container), console files and the non-root user.
  arch=$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$local_ref")
  [[ $arch == "$platform" ]] || die "built $arch, expected $platform"
  docker run --rm --network none --read-only --entrypoint sh "$local_ref" -c \
    'kurokeep check-config --config /app/share/middleware.example.toml &&
     ! command -v pg_dump >/dev/null &&
     test -f /app/console/index.html && test "$(id -u)" = 10001' \
    || die "smoke check failed"
  echo "publish: built and smoke-checked $local_ref ($arch)"
  ;;

push)
  : "${MW_REGISTRY:?set MW_REGISTRY}" "${MW_REPOSITORY:?set MW_REPOSITORY}" "${MW_PUBLISHER_ROLE:?set MW_PUBLISHER_ROLE}"
  docker image inspect "$local_ref" >/dev/null 2>&1 || die "no local $local_ref; run 'publish.sh build' first"
  region=$(sed -n 's/^[0-9]*\.dkr\.ecr\.\([a-z0-9-]*\)\.amazonaws\.com$/\1/p' <<<"$MW_REGISTRY")
  [[ -n $region ]] || die "MW_REGISTRY must be an ECR registry host"

  # Short-lived publisher credentials; the caller's own credentials are used only for AssumeRole.
  read -r ak sk st < <(aws sts assume-role --role-arn "$MW_PUBLISHER_ROLE" \
    --role-session-name "publish-$sha" --duration-seconds 900 \
    --query 'Credentials.[AccessKeyId,SecretAccessKey,SessionToken]' --output text)
  # export is a builtin, so the temporary keys never appear in any process argv (ps).
  pub() { ( unset AWS_PROFILE; export AWS_ACCESS_KEY_ID="$ak" AWS_SECRET_ACCESS_KEY="$sk" AWS_SESSION_TOKEN="$st" AWS_REGION="$region"; exec "$@" ); }

  # A throwaway Docker config holds the 12-hour registry token; it is deleted on exit.
  # A throwaway config holds the short-lived registry login. Keep the active daemon endpoint,
  # which lives in the user's Docker context and would otherwise be lost.
  DOCKER_HOST=${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}')}
  export DOCKER_HOST
  DOCKER_CONFIG=$(mktemp -d); export DOCKER_CONFIG
  trap 'rm -rf "$DOCKER_CONFIG"' EXIT
  pub aws ecr get-login-password | docker login --username AWS --password-stdin "$MW_REGISTRY" >/dev/null

  # The repository's tags are immutable, so pushing an existing tag fails here.
  repo="$MW_REGISTRY/$MW_REPOSITORY"
  for tag in "src-$sha" "rel-$ver-$sha"; do
    docker tag "$local_ref" "$repo:$tag"
    docker push --quiet "$repo:$tag" >/dev/null || die "push of $tag failed (an existing tag cannot be replaced)"
  done

  digest=$(pub aws ecr describe-images --repository-name "$MW_REPOSITORY" \
    --image-ids "imageTag=src-$sha" --query 'imageDetails[0].imageDigest' --output text)
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || die "could not read the pushed digest"

  # Append-only digest lock: one JSON object per line.
  printf '{"published_at":"%s","image":"%s@%s","digest":"%s","platform":"%s","source":"%s","version":"%s","schema":"%s","tags":["src-%s","rel-%s-%s"]}\n' \
    "$(date -u +%FT%TZ)" "$repo" "$digest" "$digest" "$platform" "$sha" "$ver" "$schema" "$sha" "$ver" "$sha" >> "$lock"
  echo "publish: $repo@$digest recorded in $lock"
  ;;

*)
  die "usage: deploy/publish.sh build | push"
  ;;
esac
