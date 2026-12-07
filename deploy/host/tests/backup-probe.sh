#!/usr/bin/env bash
# Offline probe for the host backup cap, S3 upload order and cleanup.
# On macOS, use Homebrew bash and coreutils. Use GNU findutils when installed.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/backup-probe.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
WORK=$(cd "$WORK" && pwd -P)
export LC_ALL=C
for prefix in /opt/homebrew /usr/local; do
  for formula in coreutils findutils; do
    gnubin=$prefix/opt/$formula/libexec/gnubin
    [[ ! -d $gnubin ]] || export PATH="$gnubin:$PATH"
  done
done

STUBS=$WORK/stubs
export PROBE_HEAD
PROBE_HEAD=$(command -v head)
export PROBE_FIXTURES=$WORK/fixtures
mkdir -p "$STUBS" "$PROBE_FIXTURES"
printf '%0150d' 0 > "$PROBE_FIXTURES/artifacts.tar"
printf 'fake pg_dump\n' > "$PROBE_FIXTURES/control.dump"
printf '{"test":true}\n' > "$PROBE_FIXTURES/recovery-manifest.json"

cat > "$STUBS/docker" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
shift 5  # compose --project-directory ROOT -f FILE
target=${!#}
local_path=$KUROKEEP_ROOT/data/${target#/var/lib/middleware/}
case "$*" in
  'exec -T middleware sh -c '*" sh backup $target")
    mkdir "$local_path"
    cp "$PROBE_FIXTURES/artifacts.tar" "$PROBE_FIXTURES/recovery-manifest.json" "$local_path/"
    printf 'snapshot 00000003-0000002A-1 mw_control\n'
    read -r answer
    [[ $answer == done ]]
    ;;
  'exec -T postgres pg_dump '*) cat "$PROBE_FIXTURES/control.dump" ;;
  'exec -T middleware sh -c '*" sh $target")
    cat > "$local_path"
    ;;
  'exec -T middleware sh -c '*" sh verify-backup $target")
    for file in artifacts.tar control.dump recovery-manifest.json; do
      cmp -s "$local_path/$file" "$PROBE_FIXTURES/$file"
    done
    ;;
  "exec -T middleware cat -- $target") cat "$local_path" ;;
  *) printf 'unexpected docker call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
cat > "$STUBS/aws" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  's3api put-object')
    key=$8 body=${10}
    file=${key##*/}
    printf 'aws s3api put-object %s\n' "$file" >> "$PROBE_CALLS"
    [[ $key == backups/* && -d $KUROKEEP_ROOT/data/${key%/*} ]]
    cmp -s "$PROBE_FIXTURES/$file" "$body"
    checksum=$(openssl dgst -sha256 -binary "$PROBE_FIXTURES/$file" | base64)
    [[ $* == "s3api put-object --region us-east-1 --bucket probe-bucket --key $key --body $body --if-none-match * --checksum-algorithm SHA256 --checksum-sha256 $checksum --query ChecksumSHA256 --output text" ]]
    [[ $file != "$PROBE_FAIL_UPLOAD" ]] || exit 1
    printf '%s\n' "$checksum"
    ;;
  'cloudwatch put-metric-data')
    printf 'aws %s\n' "$*" >> "$PROBE_CALLS"
    [[ $* == 'cloudwatch put-metric-data --region us-east-1 --namespace Middleware --metric-name BackupSucceeded --value 1' ]]
    ;;
  *) printf 'unexpected aws call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
cat > "$STUBS/df" <<'EOF'
#!/usr/bin/env bash
printf 'Avail\n%s\n' "$PROBE_AVAIL"
EOF
cat > "$STUBS/head" <<'EOF'
#!/usr/bin/env bash
if [[ $1 == -c ]]; then
  printf 'head -c %s\n' "$2" >> "$PROBE_CALLS"
fi
exec "$PROBE_HEAD" "$@"
EOF
chmod +x "$STUBS"/*

KEEP=20000103T000000Z
fail() {
  printf 'FAIL %s: %s\n  rc=%s\n  output:\n%s\n  calls:\n' "$CASE" "$1" "$RC" "$OUT" >&2
  cat "$CALLS" >&2
  exit 1
}
run_case() {
  CASE=$1 ROOT=$WORK/$1 CALLS=$WORK/$1.calls
  mkdir -p "$ROOT/state/backup-upload.stale0" "$ROOT/data/backups/"{20000101T000000Z,20000102T000000Z,"$KEEP"}
  printf 'BACKUP_BUCKET=probe-bucket\nBACKUP_REGION=us-east-1\n' > "$ROOT/site.env"
  : > "$CALLS"
  if OUT=$(env -u KUROKEEP_COMPOSE -u MW_COMPOSE PATH="$STUBS:$PATH" KUROKEEP_ROOT="$ROOT" \
    KUROKEEP_BACKUP_DEADLINE=1 KUROKEEP_LOCK_HELD=1 PROBE_CALLS="$CALLS" PROBE_AVAIL="$2" \
    PROBE_FAIL_UPLOAD="${3:-}" bash "$HERE/../backup.sh" 2>&1); then
    RC=0
  else
    RC=$?
  fi
  if compgen -G "$ROOT/state/backup-upload.*" >/dev/null; then
    fail "upload staging directory was left behind"
  fi
}

run_case happy-path 20000000000
[[ $RC -eq 0 ]] || fail "expected backup to succeed"
diff -u - "$CALLS" <<'EOF' || fail "expected 5 GB cap, ordered create-only uploads and success metric"
head -c 5000000001
aws s3api put-object artifacts.tar
head -c 5000000001
aws s3api put-object control.dump
head -c 5000000001
aws s3api put-object recovery-manifest.json
aws cloudwatch put-metric-data --region us-east-1 --namespace Middleware --metric-name BackupSucceeded --value 1
EOF
sets=("$ROOT/data/backups/"*)
[[ ${#sets[@]} -eq 2 && ${sets[0]} == "$ROOT/data/backups/$KEEP" && -d ${sets[1]} ]] \
  || fail "expected only the two newest local sets"
echo "ok   5 GB cap, ordered uploads, success metric and pruning"

run_case oversized-artifacts 200
[[ $RC -ne 0 && $OUT == *"artifacts.tar is larger than 100 bytes"* ]] || fail "expected cap rejection"
diff -u - "$CALLS" <<'EOF' || fail "expected no uploads or metric"
head -c 101
EOF
echo "ok   oversized artifacts stop the backup before any upload"

run_case failed-upload 20000000000 control.dump
[[ $RC -ne 0 && $OUT == *"upload of control.dump failed"* ]] || fail "expected upload failure"
diff -u - "$CALLS" <<'EOF' || fail "expected no manifest upload or metric after dump upload failed"
head -c 5000000001
aws s3api put-object artifacts.tar
head -c 5000000001
aws s3api put-object control.dump
EOF
echo "ok   failed dump upload stops the backup before the manifest and metric"
echo "backup-probe: all cases passed"
