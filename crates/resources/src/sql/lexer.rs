//! A lexer per engine for operator-written statements. It splits a statement into typed tokens at
//! every boundary the engine itself sees, whitespace or not, so `[a]DELETE` and `'x'EXEC` each
//! yield the keyword as its own `Word`; where engines may disagree (`1DELETE`, `0xKILL`, a
//! control or non-ASCII character) it refuses instead. The save-time rules (`statement.rs`,
//! `refused.rs`) run on these tokens, and the console mirrors them in `sqlLexer.ts`.
//!
//! Engine rules (docs/SQL-STATEMENTS.md):
//! - Comments (`--`, `/*`, and `#` on MySQL) are refused anywhere outside quotes, and an unclosed
//!   quote or bracket is refused.
//! - `'...'` is a string everywhere (a doubled quote stays inside); MySQL also takes backslash
//!   escapes in `'...'` and `"..."` (its default `sql_mode`, pinned per run in `mysql.rs`), and
//!   PostgreSQL in `E'...'` only (`standard_conforming_strings`, pinned per run in `postgres.rs`).
//! - Quoted identifiers: `"..."` on PostgreSQL and SQL Server, `` `...` `` on MySQL, `[...]` on
//!   SQL Server. On MySQL `"..."` is a string.
//! - Only ASCII is read outside quotes: space, tab, LF and CR separate tokens, and any other
//!   control character, and every non-ASCII character (format characters such as a BOM or a
//!   zero-width space included), is refused there. A name with non-ASCII letters is quoted.
//! - Numbers: digits, an optional `.` and digits, an optional `e` with an optional sign and
//!   digits; `0x` then zero or more hex digits (SQL Server reads `0x` alone as an empty binary).
//!   A number glued to a name character or a quote (`0xWAITFOR`, `1e0INTO`, `1'a'`) is refused
//!   on every engine, rather than guessing where the engine ends the number.
//! - Words: an ASCII letter, `_` (or `#` on SQL Server) then letters, digits, `_` and `$` (and
//!   `@`, `#` on SQL Server). Uppercased.
//! - `@` starts a variable on MySQL and SQL Server (`@x`, `@@x`); SQL Server's `@P<n>` is a
//!   placeholder. MySQL's placeholder is `?`; PostgreSQL's is `$<n>`. PostgreSQL dollar quoting
//!   (`$$`, `$tag$`) and `U&` Unicode escapes are refused: plain quotes cover every operation.
//! - Operator characters run together into one token (`::`, `->>`, `?|`, `:=`); `( ) , . ; [ ]`
//!   and anything else stand alone.

use crate::config::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A bare word, uppercased.
    Word(String),
    /// A quoted identifier's text, with doubled quotes undone.
    QuotedIdent(String),
    Str,
    Number,
    /// `@x` or `@@x` as written (MySQL and SQL Server).
    Variable(String),
    /// `$n`, `@Pn` (the number) or MySQL's `?` (0).
    Placeholder(usize),
    Punct(String),
}

pub const COMMENTS: &str =
    "comments (--, /* */, and # on MySQL) are not allowed; describe the operation in its description";
const UNCLOSED: &str = "a quote or bracket is not closed";
const DOLLAR: &str = "dollar quoting ($$ or $tag$) is not allowed; use '...' strings";
const UNICODE: &str = "U& escapes are not allowed; write the characters themselves";
const DIGIT_NAME: &str = "a number is followed directly by a name or a quote; add a space, or quote a name that starts with a digit";
const CHARACTER: &str = "only ASCII is allowed outside quotes, and no control characters but tab and line breaks; quote a name with other letters";

/// The only characters that separate tokens.
fn space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

fn word_start(c: char, engine: Engine) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (engine == Engine::Sqlserver && c == '#')
}

/// A character that opens a quoted string or identifier on this engine.
fn quote_start(c: char, engine: Engine) -> bool {
    match c {
        '\'' | '"' => true,
        '`' => engine == Engine::Mysql,
        '[' => engine == Engine::Sqlserver,
        _ => false,
    }
}

fn word_char(c: char, engine: Engine) -> bool {
    name_char(c) || (engine == Engine::Sqlserver && matches!(c, '@' | '#'))
}

fn op_char(c: char, engine: Engine) -> bool {
    matches!(
        c,
        '+' | '-' | '*' | '/' | '<' | '>' | '=' | '~' | '!' | '%' | '^' | '&' | '|' | ':'
    ) || (engine == Engine::Postgres && matches!(c, '@' | '#' | '?' | '`'))
}

