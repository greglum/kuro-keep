#!/usr/bin/env bash
# Runs ON THE HOST (as root, through SSM Run Command from deploy/promote.sh). Promotes one image
# digest, or rolls back to the previous one, under an exclusive lock.
#
#   apply-release.sh promote <registry/repo@sha256:...> <verify-host>
#   apply-release.sh rollback <verify-host>
#
# Optional inputs:
# The base64 files are staged as *.next. Their legacy MW_* aliases still work.
#   KUROKEEP_CONFIG_B64    new config/middleware.toml
#   KUROKEEP_SITE_ENV_B64  new site.env (hostnames, ACME email, backup bucket; no secrets)
#   KUROKEEP_AUTO_UPDATE  skip the current digest and refuse rejected digests when set to 1
#
# Layout under /srv/middleware: see docs/OPERATIONS.md. State files:
#   state/current, state/previous  image references (previous = where a rollback goes)
#   state/rejected                 images rolled away from or failed during automatic promotion
#   state/history                  one line per run
#   state/promote.lock             flock, held for the whole run, released when the process exits
#
# Nothing here clears a lock, skips a health check or continues after a failed step.
set -euo pipefail

# KUROKEEP_ROOT (legacy MW_ROOT) exists only for deploy/host/tests/apply-release-probe.sh; production never sets it.
ROOT=${KUROKEEP_ROOT:-${MW_ROOT:-/srv/middleware}}
STATE=$ROOT/state
COMPOSE=(docker compose --project-directory "$ROOT" -f "$ROOT/current/compose.yaml")
IMAGE_RE='^[a-z0-9.-]+(:[0-9]+)?/[a-z0-9._/-]+@sha256:[0-9a-f]{64}$'

die() { echo "apply-release: $*" >&2; exit 1; }
log() { echo "apply-release: $*"; }

while IFS= read -r name; do
  [[ -z $name ]] || die "retired environment variable $name is no longer supported; rename to KUROKEEP_*"
done < <(compgen -e KUROGATE_ || true)

mode=${1:-}
case $mode in
  promote) image=${2:-}; verify_host=${3:-} ;;
  rollback) verify_host=${2:-}; image=$(cat "$STATE/previous" 2>/dev/null || true)
            [[ -n $image ]] || die "no previous image recorded; promote an explicit digest instead" ;;
  *) die "usage: apply-release.sh promote <image@sha256:...> <verify-host> | rollback <verify-host>" ;;
