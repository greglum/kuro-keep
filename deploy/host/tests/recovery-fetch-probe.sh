#!/usr/bin/env bash
# Fault probe for the S3 fetch in deploy/host/recovery.sh (fetch_set and ensure_set in
# recovery-copy.sh). Runs the real `recovery.sh drill` against a temporary KUROKEEP_ROOT with a
# stub compose (container commands run locally, /var/lib/middleware mapped into the work
# directory), a stub aws and a stub kurokeep verify-backup first on PATH. No Docker, no host, no AWS.
# Each drill stops at CREATE DATABASE, after the set is fetched and verified.
#
#   bash deploy/host/tests/recovery-fetch-probe.sh
#
# Needs bash 4+ and GNU mv (`mv -T`). On macOS: brew install bash coreutils; the probe puts
# Homebrew's gnubin first on PATH when it exists.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT=$HERE/../recovery.sh
WORK=$(mktemp -d "${TMPDIR:-/tmp}/recovery-fetch-probe.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
STAMP=20261102T030000Z
STUBS=$WORK/stubs S3=$WORK/s3
failures=0
mkdir -p "$STUBS" "$S3/backups/$STAMP"
printf 'manifest\n' >"$S3/backups/$STAMP/recovery-manifest.json"
printf 'dump\n' >"$S3/backups/$STAMP/control.dump"
printf 'tar\n' >"$S3/backups/$STAMP/artifacts.tar"

# Compose: middleware commands run here with container paths mapped; postgres has no copy and
# refuses CREATE DATABASE, which ends the drill once the set has verified.
cat >"$STUBS/compose" <<'EOF'
#!/usr/bin/env bash
case "$1 $2" in
  "ps --status") echo running; exit 0 ;;
  "exec -T")
    service=$3; shift 3
    if [[ $service == postgres ]]; then
      [[ "$*" != *"CREATE DATABASE"* ]] || { echo "probe: stop before the restore" >&2; exit 3; }
      exit 0
    fi ;;
  *) echo "compose stub: unexpected call: $*" >&2; exit 99 ;;
esac
args=()
for a in "$@"; do args+=("${a//\/var\/lib\/middleware/$PROBE_DATA}"); done
# Map paths in the output back, as a real container prints its own paths.
"${args[@]}" | sed "s|$PROBE_DATA|/var/lib/middleware|g"
exit "${PIPESTATUS[0]}"
EOF