fn comment_at(s: &[char], i: usize, engine: Engine) -> bool {
    match (s[i], s.get(i + 1)) {
        ('-', Some('-')) | ('/', Some('*')) => true,
        ('#', _) => engine == Engine::Mysql,
        _ => false,
    }
}

/// From the opening quote at `i`: the index after the closing `end` and the text inside.
fn quoted(s: &[char], i: usize, end: char, backslash: bool) -> Result<(usize, String), &'static str> {
    let mut text = String::new();
    let mut j = i + 1;
    loop {
        match s.get(j) {
            None => return Err(UNCLOSED),
            Some('\\') if backslash => {
                j += 2;
                continue;
            }
            Some(&c) if c == end => {
                if s.get(j + 1) != Some(&end) {
                    return Ok((j + 1, text));
                }
                text.push(end);
                j += 2;
            }
            Some(&c) => {
                text.push(c);
                j += 1;
            }
        }
    }
}

fn digits(s: &[char], mut i: usize) -> usize {
    while s.get(i).is_some_and(char::is_ascii_digit) {
        i += 1;
    }
    i
}

/// The index after the number starting at `i` (a digit).
fn number(s: &[char], i: usize) -> usize {
    let at = |k: usize| s.get(k).copied();
    if at(i) == Some('0') && matches!(at(i + 1), Some('x' | 'X')) {
        let mut j = i + 2;
        while at(j).is_some_and(|c| c.is_ascii_hexdigit()) {
            j += 1;
        }
        return j;
    }
    let mut j = digits(s, i);
    if at(j) == Some('.') {
        j = digits(s, j + 1);
    }
    if matches!(at(j), Some('e' | 'E')) {
        let sign = usize::from(matches!(at(j + 1), Some('+' | '-')));
        j = digits(s, j + 1 + sign);
    }
    j
}

