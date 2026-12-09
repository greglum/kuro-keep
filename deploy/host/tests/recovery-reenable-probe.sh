#!/usr/bin/env bash
# Offline probe for recovery.sh's idempotency wait and live database URL checks, using
# stub compose, systemctl and systemd-run.
# Usage: bash deploy/host/tests/recovery-reenable-probe.sh
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT=$HERE/../recovery.sh
WORK=$(mktemp -d "${TMPDIR:-/tmp}/recovery-reenable-probe.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

STAMP=20261102T030000Z
failures=0
STUBS=$WORK/stubs
mkdir -p "$STUBS"

# Every compose call is recorded. The copy database names this set, and the server is running.
cat > "$STUBS/compose" <<'EOF'
#!/usr/bin/env bash
printf 'compose %s\n' "$*" >> "$PROBE_CALLS"
case "$*" in
  *shobj_description*) echo "recovery set $PROBE_STAMP" ;;
  "ps --status running -q middleware") echo running ;;
esac
EOF
cat > "$STUBS/systemctl" <<'EOF'
#!/usr/bin/env bash
printf 'systemctl %s\n' "$*" >> "$PROBE_CALLS"
exit "${PROBE_SYSTEMCTL_RC:-0}"
EOF
cat > "$STUBS/systemd-run" <<'EOF'
#!/usr/bin/env bash
printf 'systemd-run %s\n' "$*" >> "$PROBE_CALLS"
EOF
chmod +x "$STUBS"/*

# A config whose idempotency window is two days, set as a valid indented entry under [limits].
TWO_DAYS='artifacts_dir = "/var/lib/middleware/artifacts"
staging_dir = "/var/lib/middleware/staging"

[limits]
  request_timeout_secs = 60
  idempotency_window_secs = 172_800  # two days
'

hours_ago() { python3 -I -c 'import sys
from datetime import datetime, timedelta, timezone
t = datetime.now(timezone.utc) - timedelta(hours=float(sys.argv[1]))
print(t.strftime("%Y-%m-%dT%H:%M:%SZ"))' "$1"; }

# setup <id> <config text> [live db]: a host root with a restored set and a held list of one
# resource. The live database is mw_restore (after promote) unless named.
setup() {
  ROOT=$WORK/root-$1
  mkdir -p "$ROOT/state" "$ROOT/config" "$ROOT/secrets"
  printf '%s' "$2" > "$ROOT/config/middleware.toml"
  echo "postgres://mw_control@postgres/${3:-mw_restore}" > "$ROOT/secrets/control_db_url"
  echo "paid-model" > "$ROOT/state/restore-$STAMP.held"
}

run_case() {
  CALLS=$ROOT/calls
  : > "$CALLS"
  set +e
  OUT=$(env PATH="$STUBS:$PATH" KUROKEEP_ROOT="$ROOT" KUROKEEP_COMPOSE="$STUBS/compose" KUROKEEP_LOCK_HELD=1 \
    PROBE_CALLS="$CALLS" PROBE_STAMP="$STAMP" PROBE_SYSTEMCTL_RC="${PROBE_SYSTEMCTL_RC:-0}" \
    bash "$SCRIPT" "$@" 2>&1)
  RC=$?
  set -e
}

check() {
  if eval "$2"; then
    echo "ok   $1"
  else
    echo "FAIL $1"
    printf '  rc=%s\n  output:\n%s\n  calls:\n%s\n' "$RC" "$OUT" "$(cat "$CALLS")" | sed 's/^/    /'
    failures=$((failures + 1))
  fi
}

# 25 hours after promote, a two-day window has not ended: nothing is turned back on.
setup early "$TWO_DAYS"
hours_ago 25 > "$ROOT/state/restore-$STAMP.promoted"
run_case reenable "$STAMP"
check "reenable refuses 25 hours into an indented two-day window" \
  '[[ $RC -ne 0 && $OUT == *"idempotency window ends"* ]] && ! grep -q "UPDATE resources" "$CALLS" && [[ -f $ROOT/state/restore-$STAMP.held ]]'

# After the two days and the default skew, the held resource comes back.
setup late "$TWO_DAYS"
hours_ago 49 > "$ROOT/state/restore-$STAMP.promoted"
run_case reenable "$STAMP"
check "reenable turns the held resource on after the window" \
  '[[ $RC -eq 0 ]] && grep -q "UPDATE resources SET enabled = true WHERE id IN (.paid-model.)" "$CALLS"'

# A config that does not parse is not read as the defaults.
setup broken "$TWO_DAYS"$'\n[limits\n'
hours_ago 49 > "$ROOT/state/restore-$STAMP.promoted"
run_case reenable "$STAMP"
check "reenable refuses when the config does not parse" \
  '[[ $RC -ne 0 && $OUT == *"cannot parse"* ]] && ! grep -q "UPDATE resources" "$CALLS"'

# promote schedules reenable after the same window: 172800 + 60 skew + 60 margin.
setup timer "$TWO_DAYS" 'mw_control?sslmode=require&application_name=kuro%20keep&application_name='
run_case promote "$STAMP" --grants-as-of-snapshot
check "promote schedules reenable after the indented two-day window" \
  '[[ $RC -eq 0 &&
       $(cat "$ROOT/secrets/control_db_url") == "postgres://mw_control@postgres/mw_restore?sslmode=require&application_name=kuro%20keep&application_name=" ]] &&
     grep -q "^systemd-run .*--on-active=172920s" "$CALLS"'

for mode in promote drill restore; do
  setup "$mode-dbname" "$TWO_DAYS" 'mw_control?sslmode=require&DBNAME=other'
  run_case "$mode" "$STAMP" --grants-as-of-snapshot
  check "$mode rejects DBNAME before touching containers or changing files" \
    '[[ $RC -ne 0 && $OUT == *"secrets/control_db_url must not set a dbname query parameter"* &&
         $OUT != *"postgres://"* && ! -s $CALLS &&
         $(cat "$ROOT/secrets/control_db_url") == "postgres://mw_control@postgres/mw_control?sslmode=require&DBNAME=other" &&
         ! -e $ROOT/secrets/control_db_url.pre-restore && ! -e $ROOT/config/middleware.toml.pre-restore ]] &&
       cmp -s "$ROOT/config/middleware.toml" <(printf "%s" "$TWO_DAYS")'
done

setup reenable-dbname "$TWO_DAYS" 'mw_restore?dbname=mw_control'
hours_ago 49 > "$ROOT/state/restore-$STAMP.promoted"
run_case reenable "$STAMP"
check "reenable rejects dbname before updating resources" \
  '[[ $RC -ne 0 && $OUT == *"secrets/control_db_url must not set a dbname query parameter"* &&
       $OUT != *"postgres://"* && -f $ROOT/state/restore-$STAMP.held ]] && ! grep -q "UPDATE resources" "$CALLS"'

setup already-promoted "$TWO_DAYS" 'mw_restore?sslmode=require'
run_case promote "$STAMP"
check "promote rejects a URL that already names the restored database" \
  '[[ $RC -ne 0 && $OUT == *"the live control_db_url already names mw_restore"* && ! -s $CALLS ]]'

setup preserve-query "$TWO_DAYS" 'mw_control?sslmode=require'
run_case promote "$STAMP" --grants-as-of-snapshot
check "promote preserves sslmode when changing the database path" \
  '[[ $RC -eq 0 && $(cat "$ROOT/secrets/control_db_url") == "postgres://mw_control@postgres/mw_restore?sslmode=require" ]]'

# If systemctl restart fails after the switch, .promoted and the timer still exist and reenable works later.
setup restart-fail "$TWO_DAYS" 'mw_control?sslmode=require'
PROBE_SYSTEMCTL_RC=1 run_case promote "$STAMP" --grants-as-of-snapshot
check "promote exits non-zero when systemctl restart fails but still records promoted and timer" \
  '[[ $RC -ne 0 && $OUT == *"systemctl restart middleware failed"* &&
       $(cat "$ROOT/secrets/control_db_url") == "postgres://mw_control@postgres/mw_restore?sslmode=require" &&
       -f $ROOT/state/restore-$STAMP.promoted ]] &&
     grep -q "^systemd-run .*--on-active=172920s" "$CALLS"'
hours_ago 49 > "$ROOT/state/restore-$STAMP.promoted"
run_case reenable "$STAMP"
check "reenable succeeds later after a failed restart" \
  '[[ $RC -eq 0 && -f $ROOT/state/restore-$STAMP.held.done ]] &&
     grep -q "UPDATE resources SET enabled = true WHERE id IN (.paid-model.)" "$CALLS"'

# If the pre-cutover file switch fails, the trap removes .promoted and restarts the old server.
setup switch-fail $'artifacts_dir = "/var/lib/middleware/artifacts"\n' 'mw_control?sslmode=require'
run_case promote "$STAMP" --grants-as-of-snapshot
check "failed switch removes .promoted and restarts old middleware on original database" \
  '[[ $RC -ne 0 && $(cat "$ROOT/secrets/control_db_url") == "postgres://mw_control@postgres/mw_control?sslmode=require" &&
       ! -e $ROOT/state/restore-$STAMP.promoted ]] && grep -q "^compose start middleware$" "$CALLS"'

if ((failures > 0)); then
  echo "recovery-reenable-probe: $failures case(s) failed" >&2
  exit 1
fi
echo "recovery-reenable-probe: all cases passed"
