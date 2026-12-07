# shellcheck shell=bash
# shellcheck disable=SC2016,SC2034,SC2154 # sourced by recovery.sh, which sets ROOT, SETS, RESTORE_DB,
# RESTORE_DIR, HERE, stamp and the compose helpers; `sh -c` scripts expand inside the container.
# The isolated copy: fetch a set from S3, restore it into mw_restore and data/restore, carry
# revocations over from the live database, hold paid resources (HELD, read by recovery.sh), and check
# it against the manifest.

verify_set() { box sh -c "$container_cli" sh verify-backup "$1" >/dev/null; }

# Make sure data/backups/<stamp> holds a set that verifies, copying it in from S3 when the host has
# no such set or only one that fails verification (such as the manifest-only directory an
# interrupted download left before downloads went through a temporary directory).
ensure_set() {
  local stamp=$1
  if box test -d "$SETS/$stamp"; then
    verify_set "$SETS/$stamp" && return 0
    log "set $stamp on the host does not verify; copying it in from S3"
  fi
  fetch_set "$stamp"
}

# Remove the two download directories of an unfinished fetch_set. A fixed handler, so the paths are
# passed as arguments and never parsed as shell code.
fetch_cleanup() {
  [[ -n ${FETCH_COPY:-} ]] && rm -rf -- "$FETCH_COPY"
  [[ -n ${FETCH_PART:-} ]] && box rm -rf -- "$FETCH_PART"
  return 0
}

# Copy a set from S3 into the container. Root never opens files on the data volume (the
# container owns it): each file lands in a root-only directory and is written in by the container.
# The set is assembled in a temporary directory beside the final one, verified there, and only then
# renamed into place, so an interrupted download leaves nothing at the final path and the next run
# downloads again. A set already at the final path (one that failed verification) is moved aside to
# .<stamp>.unverified.* for the operator to inspect and remove, never deleted. All of this runs under
# state/promote.lock, so no other fetch or backup touches these names meanwhile.
fetch_set() {
  local stamp=$1 bucket region copy part f
  setting() { sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1; }
  bucket=$(setting BACKUP_BUCKET) region=$(setting BACKUP_REGION)
  [[ -n $bucket && -n $region ]] || die "no set $stamp that verifies on the host, and no BACKUP_BUCKET/BACKUP_REGION in site.env"
  # A fresh data volume has no backups directory yet. Then clear temporary directories a killed
  # run left behind for this stamp.
  box sh -c 'mkdir -p -- "$1" && rm -rf -- "$1/.$2.fetch."*' sh "$SETS" "$stamp" \
    || die "cannot prepare $SETS for a download of $stamp"
  FETCH_PART=$(box mktemp -d "$SETS/.$stamp.fetch.XXXXXX") || die "cannot make a download directory in the container"
  part=$FETCH_PART
  # The path comes from the container: accept only the shape asked for, before any use.
  [[ $part =~ ^"$SETS/.$stamp.fetch."[A-Za-z0-9]{6}$ ]] || die "unexpected download directory from the container"
  FETCH_COPY=$(mktemp -d "$ROOT/state/restore-download.XXXXXX")
  copy=$FETCH_COPY
  trap fetch_cleanup EXIT
  for f in recovery-manifest.json control.dump artifacts.tar; do
    aws s3api get-object --region "$region" --bucket "$bucket" --key "backups/$stamp/$f" \
      --checksum-mode ENABLED "$copy/$f" >/dev/null || die "download of backups/$stamp/$f failed"
    box sh -c 'cat > "$1/$2"' sh "$part" "$f" <"$copy/$f" || die "cannot write $f into the container"
    rm -f -- "$copy/$f"
  done
  rmdir -- "$copy"
  verify_set "$part" || die "the copy of s3://$bucket/backups/$stamp does not verify"
  box sh -c 'set -e
    if [ -e "$2" ]; then mv -T -- "$2" "$1/.$3.unverified.${4##*.}"; fi
    mv -T -- "$4" "$2"' sh "$SETS" "$SETS/$stamp" "$stamp" "$part" || die "cannot move the copy of $stamp into place"
  trap - EXIT
  log "copied s3://$bucket/backups/$stamp into data/backups/$stamp"
}

