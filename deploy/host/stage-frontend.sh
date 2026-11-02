#!/usr/bin/env bash
# Runs ON THE HOST (as root, through SSM Run Command from deploy/publish-frontend.sh). Stages one
# frontend release archive from S3 and, when asked, activates it:
#
#   stage-frontend.sh <app> <release> <bucket> <region> <sha256-hex> <activate:0|1> <verify-host>
#
#   1. holds state/promote.lock (shared with promotions and backups; refuses, never waits);
#   2. downloads s3://<bucket>/artifacts/<app>/<release>.tar.gz to data/incoming/ (entered by its
#      physical path, never through a symlink) with the instance role and checks its SHA-256
#      against the publisher's;
#   3. `middleware release-stage` in the running container (the upload route's validation,
#      audited as the CLI); the staged release id and digest must match;
#   4. with activate=1: `middleware release-status` for the current release_version, then
#      `middleware release-activate` with it (compare-and-set), then checks through Caddy that a
#      document on <verify-host> carries `x-mw-release: <app>@<release>`. A protected app answers
#      anonymous requests with a sign-in redirect and no release header, so the check reports
#      itself skipped there.
#
# The downloaded archive is removed on exit. Prints `state key=value` lines for the caller.
set -euo pipefail

ROOT=/srv/middleware
COMPOSE=(docker compose --project-directory "$ROOT" -f "$ROOT/current/compose.yaml")
die() { echo "stage-frontend: $*" >&2; exit 1; }
log() { echo "stage-frontend: $*"; }