esac
[[ $image =~ $IMAGE_RE ]] || die "image must be a registry reference pinned by digest, got: ${image:-<empty>}"
[[ $verify_host =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] \
  || die "verify host must be a DNS name"
auto_update=${KUROKEEP_AUTO_UPDATE:-0}
[[ $auto_update == 0 || $auto_update == 1 ]] || die "KUROKEEP_AUTO_UPDATE must be 0 or 1, got: $auto_update"

install -d -m 0750 "$STATE" "$ROOT/releases"
exec 9>"$STATE/promote.lock"
flock -n 9 || die "another promotion or backup holds $STATE/promote.lock; refusing to run concurrently"
[[ ! -f $ROOT/.env.failed ]] || die "$ROOT/.env.failed exists after a failed schema promotion; restore per RECOVERY.md before promoting"

digest=${image##*@}
registry=${image%%/*}
current=$(cat "$STATE/current" 2>/dev/null || true)
if [[ $mode == promote && $auto_update == 1 ]]; then
  if [[ -n $current && $current == "$image" ]]; then
    log "up to date ($image)"; exit 0
  fi
  if [[ -f $STATE/rejected ]] && grep -qxF "$image" "$STATE/rejected"; then
    die "$image is listed in $STATE/rejected; promote manually if intentional"
  fi
fi
# Once a host runs an image, later images come from the same registry; moving registries is a
# deliberate host change (edit state/current), not a promote argument.
if [[ -n $current && $registry != "${current%%/*}" ]]; then
  die "image registry $registry differs from the running image's ${current%%/*}"
fi
if [[ $mode == rollback ]]; then
  [[ $image != "$current" ]] || die "already running the previous image; promote an explicit digest"
  grep -qxF "$image" "$STATE/rejected" 2>/dev/null && die "$image was rolled away from before; promote an explicit digest"
fi
log "mode=$mode image=$image current=${current:-none}"

# 1. Pull by digest. The ECR credential helper uses the instance role; no password is stored.
if [[ $registry == *.dkr.ecr.*.amazonaws.com ]]; then
  export DOCKER_CONFIG=/etc/middleware/docker
  install -d -m 0700 "$DOCKER_CONFIG"
  printf '{"credHelpers":{"%s":"ecr-login"}}\n' "$registry" > "$DOCKER_CONFIG/config.json"
fi
host_arch() {
  case $(uname -m) in
    arm64|aarch64) echo linux/arm64 ;;
    x86_64|amd64) echo linux/amd64 ;;
    *) die "unsupported host architecture: $(uname -m); set KUROKEEP_PLATFORM" ;;
  esac
}
platform=${KUROKEEP_PLATFORM:-${MW_PLATFORM:-$(host_arch)}}
docker pull --quiet --platform "$platform" "$image" >/dev/null || die "pull failed"
docker image inspect --format '{{json .RepoDigests}}' "$image" | grep -q "$digest" \
  || die "pulled image does not carry digest $digest"
arch=$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image")
[[ $arch == "$platform" ]] || die "image platform is $arch, expected $platform"
schema() {
  local s
  s=$(docker image inspect --format '{{index .Config.Labels "io.kurokeep.schema"}}' "$1" 2>/dev/null || true)
  if [[ -z $s || $s == '<no value>' ]]; then
    s=$(docker image inspect --format '{{index .Config.Labels "io.middleware.schema"}}' "$1" 2>/dev/null || true)
  fi
  [[ $s == '<no value>' ]] && s=""
  printf '%s' "$s"
}
new_schema=$(schema "$image")
[[ -n $new_schema ]] || die "image has no io.kurokeep.schema (or io.middleware.schema) label (build it with deploy/publish.sh)"

# 2. Extract the deploy files that travel with this image.
release_dir=$ROOT/releases/${digest#sha256:}
if [[ ! -d $release_dir ]]; then
  tmp=$(mktemp -d "$ROOT/releases/.extract.XXXXXX")
  cid=$(docker create "$image") || die "cannot create a container from $image"
  if ! docker cp "$cid:/app/deploy/runtime/." "$tmp/"; then
    docker rm "$cid" >/dev/null || true; rm -rf "$tmp"; die "cannot copy deploy files out of $image"
  fi
  docker rm "$cid" >/dev/null || die "cannot remove the extraction container $cid"
  chmod -R go-w "$tmp"
  mv "$tmp" "$release_dir"
fi

# 3. Stage configuration as *.next; the live files change only at the swap.
config=$ROOT/config/middleware.toml
site_env=$ROOT/site.env
oidc_secret=$ROOT/secrets/oidc_client_secret
use_oidc_secret=$oidc_secret
stage() { # $1 = base64 content or empty, $2 = live file; prints the file to use
  if [[ -n $1 ]]; then printf '%s' "$1" | base64 -d > "$2.next" || die "bad base64 for $2"; echo "$2.next"
  else [[ -f $2 ]] || die "missing $2 and none supplied"; echo "$2"; fi
}
install -d -m 0755 "$ROOT/config"
use_config=$(stage "${KUROKEEP_CONFIG_B64:-${MW_CONFIG_B64:-}}" "$config")
use_site_env=$(stage "${KUROKEEP_SITE_ENV_B64:-${MW_SITE_ENV_B64:-}}" "$site_env")
discard_next() { rm -f "$config.next" "$site_env.next" "$oidc_secret.next"; }
if grep -q 'REPLACE-' "$use_config" "$use_site_env"; then
  discard_next; die "config or site.env still contains a REPLACE- placeholder"
fi
retired_setting=$(sed -nE 's/^[[:space:]]*(export[[:space:]]+)?(KUROGATE_[A-Za-z0-9_]*)[[:space:]]*=.*/\2/p' "$use_site_env" | head -n1 || true)
if [[ -n $retired_setting ]]; then
  discard_next
  die "retired site.env setting $retired_setting is no longer supported; rename to KUROKEEP_*"
fi
# Stage the SSM secret in a 0400 file owned by the middleware uid.
setting() { sed -n "s/^$1=//p" "$use_site_env" | tail -n1; }
secret_param=$(setting OIDC_SECRET_PARAMETER)
if [[ -n $secret_param ]]; then
  region=$(setting BACKUP_REGION)
  [[ -n $region ]] || { discard_next; die "site.env names OIDC_SECRET_PARAMETER but no BACKUP_REGION"; }
  install -d -m 0700 "$ROOT/secrets" && tmp=$(umask 077; mktemp "$oidc_secret.XXXXXX") \
    || { discard_next; die "cannot create a temporary file for $oidc_secret"; }
  if ! aws ssm get-parameter --region "$region" --name "$secret_param" --with-decryption \
      --query Parameter.Value --output text 2>/dev/null | tr -d '\n' > "$tmp" || [[ ! -s $tmp ]]; then
    rm -f "$tmp"; discard_next; die "cannot read the OIDC client secret from $secret_param"
  fi
  if ! { chown 10001:10001 "$tmp" && chmod 0400 "$tmp" && mv -f "$tmp" "$oidc_secret.next"; }; then
    rm -f "$tmp"; discard_next; die "cannot stage $oidc_secret"
  fi
  use_oidc_secret=$oidc_secret.next
fi
for s in postgres_password control_db_url sql_reader_url; do
  [[ -s $ROOT/secrets/$s ]] || { discard_next; die "missing secret file $ROOT/secrets/$s (see OPERATIONS.md)"; }
done
[[ -s $use_oidc_secret ]] || { discard_next; die "missing secret file $use_oidc_secret (see OPERATIONS.md)"; }
if ! docker run --rm --network none --read-only --user 10001:10001 -e KUROKEEP_ENV=production \
    -v "$use_config:/etc/middleware/middleware.toml:ro" \
    "$image" check-config --config /etc/middleware/middleware.toml >/dev/null; then
  discard_next; die "image rejected the configuration; nothing changed"
fi

# 4. A schema change gets a verified off-host recovery set first, taken with the running
# (old) image. Rolling back across a schema change is refused: restore instead (RECOVERY.md).
cur_schema=""
schema_changed=""
recovery_set=""
if [[ -n $current ]]; then
  # A replaced instance keeps state on the data volume but has no images yet: pull the current
  # image and start its stack, so the schema comparison and the pre-promotion backup are real.
  docker image inspect "$current" >/dev/null 2>&1 \
    || docker pull --quiet --platform "$platform" "$current" >/dev/null \
    || { discard_next; die "cannot pull the current image $current"; }
  "${COMPOSE[@]}" ps --status running --services 2>/dev/null | grep -qx middleware \
    || "${COMPOSE[@]}" up -d --wait --wait-timeout 180 \
    || { discard_next; die "the current release does not start; restore per RECOVERY.md before promoting"; }
  cur_schema=$(schema "$current")
  [[ -n $cur_schema ]] || { discard_next; die "current image has no io.kurokeep.schema (or io.middleware.schema) label"; }
fi
if [[ -n $current && $new_schema != "$cur_schema" ]]; then
  if [[ $mode == rollback ]]; then
    discard_next; die "previous image has a different schema ($new_schema vs $cur_schema); restore per RECOVERY.md"
  fi
  log "schema changes ($cur_schema -> $new_schema): taking a recovery set first"
  [[ -n ${KUROKEEP_CONFIG_B64:-${MW_CONFIG_B64:-}}${KUROKEEP_SITE_ENV_B64:-${MW_SITE_ENV_B64:-}} ]] && log "backup uses the live site.env, not the staged one"
  # Use the running release's tools so the backup matches its CLI and schema.
  backup_out=$(KUROKEEP_LOCK_HELD=1 MW_LOCK_HELD=1 bash "$ROOT/current/host/backup.sh" 2>&1) \
    || { printf '%s\n' "$backup_out"; discard_next; die "pre-promotion backup failed; nothing changed"; }
  printf '%s\n' "$backup_out"
  recovery_set=$(sed -n 's/^backup: \(s3:\/\/[^ ]*\) verified and uploaded$/\1/p' <<<"$backup_out" | tail -n1)
  schema_changed=1
fi

# Release identity before the swap: an image change must not change the active frontend release.
release_header() {
  curl -sS -D - -o /dev/null --max-time 10 --resolve "$verify_host:443:127.0.0.1" \
    "https://$verify_host/" 2>/dev/null | tr -d '\r' | awk -F': ' 'tolower($1)=="x-mw-release"{print $2}' || true
}
expected_release=""
[[ -n $current ]] && expected_release=$(release_header)

# 5. Back up live files, then swap in the staged files and repoint current.
previous_link=$(readlink "$ROOT/current" 2>/dev/null || true)
backup_live() {
  rm -f "$1.prev"
  if [[ -f $1 ]]; then
    (umask 077; cp -p "$1" "$1.prev")
  fi
}
backup_live "$config"; backup_live "$site_env"; backup_live "$ROOT/.env"; backup_live "$oidc_secret"
config_hash() {
  local f
  for f in "$config" "$site_env" "$oidc_secret"; do
    if [[ -f $f ]]; then cat "$f" || return 1; fi
    printf '\0'
  done | sha256sum
}
config_before=$(config_hash)
[[ $use_config == "$config.next" ]] && mv -f "$config.next" "$config"
[[ $use_site_env == "$site_env.next" ]] && mv -f "$site_env.next" "$site_env"
[[ $use_oidc_secret == "$oidc_secret.next" ]] && mv -f "$oidc_secret.next" "$oidc_secret"
chmod 0644 "$config" "$site_env"
{ cat "$site_env"; printf '\nMIDDLEWARE_IMAGE=%s\n' "$image"; } > "$ROOT/.env.next"
mv "$ROOT/.env.next" "$ROOT/.env"
ln -sfn "$release_dir" "$ROOT/current.next" && mv -T "$ROOT/current.next" "$ROOT/current"

restore_file() {
  local f=$1 tmp
  [[ -f $f.prev ]] || return 0
  tmp=$(umask 077; mktemp "$f.restore.XXXXXX") || { log "cannot create a temporary file for $f"; return 1; }
  if ! { cp -p "$f.prev" "$tmp" && mv -f "$tmp" "$f"; }; then
    rm -f "$tmp"
    log "cannot restore $f from $f.prev"
    return 1
  fi
}

restore() {
  # Across a schema change the new image may already have migrated the database, and the previous
  # image's migrator refuses newer migrations, so starting it cannot work. Stop the stack instead
  # of serving an image that failed its checks, and leave config and `current` on the new release:
  # they match the database. .env becomes .env.failed, so neither middleware.service at boot nor the
  # next promotion's precheck starts the failed image. The way back is a restore from the recovery
  # set taken earlier in this run.
  if [[ -n $schema_changed ]]; then
    log "FAILED: $1; the schema changed ($cur_schema -> $new_schema), so $current cannot start on it"
    # PostgreSQL stays up (until a reboot): the restore starts with psql against it.
    local stop_state="stopped"
    if ! "${COMPOSE[@]}" stop middleware caddy; then
      log "could not stop middleware and caddy cleanly; forcing container removal"
      if ! "${COMPOSE[@]}" rm -sf middleware caddy; then
        stop_state="stop failed"
        log "could not stop or remove middleware and caddy; containers may still be running"
      fi
    fi
    mv -f "$ROOT/.env" "$ROOT/.env.failed" || log "could not rename .env; a reboot would start $image"
    if [[ $stop_state == stopped ]]; then
      log "middleware and caddy stopped; .env moved to .env.failed; files left on the new release (*.prev keep the old ones)"
    else
      log "middleware and caddy stop failed; .env moved to .env.failed; verify containers are down before restoring"
    fi
    log "recovery set: ${recovery_set:-see the backup line above}"
    log "restore per RECOVERY.md, \"Database and artifact restore\""
    printf '%s %s FAILED %s %s (%s; schema changed)\n' "$(date -u +%FT%TZ)" "$mode" "$image" "$1" "$stop_state" >> "$STATE/history"
    exit 1
  fi
  log "FAILED: $1; restoring the previous release and its files"
  for f in "$config" "$site_env" "$ROOT/.env" "$oidc_secret"; do restore_file "$f" || true; done
  if [[ -n $previous_link ]]; then
    ln -sfn "$previous_link" "$ROOT/current.next" && mv -T "$ROOT/current.next" "$ROOT/current"
    # Restored config files need a restart too, so always recreate here.
    "${COMPOSE[@]}" up -d --remove-orphans --force-recreate --wait --wait-timeout 180 \
      || log "previous release did not become healthy either"
  else
    # A failed first deployment has nothing to fall back to: stop it rather than serve it.
    "${COMPOSE[@]}" down || log "could not stop the failed first deployment"
    rm -f "$ROOT/current"
  fi
  if [[ $mode == promote && $auto_update == 1 && $image != "$current" ]]; then
    if ! grep -qxF "$image" "$STATE/rejected" 2>/dev/null; then
      if printf '%s\n' "$image" >> "$STATE/rejected"; then
        log "recorded $image in $STATE/rejected so automatic updates will not retry it"
      else
        log "could not record $image in $STATE/rejected"
      fi
    fi
  fi
  printf '%s %s FAILED %s %s\n' "$(date -u +%FT%TZ)" "$mode" "$image" "$1" >> "$STATE/history"
  exit 1
}

recreate=()
# Compose needs to recreate the container when a mounted file changes.
config_after=$(config_hash) || restore "cannot read the new configuration"
[[ $config_after != "$config_before" ]] && recreate=(--force-recreate)
"${COMPOSE[@]}" up -d --remove-orphans "${recreate[@]}" --wait --wait-timeout 180 \
  || restore "compose did not become healthy"
# The Caddyfile is bind-mounted through the current symlink, so a running Caddy keeps the file it
# started with. Recreate it when the file it serves differs from this release's.
if ! "${COMPOSE[@]}" exec -T caddy cat /etc/caddy/Caddyfile </dev/null 2>/dev/null \
  | cmp -s - "$ROOT/current/caddy/Caddyfile"; then
  log "Caddyfile changed: recreating caddy"
  "${COMPOSE[@]}" up -d --no-deps --force-recreate --wait --wait-timeout 180 caddy \
    || restore "caddy did not become healthy with the new Caddyfile"
fi

# 6. Verify through Caddy with the real certificate: readiness and release identity.
# Caddy may still be obtaining a certificate on first start, so allow up to two minutes.
for _ in $(seq 1 24); do
  ready=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 10 \
    --resolve "$verify_host:443:127.0.0.1" "https://$verify_host/readyz" 2>/dev/null || true)
  [[ $ready == 200 ]] && break
  sleep 5
done
[[ $ready == 200 ]] || restore "readyz returned ${ready:-no response}"
release=$(release_header)
# A first deployment has no active frontend release yet, so no header to compare.
if [[ -n $expected_release && $release != "$expected_release" ]]; then
  restore "x-mw-release changed from $expected_release to $release"
fi
log "readyz=200 x-mw-release=${release:-<none: no active frontend release>}"

# 7. Record. A promotion moves current to previous; a rollback keeps previous and marks the
# image it left as rejected, so a second rollback cannot return to it.
if [[ $mode == promote ]]; then
  [[ -n $current && $current != "$image" ]] && printf '%s\n' "$current" > "$STATE/previous"
else
  printf '%s\n' "$current" >> "$STATE/rejected"
fi
printf '%s\n' "$image" > "$STATE/current"
printf '%s %s %s %s\n' "$(date -u +%FT%TZ)" "$mode" "$image" "$release" >> "$STATE/history"
echo "state current=$image"
echo "state previous=$(cat "$STATE/previous" 2>/dev/null || true)"
echo "state release=$release"
log "done"
