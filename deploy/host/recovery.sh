#!/usr/bin/env bash
# Recovery sets. Runs ON THE HOST as root (through SSM, or an SSM session):
#
#   recovery.sh drill <stamp>     restore the set into an isolated copy, check it, remove the copy
#   recovery.sh restore <stamp>   the same, but keep the copy for docs/RECOVERY.md
#   recovery.sh promote <stamp>   point the live server at that kept copy and restart it
#   recovery.sh reenable <stamp>  after the idempotency window, turn the held resources back on
#   recovery.sh recover <stamp>   restore, then promote; promote schedules reenable (systemd-run).
#                                 After a failed schema-changing promotion it first puts the
#                                 previous release's files back (docs/RECOVERY.md, Image rollback)
#   drill, restore, promote and recover take --grants-as-of-snapshot when the live database cannot be read
#   recovery.sh set <dir>         write and verify a set at <dir> in the container (backup.sh)
#
# <stamp> is a set under data/backups/<stamp>/ or, when the host no longer has it,
# s3://$BACKUP_BUCKET/backups/<stamp>/ (site.env), copied in with the instance role.
#
# The middleware image has no PostgreSQL client. pg_dump and pg_restore run in the postgres
# container, so they always match the server's major version; files move between the two
# containers through pipes. The isolated copy is the database mw_restore and
# data/restore/{artifacts,staging} (/var/lib/middleware/restore/ in the container). drill and
# restore refuse to start when either exists, and when the live control_db_url names mw_restore. They
# need PostgreSQL running, not the middleware server, and hold state/promote.lock.
#
# A restore first removes from the copy every grant the live database no longer has, revokes every
# API key revoked or missing there, keeps its active guardrail locks, disables every sign-in
# identity it has disabled (adding one the copy lacks), and turns off what the live database has off (revocations-read.sql,
# revocations-apply.sql), so access revoked
# after the snapshot does not come back; promote repeats that with the server stopped. It then
# holds every resource that does paid work (docs/RECOVERY.md step 4), lists them in
# state/restore-<stamp>.held for reenable, and names the set in the copy's database comment, which
# promote checks. drill and restore check the copy against recovery-manifest.json: migration version, the active release of every
# app, and a directory for every release the set lists.
#
# KUROKEEP_ROOT and KUROKEEP_COMPOSE (with MW_ROOT and MW_COMPOSE aliases) exist for scripts/e2e (the local stack); production sets neither.
# Single-quoted `sh -c` scripts expand their arguments inside the container, not here.
# shellcheck disable=SC2016 # Single-quoted scripts expand inside the container.
set -euo pipefail
exec </dev/null

ROOT=${KUROKEEP_ROOT:-${MW_ROOT:-/srv/middleware}}
read -ra compose <<<"${KUROKEEP_COMPOSE:-${MW_COMPOSE:-docker compose --project-directory $ROOT -f $ROOT/current/compose.yaml}}"
die() { echo "recovery: $*" >&2; exit 1; }
log() { echo "recovery: $*"; }
mw() { "${compose[@]}" exec -T middleware "$@"; }
# Older middleware images use the original CLI name.
container_cli='for cli in kurokeep middleware; do
  if command -v "$cli" >/dev/null 2>&1; then exec "$cli" "$@"; fi
done
echo "recovery: no supported CLI in the container" >&2
exit 127'
# The middleware container for restores: the running server when there is one, else a one-off
# container (after a failed schema-change promotion the server is down). A one-off beside a
# running server would fail: the service has a static address on the edge network.
box() {
  if [[ -n $("${compose[@]}" ps --status running -q middleware) ]]; then
    "${compose[@]}" exec -T middleware "$@"
  else
    "${compose[@]}" run --rm --no-deps -T --entrypoint "$1" middleware "${@:2}"
  fi
}
pg() { "${compose[@]}" exec -T postgres "$@"; }
sql() { pg psql -U postgres -v ON_ERROR_STOP=1 -qAt -F ' ' "$@"; }
# Everything inside a restored database runs as the control role: a restored set can carry
# triggers or views written by anyone with that role, so the superuser never touches its contents.
ctl() { pg psql -U mw_control -v ON_ERROR_STOP=1 -qAt -F ' ' "$@"; }

