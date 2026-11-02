# SQL statement rules

The rules every SQL resource operation passes, part of the SQL resource contract
([SQL.md](SQL.md)). Code: `crates/resources/src/sql/lexer.rs` (the statement lexer per engine),
`statement.rs` (placeholders and the checks in order) and `refused.rs` (statement shapes per
engine, cases in `refused_tests.rs`).

Checked on save (`statement.rs`, `refused.rs`) and again whenever a stored revision loads. A
stored revision that fails a rule is logged with its resource id, revision and the rule's
message (never values or SQL); calls to it fail closed with `500`, and `GET /_mw/api/v1/app`
leaves it out of the listing.

Every operation is one statement of at most 10,000 bytes, with no `;` anywhere and no
comments (`--`, `/* */`, and `#` on MySQL), and placeholders in the engine's own form that match
the declared parameters:

| Engine | Placeholder | Rule |
| --- | --- | --- |
| PostgreSQL | `$1`, `$2`, ... | Highest number equals the parameter count; a number may repeat |
| MySQL | `?` | Count equals the parameter count; each `?` binds the next parameter, so a value used twice is declared twice |
| SQL Server | `@P1`, `@P2`, ... | Highest number equals the parameter count |

Use the operation's `description` in place of comments: a comment can hide a quote, and refusing
comments is simpler than following each engine's comment rules.

## Statement lexer

The rules run on tokens from a lexer per engine; its module comment in
`crates/resources/src/sql/lexer.rs` lists the token rules. The console does not repeat them; a save
the server refuses shows its message. What operators meet:

- The lexer splits at every boundary the engine sees, so `[a]DELETE` and `'a'EXEC` still yield the
  keyword. Where engines may disagree it refuses instead of guessing: outside quotes only ASCII is
  allowed (quote a name with other letters), and a number glued to a name character or a quote
  (`1DELETE`, `0xKILL`, `1'a'`) is refused; add a space, or quote a name that starts with a digit.
- PostgreSQL dollar quoting (`$$`, `$tag$`) and `U&'...'` escapes are refused; plain `'...'`
  strings cover every operation.