[[ $# -eq 7 ]] || die "usage: stage-frontend.sh <app> <release> <bucket> <region> <sha256> <0|1> <verify-host>"
app=$1 release=$2 bucket=$3 region=$4 sha=$5 activate=$6 verify_host=$7
[[ $app =~ ^[a-z][a-z0-9-]{1,39}$ ]] || die "bad app id"
[[ $release =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]] || die "bad release id"
[[ $bucket =~ ^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$ ]] || die "bad bucket name"
[[ $region =~ ^[a-z]{2}(-[a-z]+)+-[0-9]$ ]] || die "bad region"
[[ $sha =~ ^[0-9a-f]{64}$ ]] || die "bad sha256"
[[ $activate == 0 || $activate == 1 ]] || die "activate must be 0 or 1"
[[ $verify_host =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] \
  || die "verify host must be a DNS name"
[[ -e $ROOT/current/compose.yaml ]] || die "no current deployment"

exec 9>"$ROOT/state/promote.lock"
flock -n 9 || die "a promotion, backup or another publish holds $ROOT/state/promote.lock; not running concurrently"

# data/ is /var/lib/middleware in the container. incoming/ is not the server's staging_dir,
# which the server empties on every start. Readable by the container's group only.
# The container owns data/, so it could swap data/incoming (or data) for a symlink to a host path
# at any moment. As in backup.sh's prune, root enters each directory once with `cd -P`, confirms
# the physical path, and then works only on `.` and names relative to it. incoming/ itself is
# root-owned 0750 (made so below, on the directory already entered), so once inside it the
# container cannot change what root writes, and a later swap of the path cannot redirect it.
incoming=$ROOT/data/incoming
cd -P -- "$ROOT/data" || die "cannot enter $ROOT/data"
[[ $(pwd -P) == "$ROOT/data" ]] || die "$ROOT/data resolves elsewhere; not staging"
mkdir -- incoming 2>/dev/null || true
cd -P -- incoming || die "cannot enter $incoming"
[[ $(pwd -P) == "$incoming" ]] || die "$incoming resolves elsewhere; not staging"
chown root:10001 . && chmod 0750 .
# A run killed by the SSM timeout skips its EXIT trap; drop such leftovers (we hold the lock).
find . -mindepth 1 -maxdepth 1 -type f -mmin +120 -delete
tmp=$(mktemp "./$app.XXXXXX")
trap 'rm -f -- "$tmp"' EXIT
chgrp 10001 "$tmp" && chmod 0640 "$tmp"

key=artifacts/$app/$release.tar.gz
aws s3api get-object --region "$region" --bucket "$bucket" --key "$key" --checksum-mode ENABLED \
  "$tmp" >/dev/null || die "download of s3://$bucket/$key failed"
got=$(sha256sum "$tmp" | cut -d' ' -f1)
[[ $got == "$sha" ]] || die "downloaded archive sha256 is $got, expected $sha"
log "downloaded s3://$bucket/$key ($(stat -c %s "$tmp") bytes), sha256 verified"

# The CLI's last JSON object on stdout is its result; tracing lines carry a timestamp.
result() {
  python3 -I -c '
import json, sys
out = None
for line in sys.stdin:
    try:
        v = json.loads(line)
    except ValueError:
        continue
    if isinstance(v, dict) and "timestamp" not in v:
        out = v
if out is None:
    sys.exit(1)
print(json.dumps(out, sort_keys=True))'
}
# One field of a container answer, which must match the field's whole shape (a Python regular
# expression; a missing or null field reads as empty). Only the expected characters pass, so no
# value can forge `state` lines in the publish record or reach a terminal as control bytes.
release_id='[A-Za-z0-9][A-Za-z0-9._-]{0,63}'
field() {
  python3 -I -c '
import json, re, sys
v = json.loads(sys.argv[1]).get(sys.argv[2])
v = "" if v is None else str(v)
if not re.fullmatch(sys.argv[3], v, re.ASCII):
    sys.exit("field " + sys.argv[2] + " has an unexpected form")
print(v)' "$1" "$2" "$3"
}
mw() { "${COMPOSE[@]}" exec -T middleware middleware "$@"; }

in_container=/var/lib/middleware/incoming/${tmp##*/}
staged=$(mw release-stage "$app" "$in_container" | result) || die "release-stage refused the archive (see the error above)"
[[ $(field "$staged" release "$release_id") == "$release" ]] || die "staged release is not $release: $staged"
[[ $(field "$staged" archive_sha256 '[0-9a-f]{64}') == "$sha" ]] || die "staged digest differs from the uploaded one"
[[ $(field "$staged" state '[a-z_]+') == validated ]] || die "release is not validated: $staged"
log "staged $staged"
echo "state staged=$app@$release"

if [[ $activate == 0 ]]; then
  echo "state activated=no"
  log "done (not activated)"
  exit 0
fi

status=$(mw release-status "$app" | result) || die "release-status failed"
version=$(field "$status" release_version '[0-9]+') || die "could not read release_version"
visibility=$(field "$status" asset_visibility '[a-z_]+') || die "could not read asset_visibility"
activated=$(mw release-activate "$app" "$release" --expected-version "$version" | result) \
  || die "activation refused (see the error above); the active release is unchanged"
log "activated $activated"
echo "state activated=$app@$release"
new_version=$(field "$activated" release_version '[0-9]+') || die "could not read the new release_version"
# Empty when no release was active before.
previous=$(field "$status" active_release "($release_id)?") || die "could not read the previous release"
echo "state release_version=$new_version"
echo "state previous=$previous"

if [[ $visibility != public ]]; then
  echo "state verified=skipped-protected"
  log "app is $visibility: anonymous requests get a sign-in redirect without x-mw-release; header check skipped"
  exit 0
fi
header=$(curl -sS -D - -o /dev/null --max-time 10 --resolve "$verify_host:443:127.0.0.1" \
  "https://$verify_host/" 2>/dev/null | tr -d '\r' | awk -F': ' 'tolower($1)=="x-mw-release"{print $2}' || true)
[[ $header == "$app@$release" ]] || die "https://$verify_host/ through Caddy serves x-mw-release '${header:-<none>}', expected $app@$release"
echo "state verified=$header"
log "done: https://$verify_host/ serves x-mw-release $header"
