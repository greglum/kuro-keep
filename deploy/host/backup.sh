#!/usr/bin/env bash
# Runs ON THE HOST as root. Writes one recovery set and copies it off the host:
#   1. `middleware backup` inside the running container, then `middleware verify-backup`;
#   2. each file to s3://$BACKUP_BUCKET/backups/<UTC stamp>/ with If-None-Match: * (create only)
#      and a SHA-256 checksum S3 verifies on receipt;
#   3. the BackupSucceeded metric that the freshness alarm watches.
# Any failure exits non-zero and skips the metric. Called daily by mw-backup.timer, and by
# apply-release.sh (holding the promotion lock, MW_LOCK_HELD=1) before a schema change.
#
# site.env must set BACKUP_BUCKET and BACKUP_REGION.
set -euo pipefail

ROOT=/srv/middleware
die() { echo "backup: $*" >&2; exit 1; }
setting() { sed -n "s/^$1=//p" "$ROOT/site.env" | tail -n1; }

bucket=$(setting BACKUP_BUCKET)
region=$(setting BACKUP_REGION)
[[ -n $bucket && -n $region ]] || die "set BACKUP_BUCKET and BACKUP_REGION in $ROOT/site.env"

if [[ -z ${MW_LOCK_HELD:-} ]]; then
  exec 9>"$ROOT/state/promote.lock"
  flock -n 9 || die "a promotion or another backup holds the lock; not running concurrently"
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
in_container=/var/lib/middleware/backups/$stamp
local_dir=$ROOT/data/backups/$stamp
compose=(docker compose --project-directory "$ROOT" -f "$ROOT/current/compose.yaml")

# The single quotes are intended: "$1" expands inside the container's shell, not here.
# shellcheck disable=SC2016
"${compose[@]}" exec -T middleware sh -c \
  'middleware backup "$1" && middleware verify-backup "$1"' sh "$in_container" \
  || die "backup or its verification failed; nothing uploaded"

for f in recovery-manifest.json control.dump artifacts.tar; do
  [[ -s $local_dir/$f ]] || die "missing $local_dir/$f"
  sum=$(openssl dgst -sha256 -binary "$local_dir/$f" | base64)
  got=$(aws s3api put-object --region "$region" --bucket "$bucket" \
    --key "backups/$stamp/$f" --body "$local_dir/$f" --if-none-match '*' \
    --checksum-algorithm SHA256 --checksum-sha256 "$sum" \
    --query ChecksumSHA256 --output text) || die "upload of $f failed"
  [[ $got == "$sum" ]] || die "S3 checksum for $f is $got, expected $sum"
done

aws cloudwatch put-metric-data --region "$region" --namespace Middleware \
  --metric-name BackupSucceeded --value 1 || die "uploaded, but the freshness metric failed"

# Keep the two newest sets on the host; S3 holds the history.
find "$ROOT/data/backups" -mindepth 1 -maxdepth 1 -type d | sort | head -n -2 | xargs -r rm -rf --
echo "backup: s3://$bucket/backups/$stamp verified and uploaded"