The lexer assumes each engine's default quoting, and each run pins it: MySQL sets `sql_mode =
'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,PIPES_AS_CONCAT'`
(MySQL 8's defaults, with no `ANSI_QUOTES`, `NO_BACKSLASH_ESCAPES`, `ANSI` or MariaDB `ORACLE`
mode, plus `PIPES_AS_CONCAT`, which sqlx sets at connect), and PostgreSQL sets
`standard_conforming_strings = on`. Checked live 2026-10-30 on MySQL 8.4 and MariaDB 11.8 with
`ANSI_QUOTES,NO_BACKSLASH_ESCAPES` as the server default: both accept the list. MariaDB 11.8
applies `ONLY_FULL_GROUP_BY` to tables but not through a merged view.

## What each engine refuses

Denied words match bare words only, never quoted text, so a column that shares a name can be
quoted (`[open]`, `` `into` ``, `"set"`).

Every statement is one query. Every `SELECT` must open the statement or follow `(`, `UNION`,
`ALL`, `EXCEPT`, `INTERSECT` or `DISTINCT`, except the main query of a `WITH`, which starts after
the `)` that closes the last common table expression at that `WITH`'s own depth (so a `WITH`
inside a derived table or subquery passes on MySQL and PostgreSQL). A parenthesized query right
after a value (a number, string, quoted name, placeholder or `)`) is a second statement too. So
`(SELECT 1) SELECT 2`, `SELECT 1 (SELECT 2)` and `[a]SELECT 2` are refused at any depth. A bare
name before the parenthesis (`SELECT a (SELECT 2)`) is not caught, since a function call has the
same shape; it can only read, and every other rule still applies inside it. One valid query is
refused by this rule: T-SQL `SELECT TOP (1) (SELECT 2) AS x` (or `TOP 1`); write `TOP (1) x = (SELECT 2)`.
PostgreSQL 14's `SEARCH` and `CYCLE` clauses on a recursive `WITH` are refused too, since the
main query's `SELECT` follows a word; order or filter in the main query instead.

A PostgreSQL statement must start with `SELECT`, `WITH`, `TABLE` or `VALUES` (after any opening
parentheses), and may not contain the bare words `INSERT`, `UPDATE`, `DELETE` or `MERGE`
anywhere, which refuses writable CTEs (`WITH d AS (DELETE ... RETURNING a) SELECT a FROM d`), a
`WITH` whose main statement writes, and `FOR UPDATE`; quote a column of one of those names.
Other statement words are not denied, so columns named `start`, `load` or `call` pass. sqlx
prepares every statement, so PostgreSQL runs exactly one, and the start rule refuses every
statement that is not a query (`COPY`, `SET`, `DO`, `PREPARE`, `LISTEN`, `LOAD`, `CALL`,
transaction control). Behind these rules, `BEGIN READ ONLY` refuses writes, DDL,
`SELECT ... INTO`, `FOR UPDATE`, `nextval()`, `lo_create()` and writable CTEs (checked live
2026-10-30 and 2026-11-01).

A query can still change its session through functions. A `set_config` is undone by the
rollback; a session advisory lock taken through `query_to_xml` or `ts_stat` is not (checked live on
PostgreSQL 17 and 18), so each run then sends `SELECT pg_catalog.pg_advisory_unlock_all(); RESET
ALL` and closes the connection if that fails (SQL.md, "Read-only guards"). For operators: two runs
that lock the same key wait on each other until the statement timeout, and revoking `EXECUTE` on
the advisory functions from the reader login makes every run close its connection. `setseed()`
leaves a harmless seed on the pooled connection.

Other server functions (`pg_read_file`, `dblink_exec`, `lo_import`) are left to the login's
grants: a reader login has no `EXECUTE` on them unless someone grants it. `pg_terminate_backend`
and `pg_cancel_backend` are executable by every login, but a role without
`pg_signal_backend` may signal only backends of its own role: another pooled connection of the
same resource login, never the control database or another login.

MySQL and MariaDB commit DDL through `START TRANSACTION READ ONLY` (checked 2026-10-30 on MySQL
8.4 and MariaDB 11: `DROP TABLE` and `CREATE TABLE` succeeded inside one, while writes such as
MySQL's `WITH ... DELETE` were refused with error 1792), and `SET`, user variables and named
locks persist on the pooled connection after the rollback. So a MySQL statement must start with
`SELECT` or `WITH` (after any opening parentheses) and may not contain `INTO` (user variables,
server files), `:=`, any variable (`@x`, `@@x`), `GET_LOCK` (bare or quoted; MySQL accepts
`` `GET_LOCK`(...) ``), or the bare words `INSERT`, `UPDATE`, `DELETE` and `MERGE` (so a
`WITH ... DELETE` is refused at save; this also refuses `FOR UPDATE` and the `INSERT()` string
function). MySQL has no statement that clears all user variables, and sqlx 0.9 does
not send `COM_RESET_CONNECTION`. `LAST_INSERT_ID(expr)` leaves harmless session state: a
later operation on the same pooled connection may read that number back.

Checked live 2026-10-30 through the run's own sequence: MariaDB 11.8 refuses `NEXT VALUE FOR`,
`NEXTVAL` and `SETVAL` inside it with error 1792, so no sequence words are denied; MySQL 8.4 and
MariaDB 11.8 refuse `FOR UPDATE SKIP LOCKED` (1142 or 1792); `FOR SHARE` and `LOCK IN SHARE MODE`
run on MySQL and hold shared row locks only until the rollback.

SQL Server is experimental ([SQL.md](SQL.md), "Configuration"). It has no read-only transaction, and
T-SQL runs several statements without `;`, so its rule is an allowlist over reserved keywords.
Every word that is a T-SQL reserved keyword (Microsoft's list of 185, stored in
`tsql_keywords.rs`) is refused unless it belongs to a `SELECT` query (`SELECT_GRAMMAR` there).

None of these starts a statement except `SELECT` and `WITH`, which the one-query rule follows,
and `FETCH`, which is allowed only as paging (`ROWS` or `ROW`, then `FETCH NEXT|FIRST`, then a
number, `@Pn` or `(`), never as a cursor fetch (`FETCH NEXT FROM c`). `CURRENT` and `OF` serve window frames
(`CURRENT ROW`) and temporal tables (`FOR SYSTEM_TIME AS OF`); `WHERE CURRENT OF` needs
`UPDATE` or `DELETE`. `OPTION` takes query hints (`USE PLAN` needs the refused `USE`). Refused
on purpose although a query could use them: `HOLDLOCK`, `INDEX` (table hints),
`DOUBLE PRECISION` and `NATIONAL` (write `FLOAT` and `NVARCHAR`), `IDENTITY`, `BROWSE`, `KEY`,
`TABLE` and the semantic search tables. So writes, DDL, `EXEC`, `SET`, `DECLARE`, transaction
control, `PRINT`, `RAISERROR`, `IF`, `RETURN`, `WAITFOR`, `GOTO`, cursors (`OPEN`, `FETCH`,
`CLOSE`, `DEALLOCATE`), `READTEXT`, `ADD SIGNATURE`, `KILL`, `USE` and `OPENROWSET` are all
refused as reserved words. Statement words that are not reserved are denied by name: `RECEIVE`,
`THROW` (which needs a `;` before it anyway), and the phrases `END CONVERSATION`, `MOVE
CONVERSATION`, `GET CONVERSATION`, `SEND ON` and `NEXT VALUE FOR`. A SQL Server statement must
also start with `SELECT` or `WITH`, use no variables but `@P1`, `@P2` (`@@` functions included),
no `:=`, and no four-part names (`server.database.schema.object`; three-part cross-database
names pass). A four-part column reference (`db.schema.table.column`) is refused too, since
telling it from a linked-server object needs a parser: alias the table and write
`alias.column`.

These rules work on tokens, not a parse tree. They guard against mistakes; read-only safety
rests on each resource's login having `SELECT` on its approved views and nothing else.

## Before deploying a rule change

Stored revisions are checked again when they load, so a revision the new rules refuse stops
working at deploy. A change to the pinned MySQL `sql_mode` matters too: with `ONLY_FULL_GROUP_BY`
a stored MySQL operation with a loose `GROUP BY` (a selected column neither grouped nor
aggregated) fails at run time, not at save, so dry-run each stored MySQL operation before any
change to the pin. This query on the control database lists the current revisions' operations
that the rules above may refuse. It is a candidate finder (a regular expression cannot follow
quotes): run a dry run of each hit, and after deploy watch the log for "stored revision fails a
save rule". Every SQL Server revision is listed, since the reserved-keyword rule and the
`experimental_sqlserver` flag both apply to it.

```sql
SELECT r.id, v.revision, coalesce(v.config->>'engine', 'postgres') AS engine, op->>'name' AS operation
  FROM resources r
  JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
 CROSS JOIN LATERAL jsonb_array_elements(v.config->'operations') AS op
 WHERE r.kind = 'sql'
   AND (op->>'sql' ~ '[^\x09\x0a\x0d\x20-\x7e]' OR op->>'sql' ~* '\m[0-9][0-9.e+-]*[a-z_$#@`''"[]' OR CASE coalesce(v.config->>'engine', 'postgres')
         WHEN 'postgres' THEN op->>'sql' ~* '(\$\$|\$[a-z_]\w*\$|u&[''"]|^[\s(]*(?!select|with|table|values)\w|\)\s*\(?\s*select|\m(search|cycle)\M)'
         WHEN 'mysql' THEN op->>'sql' ~* '(@|get_lock|\minto\M|:=|[^\s(,=<>][`''"][a-z_]|\)\s*\(?\s*select|^[\s(]*[^sw(])'
         ELSE true
       END)
 ORDER BY r.id, operation;
```

Zero limits are refused on load as well (`SQL.md`). This query lists current revisions that set
`max_rows`, `max_bytes` or `timeout_ms` to 0, or an operation's `max_rows` to 0:

```sql
SELECT r.id, v.revision
  FROM resources r
  JOIN resource_revisions v ON v.resource_id = r.id AND v.revision = r.current_revision
 WHERE r.kind = 'sql'
   AND (v.config->'max_rows' = '0' OR v.config->'max_bytes' = '0' OR v.config->'timeout_ms' = '0'
        OR EXISTS (SELECT 1 FROM jsonb_array_elements(v.config->'operations') AS op
                    WHERE op->'max_rows' = '0'))
 ORDER BY r.id;
```

## Sources

- Microsoft, "Reserved Keywords (Transact-SQL)",
  https://learn.microsoft.com/en-us/sql/t-sql/language-elements/reserved-keywords-transact-sql,
  read 2026-10-30 from the MicrosoftDocs/sql-docs `live` branch (page `ms.date` 2017-03-14): the
  SQL Server table of 185 keywords (Azure Synapse's own `LABEL` left out).
- Microsoft, "THROW (Transact-SQL)",
  https://learn.microsoft.com/en-us/sql/t-sql/language-elements/throw-transact-sql: the
  statement before `THROW` must end with `;`.
