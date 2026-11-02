#!/usr/bin/env bash
# Publish a frontend release archive (from `middleware pack`) to the middleware host without a
# browser session, and optionally activate it. Used by local CI and operators.
#
#   deploy/publish-frontend.sh <app> <archive.tar.gz> [--activate] [--host <app-host>]
#
#   1. reads manifest.json from the archive: its app must be <app>, its release names the key;
#   2. uploads to s3://$MW_ARTIFACT_BUCKET/artifacts/<app>/<release>.tar.gz with the publisher
#      role, create-only (If-None-Match: *) with a SHA-256 checksum S3 verifies on receipt;
#   3. runs deploy/host/stage-frontend.sh on the host through SSM (deployer role): it holds the
#      promotion lock, downloads and checks the SHA-256, stages with `middleware release-stage`,
#      and with --activate activates at the current release_version and checks
#      `x-mw-release: <app>@<release>` through Caddy for a document on --host;
#   4. with --activate on a public app, repeats the header check through public DNS.
#
# Release ids are immutable: S3 refuses to replace the key and the middleware refuses a reused
# id. If the key already exists (a retry after a failed host step), the upload is skipped and the
# host still checks the downloaded bytes against this archive's SHA-256. To activate a release
# that is already staged, use the console or the CLI's release-activate.
#
# Environment:
#   MW_INSTANCE_ID      target EC2 instance
#   MW_REGION           its region
#   MW_DEPLOYER_ROLE    role for ssm:SendCommand on that instance
#   MW_PUBLISHER_ROLE   role that may create artifacts/* in the artifact bucket
#   MW_ARTIFACT_BUCKET  the deployment's backup bucket (Terraform output backup_bucket)
#   MW_VERIFY_HOST      default for --host
# The caller's own credentials (AWS_PROFILE) are used only to assume those two roles. Publishing
# and activating change what visitors see: run it only with the operator's approval.
set -euo pipefail

cd "$(dirname "$0")/.."
die() { echo "publish-frontend: $*" >&2; exit 1; }

: "${MW_INSTANCE_ID:?}" "${MW_REGION:?}" "${MW_DEPLOYER_ROLE:?}" "${MW_PUBLISHER_ROLE:?}" "${MW_ARTIFACT_BUCKET:?}"
DNS_RE='^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$'
[[ $MW_INSTANCE_ID =~ ^i-[0-9a-f]{8,17}$ ]] || die "MW_INSTANCE_ID is not an instance ID"
[[ $MW_REGION =~ ^[a-z]{2}(-[a-z]+)+-[0-9]$ ]] || die "MW_REGION is not a region"
[[ $MW_ARTIFACT_BUCKET =~ ^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$ ]] || die "MW_ARTIFACT_BUCKET is not a bucket name"

app=${1:-}; archive=${2:-}
[[ -n $app && -n $archive ]] || die "usage: publish-frontend.sh <app> <archive.tar.gz> [--activate] [--host <app-host>]"
shift 2
activate=0; host=${MW_VERIFY_HOST:-}
while [[ $# -gt 0 ]]; do
  case $1 in
    --activate) activate=1; shift ;;
    --host) host=${2:?--host needs a value}; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done
[[ $app =~ ^[a-z][a-z0-9-]{1,39}$ ]] || die "app must match ^[a-z][a-z0-9-]{1,39}$"
[[ -f $archive && ! -L $archive ]] || die "$archive is not a regular file"
[[ $(head -c 2 "$archive" | od -An -tx1 | tr -d ' \n') == 1f8b ]] || die "$archive is not gzip (pack writes .tar.gz)"
size=$(wc -c < "$archive" | tr -d ' ')
(( size > 0 && size <= 1073741824 )) || die "archive is empty or over the 1 GiB upload limit"
if [[ $activate == 1 ]]; then
  [[ $host =~ $DNS_RE ]] || die "--activate needs --host (or MW_VERIFY_HOST): the app's DNS name"
else
  [[ -z $host || $host =~ $DNS_RE ]] || die "--host must be a DNS name"
  host=${host:-unused.invalid}
fi

# The release id comes from the archive's own manifest, so the S3 key and the staged release agree.
manifest=$(tar -xOzf "$archive" manifest.json 2>/dev/null | head -c 33554432) \
  || die "archive has no readable manifest.json at its root"