RESTORE_DB=mw_restore
HERE=$(cd "$(dirname "$0")" && pwd)
SETS=/var/lib/middleware/backups
RESTORE_DIR=/var/lib/middleware/restore

# Write a set: `kurokeep backup` exports a snapshot and waits; pg_dump reads that snapshot as
# the control role and its output goes into the set through the middleware container; `done`
# lets the backup finish the manifest. Without `done` the backup fails and nothing is verified.
write_set() {
  local dir=$1 line snapshot="" database="" status=0 pid out in
  coproc BACKUP { mw sh -c "$container_cli" sh backup "$dir"; }
  # Own copies of the coprocess pipes (bash drops BACKUP once it exits), and close the originals
  # so that closing $in is the only thing that ends the backup's stdin.
  pid=$BACKUP_PID
  exec {out}<&"${BACKUP[0]}" {in}>&"${BACKUP[1]}"
  eval "exec ${BACKUP[0]}<&- ${BACKUP[1]}>&-"
  while IFS= read -r line <&"$out"; do
    if [[ $line =~ ^snapshot\ ([0-9A-F]+-[0-9A-F]+-[0-9]+)\ ([a-z_][a-z0-9_]{0,62})$ ]]; then
      snapshot=${BASH_REMATCH[1]} database=${BASH_REMATCH[2]}
      break
    fi
    printf '%s\n' "$line"
  done
  if [[ -n $snapshot ]]; then
    cat <&"$out" {in}>&- &
    local drain=$!
    if pg pg_dump -U mw_control --format=custom --lock-wait-timeout=60s --snapshot="$snapshot" \
      --dbname="$database" {in}>&- \
      | mw sh -c 'cat > "$1.part" && mv -- "$1.part" "$1"' sh "$dir/control.dump" {in}>&-; then
      echo "done" >&"$in"
    else
      echo "recovery: pg_dump into the set failed" >&2
    fi
    exec {in}>&-
    wait "$pid" || status=$?
    wait "$drain" || true
  else
    # An image older than this script runs pg_dump itself and never prints a snapshot line.
    exec {in}>&-
    wait "$pid" || status=$?
  fi
  exec {out}<&-
  ((status == 0)) || die "backup failed with status $status; the set is incomplete"
  mw sh -c "$container_cli" sh verify-backup "$dir"
}

# Fetching, restoring and checking the isolated copy.
# shellcheck source-path=SCRIPTDIR source=recovery-copy.sh
source "$HERE/recovery-copy.sh"

