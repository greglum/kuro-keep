#!/usr/bin/env bash
# Promote a published image digest to the host, or roll back to the previous one, through SSM
# Run Command. The host script (deploy/host/apply-release.sh) holds an exclusive lock, so a
# second promotion is refused rather than queued; this script never clears a lock.
#
#   deploy/promote.sh promote <registry/repo@sha256:...> [--config file] [--site-env file]
#   deploy/promote.sh rollback
#
# Environment:
#   MW_INSTANCE_ID     target EC2 instance
#   MW_REGION          its region
#   MW_VERIFY_HOST     public host checked after the swap (readyz and x-mw-release)
#   MW_DEPLOYER_ROLE   role for ssm:SendCommand on that instance
#   MW_PUBLISHER_ROLE  role that moves the keep-current-*/keep-prev-* registry tags
#   MW_RELEASES_LOCK   digest lock file (default deploy/releases.lock)
# The caller's own credentials (AWS_PROFILE) are used only to assume those two roles.
#
# After a successful run the current and previous digests carry keep-current-<digest12> and
# keep-prev-<digest12>, which the registry lifecycle never expires, and older keep-current/
# keep-prev tags are removed. Deployment is an authorized, serialized operation: run it only with
# the operator's approval for this target. Only digest references are accepted.
set -euo pipefail

cd "$(dirname "$0")/.."
die() { echo "promote: $*" >&2; exit 1; }

: "${MW_INSTANCE_ID:?}" "${MW_REGION:?}" "${MW_VERIFY_HOST:?}" "${MW_DEPLOYER_ROLE:?}" "${MW_PUBLISHER_ROLE:?}"
IMAGE_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+@sha256:[0-9a-f]{64}$'
[[ $MW_INSTANCE_ID =~ ^i-[0-9a-f]{8,17}$ ]] || die "MW_INSTANCE_ID is not an instance ID"
[[ $MW_VERIFY_HOST =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] \
  || die "MW_VERIFY_HOST must be a DNS name"
lock=${MW_RELEASES_LOCK:-deploy/releases.lock}

mode=${1:-}; shift || true
image=""; config=""; site_env=""
case $mode in
  promote) image=${1:-}; shift || true ;;
  rollback) ;;
  *) die "usage: promote.sh promote <image@sha256:...> [--config f] [--site-env f] | rollback" ;;
esac
while [[ $# -gt 0 ]]; do
  case $1 in
    --config) config=${2:?}; shift 2 ;;
    --site-env) site_env=${2:?}; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done
if [[ $mode == promote ]]; then
  [[ $image =~ $IMAGE_RE ]] || die "pass a registry reference pinned by digest (repo@sha256:...), not a tag"
  grep -qF "\"image\":\"$image\"" "$lock" 2>/dev/null || die "$image is not in $lock; publish it first"
fi

# Short-lived credentials for each role, used through wrappers so they never mix. They last
# 15 minutes and a promotion can take 30 (a backup before a schema change), so refresh() takes new
# ones for both roles once they are 10 minutes old. Call it in this shell, not in $(...).
assume() {
  aws sts assume-role --role-arn "$1" --role-session-name "promote-$(date -u +%Y%m%dT%H%M%SZ)" \
    --duration-seconds 900 --query 'Credentials.[AccessKeyId,SecretAccessKey,SessionToken]' --output text
}
assumed_at=0
refresh() {
  [[ -n ${d_st:-} ]] && (( $(date +%s) - assumed_at < 600 )) && return 0
  d_st="" p_st=""
  read -r d_ak d_sk d_st < <(assume "$MW_DEPLOYER_ROLE") || true
  read -r p_ak p_sk p_st < <(assume "$MW_PUBLISHER_ROLE") || true
  [[ -n $d_st && -n $p_st ]] || die "could not assume the deployer and publisher roles${cmd_id:+; SSM command $cmd_id may still be running on the host}"
  assumed_at=$(date +%s)
}
cmd_id=""
refresh
# export is a builtin, so the temporary keys never appear in any process argv (ps).
# shellcheck disable=SC2030,SC2031 # the subshell keeps the keys out of the parent on purpose
as_deployer() { ( unset AWS_PROFILE; export AWS_ACCESS_KEY_ID="$d_ak" AWS_SECRET_ACCESS_KEY="$d_sk" AWS_SESSION_TOKEN="$d_st" AWS_REGION="$MW_REGION"; exec "$@" ); }
# shellcheck disable=SC2030,SC2031 # the subshell keeps the keys out of the parent on purpose
as_publisher() { ( unset AWS_PROFILE; export AWS_ACCESS_KEY_ID="$p_ak" AWS_SECRET_ACCESS_KEY="$p_sk" AWS_SESSION_TOKEN="$p_st" AWS_REGION="$MW_REGION"; exec "$@" ); }

