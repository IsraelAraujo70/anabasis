//! SQL statement counter for prepared-statement validation, by the lexical rules of each database.
//!
//! `sql_write`, `sql`, and SQL `formal.probes` execute via PostgreSQL's extended
//! query protocol (`tx.execute` / `tx.query_one`), which rejects multiple commands
//! in a single statement with `cannot insert multiple commands into a prepared statement`.
//! By contrast, `requires.fixtures[].sql` uses `tx.batch_execute` and intentionally
//! permits multi-statement scripts.

use anyhow::{Result, bail};

use crate::config::DatabaseKind;

/// Counts non-empty top-level SQL statements in `sql` according to PostgreSQL
/// lexical rules (`scan.l`, `standard_conforming_strings = on`).
///
/// Correctly ignores `;` inside:
/// - standard single-quoted string literals `'...'` (with `''` escapes)
/// - C-style escape string literals `E'...'` / `e'...'` (with `\'` / `\\` and `''` escapes)
/// - double-quoted identifiers `"..."` (with `""` escapes)
/// - dollar-quoted string literals `$$...$$` and `$tag$...$tag$`
/// - line comments `-- ... \n`
/// - nested block comments `/* ... /* ... */ ... */`
///
/// Trailing semicolons (including with trailing whitespace or comments) do not
/// start a new statement.
pub fn count_sql_statements(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut statements = 0usize;
    let mut in_statement = false;

    while i < len {
        let b = bytes[i];

        // 1. Whitespace (ASCII fast-path + Unicode).
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b >= 0x80 {
            let ch = sql[i..].chars().next().unwrap();
            if ch.is_whitespace() {
                i += ch.len_utf8();
                continue;
            }
        }

        // 2. Line comment: `--` until `\n` or EOF.
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // 3. Block comment (nested in PostgreSQL): `/* ... */`.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // 4. Top-level statement terminator `;`.
        if b == b';' {
            in_statement = false;
            i += 1;
            continue;
        }

        // Any other token belongs to a real SQL statement.
        if !in_statement {
            in_statement = true;
            statements += 1;
        }

        // 5. Standard single-quoted string literal `'...'`.
        if b == b'\'' {
            i = consume_single_quoted(sql, i + 1, false);
            continue;
        }

        // 6. Double-quoted identifier `"..."`.
        if b == b'"' {
            i = consume_double_quoted(bytes, i + 1);
            continue;
        }

        // 7. Dollar-quoted string literal `$$...$$` or `$tag$...$tag$`.
        if b == b'$' {
            if let Some(tag_end) = parse_dollar_quote_tag(sql, i) {
                let tag = &sql[i..tag_end];
                if let Some(rel_close) = sql[tag_end..].find(tag) {
                    i = tag_end + rel_close + tag.len();
                } else {
                    i = len;
                }
                continue;
            }
            i += 1;
            continue;
        }

        // 8. Unquoted identifier (also detects `E'...'` / `e'...'` escape string
        //    literals and keeps `$` inside identifiers like `foo$bar$`).
        if is_ident_start(sql, i) {
            let start = i;
            i = consume_ident(sql, i);
            let ident = &sql[start..i];
            if (ident == "E" || ident == "e") && i < len && bytes[i] == b'\'' {
                i = consume_single_quoted(sql, i + 1, true);
            }
            continue;
        }

        // 9. Any other single character (digits, operators, punctuation, etc.).
        let ch = sql[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    statements
}

/// [`count_sql_statements`] by the rules of MySQL: `\'` ends no string, `` `a;b` `` is a name, `#`
/// begins a comment, `--` only does before a space, and comments do not nest.
pub fn count_mysql_statements(sql: &str) -> usize {
    let mut statements = 0;
    let mut in_statement = false;
    let mut rest = sql;
    while let Some((token, after)) = next_mysql_token(rest) {
        match token {
            ";" => in_statement = false,
            _ if !in_statement => {
                in_statement = true;
                statements += 1;
            }
            _ => {}
        }
        rest = after;
    }
    statements
}

/// The word a statement begins with, in MySQL.
pub(crate) fn first_mysql_word(sql: &str) -> &str {
    next_mysql_token(sql).map_or("", |(token, _)| token)
}

/// The next word, string, quoted name or sign, and what comes after it.
fn next_mysql_token(sql: &str) -> Option<(&str, &str)> {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        let dashes = rest
            .strip_prefix("--")
            .is_some_and(|r| !r.starts_with(|c: char| !c.is_whitespace() && !c.is_control()));
        if rest.starts_with('#') || dashes {
            rest = rest.split_once('\n')?.1;
        } else if rest.starts_with("/*") && !rest.starts_with("/*!") {
            rest = rest[2..].split_once("*/")?.1;
        } else {
            break;
        }
    }
    let first = rest.chars().next()?;
    let end = match first {
        '\'' | '"' => consume_quoted(rest, first, true),
        '`' => consume_quoted(rest, first, false),
        // The server runs what is inside.
        '/' if rest.starts_with("/*!") => rest.find("*/").map_or(rest.len(), |at| at + 2),
        _ if is_ident_start(rest, 0) => consume_ident(rest, 0),
        _ => first.len_utf8(),
    };
    Some(rest.split_at(end))
}

/// Where a string or a name in quotes ends. A doubled quote is one more character of it.
fn consume_quoted(sql: &str, quote: char, backslash_escapes: bool) -> usize {
    let mut chars = sql.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if c == '\\' && backslash_escapes {
            chars.next();
        } else if c == quote && chars.next_if(|(_, next)| *next == quote).is_none() {
            return at + quote.len_utf8();
        }
    }
    sql.len()
}

