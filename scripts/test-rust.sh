#!/usr/bin/env bash
# Run the Rust workspace tests against a throwaway Docker pgvector container.
# Each test binary receives its own isolated database (mw_<pkg>_<binary>) via CARGO_TARGET_*_RUNNER.
# Usage: scripts/test-rust.sh [--coverage] [cargo test args...]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)

# Keep CARGO_HOME so rustup/cargo resolve toolchains while isolating build/test overrides.
for var in $(compgen -e | grep -v '^CARGO_HOME$' | grep -E '^(CARGO_|MW_|RUSTUP_TOOLCHAIN$|RUSTFLAGS$|RUSTDOCFLAGS$|RUSTC$|RUSTC_WRAPPER$|RUSTC_WORKSPACE_WRAPPER$)'); do
  unset "$var"
done

# The runner owns test database selection. Clear the alternate URL used by server tests.
unset KUROKEEP_TEST_DATABASE_URL

IMAGE=$(sed -n 's/^ *image: *\(pgvector\/pgvector:[^ ]*@sha256:[0-9a-f]\{64\}\) *$/\1/p' "$ROOT/deploy/compose.yaml" | head -n 1)
[[ -n $IMAGE ]] || { echo "test-rust: missing digest-pinned pgvector image in deploy/compose.yaml" >&2; exit 1; }

docker info >/dev/null 2>&1 || {
  echo "test-rust: Docker is required for PostgreSQL with pgvector (on macOS: start Colima)" >&2
  exit 1
}

docker image inspect "$IMAGE" >/dev/null 2>&1 || docker pull -q "$IMAGE" >/dev/null || {
  echo "test-rust: failed to pull $IMAGE" >&2
  exit 1
}

cid=""
tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/kurokeep-test-rust.XXXXXX")
cleanup() {
  rm -rf "$tmpdir"
  [[ -z $cid ]] || docker rm -f -v "$cid" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 143' TERM INT HUP

name="kurokeep-test-pg-$$"
POSTGRES_PASSWORD=$(openssl rand -hex 16)
export POSTGRES_PASSWORD

cid=$(docker run -d --rm --name "$name" -e POSTGRES_PASSWORD -p 127.0.0.1::5432 "$IMAGE" -c max_connections=300)
port=$(docker port "$cid" 5432/tcp | sed -n 's/^127\.0\.0\.1:\([0-9][0-9]*\)$/\1/p' | head -n 1)
[[ -n $port ]] || { echo "test-rust: PostgreSQL container published no port" >&2; exit 1; }

for i in $(seq 90); do
  if docker exec "$cid" pg_isready -q -h 127.0.0.1 -U postgres; then
    break
  fi
  ((i < 90)) || { echo "test-rust: PostgreSQL did not become ready in 90s" >&2; exit 1; }
  sleep 1
done
echo "test-rust: PostgreSQL ready on 127.0.0.1:$port"

triple=$(cd "$ROOT" && rustc -vV | sed -n 's/^host: //p')
[[ -n $triple ]] || { echo "test-rust: rustc reported no host target" >&2; exit 1; }

runner="$tmpdir/db-runner.sh"
# shellcheck disable=SC2016 # variables expand inside the generated per-binary runner script
cat > "$runner" <<'EOF'
#!/usr/bin/env bash
db="$(basename "$1")"
pkg="${CARGO_PKG_NAME:+${CARGO_PKG_NAME}_}"
db="${pkg}${db%-*}"
export MW_TEST_DATABASE_URL="${MW_TEST_DATABASE_BASE}mw_${db//[^A-Za-z0-9_]/_}"
exec "$@"
EOF
chmod 700 "$runner"

triple_env=$(printf '%s' "$triple" | tr '[:lower:]-' '[:upper:]_')
export MW_TEST_DATABASE_BASE="postgres://postgres:$POSTGRES_PASSWORD@127.0.0.1:$port/"
export MW_TEST_DATABASE_URL="postgres://postgres:none@127.0.0.1:1/runner_missing"
unset POSTGRES_PASSWORD

command=(cargo test)
if [[ ${1:-} == --coverage ]]; then
  shift
  command=(cargo llvm-cov --no-report)
  export CARGO_PROFILE_TEST_DEBUG=line-tables-only CARGO_INCREMENTAL=0
fi
if (($# > 0)); then
  args=("$@")
else
  args=(--workspace --locked)
fi

cd "$ROOT"
status=0
env "CARGO_TARGET_${triple_env}_RUNNER=$runner" "${command[@]}" "${args[@]}" || status=$?
exit "$status"