mode=${1:-} arg=${2:-} AS_OF_SNAPSHOT=""
if [[ $mode =~ ^(drill|restore|promote|recover)$ && $# -eq 3 && $3 == --grants-as-of-snapshot ]]; then
  AS_OF_SNAPSHOT=1
  set -- "$1" "$2"
fi
case $mode in
  set)
    [[ $# -eq 2 && $arg == "$SETS"/* ]] || die "usage: recovery.sh set $SETS/<name>"
    write_set "$arg"
    exit 0 ;;
  drill|restore|promote|reenable|recover)
    [[ $# -eq 2 && $arg =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || die "usage: recovery.sh $mode <UTC stamp, e.g. 20261102T030000Z>" ;;
  *) die "usage: recovery.sh drill|restore|promote|reenable|recover <stamp> | set <dir>" ;;
esac

# Recover: the whole procedure as one command. Each half takes the lock itself, and both run this
# same copy of the script, even when `current` is repointed below.
if [[ $mode == recover ]]; then
  self=$(cd -P "$(dirname "$0")" && pwd)/recovery.sh
  # A schema-changing promotion that failed left .env as .env.failed and the files on its release:
  # put the previous release's files back and start PostgreSQL, as apply-release.sh does for any
  # other failure (the *.prev copies it kept).
  if [[ -f $ROOT/.env.failed ]]; then
    # Under the lock, released before the two halves take it again.
    if [[ -z ${KUROKEEP_LOCK_HELD:-${MW_LOCK_HELD:-}} ]]; then
      exec 9>"$ROOT/state/promote.lock"
      flock -n 9 || die "a promotion, backup or publish holds the lock; not running concurrently"
    fi
    image=$(cat "$ROOT/state/current" 2>/dev/null || true) hex=${image##*@sha256:}
    [[ $hex =~ ^[0-9a-f]{64}$ && -d $ROOT/releases/$hex ]] || die "state/current names no release on this host"
    for f in config/middleware.toml site.env .env; do
      [[ -f $ROOT/$f.prev ]] || die "$f.prev is missing; put the previous files back by hand (docs/RECOVERY.md)"
    done
    for f in config/middleware.toml site.env .env; do cp -p -- "$ROOT/$f.prev" "$ROOT/$f"; done
    oidc_secret=$ROOT/secrets/oidc_client_secret
    if [[ -f $oidc_secret.prev ]]; then
      tmp=$(umask 077; mktemp "$oidc_secret.restore.XXXXXX") || die "cannot create a temporary file for $oidc_secret"
      if ! { cp -p "$oidc_secret.prev" "$tmp" && mv -f "$tmp" "$oidc_secret"; }; then
        rm -f "$tmp"
        die "cannot restore $oidc_secret from $oidc_secret.prev"
      fi
    fi
    ln -sfn "$ROOT/releases/$hex" "$ROOT/current.next" && mv -T "$ROOT/current.next" "$ROOT/current"
    "${compose[@]}" up -d --wait postgres
    # Last, so a rerun after a failure above puts the files back again.
    mv --backup=numbered -- "$ROOT/.env.failed" "$ROOT/.env.failed.$arg"
    log "put back the files of $image after the failed promotion"
    exec 9>&-
  fi
  flag=(); [[ -z $AS_OF_SNAPSHOT ]] || flag=(--grants-as-of-snapshot)
  bash "$self" restore "$arg" "${flag[@]}" && exec bash "$self" promote "$arg" "${flag[@]}"
  exit 1
fi

stamp=$arg
if [[ -z ${KUROKEEP_LOCK_HELD:-${MW_LOCK_HELD:-}} ]]; then
  exec 9>"$ROOT/state/promote.lock"
  # A scheduled reenable waits for a backup or publish to finish; the others refuse to queue.
  wait=(-n); [[ $mode != reenable ]] || wait=(-w 900)
  flock "${wait[@]}" 9 || die "a promotion, backup or publish holds the lock; not running concurrently"
fi
held=$ROOT/state/restore-$stamp.held promoted=$ROOT/state/restore-$stamp.promoted

# How long held resources stay off after promote: [limits] idempotency_window_secs plus
# idempotency_future_skew_secs, read from config/middleware.toml with a TOML parser as the server
# reads it. The defaults (86400 and 60) apply only to a key that is absent; a file that cannot be
# read or parsed fails, so reenable refuses rather than waiting the default.
idempotency_wait() {
  python3 -I - "$ROOT/config/middleware.toml" <<'PY'
import sys
try:
    import tomllib
except ImportError:
    sys.exit("recovery: python3 has no tomllib (3.11 or later); cannot read the idempotency window")
path = sys.argv[1]
try:
    with open(path, "rb") as f:
        limits = tomllib.load(f).get("limits", {})
except (OSError, tomllib.TOMLDecodeError) as e:
    sys.exit(f"recovery: cannot parse {path}: {e}")
if not isinstance(limits, dict):
    sys.exit(f"recovery: {path}: limits is not a table")
total = 0
for key, default in (("idempotency_window_secs", 86400), ("idempotency_future_skew_secs", 60)):
    value = limits.get(key, default)
    if type(value) is not int or value < 0:
        sys.exit(f"recovery: {path}: [limits] {key} must be a whole number of seconds")
    total += value
print(total)
PY
}

# Reenable: turn the held resources back on in the live database, which after promote is the
# restored copy. Keys the old server accepted until promote stopped it are missing from the copy and
# may be retried for the idempotency window plus the future skew after that (accounting.rs), so the
# wait runs from promote, not from the snapshot. Run once; the list is then kept as *.done.
if [[ $mode == reenable ]]; then
  [[ -f $held ]] || die "no held list for $stamp (state/restore-$stamp.held)"
  [[ -f $promoted ]] || die "set $stamp was not promoted (state/restore-$stamp.promoted); run recovery.sh promote $stamp first"
  [[ $(live_db) == "$RESTORE_DB" ]] || die "the live database is not $RESTORE_DB; promote did not finish"
  # A timer left from an earlier restore must not act on a later one.
  copy_of=$(sql -d postgres -c "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = '$RESTORE_DB'")
  [[ $copy_of == "recovery set $stamp" ]] || die "$RESTORE_DB holds ${copy_of:-no set}, not set $stamp"
  hold_secs=$(idempotency_wait) || exit 1
  # Reenable SQL is built here from ids checked against the resource id rule, never from raw text.
  stmt=$(python3 -I - "$held" "$(cat "$promoted")" "$hold_secs" <<'PY'
import re, sys
from datetime import datetime, timedelta, timezone
held, stopped, wait = sys.argv[1], sys.argv[2], int(sys.argv[3])
until = datetime.fromisoformat(stopped.replace("Z", "+00:00")) + timedelta(seconds=wait)
if datetime.now(timezone.utc) < until:
    sys.exit(f"recovery: the idempotency window ends at {until.isoformat()}; reenable after that")
ids = [line.strip() for line in open(held) if line.strip()]
if not all(re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", i) for i in ids):
    sys.exit("recovery: the held list has an invalid resource id")
print("UPDATE resources SET enabled = true WHERE id IN (%s);" % ", ".join("'%s'" % i for i in ids) if ids else "")
PY
  ) || exit 1
  [[ -z $stmt ]] || ctl -d "$RESTORE_DB" -c "$stmt"
  mv -- "$held" "$held.done"
  log "re-enabled $(grep -c . "$held.done" || true) held resource(s) in $RESTORE_DB"
  exit 0
fi

if [[ -r $ROOT/secrets/control_db_url ]]; then
  cur_db=$(live_db) || die "cannot read the live database name from secrets/control_db_url"
  [[ $cur_db != "$RESTORE_DB" ]] || die "the live control_db_url already names $RESTORE_DB (a promoted restore)"
fi
has_copy_db() { [[ -n $(sql -d postgres -c "SELECT 1 FROM pg_database WHERE datname = '$RESTORE_DB'") ]]; }

# Promote: the live control_db_url names mw_restore and the config's artifact and staging
# directories are the copy's; the files as they were stay beside them as *.pre-restore.
if [[ $mode == promote ]]; then
  [[ -f $held ]] || die "no kept restore of $stamp (state/restore-$stamp.held); run recovery.sh restore $stamp first"
  copy_of=$(sql -d postgres -c "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = '$RESTORE_DB'")
  [[ $copy_of == "recovery set $stamp" ]] || die "$RESTORE_DB does not hold set $stamp (${copy_of:-no copy}); run recovery.sh restore $stamp"
  box test -d "$RESTORE_DIR/artifacts" || die "data/restore/artifacts does not exist"
  # Stop the server so no revocation lands between the sync and the switch; if the sync fails,
  # start it again unchanged.
  "${compose[@]}" stop middleware
  # Until both files finish switching, any failure removes .promoted and starts the old server again.
  trap 'rm -f -- "$promoted" || echo "recovery: could not remove $promoted" >&2; echo "recovery: promote failed; starting the server again on the old files" >&2; "${compose[@]}" start middleware' EXIT
  stopped=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  ( sync_revocations ) || exit 1
  # A held resource the live database has turned off since restore must stay off: drop it.
  if [[ -z $AS_OF_SNAPSHOT ]]; then
    off=$(ctl -d "$(live_db)" -c "SELECT id FROM resources WHERE NOT enabled") \
      || die "cannot read the live database"
    grep -vFx -f <(printf '%s\n' "$off") "$held" >"$held.next" || true
    mv -- "$held.next" "$held"
  fi
  # Write .promoted under the rollback trap before switching files: a failed write restarts the
  # old server cleanly, while any post-cutover failure preserves .promoted for reenable.
  printf '%s\n' "$stopped" >"$promoted"
  url=$ROOT/secrets/control_db_url conf=$ROOT/config/middleware.toml
  cp -p -- "$url" "$url.pre-restore"
  cp -p -- "$conf" "$conf.pre-restore"
  # Both files are worked out before either is written. The URL is a secret: never printed.
  python3 -I - "$url" "$conf" "$RESTORE_DB" "$RESTORE_DIR" <<'PY' || { /bin/cp -p -- "$url.pre-restore" "$url"; /bin/cp -p -- "$conf.pre-restore" "$conf"; die "promotion edits failed; both files are back as they were"; }
import re, sys
from urllib.parse import parse_qsl, urlsplit, urlunsplit
url, conf, db, copy = sys.argv[1:]
with open(url) as f:
    parsed = urlsplit(f.read().strip())
if any(k.lower() == "dbname" for k, _ in parse_qsl(parsed.query, keep_blank_values=True)):
    sys.exit("recovery: secrets/control_db_url must not set a dbname query parameter")
new_url = urlunsplit(parsed._replace(path="/" + db)) + "\n"
with open(conf) as f:
    text = f.read()
for key in ("artifacts", "staging"):
    text, n = re.subn(rf"(?m)^{key}_dir\s*=.*$", f'{key}_dir = "{copy}/{key}"', text)
    if n != 1:
        sys.exit(f"config/middleware.toml must set {key}_dir once")
with open(conf, "w") as f:
    f.write(text)
with open(url, "w") as f:
    f.write(new_url)
PY
  trap - EXIT
  restart_failed=0
  systemctl restart middleware || restart_failed=1
  # Schedule reenable for when that wait ends (plus a minute), so held resources never stay off by
  # oversight. A transient timer does not survive a reboot: then run reenable by hand.
  # Both files already point at the copy, so a config that cannot be read does not skip
  # scheduling checks: no timer is scheduled, and reenable by hand refuses until the config parses.
  if hold_secs=$(idempotency_wait) && delay=$(( hold_secs + 60 )) && command -v systemd-run >/dev/null \
    && systemd-run --quiet --unit "mw-reenable-$stamp" --on-active="${delay}s" \
      /bin/bash "$HERE/recovery.sh" reenable "$stamp"; then
    log "reenable is scheduled in ${delay}s (systemctl list-timers mw-reenable-$stamp)"
  else
    log "could not schedule reenable: run recovery.sh reenable $stamp after the window"
  fi
  if ((restart_failed != 0)); then
    echo "recovery: systemctl restart middleware failed after switching to $RESTORE_DB and data/restore ($url.pre-restore and $conf.pre-restore hold the old files)" >&2
    log "fix startup and run systemctl restart middleware, or stop mw-reenable-$stamp.timer and put $url.pre-restore and $conf.pre-restore back (a second recovery.sh promote is refused once control_db_url names $RESTORE_DB)"
    log "state/restore-$stamp.promoted is recorded so recovery.sh reenable $stamp can run after the wait"
    exit 1
  fi
  log "the server now runs on $RESTORE_DB and data/restore ($url.pre-restore and $conf.pre-restore hold the old files)"
  log "next: reconcile unresolved operations in the console (docs/RECOVERY.md step 7)"
  exit 0
fi

! has_copy_db \
  || die "database $RESTORE_DB exists (a previous restore); drop it first (docs/RECOVERY.md)"
! box test -e "$RESTORE_DIR" || die "data/restore exists (a previous restore); remove it first (docs/RECOVERY.md)"

ensure_set "$stamp"
log "set $stamp verified"

trap 'cleanup_copy' EXIT
restore_set "$SETS/$stamp"
if [[ $mode == drill ]]; then
  log "drill passed for $stamp; removing the copy"
  exit 0
fi
trap - EXIT
printf '%s\n' "$HELD" | grep . >"$held" || true
echo "state database=$RESTORE_DB"
echo "state artifacts_dir=$RESTORE_DIR/artifacts"
echo "state staging_dir=$RESTORE_DIR/staging"
echo "state held=$held"
log "restored $stamp into $RESTORE_DB and data/restore; next: recovery.sh promote $stamp (docs/RECOVERY.md)"
