//! Statement-shape cases for `refused.rs`, through the engine lexer as at save.

use super::*;
use crate::sql::lexer::lex;

fn refused_on(engine: Engine, sql: &str) -> Option<String> {
    match lex(sql, engine) {
        Ok(toks) => refused(engine, &toks),
        Err(why) => Some(why.into()),
    }
}

fn all_pass(engine: Engine, cases: &[&str]) {
    for ok in cases {
        assert_eq!(refused_on(engine, ok), None, "{ok}");
    }
}

fn all_refused(engine: Engine, cases: &[&str]) {
    for bad in cases {
        assert!(refused_on(engine, bad).is_some(), "{bad}");
    }
}

#[test]
fn postgres_statements_are_one_query() {
    all_pass(
        Engine::Postgres,
        &[
            "SELECT a::int, b->>'k', c ?| ARRAY['x'], d #>> '{a}' FROM t WHERE e ILIKE $1",
            "SELECT ARRAY[1, 2][1], E'it\\'s', 'a -- b /* c # d', \"set\", settings FROM t",
            "WITH r AS (SELECT 1 AS n) SELECT n FROM r",
            "TABLE v_metrics",
            "VALUES (1, 'a'), (2, 'b')",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT * FROM (WITH c AS (SELECT 1 AS n) SELECT n FROM c) d",
            "SELECT (WITH c AS (SELECT 1 AS n) SELECT n FROM c), ARRAY(SELECT 1), f(a := 1)",
            "SELECT \"naïve\" FROM t WHERE a = 'é'",
            // Statement words are ordinary column names here: the start rule, READ ONLY and the
            // session reset after each run cover the statements (round 3, last fix round).
            "SELECT start, load, call FROM events",
            "SELECT unlisten, begin, rollback, copy, \"set\" FROM t WHERE a IN (SELECT 1) AND notify",
            "SELECT pg_advisory_lock(1)",
            // Write words are refused as bare words only; quoted names and strings pass.
            "SELECT \"update\", \"delete\", 'insert into t' FROM t",
        ],
    );
    all_refused(
        Engine::Postgres,
        &[
            "DROP TABLE x",
            // Writes fail the start rule, and a write word is refused anywhere, so writable
            // CTEs and a `WITH` whose main statement writes fail too.
            "INSERT INTO t VALUES (1)",
            "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
            "WITH w AS (INSERT INTO t (a) VALUES (1) RETURNING a) SELECT a FROM w",
            "WITH x AS (SELECT 1 AS a) UPDATE t SET a = 1 FROM x",
            "WITH x AS (SELECT 1 AS a) MERGE INTO t USING x ON true WHEN MATCHED THEN DELETE",
            "SELECT a FROM t FOR UPDATE",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            // Statements that are not queries fail the start rule.
            "PREPARE p AS SELECT 1",
            "DEALLOCATE ALL",
            "LOAD 'auto_explain'",
            "CALL p()",
            "LISTEN ch",
            "COMMIT",
            "(SELECT 1) SELECT 2",
            "SELECT 1 (SELECT 2)",
            "SELECT * FROM ((SELECT 1) SELECT 2) d",
            "SELECT 1e0FROM t",
            "SELECT 0xFROM t",
            "SELECT naïve FROM t",
            "SELECT\u{feff} 1",
            "COPY (SELECT 1) TO PROGRAM 'id'",
            "SET ROLE admin",
            "DO 'BEGIN PERFORM 1 END'",
            "SELECT $$x$$",
            "SELECT U&'d\\0061t'",
            "SELECT 1 -- x",
            // PostgreSQL 14 SEARCH and CYCLE clauses, and PostgreSQL 16 number forms.
            "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) SEARCH DEPTH FIRST BY n SET o SELECT n FROM t",
            "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) CYCLE n SET c USING p SELECT n FROM t",
            "SELECT 0b101",
            "SELECT 0o17",
            "SELECT 1_000",
        ],
    );
}

