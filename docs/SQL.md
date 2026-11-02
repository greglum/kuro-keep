# SQL resources

Part of the middleware contract (`ARCHITECTURE.md`, "Resources and accounting"). Code:
`crates/resources/src/sql/` (`mod.rs` shared limits and dispatch, `postgres.rs`, `mysql.rs`,
`mssql.rs` and `mssql_pool.rs`, `lexer.rs` the statement lexer per engine, `statement.rs`
save-time rules and placeholders, `refused.rs` statement shapes per engine, `host.rs` database
addresses, `schema.rs` browsing) and `admin_sql.rs`
(operator routes).

Apps call operator-defined **named operations** with typed parameters, never free SQL. Results are
capped by rows, bytes and time. Errors never echo values: a database error is logged by its code
(SQLSTATE, MySQL error number or SQL Server error number) and answered with a fixed message.

## Configuration

```json
{
  "engine": "postgres",
  "database_url": "file:/run/secrets/facts-reader",
  "schema": "facts",
  "max_rows": 500, "max_bytes": 1048576, "timeout_ms": 2000,
  "operations": [
    { "name": "by_region", "description": "Monthly metrics for one region",
      "sql": "SELECT region, month, visits FROM v_region_metrics WHERE region = $1",
      "params": [{ "name": "region", "type": "text", "required": true, "max_len": 64 }],
      "max_rows": 100 }
  ]
}
```

- `engine`: `postgres` (default; stored revisions without the field are PostgreSQL), `mysql`
  (MySQL and MariaDB) or `sqlserver`. `sqlserver` is experimental: it is refused on save (`422`),
  on a proposed dry run (`422`) and whenever a pool is built (`503`) unless the server config sets
  `experimental_sqlserver = true`. It defaults to off and production configs never set it,
  because the SQL Server adapter has never run against a live server; see "Running the engine
  tests" for the check that lifts this.
- `database_url`: a secret reference, never the value: `env:MW_*`, or a file inside `/run/secrets`
  (compose secrets) or `connection_secrets_dir`, read as a regular file of at most 16 KiB with no
  symlink below that directory. Any other reference is refused on save and on a proposed dry run
  (`422`), and for a stored revision whenever a pool is built (`503`). PostgreSQL and MySQL take
  a URL (`postgres://reader:...@host:5432/db`, `mysql://reader:...@host:3306/db`). SQL Server takes
  an ADO.NET connection string (`server=tcp:host,1433;database=facts;user=reader;password=...;encrypt=true`)
  or a `jdbc:sqlserver://` string. Named instances need an explicit port.
- `schema`: a lowercase identifier. PostgreSQL: the only schema on the search path. MySQL: the
  default database (`USE`). SQL Server: the schema that is browsed; statements name objects with
  their schema (`facts.v_metrics`), since a login's default schema cannot be set per session.
  Mixed-case schema names (a SQL Server `Sales`) cannot be configured yet.