b64() { base64 < "$1" | tr -d '\n'; }
envs=""
[[ -n $config ]] && envs+="export MW_CONFIG_B64=$(b64 "$config"); "
[[ -n $site_env ]] && envs+="export MW_SITE_ENV_B64=$(b64 "$site_env"); "
if [[ $mode == promote ]]; then args="promote '$image' '$MW_VERIFY_HOST'"; else args="rollback '$MW_VERIFY_HOST'"; fi
command="set -euo pipefail; ${envs}echo '$(b64 deploy/host/apply-release.sh)' | base64 -d > /run/mw-apply-release.sh; bash /run/mw-apply-release.sh $args"
# SSM documents are limited to 64 KB; the parameter limit is not documented, so stay well under.
(( ${#command} < 48000 )) || die "command too large for SSM (${#command} bytes)"

params=$(python3 -I -c 'import json,sys; print(json.dumps({"commands":[sys.argv[1]],"executionTimeout":["1800"]}))' "$command")
cmd_id=$(as_deployer aws ssm send-command --instance-ids "$MW_INSTANCE_ID" --document-name AWS-RunShellScript \
  --comment "middleware $mode" --timeout-seconds 120 --parameters "$params" \
  --query 'Command.CommandId' --output text)
echo "promote: SSM command $cmd_id sent to $MW_INSTANCE_ID"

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
[[ $status == Success ]] || die "host reported $status (the host restored the previous release if it had one, or stopped the stack after a schema change: see its output above)"

state() { sed -n "s/^state $1=//p" <<<"$out" | tail -n1; }
current=$(state current); previous=$(state previous); host_release=$(state release)
[[ $current =~ $IMAGE_RE ]] || die "host did not report its current image"

# Protect the active and rollback digests from the registry lifecycle; drop older keep tags.
keep_tag() { local d=${2##*@}; echo "keep-$1-${d:7:12}"; }
tag_image() { # $1 = kind (current|prev), $2 = image reference
  local repo=${2#*/}; repo=${repo%@*}; local digest=${2##*@} tag; tag=$(keep_tag "$1" "$2")
  local have; have=$(as_publisher aws ecr describe-images --repository-name "$repo" --image-ids "imageTag=$tag" \
    --query 'imageDetails[0].imageDigest' --output text 2>/dev/null || true)
  [[ $have == "$digest" ]] && return 0
  local manifest type
  manifest=$(as_publisher aws ecr batch-get-image --repository-name "$repo" --image-ids "imageDigest=$digest" \
    --query 'images[0].imageManifest' --output text)
  type=$(as_publisher aws ecr batch-get-image --repository-name "$repo" --image-ids "imageDigest=$digest" \
    --query 'images[0].imageManifestMediaType' --output text)
  as_publisher aws ecr put-image --repository-name "$repo" --image-tag "$tag" \
    --image-manifest "$manifest" --image-manifest-media-type "$type" >/dev/null
}
repo=${current#*/}; repo=${repo%@*}
wanted=("$(keep_tag current "$current")")
tag_image current "$current" || die "promoted, but tagging $current keep-current failed: tag it by hand"
if [[ $previous =~ $IMAGE_RE ]]; then
  wanted+=("$(keep_tag prev "$previous")")
  tag_image prev "$previous" || die "promoted, but tagging $previous keep-prev failed: tag it by hand"
fi
stale=$(as_publisher aws ecr list-images --repository-name "$repo" --filter tagStatus=TAGGED \
  --query 'imageIds[].imageTag' --output text | tr '\t' '\n' | grep -E '^keep-(current|prev)-' || true)
for t in $stale; do
  [[ " ${wanted[*]} " == *" $t "* ]] && continue
  as_publisher aws ecr batch-delete-image --repository-name "$repo" --image-ids "imageTag=$t" >/dev/null \
    || echo "promote: could not remove stale tag $t (harmless; it only keeps an image longer)" >&2
done
echo "promote: protected ${wanted[*]}"

# Independent check from outside the host, through public DNS.
code=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 15 "https://$MW_VERIFY_HOST/readyz" 2>/dev/null || true)
[[ $code == 200 ]] || die "public readyz returned ${code:-no response}"
release=$(curl -sS -D - -o /dev/null --max-time 15 "https://$MW_VERIFY_HOST/" 2>/dev/null | tr -d '\r' \
  | awk -F': ' 'tolower($1)=="x-mw-release"{print $2}' || true)
[[ $release == "$host_release" ]] || die "public x-mw-release '$release' differs from the host's '$host_release'"
echo "promote: public readyz=200 x-mw-release=${release:-<none>}"
printf '{"promoted_at":"%s","mode":"%s","instance":"%s","image":"%s","previous":"%s","verified_host":"%s","x_mw_release":"%s"}\n' \
  "$(date -u +%FT%TZ)" "$mode" "$MW_INSTANCE_ID" "$current" "$previous" "$MW_VERIFY_HOST" "$release" >> "$lock"