#[test]
fn mysql_statements_are_one_query() {
    all_pass(
        Engine::Mysql,
        &[
            "SELECT region FROM v_metrics WHERE region = ?",
            "WITH r AS (SELECT 1 AS n) SELECT n FROM r",
            "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT a FROM t UNION DISTINCT SELECT b FROM u",
            "SELECT REPLACE(note, 'a', 'b'), 'drop table', `into`, \"@x\" FROM v_metrics",
            "SELECT a, ROW_NUMBER() OVER (PARTITION BY b ORDER BY c) FROM t WHERE d IN (SELECT e FROM u)",
            "SELECT `1a` FROM t WHERE x = 1.5e3",
            "SELECT * FROM (WITH c AS (SELECT 1 AS n) SELECT n FROM c) AS d",
            "SELECT a FROM t WHERE a IN (WITH c AS (SELECT 1 AS n) SELECT n FROM c)",
            "SELECT (WITH c AS (SELECT 1 AS n) SELECT n FROM c) AS x",
            "SELECT `naïve`, 'é' FROM t",
        ],
    );
    all_refused(
        Engine::Mysql,
        &[
            "DROP TABLE notes",
            "CREATE TABLE x (a INT)",
            "SET time_zone = '+05:00'",
            "SELECT @x := 1",
            "SELECT a:=1",
            "SELECT a INTO @v FROM v_metrics",
            "WITH x AS (SELECT 1 AS note) DELETE FROM notes WHERE note IN (SELECT note FROM x)",
            "WITH x AS (SELECT 1 AS a) UPDATE t, x SET t.a = x.a",
            "SELECT a FROM v_metrics INTO OUTFILE '/tmp/x'",
            // Keywords glued to quotes, numbers and `@` (review of round 3).
            "SELECT `a`INTO OUTFILE '/tmp/x' FROM t",
            "SELECT \"a\"INTO DUMPFILE '/tmp/x'",
            "SELECT 'a'INTO DUMPFILE '/tmp/x'",
            "SELECT `x`INTO @v FROM t",
            "SELECT 1 INTO@v",
            "SELECT 1INTO @v",
            "SELECT 1e0INTO @v",
            "SELECT @v",
            "SELECT @@version",
            "SELECT 1 FROM t WHERE a = @`x`",
            "SELECT GET_LOCK('x', 0)",
            "SELECT `get_lock`('x', 0)",
            "(SELECT 1) SELECT 2",
            "SELECT `a`SELECT 2",
            "SELECT 1 # x",
            "SELECT 1 (SELECT 2)",
            "SELECT 'a' (SELECT 2)",
            "SELECT * FROM ((SELECT 1) SELECT 2) AS d",
            "SELECT * FROM (SELECT 1 (SELECT 2)) AS d",
            "SELECT 0xINTO @v",
            "SELECT 1eINTO @v",
            "SELECT 1.eINTO @v",
            "SELECT naïve FROM t",
            "SELECT\u{1}1",
        ],
    );
}

