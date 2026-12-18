#!/usr/bin/env bash
# Seed synthetic demo data for the SQL, vector and model resources. Local development only;
# every value is invented. Needs psql and a built `kurokeep` binary.
#
#   seed.sh [migrate|sql|corpus|workbench]   one step; with none named, the first three in order
#
# `workbench` publishes the Workbench release packed into the image. It needs the demo app from
# MW_SEED_DEMO_APP=1 and leaves an app that already has an active release alone.
#
# deploy/compose.local.yaml runs the steps as three one-shot services, because no single image has
# both: `seed-migrate` and `seed` (corpus) in the kurokeep image, `seed-sql` in the postgres one.
#
#   MW_SEED_RESOURCE_URL  superuser URL of the resource database (gets schemas facts and vec)
#   MW_SEED_CONTROL_URL   URL of the control database (migrated here with `kurokeep migrate`)
#   MW_READER_PASSWORD    password to set for the mw_sql_reader and mw_vector_reader roles
#   KUROKEEP_CONFIG       kurokeep config file (or MIDDLEWARE_CONFIG), for migrate and corpus load
# Optional: MW_FIXTURE_ENDPOINT (http://127.0.0.1:9091), MW_FIXTURE_BACKUP_ENDPOINT
# (http://127.0.0.1:9092, the demo route's second target), KUROKEEP_BIN / MIDDLEWARE_BIN (kurokeep),
# MW_SEED_DEMO_APP (1: also run 04_workbench_demo.sql, a workbench app with operator grants),
# MW_OPERATOR_ISSUER (http://127.0.0.1:19090), MW_OPERATOR_SUBJECT (operator-1).
#
# The server then needs KUROKEEP_FACTS_READER_URL and KUROKEEP_VECTOR_READER_URL set to reader-role URLs
# (the resource configs reference them as env:KUROKEEP_FACTS_READER_URL and env:KUROKEEP_VECTOR_READER_URL).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
step=${1:-all}
bin=${KUROKEEP_BIN:-${MIDDLEWARE_BIN:-kurokeep}}
fixture=${MW_FIXTURE_ENDPOINT:-http://127.0.0.1:9091}
fixture_backup=${MW_FIXTURE_BACKUP_ENDPOINT:-http://127.0.0.1:9092}
config=${KUROKEEP_CONFIG:-${MIDDLEWARE_CONFIG:-}}

if [[ $step == workbench ]]; then
  : "${config:?set KUROKEEP_CONFIG or MIDDLEWARE_CONFIG}"
  share=${MW_WORKBENCH_SHARE:-/app/share}
  release=$(<"$share/workbench.release")
  status=$("$bin" release-status --config "$config" workbench)
  if [[ $status != *'"active_release":null'* ]]; then
    echo "workbench already has an active release: $status"
    exit 0
  fi
  version=$(sed -n 's/.*"release_version":\([0-9][0-9]*\).*/\1/p' <<<"$status")
  # A run interrupted before activation leaves this release staged. Only that refusal is expected.
  if ! staged=$("$bin" release-stage --config "$config" workbench "$share/workbench.tar.gz" 2>&1); then
    echo "$staged" >&2
    [[ $staged == *"release id is already used"* ]] || exit 1
    echo "seed: activating $release, staged by an earlier run" >&2
  fi
  "$bin" release-activate --config "$config" workbench "$release" --expected-version "${version:?}"
  exit 0
fi
: "${MW_SEED_RESOURCE_URL:?set MW_SEED_RESOURCE_URL}"

# The control schema must exist before 03 inserts resources; migrate is idempotent and safe to
# run beside a starting server (both take the migration lock).
if [[ $step == all || $step == migrate ]]; then
  : "${config:?set KUROKEEP_CONFIG or MIDDLEWARE_CONFIG}"
  "$bin" migrate --config "$config"
fi

if [[ $step == all || $step == sql ]]; then
  : "${MW_SEED_CONTROL_URL:?set MW_SEED_CONTROL_URL}" "${MW_READER_PASSWORD:?set MW_READER_PASSWORD}"
  psql "$MW_SEED_RESOURCE_URL" -v ON_ERROR_STOP=1 -q -f "$here/01_facts.sql" -f "$here/02_vector_store.sql"
  psql "$MW_SEED_RESOURCE_URL" -v ON_ERROR_STOP=1 -q -v pw="$MW_READER_PASSWORD" <<'SQL'
ALTER ROLE mw_sql_reader PASSWORD :'pw';
ALTER ROLE mw_vector_reader PASSWORD :'pw';
SQL

  psql "$MW_SEED_CONTROL_URL" -v ON_ERROR_STOP=1 -q \
    -v fixture_endpoint="$fixture" \
    -v facts_ref="env:KUROKEEP_FACTS_READER_URL" \
    -v vector_ref="env:KUROKEEP_VECTOR_READER_URL" \
    -f "$here/03_resources.sql"
  if [[ ${MW_SEED_DEMO_APP:-1} == 1 ]]; then
    psql "$MW_SEED_CONTROL_URL" -v ON_ERROR_STOP=1 -q \
      -v op_issuer="${MW_OPERATOR_ISSUER:-http://127.0.0.1:19090}" \
      -v op_subject="${MW_OPERATOR_SUBJECT:-operator-1}" \
      -v fixture_backup_endpoint="$fixture_backup" \
      -f "$here/04_workbench_demo.sql"
  fi
fi
[[ $step == all || $step == corpus ]] || exit 0

# The loader embeds through the deterministic fixture (no spend). Wait for it: in Compose it
# starts beside this script. Bash's /dev/tcp avoids needing curl in the image.
hostport=${fixture#http://}; hostport=${hostport%%/*}
for _ in $(seq 1 60); do
  (exec 3<>"/dev/tcp/${hostport%:*}/${hostport#*:}") 2>/dev/null && break
  sleep 1
done
# The loader writes with the superuser reference; the running server only ever reads through
# mw_vector_reader.
: "${config:?set KUROKEEP_CONFIG or MIDDLEWARE_CONFIG}"
"$bin" load-corpus --config "$config" \
  docs-vector "$here/corpus/handbook.jsonl" env:MW_SEED_RESOURCE_URL
echo "seeded facts-sql, docs-vector (corpus handbook) and fixture-model"
