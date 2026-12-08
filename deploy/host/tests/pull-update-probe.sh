#!/usr/bin/env bash
# Offline probe for deploy/host/pull-update.sh using stub docker, cosign, and apply-release.sh.
# Usage: bash deploy/host/tests/pull-update-probe.sh
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT=$HERE/../pull-update.sh
WORK=$(mktemp -d "${TMPDIR:-/tmp}/pull-update-probe.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

OLD_DIGEST=sha256:$(printf 'a%.0s' {1..64})
NEW_DIGEST=sha256:$(printf 'b%.0s' {1..64})
REPO="ghcr.io/greglum/kurokeep"
ECR_REPO="123456789012.dkr.ecr.us-east-1.amazonaws.com/kurokeep"
ECR_CONFIG_JSON='{"credHelpers":{"123456789012.dkr.ecr.us-east-1.amazonaws.com":"ecr-login"}}'
VERIFY_HOST="console.example.test"
failures=0

STUBS=$WORK/stubs
mkdir -p "$STUBS"

cat > "$STUBS/log-docker-config" <<'EOF'
if [[ -n ${DOCKER_CONFIG:-} && -f $DOCKER_CONFIG/config.json ]]; then
  printf 'docker-config:%s\ndocker-config-json:%s\n' "$DOCKER_CONFIG" "$(cat "$DOCKER_CONFIG/config.json")" >> "$PROBE_CALLS"
fi
EOF

cat > "$STUBS/docker" <<'EOF'
#!/usr/bin/env bash
echo "docker $*" >> "$PROBE_CALLS"
source "${0%/*}/log-docker-config"
if [[ $1 == buildx && $2 == imagetools && $3 == inspect ]]; then
  if [[ -n ${PROBE_NO_BUILDX:-} ]]; then
    exit 1
  fi
  echo "Name:      $4"
  echo "MediaType: application/vnd.oci.image.index.v1+json"
  echo "Digest:    ${PROBE_RESOLVED_DIGEST}"
  exit 0
fi
if [[ $1 == pull ]]; then
  exit 0
fi
if [[ $1 == image && $2 == inspect ]]; then
  echo "${PROBE_REPO}@${PROBE_RESOLVED_DIGEST}"
  exit 0
fi
echo "docker stub: unexpected call: $*" >&2
exit 99
EOF

cat > "$STUBS/cosign" <<'EOF'
#!/usr/bin/env bash
echo "cosign $*" >> "$PROBE_CALLS"
source "${0%/*}/log-docker-config"
printf 'cosign-arg:%s\n' "$@" >> "$PROBE_CALLS"
[[ -z ${PROBE_FAIL_COSIGN:-} ]] || exit 1
EOF

cat > "$STUBS/stub-apply.sh" <<'EOF'
#!/usr/bin/env bash
echo "apply-release $*" >> "$PROBE_CALLS"
source "${0%/*}/log-docker-config"
echo "AUTO_UPDATE=${KUROKEEP_AUTO_UPDATE:-}" >> "$PROBE_CALLS"
EOF

chmod +x "$STUBS/docker" "$STUBS/cosign" "$STUBS/stub-apply.sh"

setup_root() {
  local repo=${2:-$REPO}
  ROOT=$WORK/root-$1
  mkdir -p "$ROOT/state" "$ROOT/config"
  echo "CONSOLE_HOST=$VERIFY_HOST" > "$ROOT/site.env"
  echo "IMAGE_REF=$repo:v0" >> "$ROOT/site.env"
  echo "$repo@$OLD_DIGEST" > "$ROOT/state/current"
}

run_case() {
  local id=$1; shift
  CALLS=$WORK/calls-$id
  : > "$CALLS"
  set +e
  OUT=$(env \
    -u DOCKER_CONFIG -u KUROKEEP_IMAGE_REF \
    -u KUROKEEP_VERIFY_COSIGN \
    -u KUROKEEP_COSIGN_KEY \
    -u KUROKEEP_COSIGN_IDENTITY_REGEXP -u COSIGN_IDENTITY_REGEXP \
    -u KUROKEEP_COSIGN_OIDC_ISSUER -u COSIGN_OIDC_ISSUER \
    -u KUROKEEP_DRY_RUN \
    -u KUROKEEP_AUTO_UPDATE \
    -u KUROGATE_VERIFY_COSIGN \
    -u KUROGATE_DRY_RUN \
    PATH="$STUBS:$PATH" MW_ROOT="$ROOT" MW_APPLY_RELEASE="$STUBS/stub-apply.sh" \
    PROBE_CALLS="$CALLS" PROBE_REPO="$REPO" PROBE_RESOLVED_DIGEST="$NEW_DIGEST" \
    "$@" bash "$SCRIPT" 2>&1)
  RC=$?
  set -e
}

file_mode() {
  stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"
}

saw_docker_config() {
  local call=$1 config=$2
  [[ $(grep -A 2 -xF "$call" "$CALLS") == "$call"$'\n'"docker-config:$config"$'\n'"docker-config-json:$ECR_CONFIG_JSON" ]]
}

check() {
  local what=$1; shift
  if "$@" >/dev/null 2>&1; then
    echo "    ok   $what"
  else
    echo "    MISS $what"
    case_ok=0
  fi
}

finish() {
  if [[ $case_ok -eq 1 ]]; then
    echo "PASS $1"
  else
    echo "FAIL $1"
    failures=$((failures + 1))
    echo "$OUT" | sed 's/^/  | /'
  fi
}

echo "case 1: up-to-date digest is a no-op"
case_ok=1; setup_root 1
run_case 1 PROBE_RESOLVED_DIGEST="$OLD_DIGEST"
check "exits 0" test "$RC" -eq 0
check "logs up to date" grep -q "up to date ($REPO@$OLD_DIGEST)" <<<"$OUT"
check "does not invoke apply-release" bash -c '! grep -q "^apply-release " "$1"' _ "$CALLS"
finish "case 1: up-to-date"

echo "case 2: new digest promotes via apply-release"
case_ok=1; setup_root 2
run_case 2
check "exits 0" test "$RC" -eq 0
check "calls apply-release with digest and verify host" grep -qxF "apply-release promote $REPO@$NEW_DIGEST $VERIFY_HOST" "$CALLS"
check "enables auto-update guards" grep -qxF "AUTO_UPDATE=1" "$CALLS"
finish "case 2: promote"

echo "case 3: digest in state/rejected is refused"
case_ok=1; setup_root 3
echo "$REPO@$NEW_DIGEST" > "$ROOT/state/rejected"
run_case 3 PROBE_NO_BUILDX=1
check "exits non-zero" test "$RC" -ne 0
check "falls back to docker pull when buildx absent" grep -q '^docker pull ' "$CALLS"
check "mentions state/rejected" grep -q "rejected" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 3: rejected digest"

echo "case 4: failed cosign check blocks promotion"
case_ok=1; setup_root 4
run_case 4 KUROKEEP_VERIFY_COSIGN=1 KUROKEEP_COSIGN_KEY=/tmp/test.pub PROBE_FAIL_COSIGN=1
check "exits non-zero" test "$RC" -ne 0
check "ran cosign verify" grep -q '^cosign verify ' "$CALLS"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 4: cosign failure"

echo "case 5: .env.failed blocks polling"
case_ok=1; setup_root 5
touch "$ROOT/.env.failed"
run_case 5
check "exits non-zero" test "$RC" -ne 0
check "no docker calls" test ! -s "$CALLS"
check "mentions .env.failed" grep -q ".env.failed" <<<"$OUT"
finish "case 5: .env.failed guard"

echo "case 6: site.env VERIFY_COSIGN=1 + COSIGN_KEY invokes cosign and fails closed"
case_ok=1; setup_root 6
printf 'VERIFY_COSIGN=1\nCOSIGN_KEY="/tmp/site.pub"\n' >> "$ROOT/site.env"
run_case 6 PROBE_FAIL_COSIGN=1
check "exits non-zero" test "$RC" -ne 0
check "ran cosign verify with unquoted site.env key" grep -qxF "cosign-arg:/tmp/site.pub" "$CALLS"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 6: site.env cosign fail-closed"

echo "case 7: quoted OIDC settings and CR in site.env pass unquoted args to cosign"
case_ok=1; setup_root 7
printf 'KUROKEEP_VERIFY_COSIGN=1\r\nCOSIGN_IDENTITY_REGEXP='\''^https://example\\.test/.+'\''\r\nCOSIGN_OIDC_ISSUER="https://issuer.example.test"\n' >> "$ROOT/site.env"
run_case 7
check "exits 0" test "$RC" -eq 0
check "passes unquoted regexp without literal quotes" grep -qxF 'cosign-arg:^https://example\.test/.+' "$CALLS"
check "passes unquoted issuer without literal quotes" grep -qxF 'cosign-arg:https://issuer.example.test' "$CALLS"
check "promotes after cosign succeeds" grep -qx "apply-release promote $REPO@$NEW_DIGEST $VERIFY_HOST" "$CALLS"
finish "case 7: site.env quoted OIDC args"

echo "case 8: process env KUROKEEP_VERIFY_COSIGN=0 overrides site.env"
case_ok=1; setup_root 8
printf 'VERIFY_COSIGN=1\n' >> "$ROOT/site.env"
run_case 8 KUROKEEP_VERIFY_COSIGN=0
check "exits 0" test "$RC" -eq 0
check "skips cosign verify" test "$(grep -c '^cosign ' "$CALLS" || true)" -eq 0
check "calls apply-release promote" grep -qx "apply-release promote $REPO@$NEW_DIGEST $VERIFY_HOST" "$CALLS"
finish "case 8: env overrides site.env verify_cosign"

echo "case 9: process env OIDC pattern overrides site.env and site.env DRY_RUN=1 skips promote"
case_ok=1; setup_root 9
printf 'VERIFY_COSIGN=1\nCOSIGN_IDENTITY_REGEXP='\''^https://site\.test/.+'\''\nCOSIGN_OIDC_ISSUER="https://issuer.site.test"\nDRY_RUN=1\n' >> "$ROOT/site.env"
run_case 9 COSIGN_IDENTITY_REGEXP='^https://env\.test/.+'
check "exits 0" test "$RC" -eq 0
check "uses env identity regexp" grep -qxF 'cosign-arg:^https://env\.test/.+' "$CALLS"
check "does not use site.env identity regexp" bash -c '! grep -qxF '\''cosign-arg:^https://site\.test/.+'\'' "$1"' _ "$CALLS"
check "uses site.env issuer fallback" grep -qxF 'cosign-arg:https://issuer.site.test' "$CALLS"
check "dry-run skips apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 9: env OIDC override and site.env dry-run"

echo "case 10: non-binary VERIFY_COSIGN in site.env fails closed"
case_ok=1; setup_root 10
printf 'VERIFY_COSIGN=true\n' >> "$ROOT/site.env"
run_case 10
check "exits non-zero" test "$RC" -ne 0
check "mentions 0 or 1" grep -q "0 or 1" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 10: invalid VERIFY_COSIGN fails closed"

echo "case 11: non-binary DRY_RUN in site.env fails closed"
case_ok=1; setup_root 11
printf 'DRY_RUN=true\n' >> "$ROOT/site.env"
run_case 11
check "exits non-zero" test "$RC" -ne 0
check "mentions 0 or 1" grep -q "0 or 1" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 11: invalid DRY_RUN fails closed"

echo "case 12: retired KUROGATE_VERIFY_COSIGN in env fails closed"
case_ok=1; setup_root 12
run_case 12 env KUROGATE_VERIFY_COSIGN=1
check "exits non-zero" test "$RC" -ne 0
check "mentions retired KUROGATE_VERIFY_COSIGN" grep -q "retired environment variable KUROGATE_VERIFY_COSIGN" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 12: retired KUROGATE_VERIFY_COSIGN in env fails closed"

echo "case 13: retired KUROGATE_VERIFY_COSIGN in site.env fails closed"
case_ok=1; setup_root 13
printf 'KUROGATE_VERIFY_COSIGN=1\n' >> "$ROOT/site.env"
run_case 13
check "exits non-zero" test "$RC" -ne 0
check "mentions retired site.env KUROGATE_VERIFY_COSIGN" grep -q "retired site.env setting KUROGATE_VERIFY_COSIGN" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 13: retired KUROGATE_VERIFY_COSIGN in site.env fails closed"

echo "case 14: retired KUROGATE_DRY_RUN in env fails closed"
case_ok=1; setup_root 14
run_case 14 env KUROGATE_DRY_RUN=1
check "exits non-zero" test "$RC" -ne 0
check "mentions retired KUROGATE_DRY_RUN" grep -q "retired environment variable KUROGATE_DRY_RUN" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 14: retired KUROGATE_DRY_RUN in env fails closed"

echo "case 15: retired setting with space before equals fails closed"
case_ok=1; setup_root 15
printf '  export KUROGATE_VERIFY_COSIGN =1\n' >> "$ROOT/site.env"
run_case 15
check "exits non-zero" test "$RC" -ne 0
check "names the retired site.env setting" grep -q "retired site.env setting KUROGATE_VERIFY_COSIGN" <<<"$OUT"
check "does not invoke apply-release" test "$(grep -c '^apply-release ' "$CALLS" || true)" -eq 0
finish "case 15: retired setting with space before equals fails closed"

echo "case 16: ECR config is ready for buildx, cosign, and promotion"
case_ok=1; setup_root 16 "$ECR_REPO"
docker_config=$WORK/ecr-docker-16
run_case 16 PROBE_REPO="$ECR_REPO" DOCKER_CONFIG="$docker_config" \
  KUROKEEP_VERIFY_COSIGN=1 KUROKEEP_COSIGN_KEY=/tmp/test.pub
check "exits 0" test "$RC" -eq 0
check "Docker config directory mode is 700" test "$(file_mode "$docker_config")" = 700
check "Docker config file mode is 600" test "$(file_mode "$docker_config/config.json")" = 600
check "Docker config contains the ECR credential helper" cmp -s "$docker_config/config.json" <(printf '%s\n' "$ECR_CONFIG_JSON")
check "buildx sees ECR config" saw_docker_config "docker buildx imagetools inspect $ECR_REPO:v0" "$docker_config"
check "cosign sees ECR config" saw_docker_config "cosign verify --key /tmp/test.pub $ECR_REPO@$NEW_DIGEST" "$docker_config"
check "apply-release sees ECR config and promotes the digest" saw_docker_config "apply-release promote $ECR_REPO@$NEW_DIGEST $VERIFY_HOST" "$docker_config"
finish "case 16: ECR buildx and cosign"

echo "case 17: ECR config is ready for docker pull fallback"
case_ok=1; setup_root 17 "$ECR_REPO"
docker_config=$WORK/ecr-docker-17
run_case 17 PROBE_REPO="$ECR_REPO" DOCKER_CONFIG="$docker_config" PROBE_NO_BUILDX=1 KUROKEEP_PLATFORM=linux/amd64
check "exits 0" test "$RC" -eq 0
check "docker pull sees ECR config" saw_docker_config "docker pull --quiet --platform linux/amd64 $ECR_REPO:v0" "$docker_config"
check "docker image inspect sees ECR config" saw_docker_config "docker image inspect --format {{range .RepoDigests}}{{println .}}{{end}} $ECR_REPO:v0" "$docker_config"
check "apply-release sees ECR config and promotes the digest" saw_docker_config "apply-release promote $ECR_REPO@$NEW_DIGEST $VERIFY_HOST" "$docker_config"
finish "case 17: ECR docker pull fallback"

echo "case 18: GHCR leaves Docker config alone"
case_ok=1; setup_root 18
docker_config=$WORK/ghcr-docker-18
run_case 18 DOCKER_CONFIG="$docker_config"
check "exits 0" test "$RC" -eq 0
check "does not create config.json" test ! -e "$docker_config/config.json"
mkdir -p "$docker_config"
printf '{}\n' > "$docker_config/config.json"
run_case 18 DOCKER_CONFIG="$docker_config"
check "exits 0 with existing config.json" test "$RC" -eq 0
check "preserves existing config.json" cmp -s "$docker_config/config.json" <(printf '{}\n')
finish "case 18: non-ECR Docker config"

echo "case 19: unset identity uses a default that accepts both repository names"
case_ok=1; setup_root 19
run_case 19 KUROKEEP_VERIFY_COSIGN=1
id_re=$(awk 'f {sub(/^cosign-arg:/, ""); print; exit} $0 == "cosign-arg:--certificate-identity-regexp" {f=1}' "$CALLS")
issuer=$(awk 'f {sub(/^cosign-arg:/, ""); print; exit} $0 == "cosign-arg:--certificate-oidc-issuer" {f=1}' "$CALLS")
old_id='https://github.com/greglum/kurokeep/.github/workflows/release.yml@refs/tags/v0.5.0'
new_id='https://github.com/greglum/kuro-keep/.github/workflows/release.yml@refs/tags/v0.5.0'
ci_id='https://github.com/greglum/kuro-keep/.github/workflows/ci.yml@refs/tags/v0.5.0'
other_id='https://github.com/other/kurokeep/.github/workflows/release.yml@refs/tags/v0.5.0'
extra_id='https://github.com/greglum/kurokeep-extra/.github/workflows/release.yml@refs/tags/v0.5.0'
branch_id='https://github.com/greglum/kuro-keep/.github/workflows/release.yml@refs/heads/main'
check "exits 0" test "$RC" -eq 0
check "uses GitHub Actions issuer" test "$issuer" = "https://token.actions.githubusercontent.com"
check "default matches pre-rename release identity" bash -c '[[ $1 =~ $2 ]]' _ "$old_id" "$id_re"
check "default matches post-rename release identity" bash -c '[[ $1 =~ $2 ]]' _ "$new_id" "$id_re"
check "default rejects ci.yml identity" bash -c '! [[ $1 =~ $2 ]]' _ "$ci_id" "$id_re"
check "default rejects another owner" bash -c '! [[ $1 =~ $2 ]]' _ "$other_id" "$id_re"
check "default rejects a longer repository name" bash -c '! [[ $1 =~ $2 ]]' _ "$extra_id" "$id_re"
check "default rejects a branch ref" bash -c '! [[ $1 =~ $2 ]]' _ "$branch_id" "$id_re"
check "promotes after default cosign succeeds" grep -qx "apply-release promote $REPO@$NEW_DIGEST $VERIFY_HOST" "$CALLS"
finish "case 19: default identity accepts both repository names"

if [[ $failures -eq 0 ]]; then
  echo "pull-update probe: all 19 cases PASS"
else
  echo "pull-update probe: $failures case(s) FAIL"
  exit 1
fi