# The live control database's name, from secrets/control_db_url (never printed). The local e2e
# stack has no secrets directory; its live database is mw_control.
live_db() {
  local url=$ROOT/secrets/control_db_url name
  [[ -e $url ]] || { echo mw_control; return; }
  name=$(python3 -I - "$url" <<'PY'
import sys
from urllib.parse import parse_qsl, urlsplit

with open(sys.argv[1]) as f:
    parsed = urlsplit(f.read().strip())
if any(k.lower() == "dbname" for k, _ in parse_qsl(parsed.query, keep_blank_values=True)):
    sys.exit("recovery: secrets/control_db_url must not set a dbname query parameter")
print(parsed.path.lstrip("/"))
PY
  ) || return 1
  [[ $name =~ ^[a-z_][a-z0-9_]{0,62}$ ]] || return 1
  echo "$name"
}

# Carry revocations from the live database into the copy (the two SQL files beside this script).
# Without the live database there is nothing to compare: refuse unless the operator chose to keep
# the snapshot's grants and re-apply revocations by hand (docs/RECOVERY.md).
sync_revocations() {
  local live rows
  if [[ -n $AS_OF_SNAPSHOT ]]; then
    log "revocations not synced (--grants-as-of-snapshot): re-apply those made after the snapshot by hand"
    return 0
  fi
  live=$(live_db) || die "cannot read the live database name from secrets/control_db_url"
  rows=$(ctl -d "$live" <"$HERE/revocations-read.sql") \
    || die "cannot read grants from the live database $live; if it is lost, rerun with --grants-as-of-snapshot"
  { echo 'CREATE TEMP TABLE live (t text NOT NULL, k text NOT NULL);'; printf '%s\n' "$rows"
    cat "$HERE/revocations-apply.sql"; } | ctl -d "$RESTORE_DB" | sed 's/^/recovery: /' \
    || die "applying revocations to $RESTORE_DB failed"
}

# Restore a verified set into mw_restore and data/restore, carry over revocations, hold paid
# resources, and check the copy against the manifest. HELD lists the held resources.
restore_set() {
  local set=$1 manifest want got missing version names releases=()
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
  # Before the hold, so a resource the live database has off is never held and turned back on.
  sync_revocations
  # Sign everyone out, and hold model resources and vector resources on a priced managed search
  # connection until reenable (docs/RECOVERY.md step 4).
  HELD=$(ctl -d "$RESTORE_DB" <<'SQL'
DELETE FROM sessions; DELETE FROM login_flows;
DO $op_tok$ BEGIN
  IF to_regclass('operator_tokens') IS NOT NULL THEN
    DELETE FROM operator_tokens;
  END IF;
END $op_tok$;
DELETE FROM preview_tokens; DELETE FROM preview_access;
-- Forget each upstream MCP server's revision hint (migration 2027): the upstream may have changed
-- since the backup. A copy from before 2027 has no hints.
DO $hints$ BEGIN
  IF EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass('mcp_upstreams')
               AND attname = 'negotiated_protocol_version' AND NOT attisdropped) THEN
    UPDATE mcp_upstreams SET negotiated_protocol_version = NULL WHERE negotiated_protocol_version IS NOT NULL;
  END IF;
END $hints$;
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
SELECT id FROM held ORDER BY id;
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
  # Captured first, so a failure partway never passes the rows before it as the whole list.
  names=$(python3 -I -c '
import json, re, sys
for app, release in json.load(sys.stdin)["releases"]:
    if not (re.fullmatch(r"[a-z][a-z0-9-]{1,39}", app) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", release)):
        sys.exit("manifest lists an invalid release")
    print(app + "/" + release)' <<<"$manifest") || die "cannot read the release list in recovery-manifest.json"
  # An empty list stays an empty array: a here-string would give mapfile one empty line.
  [[ -z $names ]] || mapfile -t releases <<<"$names"
  missing=$(box sh -c 'cd "$1/artifacts" && shift && for d; do test -d "$d" || echo "$d"; done' \
    sh "$RESTORE_DIR" "${releases[@]}")
  [[ -z $missing ]] || die "restored artifacts lack: $missing"
  log "checked: migration $version, $(grep -c . <<<"$got") app(s) on their recorded release, ${#releases[@]} release(s) present"
  # Last, once every check passed: the set the copy holds, which promote requires. It goes with the
  # database, so no claim outlives the copy, and a failed restore never makes one.
  ctl -d "$RESTORE_DB" -c "COMMENT ON DATABASE $RESTORE_DB IS 'recovery set $stamp'"
}

cleanup_copy() {
  if [[ -n ${CLEANUP_DIR:-} ]]; then box rm -rf -- "$RESTORE_DIR" || true; fi
  if [[ -n ${CLEANUP_DB:-} ]]; then sql -d postgres -c "DROP DATABASE IF EXISTS $RESTORE_DB" || true; fi
}