read -r m_app release < <(python3 -I -c '
import json, sys
m = json.loads(sys.stdin.read())
print(m.get("app", ""), m.get("release", ""))' <<<"$manifest") || die "manifest.json is not valid JSON"
[[ $m_app == "$app" ]] || die "manifest names app '$m_app', not '$app'"
[[ $release =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]] || die "manifest release id '$release' is not valid"

sha_hex=$(shasum -a 256 "$archive" | cut -d' ' -f1)
sha_b64=$(openssl dgst -sha256 -binary "$archive" | base64)
key=artifacts/$app/$release.tar.gz
echo "publish-frontend: $app@$release ($size bytes, sha256 $sha_hex)"

# Short-lived credentials for each role, used through wrappers so they never mix. They last
# 15 minutes and the host step can be polled for 32, so refresh() takes new ones for both roles
# once they are 10 minutes old (as promote.sh does). Call it in this shell, not in $(...).
assume() {
  aws sts assume-role --role-arn "$1" --role-session-name "publish-frontend-$(date -u +%Y%m%dT%H%M%SZ)" \
    --duration-seconds 900 --query 'Credentials.[AccessKeyId,SecretAccessKey,SessionToken]' --output text
}
assumed_at=0
refresh() {
  [[ -n ${d_st:-} ]] && (( $(date +%s) - assumed_at < 600 )) && return 0
  d_st="" p_st=""
  read -r p_ak p_sk p_st < <(assume "$MW_PUBLISHER_ROLE") || true
  read -r d_ak d_sk d_st < <(assume "$MW_DEPLOYER_ROLE") || true
  [[ -n $d_st && -n $p_st ]] || die "could not assume the publisher and deployer roles${cmd_id:+; SSM command $cmd_id may still be running on the host}"
  assumed_at=$(date +%s)
}
cmd_id=""
refresh
# export is a builtin, so the temporary keys never appear in any process argv (ps).
# shellcheck disable=SC2030,SC2031 # the subshell keeps the keys out of the parent on purpose
as_publisher() { ( unset AWS_PROFILE; export AWS_ACCESS_KEY_ID="$p_ak" AWS_SECRET_ACCESS_KEY="$p_sk" AWS_SESSION_TOKEN="$p_st" AWS_REGION="$MW_REGION"; exec "$@" ); }
# shellcheck disable=SC2030,SC2031 # the subshell keeps the keys out of the parent on purpose
as_deployer() { ( unset AWS_PROFILE; export AWS_ACCESS_KEY_ID="$d_ak" AWS_SECRET_ACCESS_KEY="$d_sk" AWS_SESSION_TOKEN="$d_st" AWS_REGION="$MW_REGION"; exec "$@" ); }

err=$(mktemp); trap 'rm -f "$err"' EXIT
if got=$(as_publisher aws s3api put-object --bucket "$MW_ARTIFACT_BUCKET" --key "$key" --body "$archive" \
    --if-none-match '*' --checksum-algorithm SHA256 --checksum-sha256 "$sha_b64" \
    --query ChecksumSHA256 --output text 2>"$err"); then
  [[ $got == "$sha_b64" ]] || die "S3 checksum is $got, expected $sha_b64"
  echo "publish-frontend: uploaded s3://$MW_ARTIFACT_BUCKET/$key"
elif grep -q PreconditionFailed "$err"; then
  echo "publish-frontend: s3://$MW_ARTIFACT_BUCKET/$key already exists; the host checks its sha256"
else
  cat "$err" >&2; die "upload failed"
fi

args="'$app' '$release' '$MW_ARTIFACT_BUCKET' '$MW_REGION' '$sha_hex' '$activate' '$host'"
command="set -euo pipefail; echo '$(base64 < deploy/host/stage-frontend.sh | tr -d '\n')' | base64 -d > /run/mw-stage-frontend.sh; bash /run/mw-stage-frontend.sh $args"
(( ${#command} < 48000 )) || die "command too large for SSM (${#command} bytes)"
params=$(python3 -I -c 'import json,sys; print(json.dumps({"commands":[sys.argv[1]],"executionTimeout":["1800"]}))' "$command")
refresh
cmd_id=$(as_deployer aws ssm send-command --instance-ids "$MW_INSTANCE_ID" --document-name AWS-RunShellScript \
  --comment "middleware frontend $app@$release" --timeout-seconds 120 --parameters "$params" \
  --query 'Command.CommandId' --output text)
echo "publish-frontend: SSM command $cmd_id sent to $MW_INSTANCE_ID"

status=Pending
for _ in $(seq 1 240); do
  refresh
  status=$(as_deployer aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$MW_INSTANCE_ID" \
    --query Status --output text 2>/dev/null || echo Pending)
  case $status in Pending|InProgress|Delayed) sleep 8 ;; *) break ;; esac
done
refresh
out=$(as_deployer aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$MW_INSTANCE_ID" \
  --query '[StandardOutputContent,StandardErrorContent]' --output text)
printf '%s\n' "$out"
[[ $status == Success ]] || die "host reported $status"

state() { sed -n "s/^state $1=//p" <<<"$out" | tail -n1; }
[[ $(state staged) == "$app@$release" ]] || die "host did not report the staged release"
verified=$(state verified)
if [[ $activate == 1 && $verified == "$app@$release" ]]; then
  # Independent check from outside the host, through public DNS.
  public=$(curl -sS -D - -o /dev/null --max-time 15 "https://$host/" 2>/dev/null | tr -d '\r' \
    | awk -F': ' 'tolower($1)=="x-mw-release"{print $2}' || true)
  [[ $public == "$app@$release" ]] || die "public x-mw-release '${public:-<none>}' differs from $app@$release"
  echo "publish-frontend: public https://$host/ serves x-mw-release $public"
fi
printf '{"published_at":"%s","app":"%s","release":"%s","archive_sha256":"%s","key":"%s","activated":%s,"release_version":"%s","previous":"%s","verified":"%s"}\n' \
  "$(date -u +%FT%TZ)" "$app" "$release" "$sha_hex" "$key" "$([[ $activate == 1 ]] && echo true || echo false)" \
  "$(state release_version)" "$(state previous)" "${verified:-}"
