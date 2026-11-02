#!/usr/bin/env bash
# Recovery sets. Runs ON THE HOST as root (through SSM, or an SSM session):
#
#   recovery.sh drill <stamp>     restore the set into an isolated copy, check it, remove the copy
#   recovery.sh restore <stamp>   the same, but keep the copy for docs/RECOVERY.md
#   recovery.sh promote <stamp>   point the live server at that kept copy and restart it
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
# A restore holds every resource that does paid work (docs/RECOVERY.md step 3) and writes the
# statement that re-enables exactly those to state/restore-<stamp>.reenable.sql, and names the set
# in the copy's database comment, which promote checks. drill and restore
# check the copy against recovery-manifest.json: migration version, the active release of every
# app, and a directory for every release the set lists.
#
# MW_ROOT and MW_COMPOSE exist for scripts/e2e (the local stack); production sets neither.
# Single-quoted `sh -c` scripts expand their arguments inside the container, not here.
# shellcheck disable=SC2016
set -euo pipefail
exec </dev/null

ROOT=${MW_ROOT:-/srv/middleware}
read -ra compose <<<"${MW_COMPOSE:-docker compose --project-directory $ROOT -f $ROOT/current/compose.yaml}"
die() { echo "recovery: $*" >&2; exit 1; }
log() { echo "recovery: $*"; }
mw() { "${compose[@]}" exec -T middleware "$@"; }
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
SETS=/var/lib/middleware/backups
RESTORE_DIR=/var/lib/middleware/restore

# Write a set: `middleware backup` exports a snapshot and waits; pg_dump reads that snapshot as
# the control role and its output goes into the set through the middleware container; `done`
# lets the backup finish the manifest. Without `done` the backup fails and nothing is verified.
write_set() {
  local dir=$1 line snapshot="" database="" status=0 pid out in
  coproc BACKUP { mw middleware backup "$dir"; }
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
  mw middleware verify-backup "$dir"
}

# Copy a set from S3 into the container. Root never opens files on the data volume (the
# container owns it): each file lands in a root-only directory and is written in by the container.
fetch_set() {
  local stamp=$1 bucket region copy f
  setting() { sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1; }
  bucket=$(setting BACKUP_BUCKET) region=$(setting BACKUP_REGION)
  [[ -n $bucket && -n $region ]] || die "no set $stamp on the host, and no BACKUP_BUCKET/BACKUP_REGION in site.env"
  copy=$(mktemp -d "$ROOT/state/restore-download.XXXXXX")
  # shellcheck disable=SC2064 # expand $copy now
  trap "rm -rf -- '$copy'" EXIT
  for f in recovery-manifest.json control.dump artifacts.tar; do
    aws s3api get-object --region "$region" --bucket "$bucket" --key "backups/$stamp/$f" \
      --checksum-mode ENABLED "$copy/$f" >/dev/null || die "download of backups/$stamp/$f failed"
    box sh -c 'mkdir -p -- "$1" && cat > "$1/$2"' sh "$SETS/$stamp" "$f" <"$copy/$f" \
      || die "cannot write $f into the container"
    rm -f -- "$copy/$f"
  done
  rmdir -- "$copy"
  trap - EXIT
  log "copied s3://$bucket/backups/$stamp into data/backups/$stamp"
}