#[test]
fn sqlserver_statements_stay_one_read() {
    all_pass(
        Engine::Sqlserver,
        &[
            "SELECT region, visits FROM facts.v_region WHERE region = @P1",
            "WITH r AS (SELECT 1 AS n) SELECT n FROM r",
            "WITH r (n) AS (SELECT 1), s AS (SELECT n FROM r) SELECT n FROM s",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT 'commit -- insert /*' AS note, [update] FROM facts.t",
            "SELECT created_at, updated_by FROM facts.t",
            "SELECT CASE WHEN a = 1 THEN 'x' END AS b FROM facts.t ORDER BY a OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
            "SELECT a FROM facts.t UNION ALL SELECT b FROM facts.u EXCEPT SELECT c FROM facts.v",
            "SELECT a FROM facts.t WHERE a IN (SELECT b FROM facts.u) AND EXISTS (SELECT 1)",
            "SELECT [open], [close], value FROM db.facts.prices",
            "SELECT a, SUM(b) OVER (PARTITION BY c ORDER BY d) FROM facts.t WITH (NOLOCK) WHERE e = N'x'",
            "SELECT 1.5e3 AS a, 0x1F AS b, 0x AS c, #tmp.c FROM #tmp",
            "WITH XMLNAMESPACES ('urn:x' AS x) SELECT a FROM facts.t FOR XML PATH('r')",
            "SELECT TOP (10) PERCENT a FROM facts.t TABLESAMPLE (5 PERCENT) ORDER BY a DESC",
            "SELECT a FROM facts.t ORDER BY a OFFSET @P1 ROWS FETCH FIRST (@P2) ROWS ONLY",
            "SELECT STRING_AGG(a, ',') WITHIN GROUP (ORDER BY a) FROM facts.t",
            "SELECT SUM(a) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM facts.t",
            "SELECT TRY_CONVERT(INT, a), COALESCE(b, NULLIF(c, 0)), CURRENT_TIMESTAMP, USER FROM facts.t",
            "SELECT a FROM facts.t FOR SYSTEM_TIME AS OF '2026-01-01' CROSS APPLY facts.f(a) AS f",
            "SELECT a FROM facts.t WHERE CONTAINS(a, 'x') OPTION (RECOMPILE)",
            "SELECT [naïve], N'é' FROM facts.t",
            "SELECT TOP (1) x = (SELECT 2) FROM facts.t",
        ],
    );
    all_refused(
        Engine::Sqlserver,
        &[
            "SELECT 1 COMMIT INSERT INTO facts.t VALUES (1)",
            "SELECT 1 SET LOCK_TIMEOUT -1",
            "SELECT * INTO facts.copy FROM facts.t",
            "EXEC sp_who",
            "UPDATE facts.t SET a = 1",
            "select 1 exec('drop table x')",
            "SELECT * FROM OPENROWSET('SQLNCLI', 'x', 'SELECT 1')",
            "WAITFOR DELAY '00:00:05'",
            // Comments hid quotes from the scan (review of round 3).
            "SELECT 1 AS a -- '\nCOMMIT UPDATE facts.t SET a = 1 -- '",
            "SELECT 1 AS a /* ' */ COMMIT EXEC xp_cmdshell 'whoami' /* ' */",
            "SELECT 1 AS a -- [\nCOMMIT DROP TABLE facts.t -- ]",
            "SELECT 1 /*'*/ COMMIT DELETE FROM facts.t --'",
            "SELECT 1 AS a WAITFOR DELAY '00:01'",
            "SELECT 1 AS a WHILE 1 = 1 SELECT 2",
            "SELECT 1 AS a DECLARE @x INT",
            "SELECT 1 AS a SETUSER 'dbo'",
            "SELECT 1 AS a RECEIVE * FROM q",
            "SELECT 1 AS a END CONVERSATION @h",
            "SELECT 1 AS a DISABLE TRIGGER ALL ON facts.t",
            "SELECT NEXT VALUE FOR facts.seq",
            "SELECT * FROM srv.db.facts.t",
            "SELECT * FROM [srv] . [db]..[t]",
            "SELECT 1 AS a SELECT 2 AS b",
            "WITH r AS (SELECT 1 AS n) SELECT n FROM r SELECT 3",
            "SELECT 'a",
            // Keywords glued to quotes, numbers and `@` (review of round 3).
            "SELECT 1 AS [a]DELETE[facts].[t]",
            "SELECT 1 AS \"a\"EXEC[xp_cmdshell] 'whoami'",
            "SELECT 1 AS 'a'EXEC[xp_cmdshell] 'whoami'",
            "SELECT 1 AS [a]EXEC('COMMIT UPDATE facts.t SET a = 1')",
            "SELECT 1 AS [a]COMMIT[x]",
            "SELECT 1 AS [a]WAITFOR DELAY '00:10'",
            "SELECT 1 AS [a]SELECT 2 AS b",
            "SELECT [x]INTO facts.copy FROM facts.t",
            "SELECT 1 AS a FROM facts.t WHERE 1=1DELETE facts.t",
            "SELECT 1SELECT 2",
            "SELECT 1.0COMMIT",
            "SELECT 1e0WAITFOR DELAY '00:10'",
            "SELECT 1EXEC('x')",
            "SELECT 0x1FUPDATE facts.t SET a = 1",
            "(SELECT 1) SELECT 2",
            "(SELECT 1)SELECT 2",
            "WITH r AS (SELECT 1 AS n) (SELECT n FROM r) SELECT 2",
            "SELECT @x",
            "SELECT @@ROWCOUNT",
            "SELECT a FROM facts.t WHERE b = @p1",
            "SELECT 1 AS a:=1",
            // `0x` alone is an empty binary, and an exponent may have no digits (third review).
            "SELECT 0xWAITFOR DELAY '00:00:30'",
            "SELECT 0xKILL 53",
            "SELECT 0xUSE master",
            "SELECT 0xTRUNCATE TABLE t",
            "SELECT 0xROLLBACK PRINT 0xINSERT dbo.t VALUES (1)",
            "SELECT 1eWAITFOR DELAY '00:00:30'",
            "SELECT 1.eINSERT dbo.t VALUES (1)",
            "SELECT 1e+KILL 53",
            // C0 and format characters may be whitespace to T-SQL.
            "SELECT NEXT\u{1}VALUE FOR facts.seq",
            "SELECT * FROM srv.db.dbo\u{1}.t",
            "SELECT 1 AS a\u{200b}WAITFOR DELAY '00:01'",
            "SELECT naïve FROM facts.t",
            // Statement words that are reserved but were not denied.
            "SELECT 1 AS a PRINT 'x'",
            "SELECT 1 AS a RAISERROR('x', 16, 1)",
            "SELECT 1 AS a IF 1 = 1 SELECT 2 ELSE SELECT 3",
            "SELECT 1 AS a RETURN",
            "SELECT 1 AS a OPEN c",
            "SELECT 1 AS a FETCH NEXT FROM c",
            "SELECT a FROM facts.t ORDER BY a OFFSET 0 ROWS FETCH NEXT FROM c",
            "SELECT 1 AS a CLOSE c",
            "SELECT 1 AS a DEALLOCATE c",
            "SELECT 1 AS a READTEXT facts.t.c @p 0 1",
            "SELECT 1 AS a ADD SIGNATURE TO p BY CERTIFICATE c",
            "SELECT 1 AS a THROW 51000, 'x', 1",
            "SELECT a FROM facts.t WITH (HOLDLOCK)",
            "SELECT CAST(a AS DOUBLE PRECISION) FROM facts.t",
            "SELECT 1 (SELECT 2)",
            "SELECT [a] (SELECT 2)",
        ],
    );
}
