//! Statement-shape rules per engine, applied to the engine's tokens (`lexer.rs`) at save and when
//! a stored revision loads. Denied words match bare `Word` tokens only, so a quoted column of the
//! same name passes.
//!
//! Every engine: the statement starts with a query word (after any opening parentheses) and is
//! one query (`second_statement`), and the data-changing words (`WRITES`) are refused anywhere,
//! so a writable CTE (`WITH d AS (DELETE ... RETURNING a) SELECT a FROM d`) or a `WITH` whose
//! main statement writes fails at save. sqlx prepares every PostgreSQL statement, so PostgreSQL
//! runs exactly one, and the start rule leaves only queries. `BEGIN READ ONLY` still refuses
//! writes and DDL behind these rules (a function such as `lo_create`), and after the rollback the run
//! releases session advisory locks and resets settings (`postgres.rs`), since a function that
//! runs SQL text (`query_to_xml`, `ts_stat`) can take a lock no word list sees. Other server
//! functions (`set_config`, `pg_read_file`, `dblink_exec`, `pg_terminate_backend`) are left to
//! the login's grants, which remain the boundary for every engine.

use super::lexer::Token;
use super::tsql_keywords::{RESERVED, SELECT_GRAMMAR, has};
use crate::config::Engine;

/// Data-changing statement words, refused on PostgreSQL and MySQL (SQL Server refuses them as
/// reserved keywords). `UPDATE` also refuses a `FOR UPDATE` row lock, which the read-only
/// transaction refuses anyway, and on MySQL the `INSERT(...)` string function.
const WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE"];

/// Words a MySQL operation may not contain. With the `SELECT`/`WITH` start rule (MySQL commits
/// DDL through `START TRANSACTION READ ONLY`: checked 2026-10-30 on 8.4 and MariaDB 11), this
/// leaves `SELECT ... INTO` (user variables and server files) and `GET_LOCK`, a named lock that
/// outlives the rollback on a pooled connection. `:=` and every `@` variable are refused too.
const MYSQL_DENIED: &[&str] = &["GET_LOCK", "INTO"];

/// SQL Server has no read-only transaction, and T-SQL runs several statements without ';'. Every
/// reserved keyword outside the `SELECT` grammar (`tsql_keywords.rs`) is refused, which covers
/// writes, DDL, `EXEC`, transaction control, `SET`, `DECLARE`, control flow, `WAITFOR`, `PRINT`,
/// cursors and remote sources. These statement words are not reserved: `RECEIVE`, and `THROW`
/// (which needs a `;` before it anyway). The login's own permissions remain the boundary; this
/// guards against mistakes.
const SQLSERVER_DENIED: &[&str] = &["RECEIVE", "THROW"];

/// SQL Server phrases of words that are not reserved, or ordinary alone (`CASE ... END`).
const SQLSERVER_PHRASES: &[&[&str]] = &[
    &["END", "CONVERSATION"],
    &["MOVE", "CONVERSATION"],
    &["GET", "CONVERSATION"],
    &["SEND", "ON"],
    &["NEXT", "VALUE", "FOR"],
];

fn word(t: &Token) -> Option<&str> {
    match t {
        Token::Word(w) => Some(w),
        _ => None,
    }
}

fn punct(t: Option<&Token>, p: &str) -> bool {
    matches!(t, Some(Token::Punct(x)) if x == p)
}

/// Why a statement's tokens are refused for its engine, if they are.
pub fn refused(engine: Engine, toks: &[Token]) -> Option<String> {
    let (denied, name, starts): (&[&str], _, &[&str]) = match engine {
        Engine::Postgres => (&[], "PostgreSQL", &["SELECT", "WITH", "TABLE", "VALUES"]),
        Engine::Mysql => (MYSQL_DENIED, "MySQL", &["SELECT", "WITH"]),
        Engine::Sqlserver => (SQLSERVER_DENIED, "SQL Server", &["SELECT", "WITH"]),
    };
    let first = toks.iter().find(|t| !punct(Some(t), "("));
    if !first.and_then(word).is_some_and(|w| starts.contains(&w)) {
        return Some(format!(
            "a {name} statement must start with {}",
            starts.join(", ")
        ));
    }
    if engine != Engine::Postgres {
        if toks
            .iter()
            .any(|t| matches!(t, Token::Punct(p) if p.contains(":=")))
        {
            return Some(format!("':=' is not allowed in a {name} operation"));
        }
        if toks.iter().any(|t| matches!(t, Token::Variable(_))) {
            return Some(match engine {
                Engine::Mysql => "variables (@x, @@x) are not allowed in a MySQL operation".into(),
                _ => "variables other than the @P1, @P2 parameters are not allowed in a SQL Server operation"
                    .into(),
            });
        }
    }
    let writes = if engine == Engine::Sqlserver {
        &[][..]
    } else {
        WRITES
    };
    if let Some(w) = toks
        .iter()
        .filter_map(word)
        .find(|w| denied.contains(w) || writes.contains(w))
    {
        return Some(format!(
            "{w} is not allowed in a {name} operation (quote a column of that name)"
        ));
    }
    match engine {
        // A built-in function may be called by its quoted name (`` `GET_LOCK`(...) ``, checked
        // 2026-10-30 on MySQL 8.4 and MariaDB 11), so the lock function is refused quoted too.
        Engine::Mysql
            if toks
                .iter()
                .any(|t| matches!(t, Token::QuotedIdent(n) if n.eq_ignore_ascii_case("GET_LOCK"))) =>
        {
            return Some("GET_LOCK is not allowed in a MySQL operation".into());
        }
        Engine::Sqlserver => {
            if let Some(why) = refused_sqlserver(toks) {
                return Some(why);
            }
        }
        Engine::Postgres | Engine::Mysql => {}
    }
    second_statement(toks)
        .then(|| format!("a {name} operation is one query; a second statement is not allowed"))
}

