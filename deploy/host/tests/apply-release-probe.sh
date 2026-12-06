#!/usr/bin/env bash
# Fault probe for deploy/host/apply-release.sh. Runs the real script against a temporary MW_ROOT
# with stub docker, curl and sleep first on PATH (no Docker, no host, no AWS), and checks what it
# leaves behind in four failure cases. Each case prints PASS or FAIL with its evidence.
#
#   bash deploy/host/tests/apply-release-probe.sh
#
# Needs bash 4+, flock, sha256sum and GNU mv (`mv -T`). On macOS: brew install bash flock
# coreutils; the probe puts Homebrew's gnubin first on PATH when it exists.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT=$HERE/../apply-release.sh
WORK=$(mktemp -d "${TMPDIR:-/tmp}/apply-release-probe.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

OLD_IMAGE=registry.test/mw@sha256:$(printf 'a%.0s' {1..64})
NEW_IMAGE=registry.test/mw@sha256:$(printf 'b%.0s' {1..64})
VERIFY_HOST=mw.example.test
HOST_ARCH=$(case $(uname -m) in arm64|aarch64) echo linux/arm64 ;; x86_64|amd64) echo linux/amd64 ;; *) echo linux/amd64 ;; esac)
failures=0

# --- Stubs --------------------------------------------------------------------------------------
# Every call goes to $PROBE_CALLS. Scripted results come from PROBE_* variables set per case.
STUBS=$WORK/stubs
mkdir -p "$STUBS"
cat > "$STUBS/docker" <<'EOF'
#!/usr/bin/env bash
echo "docker $*" >> "$PROBE_CALLS"
args=" $* "
if [[ $1 == compose ]]; then
  case $args in
    *" ps "*) echo middleware ;;
    *" exec -T caddy cat "*)
      if [[ -n ${PROBE_CADDY_DIFFERS:-} ]]; then echo "old Caddyfile"
      else cat "$MW_ROOT/current/caddy/Caddyfile"; fi ;;
    *" up "*)
      n=$(( $(cat "$PROBE_UP_COUNT" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$PROBE_UP_COUNT"
      [[ " ${PROBE_FAIL_UP:-} " == *" $n "* ]] && exit 1 ;;
  esac
  exit 0
fi
case $1 in
  pull|rm) ;;
  image)
    img=${*: -1}
    case $args in
      *RepoDigests*) echo "[\"$img\"]" ;;
      *Architecture*) echo "${PROBE_ARCH:-linux/arm64}" ;;
      *io.kurokeep.schema*)
        if [[ $img == "$PROBE_NEW_IMAGE" ]]; then echo "$PROBE_NEW_SCHEMA"; else echo '<no value>'; fi ;;
      *io.middleware.schema*)
        if [[ $img == "$PROBE_NEW_IMAGE" ]]; then echo '<no value>'; else echo 7; fi ;;
    esac ;;
  create) echo probe-cid ;;
  cp) cp -R "$PROBE_RELEASE_SRC/." "${*: -1}" ;;
  run) [[ -z ${PROBE_FAIL_CHECK_CONFIG:-} ]] || exit 1 ;;
  *) echo "docker stub: unexpected call: $*" >&2; exit 99 ;;
