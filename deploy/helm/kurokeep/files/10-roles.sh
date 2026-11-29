#!/usr/bin/env bash
# Creates the middleware databases and roles. The official postgres entrypoint runs this once,
# as the postgres OS user, only when the data directory is empty. Changing it later does nothing
# to an existing database: apply role changes by hand or in a migration.
#
#   mw_control        LOGIN, owns database mw_control (the control schema; migrations run as it)
#   mw_resource_owner NOLOGIN, owns database mw_resources (operator-approved views for SQL resources)
#   mw_sql_reader     LOGIN, read-only: CONNECT on mw_resources, SELECT only where granted, every
#                     transaction read-only, no access to mw_control
#
# Passwords come from the connection URLs in /run/secrets/control_db_url and
# /run/secrets/sql_reader_url (postgres://user:password@postgres:5432/db), so each password lives in
# one file. Generate them URL-safe, e.g. `openssl rand -hex 32`. When a secret file is absent (the
# credential-free local stack uses trust authentication on an internal network), the role gets no
# password.
set -euo pipefail

url_password() {
  local file=$1
  [[ -r $file ]] || return 0
  sed -n 's#^postgres\(ql\)\{0,1\}://[^:/@]*:\([^@]*\)@.*#\2#p' "$file" | head -n1
}

control_pw=$(url_password /run/secrets/control_db_url)
reader_pw=$(url_password /run/secrets/sql_reader_url)
for pw in "$control_pw" "$reader_pw"; do
  if [[ -n $pw && ! $pw =~ ^[A-Za-z0-9._~-]+$ ]]; then
    echo "initdb: database passwords must be URL-safe ([A-Za-z0-9._~-])" >&2
    exit 1
  fi
done

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname postgres \
  -v control_pw="$control_pw" -v reader_pw="$reader_pw" <<'SQL'
REVOKE CONNECT ON DATABASE postgres FROM PUBLIC;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;

CREATE ROLE mw_control LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION;
SELECT CASE WHEN :'control_pw' <> '' THEN format('ALTER ROLE mw_control PASSWORD %L', :'control_pw') END \gexec
CREATE DATABASE mw_control OWNER mw_control;
REVOKE ALL ON DATABASE mw_control FROM PUBLIC;
GRANT CONNECT, TEMPORARY ON DATABASE mw_control TO mw_control;

CREATE ROLE mw_resource_owner NOLOGIN;
CREATE DATABASE mw_resources OWNER mw_resource_owner;
REVOKE ALL ON DATABASE mw_resources FROM PUBLIC;

CREATE ROLE mw_sql_reader LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOINHERIT
  CONNECTION LIMIT 16;
SELECT CASE WHEN :'reader_pw' <> '' THEN format('ALTER ROLE mw_sql_reader PASSWORD %L', :'reader_pw') END \gexec
ALTER ROLE mw_sql_reader SET default_transaction_read_only = on;
ALTER ROLE mw_sql_reader SET statement_timeout = '5s';
GRANT CONNECT ON DATABASE mw_resources TO mw_sql_reader;
SQL

# pgvector is not a trusted extension, so the superuser creates it in each database.
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname mw_control <<'SQL'
CREATE EXTENSION IF NOT EXISTS vector;
REVOKE ALL ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO mw_control;
ALTER SCHEMA public OWNER TO mw_control;
SQL

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname mw_resources <<'SQL'
CREATE EXTENSION IF NOT EXISTS vector;
REVOKE ALL ON SCHEMA public FROM PUBLIC;
ALTER SCHEMA public OWNER TO mw_resource_owner;
GRANT USAGE ON SCHEMA public TO mw_sql_reader;
-- No default SELECT: each approved view is granted to mw_sql_reader explicitly.
SQL