- `max_rows`, `max_bytes`, `timeout_ms`: per resource (`max_rows` also per operation), each capped
  by the deployment limits `sql_max_rows`, `sql_max_bytes` and `sql_timeout_ms`. Zero is refused
  on save and on load (PostgreSQL and MySQL read a zero statement timeout as no limit); leave a
  field out to take the deployment limit. A stored revision saved with a 0 before this rule fails
  the load check: it is left out of `GET /_mw/api/v1/app` (logged as "stored revision fails a
  save rule"), app calls to it fail closed, and admin routes that load it (schema, dry run)
  answer `500 internal` until an operator saves a new revision. `SQL-STATEMENTS.md`, "Before
  deploying a rule change", has a query that finds them.
- Parameter types: `text` (needs `max_len` 1-10000), `int` (optional `min`, `max`), `bool`, `date`
  (`YYYY-MM-DD`). A missing optional parameter binds SQL `NULL`.

- `database_url` may not be the deployment's control database URL or OIDC client secret, by
  reference or by resolved value: refused on save and on a proposed dry run with `422
  validation_failed`, and again whenever a pool is built for a stored revision (one saved before
  this rule) with `503 unavailable`; both say "database_url may not be the control database URL
  or the OIDC client secret". This check guards against mistakes; it cannot know every copy of
  a secret. What a resource can read or change rests on its login's grants.

## Statement rules

Every operation is one statement without `;` or comments, with placeholders in the engine's form
(`$1`, `?`, `@P1`) that match its parameters, checked on save and again when a stored revision
loads. Every statement is one query that starts with `SELECT` or `WITH` (PostgreSQL also
`TABLE` or `VALUES`), outside quotes only ASCII is allowed (quote a name with other letters),
SQL Server allows only the T-SQL reserved keywords a `SELECT` uses, and MySQL refuses what its
read-only guard lets through. The rules, the lexer they run on, and a
pre-deploy query for stored revisions a rule change may refuse: [SQL-STATEMENTS.md](SQL-STATEMENTS.md).

## Read-only guards

| Engine | Driver | Guard per run |
| --- | --- | --- |
| PostgreSQL | sqlx | `BEGIN READ ONLY`, `SET LOCAL statement_timeout`, `SET LOCAL search_path`, `SET LOCAL standard_conforming_strings = on`, statement, `ROLLBACK`, then `SELECT pg_catalog.pg_advisory_unlock_all(); RESET ALL` (a session advisory lock taken through `query_to_xml` or `ts_stat` outlives the rollback). If that reset fails, the connection is closed instead of returned to the pool |
| MySQL | sqlx (`mysql`) | `SET SESSION MAX_EXECUTION_TIME` (ms), `innodb_lock_wait_timeout` (s, rounded up, at least 1), `time_zone = '+00:00'`, the pinned `sql_mode`, `USE schema`, `START TRANSACTION READ ONLY`, statement, `ROLLBACK`. `READ ONLY` refuses writes but not DDL, so the statement rules are part of the guard |
| MariaDB | sqlx (`mysql`) | Same, with `max_statement_time` (seconds) in place of `MAX_EXECUTION_TIME`; chosen when `VERSION()` contains `MariaDB` |
| SQL Server | tiberius 0.13.0 | `SET LOCK_TIMEOUT` (ms), `SET XACT_ABORT ON`, `SET IMPLICIT_TRANSACTIONS OFF`, `BEGIN TRANSACTION`, statement, `IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION` |

Every engine should also run as a login that can read only the approved views. For SQL Server this
is the main guard: give the login `SELECT` on its views and nothing else. Schema browsing lists any
write permission the login holds as a warning.

Time limits and cancellation:

- PostgreSQL: a run that is dropped, times out or truncates closes its connection and sends
  `pg_cancel_backend` over a fresh connection, abandoned after 5 seconds (connect included);
  `statement_timeout` is the backstop.
- MySQL and MariaDB: the same with `KILL QUERY <connection id>` (a login may kill its own
  threads). `MAX_EXECUTION_TIME` covers `SELECT` only, which is all an operation may be. The
  setup statements run under the same client deadline. Timeouts (MySQL 3024 or 1028, MariaDB 1969, lock wait 1205, killed 1317) answer
  `502 upstream_failed` with "The query exceeded its time limit."
- SQL Server has no server-side statement time limit, and a `SELECT`-only login cannot `KILL`.
  Past `timeout_ms` (plus 250 ms) the client stops waiting and drops the connection; the server
  may keep running the statement until it next writes to the closed socket. The server-side
  bound is the login's own limits and Resource Governor (a workload group with
  `REQUEST_MAX_CPU_TIME_SEC`). `LOCK_TIMEOUT` bounds lock waits (error 1222 answers like a
  timeout).
- Every engine: the client-side deadline (`timeout_ms` + 250 ms) bounds reading the rows. On SQL
  Server it bounds the whole run, and on MySQL the setup too. PostgreSQL's setup and rollback and
  MySQL's `ROLLBACK` run outside it. A connection that did not finish cleanly is never reused.

Pools: one per (resource, revision), built on first use and retired when the resource is revised or
disabled; caching a newer revision closes the older one. At most `resource_pools_max` (default 8)
SQL and vector pools stay cached across every resource, the least recently used closing first
(once its connections return), so cached pools hold at most `resource_pools_max` x
`resource_pool_max` connections. PostgreSQL and MySQL use sqlx pools; SQL Server uses a small pool in `mssql_pool.rs`
(semaphore of `resource_pool_max` connections, `resource_pool_acquire_secs` wait then `503
overloaded`, idle connections dropped after five minutes).

TLS: sqlx is built with rustls (aws-lc-rs); its default modes apply (`sslmode=prefer` for
PostgreSQL, `ssl-mode=PREFERRED` for MySQL), which encrypt when the server offers it but verify
nothing. Put `sslmode=verify-full` (PostgreSQL) or `ssl-mode=VERIFY_IDENTITY` (MySQL) in every
resource URL that crosses a network. MySQL 8 `caching_sha2_password` logins need
TLS (or a cached login) to sign in; RSA key exchange is not built in. SQL Server: tiberius with
rustls; `encrypt=true` and certificate trust come from the connection string.
`TrustServerCertificate=true` skips verification and is the operator's call (local test servers only).