/// Where a spec has SQL that is one statement.
#[derive(Clone, Copy)]
pub(super) enum SqlPlace {
    Query,
    Write,
    Probe,
}

/// Validates that `sql` contains exactly one top-level SQL statement. Without a `kind`, when the
/// configuration was not read yet, it is enough that one of the databases takes it as one.
pub(super) fn validate_single_sql_statement(
    sql: &str,
    place: SqlPlace,
    kind: Option<DatabaseKind>,
) -> Result<()> {
    let (empty_err, multi_subject, unit, split_hint) = match place {
        SqlPlace::Query => (
            "query cannot be empty",
            "sql",
            "SQL query per step",
            "split into separate sql steps",
        ),
        SqlPlace::Write => (
            "statement cannot be empty",
            "sql_write",
            "SQL command per step",
            "split into separate sql_write steps",
        ),
        SqlPlace::Probe => (
            "sql query cannot be empty",
            "sql probe",
            "SQL query",
            "split into separate sql probes",
        ),
    };
    let found = match kind {
        Some(DatabaseKind::Mysql) => count_mysql_statements(sql),
        None if count_mysql_statements(sql) == 1 => 1,
        Some(DatabaseKind::Postgres) | None => count_sql_statements(sql),
    };
    match found {
        0 => bail!("{empty_err}"),
        1 => Ok(()),
        n => bail!(
            "{multi_subject} executes via a prepared statement and accepts only 1 {unit} (found {n}); {split_hint}"
        ),
    }
}

fn consume_single_quoted(sql: &str, mut i: usize, backslash_escapes: bool) -> usize {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    while i < len {
        match bytes[i] {
            b'\\' if backslash_escapes => {
                i += 1;
                if i < len {
                    let ch = sql[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
            }
            b'\'' => {
                if i + 1 < len && bytes[i + 1] == b'\'' {
                    i += 2;
                } else {
                    return i + 1;
                }
            }
            _ => i += 1,
        }
    }
    len
}

fn consume_double_quoted(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        if bytes[i] == b'"' {
            if i + 1 < len && bytes[i + 1] == b'"' {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    len
}

/// Parses a PostgreSQL dollar-quote opening delimiter (`$$` or `$tag$`) starting at
/// `start` (which must point at `'$'`), returning the byte index immediately after
/// the closing `'$'` of the opening tag.
fn parse_dollar_quote_tag(sql: &str, start: usize) -> Option<usize> {
    let mut iter = sql[start + 1..].char_indices();
    let (first_rel, first_ch) = iter.next()?;
    if first_ch == '$' {
        return Some(start + 1 + first_rel + 1);
    }
    if !is_dolq_start(first_ch) {
        return None;
    }
    for (rel, ch) in iter {
        if ch == '$' {
            return Some(start + 1 + rel + 1);
        }
        if !is_dolq_cont(ch) {
            return None;
        }
    }
    None
}

fn is_dolq_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || (!ch.is_ascii() && !ch.is_whitespace())
}

fn is_dolq_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || (!ch.is_ascii() && !ch.is_whitespace())
}

fn is_ident_start(sql: &str, i: usize) -> bool {
    let Some(ch) = sql[i..].chars().next() else {
        return false;
    };
    ch.is_ascii_alphabetic() || ch == '_' || (!ch.is_ascii() && !ch.is_whitespace())
}

fn consume_ident(sql: &str, i: usize) -> usize {
    let mut end = i;
    for (rel, ch) in sql[i..].char_indices() {
        let is_cont = ch.is_ascii_alphanumeric()
            || ch == '_'
            || ch == '$'
            || (!ch.is_ascii() && !ch.is_whitespace());
        if !is_cont {
            return i + rel;
        }
        end = i + rel + ch.len_utf8();
    }
    end
}