esac
EOF
cat > "$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
echo "curl $*" >> "$PROBE_CALLS"
if [[ " $* " == *" -w "* ]]; then printf '%s' "${PROBE_READYZ:-200}"
else printf 'HTTP/2 200\r\nx-mw-release: rel-1\r\n\r\n'; fi
EOF
cat > "$STUBS/sleep" <<'EOF'
#!/usr/bin/env bash
echo "sleep $*" >> "$PROBE_CALLS"
EOF
cat > "$STUBS/aws" <<'EOF'
#!/usr/bin/env bash
echo "aws stub: unexpected call: $*" >&2; exit 99
EOF
chmod +x "$STUBS"/*
PATH_PREFIX=$STUBS
[[ -d /opt/homebrew/opt/coreutils/libexec/gnubin ]] && PATH_PREFIX+=:/opt/homebrew/opt/coreutils/libexec/gnubin
[[ -d /opt/homebrew/bin ]] && PATH_PREFIX+=:/opt/homebrew/bin

# The deploy files the new image "carries" (what docker cp extracts).
make_release() { # $1 = dir, $2 = label
  mkdir -p "$1/caddy" "$1/host"
  echo "services: {} # $2" > "$1/compose.yaml"
  echo "# Caddyfile $2" > "$1/caddy/Caddyfile"
  cat > "$1/host/backup.sh" <<'EOF'
echo "backup.sh $0 MW_LOCK_HELD=${MW_LOCK_HELD:-}" >> "$PROBE_CALLS"
[[ -z ${PROBE_FAIL_BACKUP:-} ]] || exit 1
echo "backup: s3://probe-bucket/set-1 verified and uploaded"
EOF
}
make_release "$WORK/new-release-src" new

# A host running OLD_IMAGE (schema 7) with its release, config, site.env, .env and secrets.
setup_root() {
  ROOT=$WORK/root-$1
  local old_rel=$ROOT/releases/${OLD_IMAGE##*sha256:}
  make_release "$old_rel" old
  mkdir -p "$ROOT/config" "$ROOT/secrets" "$ROOT/state"
  ln -s "$old_rel" "$ROOT/current"
  echo 'old = true' > "$ROOT/config/middleware.toml"
  echo 'SITE=old' > "$ROOT/site.env"
  printf 'SITE=old\nMIDDLEWARE_IMAGE=%s\n' "$OLD_IMAGE" > "$ROOT/.env"
  for s in postgres_password control_db_url sql_reader_url oidc_client_secret; do echo x > "$ROOT/secrets/$s"; done
  echo "$OLD_IMAGE" > "$ROOT/state/current"
  echo "2026-01-01T00:00:00Z promote $OLD_IMAGE rel-1" > "$ROOT/state/history"
}

# Live state the script must not change when it refuses early.
snapshot() {
  (cd "$ROOT" && cat config/middleware.toml site.env .env state/current state/history | sha256sum)
  readlink "$ROOT/current"
}

# Runs the real script; sets RC and OUT. Extra PROBE_* settings come in as arguments.
run_case() {
  CALLS=$WORK/calls-$1; : > "$CALLS"; shift
  set +e
  OUT=$(env PATH="$PATH_PREFIX:$PATH" MW_ROOT="$ROOT" PROBE_CALLS="$CALLS" \
    PROBE_UP_COUNT="$ROOT/.probe-up-count" PROBE_RELEASE_SRC="$WORK/new-release-src" \
    PROBE_NEW_IMAGE="$NEW_IMAGE" PROBE_NEW_SCHEMA=7 PROBE_ARCH="$HOST_ARCH" \
    MW_CONFIG_B64="$(printf 'new = true\n' | base64)" MW_SITE_ENV_B64="$(printf 'SITE=new\n' | base64)" \
    "$@" bash "$SCRIPT" promote "$NEW_IMAGE" "$VERIFY_HOST" 2>&1)
  RC=$?
  set -e
}

# check <description> <command...>: records one expectation for the current case.
check() {
  local what=$1; shift
  if "$@" >/dev/null 2>&1; then echo "    ok   $what"; else echo "    MISS $what"; case_ok=0; fi
}
has_call() { grep -qF -- "$1" "$CALLS"; }
no_call() { ! grep -qF -- "$1" "$CALLS"; }
# The swap's own `up` also forces a recreate (the config changed), so count the full-stack ups.
ups_with_recreate() { [[ $(grep -cF -- "up -d --remove-orphans --force-recreate --wait" "$CALLS") == "$1" ]]; }
file_is() { [[ $(cat "$1") == "$2" ]]; }
link_is() { [[ $(readlink "$ROOT/current") == "$ROOT/releases/$1" ]]; }
last_history_has() { tail -n1 "$ROOT/state/history" | grep -qF -- "$1"; }
no_next_files() { ! compgen -G "$ROOT/config/*.next" && ! compgen -G "$ROOT/*.next"; }

finish() { # $1 = case name
  if [[ $case_ok == 1 ]]; then echo "PASS $1"; else
    echo "FAIL $1"; failures=$((failures + 1))
    echo "  --- script output"; while IFS= read -r line; do echo "  | $line"; done <<<"$OUT"
  fi
  echo "  --- stub calls (count, call; $(grep -c '^sleep ' "$CALLS") sleep calls not listed)"
  { grep -v '^sleep ' "$CALLS" || true; } | uniq -c | sed -e 's/^ */  | /' -e "s#$WORK#\$WORK#g"
  echo
}
OLD_DIR=${OLD_IMAGE##*sha256:}
NEW_DIR=${NEW_IMAGE##*sha256:}

# --- Case 1: the new image's check-config rejects the config --------------------------------------
echo "case 1: bad config (check-config fails)"
case_ok=1; setup_root 1; before=$(snapshot)
run_case 1 PROBE_FAIL_CHECK_CONFIG=1
echo "  exit=$RC"
check "exit non-zero" test "$RC" -ne 0
check "says nothing changed" grep -q "rejected the configuration; nothing changed" <<<"$OUT"
check "config, site.env, .env, current, state unchanged" test "$(snapshot)" == "$before"
check "staged *.next discarded" no_next_files
check "no compose up ran" no_call "compose"
finish "case 1: bad config"

# --- Case 2: unhealthy image, same schema (compose up --wait fails) -------------------------------
echo "case 2: unhealthy image, same schema (compose up fails)"
case_ok=1; setup_root 2
run_case 2 PROBE_FAIL_UP=1
echo "  exit=$RC current -> $(basename "$(readlink "$ROOT/current")")"
check "exit 1" test "$RC" -eq 1
check "config restored" file_is "$ROOT/config/middleware.toml" "old = true"
check "site.env restored" file_is "$ROOT/site.env" "SITE=old"
check ".env restored (old image)" grep -qF "MIDDLEWARE_IMAGE=$OLD_IMAGE" "$ROOT/.env"
check "current back on the old release" link_is "$OLD_DIR"
check "restore ran up --force-recreate (2nd full up)" ups_with_recreate 2
check "FAILED history line" last_history_has "FAILED $NEW_IMAGE compose did not become healthy"
check "state/current still the old image" file_is "$ROOT/state/current" "$OLD_IMAGE"
check "no backup (schema unchanged)" no_call "backup.sh"
finish "case 2: unhealthy image, same schema"

# --- Case 3: unhealthy image, schema changed (readyz never 200) -----------------------------------
echo "case 3: unhealthy image, schema changed (readyz 503)"
case_ok=1; setup_root 3
run_case 3 PROBE_NEW_SCHEMA=8 PROBE_READYZ=503
echo "  exit=$RC current -> $(basename "$(readlink "$ROOT/current")")"
check "exit 1" test "$RC" -eq 1
check "running release backup ran under the held lock" has_call "backup.sh $ROOT/current/host/backup.sh MW_LOCK_HELD=1"
check "middleware and caddy stopped" has_call "stop middleware caddy"
check "no restart of the old image (1 full up only)" ups_with_recreate 1
check ".env moved to .env.failed" test ! -e "$ROOT/.env" -a -f "$ROOT/.env.failed"
check ".env.failed names the new image" grep -qF "MIDDLEWARE_IMAGE=$NEW_IMAGE" "$ROOT/.env.failed"
check "current left on the new release" link_is "$NEW_DIR"
check "config left on the new release" file_is "$ROOT/config/middleware.toml" "new = true"
check "FAILED line mentions the schema change" last_history_has "FAILED $NEW_IMAGE readyz returned 503 (stopped; schema changed)"
check "recovery set printed" grep -qF "recovery set: s3://probe-bucket/set-1" <<<"$OUT"
check "state/current still the old image" file_is "$ROOT/state/current" "$OLD_IMAGE"
finish "case 3: unhealthy image, schema changed"

# --- Case 4: the new Caddyfile does not come up --------------------------------------------------
echo "case 4: bad Caddyfile (caddy recreate fails)"
case_ok=1; setup_root 4
run_case 4 PROBE_CADDY_DIFFERS=1 PROBE_FAIL_UP=2
echo "  exit=$RC current -> $(basename "$(readlink "$ROOT/current")")"
check "exit 1" test "$RC" -eq 1
check "caddy recreate attempted" has_call "up -d --no-deps --force-recreate --wait --wait-timeout 180 caddy"
check "config restored" file_is "$ROOT/config/middleware.toml" "old = true"
check "site.env restored" file_is "$ROOT/site.env" "SITE=old"
check ".env restored (old image)" grep -qF "MIDDLEWARE_IMAGE=$OLD_IMAGE" "$ROOT/.env"
check "current back on the old release" link_is "$OLD_DIR"
check "restore ran up --force-recreate (2nd full up)" ups_with_recreate 2
check "FAILED history line" last_history_has "FAILED $NEW_IMAGE caddy did not become healthy with the new Caddyfile"
check "readyz never checked" no_call "/readyz"
finish "case 4: bad Caddyfile"

# --- Case 5: an image from another registry than the running one -----------------------------------
echo "case 5: other registry"
case_ok=1; setup_root 5; before=$(snapshot)
NEW_IMAGE=other.test/mw@sha256:$(printf 'c%.0s' {1..64}) run_case 5
echo "  exit=$RC"
check "exit non-zero" test "$RC" -ne 0
check "names the registry" grep -q "registry other.test differs" <<<"$OUT"
check "nothing pulled" no_call "pull"
check "config, site.env, .env, current, state unchanged" test "$(snapshot)" == "$before"
finish "case 5: other registry"

# --- Case 6: retired KUROGATE_* env var fails closed -----------------------------------------------
echo "case 6: retired KUROGATE_CONFIG_B64 env var"
case_ok=1; setup_root 6; before=$(snapshot)
KUROGATE_CONFIG_B64=invalid run_case 6
echo "  exit=$RC"
check "exit non-zero" test "$RC" -ne 0
check "mentions retired env var" grep -q "retired environment variable KUROGATE_CONFIG_B64" <<<"$OUT"
check "nothing pulled" no_call "pull"
check "config, site.env, .env, current, state unchanged" test "$(snapshot)" == "$before"
finish "case 6: retired KUROGATE_CONFIG_B64 env var"

# --- Case 7: retired setting with whitespace in staged site.env ----------------------------------
echo "case 7: retired setting with whitespace before equals"
case_ok=1; setup_root 7; before=$(snapshot)
run_case 7 MW_SITE_ENV_B64="$(printf 'SITE=new\n  export KUROGATE_VERIFY_COSIGN \t=1\n' | base64)"
check "exit non-zero" test "$RC" -ne 0
check "names retired site.env setting" grep -q "retired site.env setting KUROGATE_VERIFY_COSIGN" <<<"$OUT"
check "staged *.next discarded" no_next_files
check "no compose command ran" no_call "compose"
check "config, site.env, .env, current, state unchanged" test "$(snapshot)" == "$before"
finish "case 7: retired setting with whitespace before equals"

if [[ $failures -eq 0 ]]; then echo "apply-release probe: all 7 cases PASS"
else echo "apply-release probe: $failures case(s) FAIL"; exit 1; fi