## Database addresses

Private and loopback addresses are allowed; link-local (the metadata service), unspecified,
multicast, reserved and IPv6 transition ranges are refused for every engine. See
[EGRESS.md](EGRESS.md), "SQL databases".

## Value mapping

Values become JSON as follows; any other column type is refused with a bare `500 internal`. The
answer does not name the type; the server log records it with the request id (cast it in the
approved view). `NULL` is always `null`.

| JSON | PostgreSQL | MySQL / MariaDB | SQL Server |
| --- | --- | --- | --- |
| boolean | `bool` | `TINYINT(1)` | `bit` |
| number (integer) | `int2`, `int4`, `int8` | `TINYINT`..`BIGINT`, and `UNSIGNED` | `tinyint`, `smallint`, `int`, `bigint` |
| number (float) | `float4`, `float8` | `FLOAT`, `DOUBLE` | `real`, `float`, `money` (as a float) |
| string (exact decimal) | not supported | `DECIMAL` | `decimal`, `numeric` (scale 0 has no `.0`) |
| string | `text`, `varchar`, `bpchar`, `name`, `uuid` | `CHAR`, `VARCHAR`, `*TEXT`, `ENUM`, `SET` | `char`, `varchar`, `nchar`, `nvarchar`, `text`, `uniqueidentifier` |
| object or array | `json`, `jsonb` | `JSON` (MySQL; MariaDB's `JSON` is a `LONGTEXT` that sqlx reports as `BLOB`: cast it to `CHAR` and it arrives as a string) | not supported |
| `"YYYY-MM-DD"` | `date` | `DATE` | `date` |
| `"YYYY-MM-DD H:MM:SS.f"` (no zone) | `timestamp` | `DATETIME` | `datetime`, `smalldatetime`, `datetime2` |
| RFC 3339 | `timestamptz` | `TIMESTAMP` (sqlx sets the session zone to UTC) | `datetimeoffset` |
| `"H:MM:SS.f"` | not supported | `TIME` (within one day) | `time` |

Not supported anywhere: binary types, MySQL `BIT`, `YEAR` and spatial types, SQL Server `xml`,
PostgreSQL `numeric` and arrays.

## Schema browsing

`GET /api/v1/admin/resources/{id}/schema` (operator). Reads `information_schema` for the current
revision's `schema` through the same guarded run, so it lists only what the resource login can
see. Bounded: at most 5,000 column rows, 200 tables and 200 columns per table, 1 MiB, and
`sql_timeout_ms`; past a bound the answer is `truncated: true`.

```json
{
  "engine": "postgres",
  "schema": "facts",
  "tables": [
    { "name": "v_region_metrics", "kind": "view",
      "columns": [{ "name": "region", "type": "text", "nullable": true }] }
  ],
  "truncated": false,
  "warnings": []
}
```

`kind` is `table` or `view` (other `information_schema` table types are lowercased). `type` is the
engine's own name (`data_type` for PostgreSQL and SQL Server, `COLUMN_TYPE` such as `varchar(32)`
for MySQL). `warnings` is empty except on SQL Server, where it names each write permission the
login holds (`INSERT`, `UPDATE`, `DELETE`, `EXECUTE`, `CONTROL`, `ALTER ...`, `CREATE ...`, ...).
Errors: `404 not_found` (no such resource), `422 unsupported_capability` (not a SQL resource),
`502 upstream_failed`, `503 unavailable` (credential missing, address refused, a stored `database_url` that is out of scope or is the control database URL or OIDC client secret, or a SQL Server resource without `experimental_sqlserver`).

## Dry run

`POST /api/v1/admin/resources/{id}/dry-run` (operator, CSRF like other admin writes):

```json
{ "operation": "by_region", "params": { "region": "north" }, "config": { "...": "optional proposed SQL config" } }
```

Without `config` it runs the current revision on its cached pool. With `config` the proposed SQL
config is validated as a revision would be and run on a one-connection pool that is closed
afterwards; nothing is saved or cached. The resource must exist and be a SQL resource (enabled or
not). At most 20 rows, otherwise the usual limits. Answer:

```json
{ "operation": "by_region", "engine": "postgres", "revision": 3,
  "columns": ["region", "month", "visits"], "rows": [["north", "2026-07-01", 12040]],
  "truncated": false, "elapsed_ms": 4 }
```

`revision` is `null` for a proposed config. `columns` is empty when no row came back. Errors: `422
validation_failed` (bad config, unknown operation or parameters), the rest as for schema browsing.
Each dry run is audited as `resource.dry_run` (`success` or `refused`) with the requested operation name,
the parameter names (never values), `proposed`, `revision`, and on success `rows`, `truncated` and
`elapsed_ms`, or on refusal the error `code`. A proposed config also records what was tried,
read from its JSON before it is validated, so a config the statement rules refuse is recorded
too: `engine`, `schema`, the `database_url` reference (never its value), and the requested
operation's `sql`. A field that is not in its valid form (an unknown engine, a schema that is
not a lowercase identifier, a `database_url` that is not an `env:` or `file:` reference, which
could be a pasted URL with a password) is recorded as `"invalid"`.

## Running the engine tests

PostgreSQL tests run in the default `cargo test` (`MW_TEST_DATABASE_URL`). MySQL and SQL Server
tests skip unless their variable is set; each needs a disposable server and an administrative login,
because it creates a database, tables and a reader login.

```sh
# MySQL 8.4 (arm64 and amd64 images exist); the same suite runs on mariadb:11
docker run -d --name mw-mysql -p 127.0.0.1:55433:3306 -e MYSQL_ROOT_PASSWORD=dev-root-only mysql:8.4
MW_TEST_MYSQL_URL=mysql://root:dev-root-only@127.0.0.1:55433/mysql \
  cargo test -p resources --test sql_mysql
docker rm -f mw-mysql
```

The SQL Server suite has never run, so `engine: sqlserver` stays behind `experimental_sqlserver`
(the test config sets it). To lift the flag, run it on an amd64 host (Linux, or an x86 Mac): the
SQL Server 2022 image does not start under qemu emulation on arm64.

```sh
uname -m   # x86_64
docker run -d --name mw-mssql -p 127.0.0.1:55434:1433 -e ACCEPT_EULA=Y \
  -e 'MSSQL_SA_PASSWORD=Dev-Only-Passw0rd!' mcr.microsoft.com/mssql/server:2022-latest
until docker exec mw-mssql /opt/mssql-tools18/bin/sqlcmd -C -S localhost -U sa \
  -P 'Dev-Only-Passw0rd!' -Q 'SELECT 1' >/dev/null 2>&1; do sleep 2; done
MW_TEST_DATABASE_URL=postgres://... \
MW_TEST_MSSQL_URL='server=tcp:127.0.0.1,55434;user=sa;password=Dev-Only-Passw0rd!;TrustServerCertificate=true' \
  cargo test -p resources --test sql_mssql -- --nocapture
docker rm -f mw-mssql
```

Both tests must pass and print no skip line, and the timeout test's report of how long the
statement kept running should be read. Then also try each refused case in
`sql/refused_tests.rs` by hand against that server, so the reserved-keyword rule is checked
against the real parser. Until then the flag stays off outside tests.

Covered: parameter binding of every type, value mapping, row and byte caps, the read-only guard
(MySQL: DDL and writes are refused at save, and
the pinned `sql_mode` holds under an `ANSI_QUOTES,NO_BACKSLASH_ESCAPES` server default),
timeouts (MySQL and MariaDB: nothing left running; SQL Server: the test prints how long
`sys.dm_exec_requests` still shows the statement), schema browsing and dry runs. Verified live on
2026-10-30: MySQL 8.4 and MariaDB 11.8. SQL Server's batch, value mapping and parameter binding
also have unit tests in `sql/mssql.rs`; the live SQL Server test has not run (no amd64 host).

## Sources

Checked 2026-10-30:

- MySQL 8.4 Reference Manual, server system variables (`max_execution_time`: milliseconds,
  `SELECT` only) and optimizer hints (dev.mysql.com).
- MariaDB docs, "Aborting Statements that Exceed a Certain Time to Execute" (`max_statement_time`
  in seconds) and error 1969 (mariadb.com).
- MySQL bug 96537: timeouts during a sort report 1028 (bugs.mysql.com).
- tiberius 0.13.0 on crates.io (`cargo info tiberius`): features `tds73`, `rustls`, `time`;
  `Config::command_timeout` and `Row::builder` read from its source.
- sqlx-mysql 0.9.0 source: type names, `caching_sha2_password` needs TLS or the `rsa` feature.
