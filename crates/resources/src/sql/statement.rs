//! Rules for operator-written statements, checked when a revision is saved (and again when a
//! stored revision is loaded): one statement without `;` or comments, engine-native placeholders
//! that match the declared parameters, and the per-engine statement shapes in `refused.rs`. Every
//! rule runs on the engine's tokens (`lexer.rs`), never on raw text.

use std::collections::HashSet;

use super::lexer::{Token, lex};
use crate::config::{Engine, ParamType, SqlConfig, is_ident};

/// The longest operation statement, in bytes. The console copies it (sqlConfig.ts); a test below
/// compares the two.
pub const MAX_STATEMENT_BYTES: usize = 10_000;

pub fn check(c: &SqlConfig) -> Result<(), String> {
    // Zero is not "no limit" here: `SET LOCAL statement_timeout = 0` and MySQL's 0 both turn the
    // server-side timeout off. Leave a field out to take the deployment limit.
    let zero_rows = c.max_rows == Some(0) || c.operations.iter().any(|op| op.max_rows == Some(0));
    if zero_rows || c.max_bytes == Some(0) || c.timeout_ms == Some(0) {
        return Err("max_rows, max_bytes and timeout_ms must be above 0 when set".into());
    }
    if !is_ident(&c.schema) {
        return Err("schema must be a lowercase identifier".into());
    }
    if c.operations.is_empty() {
        return Err("at least one operation is required".into());
    }
    let mut names = HashSet::new();
    for op in &c.operations {
        if !is_ident(&op.name) || !names.insert(op.name.as_str()) {
            return Err(format!("operation name {:?} is invalid or repeated", op.name));
        }
        if op.sql.trim().is_empty() || op.sql.len() > MAX_STATEMENT_BYTES || op.sql.contains(';') {
            return Err(format!("operation {} must be one statement without ';'", op.name));
        }
        let toks = lex(&op.sql, c.engine).map_err(|why| format!("operation {}: {why}", op.name))?;
        let (used, form) = placeholders(c.engine, &toks);
        if used != op.params.len() {
            return Err(format!(
                "operation {} uses {used} {form} placeholders but declares {} params",
                op.name,
                op.params.len()
            ));
        }
        if let Some(why) = super::refused::refused(c.engine, &toks) {
            return Err(format!("operation {}: {why}", op.name));
        }
        let mut pnames = HashSet::new();
        for p in &op.params {
            if !is_ident(&p.name) || !pnames.insert(p.name.as_str()) {
                return Err(format!("param name {:?} is invalid or repeated", p.name));
            }
            if p.ty == ParamType::Text && !p.max_len.is_some_and(|n| (1..=10_000).contains(&n)) {
                return Err(format!("text param {} needs max_len 1..10000", p.name));
            }
        }
    }
    Ok(())
}