# aws s3api get-object ... --key <key> ... <outfile>. Fails once for $PROBE_FAIL_ONCE while the
# marker exists, and logs whether the final set directory existed at each download.
cat >"$STUBS/aws" <<'EOF'
#!/usr/bin/env bash
key="" out=${*: -1}
while (($#)); do [[ $1 == --key ]] && key=$2; shift; done
final=$PROBE_DATA/backups/${key#backups/}; final=${final%/*}
if [[ -e $final ]]; then echo "get $key final-present" >>"$PROBE_CALLS"; else echo "get $key" >>"$PROBE_CALLS"; fi
if [[ ${key##*/} == "${PROBE_FAIL_ONCE:-}" && -e $PROBE_FAIL_MARK ]]; then
  rm -f -- "$PROBE_FAIL_MARK"; echo "probe: connection reset" >&2; exit 255
fi
cp -- "$PROBE_S3/$key" "$out"
EOF

# kurokeep verify-backup <dir>: every part present and equal to the S3 copy.
cat >"$STUBS/kurokeep" <<'EOF'
#!/usr/bin/env bash
[[ $1 == verify-backup ]] || exit 99
for f in recovery-manifest.json control.dump artifacts.tar; do
  cmp -s -- "$2/$f" "$PROBE_S3/backups/$PROBE_STAMP/$f" || { echo "verify-backup: $f is missing or differs" >&2; exit 1; }
done
EOF
chmod +x "$STUBS"/*

PATH_PREFIX=$STUBS
[[ -d /opt/homebrew/opt/coreutils/libexec/gnubin ]] && PATH_PREFIX+=:/opt/homebrew/opt/coreutils/libexec/gnubin

setup_root() {
  ROOT=$WORK/root-$1 DATA=$WORK/root-$1/data
  # No data/backups yet, as on a fresh data volume: the fetch must create it.
  mkdir -p "$ROOT/state" "$DATA"
  printf 'BACKUP_BUCKET=probe-bucket\nBACKUP_REGION=us-east-1\n' >"$ROOT/site.env"
  FINAL=$DATA/backups/$STAMP CALLS=$WORK/calls-$1
  : >"$CALLS"
}

drill() {
  set +e
  OUT=$(env PATH="$PATH_PREFIX:$PATH" KUROKEEP_ROOT="$ROOT" KUROKEEP_COMPOSE="$STUBS/compose" \
    KUROKEEP_LOCK_HELD=1 PROBE_DATA="$DATA" PROBE_S3="$S3" PROBE_STAMP="$STAMP" PROBE_CALLS="$CALLS" \
    "$@" bash "$SCRIPT" drill "$STAMP" 2>&1)
  set -e
}

check() {
  local id=$1 ok=$2 why=$3
  if [[ $ok == 1 ]]; then echo "PASS $id"; else echo "FAIL $id: $why"; printf '%s\n' "$OUT" | sed 's/^/    /'; failures=$((failures + 1)); fi
}
verified() { grep -qx "recovery: set $STAMP verified" <<<"$OUT"; }
complete() { for f in recovery-manifest.json control.dump artifacts.tar; do cmp -s "$FINAL/$f" "$S3/backups/$STAMP/$f" || return 1; done; }
leftovers() { find "$DATA/backups" -mindepth 1 -maxdepth 1 -name ".$STAMP.fetch.*" | grep -c . || true; }

# Case 1: control.dump fails once. Nothing appears at the final path; the retry downloads again
# and the verified set appears only at the end.
setup_root interrupted
touch "$WORK/fail-mark"
drill PROBE_FAIL_ONCE=control.dump PROBE_FAIL_MARK="$WORK/fail-mark"
ok=1 why=""
verified && { ok=0 why="the failed fetch verified"; }
grep -q "download of backups/$STAMP/control.dump failed" <<<"$OUT" || { ok=0 why="no download failure reported"; }
[[ ! -e $FINAL ]] || { ok=0 why="the failed fetch left $(ls "$FINAL" | tr '\n' ' ')at the final path"; }
[[ $(leftovers) == 0 ]] || { ok=0 why="the failed fetch left a temporary directory"; }
check "interrupted fetch leaves no set" "$ok" "$why"
: >"$CALLS"
drill
ok=1 why=""
verified || { ok=0 why="the retry did not verify"; }
complete || { ok=0 why="the final set is incomplete"; }
[[ $(grep -c '^get ' "$CALLS") == 3 ]] || { ok=0 why="the retry did not download all three parts"; }
! grep -q final-present "$CALLS" || { ok=0 why="the final path existed during the retry's download"; }
[[ $(leftovers) == 0 ]] || { ok=0 why="the retry left a temporary directory"; }
check "retry with the same stamp downloads and verifies" "$ok" "$why"

# Case 2: a manifest-only directory from an older version is moved aside and fetched again.
setup_root legacy
mkdir -p "$FINAL" && cp "$S3/backups/$STAMP/recovery-manifest.json" "$FINAL/"
drill
ok=1 why=""
verified || { ok=0 why="the set did not verify"; }
complete || { ok=0 why="the final set is incomplete"; }
aside=$(find "$DATA/backups" -mindepth 1 -maxdepth 1 -name ".$STAMP.unverified.*")
[[ -n $aside && -f $aside/recovery-manifest.json && ! -e $aside/control.dump ]] || { ok=0 why="the broken set was not kept aside"; }
check "older partial set is replaced and kept aside" "$ok" "$why"

# Case 3: the same partial set without S3 settings is refused and left as it was.
setup_root legacy-no-s3
: >"$ROOT/site.env"
mkdir -p "$FINAL" && cp "$S3/backups/$STAMP/recovery-manifest.json" "$FINAL/"
drill
ok=1 why=""
verified && { ok=0 why="an unverified set passed"; }
grep -q "no BACKUP_BUCKET" <<<"$OUT" || { ok=0 why="no refusal naming the settings"; }
[[ $(ls "$FINAL") == recovery-manifest.json ]] || { ok=0 why="the partial set was changed"; }
check "partial set without S3 settings is refused" "$ok" "$why"

# Case 4: a set on the host that verifies is used without downloading.
setup_root local
mkdir -p "$FINAL" && cp "$S3/backups/$STAMP/"* "$FINAL/"
drill
ok=1 why=""
verified || { ok=0 why="the local set did not verify"; }
[[ ! -s $CALLS ]] || { ok=0 why="a verified local set was downloaded again"; }
check "verified local set is not fetched" "$ok" "$why"

((failures == 0)) || { echo "$failures case(s) failed" >&2; exit 1; }
echo "all recovery fetch cases passed"