# Restore a verified set into mw_restore and data/restore, hold paid resources, and check the
# copy against the manifest. Prints the re-enable statement on its last line.
restore_set() {
  local set=$1 manifest want got missing version
  manifest=$(box cat -- "$set/recovery-manifest.json")
  sql -d postgres -c "CREATE DATABASE $RESTORE_DB"
  CLEANUP_DB=1
  # Closed to other roles like mw_control (initdb/10-roles.sh), since promote makes it live.
  sql -d postgres -c "REVOKE ALL ON DATABASE $RESTORE_DB FROM PUBLIC"
  # pgvector is not a trusted extension, so the superuser adds it while it still owns the database
  # and its public schema; only then does the control role take them over. The restore runs as the
  # control role, which owns everything it creates. --no-comments skips COMMENT ON EXTENSION.
  sql -d "$RESTORE_DB" -c 'CREATE EXTENSION vector'
  sql -d postgres -c "ALTER DATABASE $RESTORE_DB OWNER TO mw_control" \
    -c "GRANT CONNECT, TEMPORARY ON DATABASE $RESTORE_DB TO mw_control"
  box cat -- "$set/control.dump" \
    | pg pg_restore -U mw_control --no-owner --no-comments --exit-on-error --dbname="$RESTORE_DB" \
    || die "pg_restore failed"
  # Sign everyone out, and hold model resources and vector resources on a priced managed search
  # connection until the idempotency window has passed (docs/RECOVERY.md step 3).
  REENABLE=$(ctl -d "$RESTORE_DB" <<'SQL'
DELETE FROM sessions; DELETE FROM login_flows;
DELETE FROM preview_tokens; DELETE FROM preview_access;
WITH held AS (
  UPDATE resources r SET enabled = false
   WHERE r.enabled
     AND (r.kind = 'model'
      OR (r.kind = 'vector' AND EXISTS (
            SELECT 1 FROM resource_revisions v
              JOIN connections c ON c.id = v.config->>'connection'
             WHERE v.resource_id = r.id AND v.revision = r.current_revision
               AND c.protocol IN ('azure_ai_search', 'bedrock_kb', 'vertex_ai_search'))))
  RETURNING r.id)
SELECT coalesce('UPDATE resources SET enabled = true WHERE id IN ('
       || string_agg(quote_literal(id), ', ' ORDER BY id) || ');', '-- no resource was held')
  FROM held;
SQL
  ) || die "holding paid resources failed"
  CLEANUP_DIR=1
  box sh -c 'mkdir -p -- "$2/artifacts" "$2/staging" && tar -xf "$1/artifacts.tar" -C "$2/artifacts"' \
    sh "$set" "$RESTORE_DIR" || die "extracting artifacts.tar failed"

  want=$(python3 -I -c 'import json, sys; print(json.load(sys.stdin)["migration_version"] or "")' <<<"$manifest")
  version=$(ctl -d "$RESTORE_DB" -c 'SELECT max(version) FROM _sqlx_migrations WHERE success')
  [[ $version == "$want" ]] || die "restored migration version $version, manifest says $want"
  want=$(python3 -I -c '
import json, sys
for app, release in sorted(json.load(sys.stdin)["active"].items()):
    print(app, release or "")' <<<"$manifest")
  got=$(ctl -d "$RESTORE_DB" -c "SELECT id, coalesce(active_release, '') FROM apps ORDER BY id")
  [[ $got == "$want" ]] || die "restored active releases differ from the manifest"
  # Names are checked against the release id rules, so they cannot become options or paths.
  mapfile -t want < <(python3 -I -c '
import json, re, sys
for app, release in json.load(sys.stdin)["releases"]:
    if not (re.fullmatch(r"[a-z][a-z0-9-]{1,39}", app) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", release)):
        sys.exit("manifest lists an invalid release")
    print(app + "/" + release)' <<<"$manifest")
  missing=$(box sh -c 'cd "$1/artifacts" && shift && for d; do test -d "$d" || echo "$d"; done' \
    sh "$RESTORE_DIR" "${want[@]}")
  [[ -z $missing ]] || die "restored artifacts lack: $missing"
  log "checked: migration $version, $(grep -c . <<<"$got") app(s) on their recorded release, ${#want[@]} release(s) present"
  # Last, once every check passed: the set the copy holds, which promote requires. It goes with the
  # database, so no claim outlives the copy, and a failed restore never makes one.
  ctl -d "$RESTORE_DB" -c "COMMENT ON DATABASE $RESTORE_DB IS 'recovery set $stamp'"
}

cleanup_copy() {
  if [[ -n ${CLEANUP_DIR:-} ]]; then box rm -rf -- "$RESTORE_DIR" || true; fi
  if [[ -n ${CLEANUP_DB:-} ]]; then sql -d postgres -c "DROP DATABASE IF EXISTS $RESTORE_DB" || true; fi
}

mode=${1:-} arg=${2:-}
case $mode in
  set)
    [[ $# -eq 2 && $arg == "$SETS"/* ]] || die "usage: recovery.sh set $SETS/<name>"
    write_set "$arg"
    exit 0 ;;
  drill|restore|promote)
    [[ $# -eq 2 && $arg =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || die "usage: recovery.sh $mode <UTC stamp, e.g. 20261102T030000Z>" ;;
  *) die "usage: recovery.sh drill|restore|promote <stamp> | set <dir>" ;;
esac

stamp=$arg
if [[ -z ${MW_LOCK_HELD:-} ]]; then
  exec 9>"$ROOT/state/promote.lock"
  flock -n 9 || die "a promotion, backup or publish holds the lock; not running concurrently"
fi
if [[ -r $ROOT/secrets/control_db_url ]] && grep -q "/$RESTORE_DB\([?]\|$\)" "$ROOT/secrets/control_db_url"; then
  die "the live control_db_url already names $RESTORE_DB (a promoted restore)"
fi
has_copy_db() { [[ -n $(sql -d postgres -c "SELECT 1 FROM pg_database WHERE datname = '$RESTORE_DB'") ]]; }
reenable=$ROOT/state/restore-$stamp.reenable.sql

# Promote: the live control_db_url names mw_restore and the config's artifact and staging
# directories are the copy's; the files as they were stay beside them as *.pre-restore.
if [[ $mode == promote ]]; then
  [[ -f $reenable ]] || die "no kept restore of $stamp (state/restore-$stamp.reenable.sql); run recovery.sh restore $stamp first"
  copy_of=$(sql -d postgres -c "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = '$RESTORE_DB'")
  [[ $copy_of == "recovery set $stamp" ]] || die "$RESTORE_DB does not hold set $stamp (${copy_of:-no copy}); run recovery.sh restore $stamp"
  box test -d "$RESTORE_DIR/artifacts" || die "data/restore/artifacts does not exist"
  url=$ROOT/secrets/control_db_url conf=$ROOT/config/middleware.toml
  cp -p -- "$url" "$url.pre-restore"
  cp -p -- "$conf" "$conf.pre-restore"
  # Both files are worked out before either is written. The URL is a secret: never printed.
  python3 -I - "$url" "$conf" "$RESTORE_DB" "$RESTORE_DIR" <<'PY' || die "promotion edits failed; the *.pre-restore copies hold both files as they were"
import re, sys
from urllib.parse import urlsplit, urlunsplit
url, conf, db, copy = sys.argv[1:]
with open(url) as f:
    new_url = urlunsplit(urlsplit(f.read().strip())._replace(path="/" + db)) + "\n"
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
  systemctl restart middleware
  log "the server now runs on $RESTORE_DB and data/restore ($url.pre-restore and $conf.pre-restore hold the old files)"
  log "once the idempotency window has passed, re-enable the held resources: docs/RECOVERY.md, restore step 9"
  exit 0
fi

! has_copy_db \
  || die "database $RESTORE_DB exists (a previous restore); drop it first (docs/RECOVERY.md)"
! box test -e "$RESTORE_DIR" || die "data/restore exists (a previous restore); remove it first (docs/RECOVERY.md)"

box test -d "$SETS/$stamp" || fetch_set "$stamp"
box middleware verify-backup "$SETS/$stamp" >/dev/null || die "set $stamp does not verify"
log "set $stamp verified"

trap 'cleanup_copy' EXIT
restore_set "$SETS/$stamp"
if [[ $mode == drill ]]; then
  log "drill passed for $stamp; removing the copy"
  exit 0
fi
trap - EXIT
printf '%s\n' "$REENABLE" >"$reenable"
echo "state database=$RESTORE_DB"
echo "state artifacts_dir=$RESTORE_DIR/artifacts"
echo "state staging_dir=$RESTORE_DIR/staging"
echo "state reenable=$reenable"
log "restored $stamp into $RESTORE_DB and data/restore; continue with docs/RECOVERY.md, restore step 5; step 9 is recovery.sh promote $stamp"