/// Parameters a statement uses and how the engine writes them: the highest `$n` or `@Pn` (a
/// number may repeat), or the count of MySQL `?`.
pub fn placeholders(engine: Engine, toks: &[Token]) -> (usize, &'static str) {
    let numbers = toks.iter().filter_map(|t| match t {
        Token::Placeholder(n) => Some(*n),
        _ => None,
    });
    match engine {
        Engine::Postgres => (numbers.max().unwrap_or(0), "$n"),
        Engine::Mysql => (numbers.count(), "?"),
        Engine::Sqlserver => (numbers.max().unwrap_or(0), "@Pn"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SqlOperation;

    #[test]
    fn console_statement_limit_matches_the_server() {
        let console = include_str!("../../../../console/src/management/sqlConfig.ts");
        let line = format!("export const MAX_STATEMENT_BYTES = {MAX_STATEMENT_BYTES};");
        assert!(
            console.lines().any(|l| l == line),
            "console sqlConfig.ts must declare `{line}`"
        );
    }

    #[test]
    fn zero_limits_are_refused() {
        let config = |rows, bytes, timeout, op_rows| SqlConfig {
            engine: Engine::Postgres,
            database_url: "env:FACTS".to_owned().try_into().expect("ref"),
            schema: "facts".into(),
            max_rows: rows,
            max_bytes: bytes,
            timeout_ms: timeout,
            operations: vec![SqlOperation {
                name: "all".into(),
                description: None,
                sql: "SELECT a FROM t".into(),
                params: vec![],
                max_rows: op_rows,
            }],
        };
        assert_eq!(check(&config(None, None, None, None)), Ok(()));
        assert_eq!(check(&config(Some(1), Some(1), Some(1), Some(1))), Ok(()));
        for zero in [
            config(Some(0), None, None, None),
            config(None, Some(0), None, None),
            config(None, None, Some(0), None),
            config(None, None, None, Some(0)),
        ] {
            assert!(check(&zero).is_err(), "{zero:?}");
        }
    }

    /// The limit counts UTF-8 bytes, as the console does, so multibyte text reaches it sooner.
    #[test]
    fn the_statement_limit_counts_bytes() {
        let with = |sql: String| SqlConfig {
            engine: Engine::Postgres,
            database_url: "env:FACTS".to_owned().try_into().expect("ref"),
            schema: "facts".into(),
            max_rows: None,
            max_bytes: None,
            timeout_ms: None,
            operations: vec![SqlOperation {
                name: "all".into(),
                description: None,
                sql,
                params: vec![],
                max_rows: None,
            }],
        };
        // `SELECT '` and `' AS a` take 14 bytes.
        let ascii = |n: usize| format!("SELECT '{}' AS a", "x".repeat(n - 14));
        assert_eq!(check(&with(ascii(MAX_STATEMENT_BYTES))), Ok(()));
        assert!(check(&with(ascii(MAX_STATEMENT_BYTES + 1))).is_err());
        // 5,001 two-byte characters: 10,016 bytes but only 5,015 characters.
        let wide = format!("SELECT '{}' AS a", "é".repeat(5_001));
        assert!(wide.chars().count() < MAX_STATEMENT_BYTES && wide.len() > MAX_STATEMENT_BYTES);
        assert!(check(&with(wide)).is_err());
    }

    fn used(engine: Engine, sql: &str) -> Option<usize> {
        lex(sql, engine).ok().map(|t| placeholders(engine, &t).0)
    }

    #[test]
    fn placeholders_follow_each_engine_outside_quotes() {
        assert_eq!(used(Engine::Postgres, "SELECT $1, $2 WHERE x = $2"), Some(2));
        assert_eq!(
            used(Engine::Postgres, "SELECT '$9', \"a$8\", b$7 WHERE x = $1"),
            Some(1)
        );
        assert_eq!(
            used(Engine::Postgres, "SELECT a ?| b, c->>'k' FROM t WHERE d = $1"),
            Some(1)
        );
        assert_eq!(
            used(
                Engine::Sqlserver,
                "SELECT * FROM t WHERE a = @P1 AND b = @P2 AND c = '@P3'"
            ),
            Some(2)
        );
        assert_eq!(
            used(Engine::Sqlserver, "SELECT [@P4], a@P5 FROM t WHERE b = @P1"),
            Some(1)
        );
        assert_eq!(
            used(Engine::Mysql, "SELECT ? , '?' , `a?` FROM t WHERE b=?"),
            Some(2)
        );
        assert_eq!(
            used(Engine::Mysql, "SELECT 'it''s?', 'it\\'s?' WHERE a = ?"),
            Some(1)
        );
        assert_eq!(
            used(Engine::Mysql, "SELECT a[1] FROM t WHERE b = ?"),
            Some(1),
            "[ is not a quote on MySQL"
        );
        for (engine, sql) in [
            (Engine::Postgres, "SELECT 1 -- $1"),
            (Engine::Postgres, "SELECT /* $1 */ 1"),
            (Engine::Mysql, "SELECT 1 # ?"),
            (Engine::Mysql, "SELECT 'a"),
        ] {
            assert!(lex(sql, engine).is_err(), "{sql}");
        }
        assert_eq!(used(Engine::Mysql, "SELECT '--', \"/*\", '#'"), Some(0));
    }
}
