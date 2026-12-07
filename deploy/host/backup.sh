#!/usr/bin/env bash
# Runs ON THE HOST as root. Writes one recovery set and copies it off the host:
#   1. `recovery.sh set`: `kurokeep backup` in the running container with pg_dump from the
#      postgres container, then `kurokeep verify-backup`;
#   2. each file to s3://$BACKUP_BUCKET/backups/<UTC stamp>/ with If-None-Match: * (create only)
#      and a SHA-256 checksum S3 verifies on receipt;
#   3. the BackupSucceeded metric that the freshness alarm watches.
# Any failure before the metric exits non-zero and skips it; a refused prune after the metric
# exits non-zero with the set already uploaded. Called daily by mw-backup.timer, and by
# apply-release.sh (holding the promotion lock, KUROKEEP_LOCK_HELD=1 / MW_LOCK_HELD=1) before a schema change.
#
# site.env must set BACKUP_BUCKET and BACKUP_REGION.
set -euo pipefail

# A hung dump, container read or upload must not hold the promotion lock forever: the whole run
# stops after 30 minutes. Kept here, not in the systemd unit, so changing it ships with a release
# instead of replacing the instance (user data changes replace it).
if [[ -z ${KUROKEEP_BACKUP_DEADLINE:-${MW_BACKUP_DEADLINE:-}} ]]; then
  KUROKEEP_BACKUP_DEADLINE=1 MW_BACKUP_DEADLINE=1 exec timeout --kill-after=60 30m bash "$0" "$@"
fi

# `timeout` ends the run with SIGTERM (SIGKILL 60 s later). Bash may skip the EXIT trap on a fatal
# signal, so turn TERM and INT into an ordinary exit and the copy below is removed.
trap 'exit 143' TERM
trap 'exit 130' INT

ROOT=${KUROKEEP_ROOT:-${MW_ROOT:-/srv/middleware}}
die() { echo "backup: $*" >&2; exit 1; }
setting() { sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1; }

bucket=$(setting BACKUP_BUCKET)
region=$(setting BACKUP_REGION)
[[ -n $bucket && -n $region ]] || die "set BACKUP_BUCKET and BACKUP_REGION in $ROOT/site.env"

if [[ -z ${KUROKEEP_LOCK_HELD:-${MW_LOCK_HELD:-}} ]]; then
  exec 9>"$ROOT/state/promote.lock"
  flock -n 9 || die "a promotion or another backup holds the lock; not running concurrently"
fi

# A run killed outright (SIGKILL) leaves its copy behind; with the lock held no other run owns
# one. `state/` is root-only, and only real directories named like mktemp's are removed.
find "$ROOT/state" -mindepth 1 -maxdepth 1 -type d -name 'backup-upload.??????' -print0 \
  | xargs -0r rm -rf --

stamp=$(date -u +%Y%m%dT%H%M%SZ)
in_container=/var/lib/middleware/backups/$stamp
compose=(docker compose --project-directory "$ROOT" -f "$ROOT/current/compose.yaml")

KUROKEEP_LOCK_HELD=1 MW_LOCK_HELD=1 bash "$(dirname "$0")/recovery.sh" set "$in_container" \
  || die "backup or its verification failed; nothing uploaded"

# The container user writes the set, so on the host any of its files could be a symlink to a
# root-only host file by the time root reads it. Root therefore never opens the set on the
# host: each file is read through the container (`cat` runs as the container user, so a symlink
# resolves inside the container's filesystem and its permissions) into a root-only directory,
# and only that copy is checked, hashed and uploaded. The copy sits on the data volume, not
# /tmp, because artifacts.tar can be larger than the tmpfs.
# The container controls what `cat` returns (a link to /dev/zero reads forever), so each copy is
# capped at half the free space on the data volume, at most 5 GB (5,000,000,000 bytes,
# S3's single PutObject limit). Upload the manifest last so it marks a complete set.
copy=$(mktemp -d "$ROOT/state/backup-upload.XXXXXX")
trap 'rm -rf -- "$copy"' EXIT
for f in artifacts.tar control.dump recovery-manifest.json; do
  avail=$(df --output=avail -B1 "$copy" | tail -n1)
  cap=$(( avail / 2 < 5000000000 ? avail / 2 : 5000000000 ))
  if ! "${compose[@]}" exec -T middleware cat -- "$in_container/$f" </dev/null \
    | head -c $((cap + 1)) >"$copy/$f"; then
    (( $(stat -c %s "$copy/$f") <= cap )) || die "$f is larger than $cap bytes; nothing more uploaded"
    die "cannot read $f through the container"
  fi
  (( $(stat -c %s "$copy/$f") <= cap )) || die "$f is larger than $cap bytes; nothing more uploaded"
  [[ -s $copy/$f ]] || die "$f is empty"
  sum=$(openssl dgst -sha256 -binary "$copy/$f" | base64)
  got=$(aws s3api put-object --region "$region" --bucket "$bucket" \
    --key "backups/$stamp/$f" --body "$copy/$f" --if-none-match '*' \
    --checksum-algorithm SHA256 --checksum-sha256 "$sum" \
    --query ChecksumSHA256 --output text) || die "upload of $f failed"
  [[ $got == "$sum" ]] || die "S3 checksum for $f is $got, expected $sum"
  rm -f -- "$copy/$f"
done

aws cloudwatch put-metric-data --region "$region" --namespace Middleware \
  --metric-name BackupSucceeded --value 1 || die "uploaded, but the freshness metric failed"

# Keep the two newest sets on the host; S3 holds the history. The container owns data/, so it
# could swap data/backups (or data) for a symlink to a host path at any moment. The prune
# therefore refuses a symlink, enters the directory once, confirms the physical path, and then
# works only on names relative to that directory: a later swap of the path cannot redirect it.
# Only real directories (not symlinks) named exactly like a stamp are pruned, names travel
# NUL-separated, and `rm -rf` never follows a symlink it meets inside.
backups=$ROOT/data/backups
(
  [[ -d $backups && ! -L $backups ]] || die "$backups is missing or a symlink; not pruning"
  cd -P -- "$backups" || die "cannot enter $backups; not pruning"
  [[ $(pwd -P) == "$backups" ]] || die "$backups resolves elsewhere; not pruning"
  find . -mindepth 1 -maxdepth 1 -type d \
    -name '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9]Z' -print0 \
    | sort -z | head -z -n -2 | xargs -0r rm -rf --
)
echo "backup: s3://$bucket/backups/$stamp verified and uploaded"