/// The statement's tokens, or why it is refused before any rule runs.
pub fn lex(sql: &str, engine: Engine) -> Result<Vec<Token>, &'static str> {
    let s: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&c) = s.get(i) {
        if space(c) {
            i += 1;
            continue;
        }
        if !c.is_ascii() || c.is_ascii_control() {
            return Err(CHARACTER);
        }
        if comment_at(&s, i, engine) {
            return Err(COMMENTS);
        }
        let next = s.get(i + 1).copied();
        let mysql = engine == Engine::Mysql;
        let (end, tok) = match c {
            '\'' => (quoted(&s, i, '\'', mysql)?.0, Token::Str),
            '"' if mysql => (quoted(&s, i, '"', true)?.0, Token::Str),
            '"' => quoted(&s, i, '"', false).map(|(e, t)| (e, Token::QuotedIdent(t)))?,
            '`' if mysql => quoted(&s, i, '`', false).map(|(e, t)| (e, Token::QuotedIdent(t)))?,
            '[' if engine == Engine::Sqlserver => {
                quoted(&s, i, ']', false).map(|(e, t)| (e, Token::QuotedIdent(t)))?
            }
            '?' if mysql => (i + 1, Token::Placeholder(0)),
            '@' if engine != Engine::Postgres => {
                let mut j = i + 1 + usize::from(next == Some('@'));
                while s.get(j).is_some_and(|&x| word_char(x, engine)) {
                    j += 1;
                }
                let text: String = s[i..j].iter().collect();
                let param = text
                    .strip_prefix("@P")
                    .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|n| n.parse().ok());
                let tok = match param {
                    Some(n) if engine == Engine::Sqlserver => Token::Placeholder(n),
                    _ => Token::Variable(text),
                };
                (j, tok)
            }
            '$' if engine == Engine::Postgres && next.is_some_and(|x| x.is_ascii_digit()) => {
                let j = digits(&s, i + 1);
                let n: String = s[i + 1..j].iter().collect();
                (j, Token::Placeholder(n.parse().unwrap_or(usize::MAX)))
            }
            '$' if engine == Engine::Postgres && next.is_some_and(|x| x == '$' || word_start(x, engine)) => {
                return Err(DOLLAR);
            }
            _ if c.is_ascii_digit() => {
                let j = number(&s, i);
                if s.get(j)
                    .is_some_and(|&x| word_char(x, engine) || quote_start(x, engine))
                {
                    return Err(DIGIT_NAME);
                }
                (j, Token::Number)
            }
            _ if word_start(c, engine) => {
                let mut j = i + 1;
                while s.get(j).is_some_and(|&x| word_char(x, engine)) {
                    j += 1;
                }
                let w: String = s[i..j].iter().collect::<String>().to_ascii_uppercase();
                match (engine, w.as_str(), s.get(j)) {
                    (Engine::Postgres, "E", Some('\'')) => (quoted(&s, j, '\'', true)?.0, Token::Str),
                    (Engine::Postgres, "U", Some('&')) if matches!(s.get(j + 1), Some('\'' | '"')) => {
                        return Err(UNICODE);
                    }
                    _ => (j, Token::Word(w)),
                }
            }
            _ if op_char(c, engine) => {
                let mut j = i;
                while s.get(j).is_some_and(|&x| op_char(x, engine)) {
                    if comment_at(&s, j, engine) {
                        return Err(COMMENTS);
                    }
                    j += 1;
                }
                (j, Token::Punct(s[i..j].iter().collect()))
            }
            _ => (i + 1, Token::Punct(c.to_string())),
        };
        out.push(tok);
        i = end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{Token::*, *};

    fn w(s: &str) -> Token {
        Word(s.into())
    }

    #[test]
    fn keywords_split_from_quotes_numbers_and_variables() {
        let ms = |s: &str| lex(s, Engine::Sqlserver);
        assert_eq!(ms("[a]DELETE"), Ok(vec![QuotedIdent("a".into()), w("DELETE")]));
        assert_eq!(ms("'a'EXEC"), Ok(vec![Str, w("EXEC")]));
        assert_eq!(
            ms("@P2 @@ROWCOUNT a@b #t 0x 0x1F 1e5 1.e+2"),
            Ok(vec![
                Placeholder(2),
                Variable("@@ROWCOUNT".into()),
                w("A@B"),
                w("#T"),
                Number,
                Number,
                Number,
                Number
            ])
        );
        for glued in [
            "1DELETE",
            "1.0COMMIT",
            "1e0WAITFOR",
            "0xWAITFOR",
            "0x1FUPDATE",
            "1eINSERT",
        ] {
            assert_eq!(ms(glued), Err(DIGIT_NAME), "{glued}");
        }
        for glued in ["1.eINSERT", "1e+KILL", "1'a'", "1[a]", "1#t", "1@P1"] {
            assert_eq!(ms(glued), Err(DIGIT_NAME), "{glued}");
        }
        for c in [
            '\u{1}', '\u{b}', '\u{c}', '\u{7f}', '\u{85}', '\u{a0}', '\u{200b}', '\u{feff}', 'é',
        ] {
            let sql = format!("SELECT NEXT{c}VALUE FOR s");
            assert_eq!(ms(&sql), Err(CHARACTER), "{c:?}");
        }
        assert_eq!(
            ms("SELECT N'é\u{1}', [naïve]\t\r\nFROM t"),
            Ok(vec![
                w("SELECT"),
                w("N"),
                Str,
                Punct(",".into()),
                QuotedIdent("naïve".into()),
                w("FROM"),
                w("T")
            ])
        );
        let my = |s| lex(s, Engine::Mysql);
        assert_eq!(
            my("`a`INTO@v ?"),
            Ok(vec![
                QuotedIdent("a".into()),
                w("INTO"),
                Variable("@v".into()),
                Placeholder(0)
            ])
        );
        assert_eq!(
            my("SELECT 'it\\'s', \"a\\\"b\""),
            Ok(vec![w("SELECT"), Str, Punct(",".into()), Str])
        );
        assert_eq!(my("SELECT 1INTO"), Err(DIGIT_NAME));
        assert_eq!(my("a:=1"), Ok(vec![w("A"), Punct(":=".into()), Number]));
        let pg = |s| lex(s, Engine::Postgres);
        assert_eq!(
            pg("x::int ->> a$1 $1 E'\\''"),
            Ok(vec![
                w("X"),
                Punct("::".into()),
                w("INT"),
                Punct("->>".into()),
                w("A$1"),
                Placeholder(1),
                Str
            ])
        );
        assert_eq!(pg("SELECT $$x$$"), Err(DOLLAR));
        assert_eq!(pg("SELECT $a$x$a$"), Err(DOLLAR));
        assert_eq!(pg("SELECT U&'x'"), Err(UNICODE));
        assert_eq!(pg("SELECT 1 +-- x"), Err(COMMENTS));
        assert_eq!(pg("SELECT 'a"), Err(UNCLOSED));
    }
}