fn refused_sqlserver(toks: &[Token]) -> Option<String> {
    for (i, t) in toks.iter().enumerate() {
        let Some(w) = word(t) else { continue };
        let allowed = match w {
            "FETCH" => offset_fetch(toks, i),
            _ => !has(RESERVED, w) || has(SELECT_GRAMMAR, w),
        };
        if !allowed {
            return Some(format!(
                "{w} is a T-SQL reserved keyword that a query does not use here (quote a column of that name)"
            ));
        }
    }
    if let Some(p) = SQLSERVER_PHRASES.iter().find(|p| {
        toks.windows(p.len())
            .any(|w| w.iter().zip(p.iter()).all(|(t, x)| word(t) == Some(*x)))
    }) {
        return Some(format!(
            "{} is not allowed in a SQL Server operation",
            p.join(" ")
        ));
    }
    four_part(toks).then(|| {
        "four-part names (server.database.schema.object) are not allowed; alias the table and name columns as alias.column".into()
    })
}

/// `FETCH` at `i` is the paging clause `... ROWS FETCH NEXT|FIRST <n|@Pn|(expr)> ...`, not a
/// cursor fetch (`FETCH NEXT FROM c`).
fn offset_fetch(toks: &[Token], i: usize) -> bool {
    let at = |k: usize| toks.get(k);
    i > 0
        && matches!(at(i - 1).and_then(word), Some("ROWS" | "ROW"))
        && matches!(at(i + 1).and_then(word), Some("NEXT" | "FIRST"))
        && (matches!(at(i + 2), Some(Token::Number | Token::Placeholder(_))) || punct(at(i + 2), "("))
}

/// A second statement. Every `SELECT` must open the statement or follow `(` or a set operator,
/// except the main query of a `WITH`, which starts after the `)` that closes the last common
/// table expression at the `WITH`'s own depth (so a `WITH` inside a derived table or subquery
/// passes). A parenthesized query right after a value (`SELECT 1 (SELECT 2)`) is a second
/// statement too. T-SQL needs no `;` between statements, so `(SELECT 1) SELECT 2`, `[a]SELECT 2`
/// and `1 SELECT 2` are two.
fn second_statement(toks: &[Token]) -> bool {
    // Per open parenthesis (and the top level): whether a `WITH` there still waits for its main
    // query.
    let mut pending = vec![false];
    let mut prev: Option<&Token> = None;
    for (i, t) in toks.iter().enumerate() {
        let top = pending.len() - 1;
        let opens_main = pending[top] && punct(prev, ")") && !punct(Some(t), ",") && word(t) != Some("AS");
        if opens_main {
            pending[top] = false;
        }
        match t {
            Token::Punct(p) if p == "(" => {
                let query = matches!(toks.get(i + 1).and_then(word), Some("SELECT" | "WITH"));
                let after_value = punct(prev, ")")
                    || matches!(
                        prev,
                        Some(Token::Number | Token::Str | Token::QuotedIdent(_) | Token::Placeholder(_))
                    );
                if query && after_value && !opens_main {
                    return true;
                }
                pending.push(false);
            }
            Token::Punct(p) if p == ")" && pending.len() > 1 => {
                pending.pop();
            }
            Token::Word(w) if w == "WITH" && (prev.is_none() || punct(prev, "(")) => {
                pending[top] = true;
            }
            Token::Word(w) if w == "SELECT" && !opens_main => {
                let after_set = match prev {
                    None => true,
                    Some(Token::Punct(p)) => p == "(",
                    Some(Token::Word(w)) => {
                        matches!(w.as_str(), "UNION" | "ALL" | "EXCEPT" | "INTERSECT" | "DISTINCT")
                    }
                    Some(_) => false,
                };
                if !after_set {
                    return true;
                }
            }
            _ => {}
        }
        prev = Some(t);
    }
    false
}

/// A dotted name with four or more parts (`a.b.c.d`, `[a]..[b].c`; empty parts count). A
/// four-part column reference (`db.schema.table.column`) is refused too: telling it from a
/// linked-server object needs a parser.
fn four_part(toks: &[Token]) -> bool {
    let (mut dots, mut after_name) = (0, false);
    for t in toks {
        match t {
            Token::Word(_) | Token::QuotedIdent(_) => {
                if after_name {
                    dots = 0;
                }
                after_name = true;
            }
            Token::Punct(p) if p == "." => {
                dots += 1;
                after_name = false;
                if dots >= 3 {
                    return true;
                }
            }
            _ => (dots, after_name) = (0, false),
        }
    }
    false
}

#[cfg(test)]
#[path = "refused_tests.rs"]
mod tests;
