//! The Postgres database adapter: its SQL, as far as the model needs it
//! (advisory locks, `SELECT ... FOR UPDATE` on one row, which tables a
//! statement writes), its isolation levels, and what a failed statement does
//! to its transaction.
//!
//! What it maps onto the generic IR:
//!
//! | Postgres | IR |
//! |---|---|
//! | `SELECT pg_advisory_xact_lock(<key>)` | a `key` lock; a function around the key (`hashtext`) is its `fn` |
//! | `SELECT ... FROM t WHERE <unique column> = $n FOR UPDATE` (or `FOR NO KEY UPDATE`) | a `row` lock |
//! | session, shared and `try` advisory locks, other row locks | left out, with an `uncovered` entry (a lock only removes interleavings) |
//! | `UPDATE` of a tracked table | a write of any status to `"*"` |
//! | other writes to a tracked table, `CALL`, `DO` | `havoc` |
//! | no level asked for | `read_committed`, the server default |
//! | `READ UNCOMMITTED` | `read_committed`: Postgres runs it so |

use super::{Database, ExactRowLock, KeyExpr, KeyItem, RawStatement, SelectCols};
use crate::ir::Isolation;

/// Postgres, as Prisma's `postgresql` provider reaches it.
#[derive(Debug)]
pub struct Postgres;

pub static POSTGRES: Postgres = Postgres;

impl Database for Postgres {
    fn name(&self) -> &'static str {
        "postgresql"
    }

    fn default_isolation(&self) -> Isolation {
        Isolation::ReadCommitted
    }

    fn provided_isolation(&self, asked: Isolation) -> Isolation {
        match asked {
            Isolation::ReadUncommitted => Isolation::ReadCommitted,
            // Postgres has no level by that name.
            Isolation::Snapshot => Isolation::Unknown,
            other => other,
        }
    }

    fn classify(&self, sql: &str, tables: &[String]) -> RawStatement {
        classify(sql, tables)
    }

    fn may_change(&self, sql: &str) -> bool {
        may_change(sql)
    }

    fn is_exact_lock_outside_tx(&self, sql: &str, row: Option<ExactRowLock<'_>>) -> bool {
        is_exact_lock_outside_tx(sql, row)
    }

    fn error_aborts_transaction(&self) -> bool {
        // Any error inside a transaction aborts it: later statements fail
        // and its `COMMIT` rolls back.
        true
    }
}

/// Whether a raw statement may change data: anything but a plain `SELECT`
/// (or `WITH`) that calls no function that may write.
fn may_change(sql: &str) -> bool {
    let words = sql_words(sql);
    let select = matches!(words.first().map(|w| w.0.as_str()), Some("SELECT" | "WITH"));
    let writes = words
        .iter()
        .enumerate()
        .any(|(i, (w, _))| match w.as_str() {
            // `FOR UPDATE` and `FOR NO KEY UPDATE` lock: a lock the IR does
            // not know only means fewer interleavings.
            "UPDATE" => {
                let before = |n: usize| i.checked_sub(n).map(|j| words[j].0.as_str());
                before(1) != Some("FOR") && (before(1), before(2)) != (Some("KEY"), Some("NO"))
            }
            "INSERT" | "DELETE" | "MERGE" | "CALL" | "DO" | "COPY" | "TRUNCATE" => true,
            _ => false,
        });
    // A function a `SELECT` calls may write (`SELECT close_order($1)`):
    // only the ones known not to are harmless, and never when schema-qualified.
    let calls = words.iter().enumerate().any(|(i, (w, call))| {
        *call
            && (!HARMLESS.contains(&w.as_str())
                || i.checked_sub(1).is_some_and(|j| words[j].0 == "."))
    });
    !(select && !writes && !calls)
}

/// SQL words followed by `(` that call nothing that writes: keywords and
/// built-in functions, advisory locks included.
const HARMLESS: &[&str] = &[
    "LIMIT",
    "OFFSET",
    "BY",
    "THEN",
    "ELSE",
    "WHEN",
    "CASE",
    "SELECT",
    "WITH",
    "AS",
    "IN",
    "VALUES",
    "EXISTS",
    "ANY",
    "ALL",
    "FROM",
    "JOIN",
    "ON",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "OVER",
    "FILTER",
    "USING",
    "CAST",
    "COALESCE",
    "NULLIF",
    "GREATEST",
    "LEAST",
    "LOWER",
    "UPPER",
    "LENGTH",
    "CONCAT",
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "NOW",
    "ROW",
    "ARRAY",
    "HASHTEXT",
    "HASHTEXTEXTENDED",
    "EXTRACT",
    "DATE_TRUNC",
    "PG_ADVISORY_XACT_LOCK",
    "PG_ADVISORY_XACT_LOCK_SHARED",
    "PG_ADVISORY_LOCK",
    "PG_TRY_ADVISORY_XACT_LOCK",
    "PG_TRY_ADVISORY_LOCK",
];

/// The words of an SQL text, upper-cased, outside string literals, quoted
/// identifiers, and comments (`--` and nested `/* ... */`), each with whether
/// a `(` follows it. Preserves `.` tokens so schema-qualified calls are not
/// mistaken for unqualified built-ins.
fn sql_words(sql: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut word = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            if !word.is_empty() {
                out.push((std::mem::take(&mut word), false));
            }
            while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            if !word.is_empty() {
                out.push((std::mem::take(&mut word), false));
            }
            i += 2;
            let mut depth = 1usize;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if c == '\'' || c == '"' {
            if !word.is_empty() {
                out.push((std::mem::take(&mut word), false));
            }
            let q = c;
            i += 1;
            while i < chars.len() {
                if chars[i] == q {
                    if chars.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            // A quoted name is a word of its own: `"close_order"(` calls it.
            out.push(("\"".into(), false));
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            word.extend(c.to_uppercase());
            i += 1;
            continue;
        }
        if !word.is_empty() {
            out.push((std::mem::take(&mut word), false));
        }
        if c == '(' {
            if let Some(last) = out.last_mut().filter(|l| !l.0.is_empty()) {
                last.1 = true;
            }
        } else if c == '.' {
            out.push((".".into(), false));
        } else if !c.is_whitespace() {
            out.push((String::new(), false));
        }
        i += 1;
    }
    if !word.is_empty() {
        out.push((word, false));
    }
    out.retain(|(w, _)| !w.is_empty());
    out
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Quoted(String),
    Str(String),
    Param(usize),
    Punct(char),
    Concat,
    Cast,
}

/// Classifies one raw statement. `tables` are the tracked tables.
fn classify(text: &str, tables: &[String]) -> RawStatement {
    let mut tokens = tokenize(text);
    while tokens.last() == Some(&Token::Punct(';')) {
        tokens.pop();
    }
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let mentioned: Vec<String> = tables
        .iter()
        .filter(|table| {
            tokens.iter().any(|t| match t {
                Token::Quoted(q) => q == *table,
                Token::Word(w) => w.eq_ignore_ascii_case(table),
                _ => false,
            })
        })
        .cloned()
        .collect();

    let writes: Vec<&str> = ["update", "insert", "delete", "merge", "truncate", "copy"]
        .into_iter()
        .filter(|kw| tokens.iter().any(|t| word(t, kw)))
        .collect();
    let first = tokens.first();
    if first.is_some_and(|t| ["call", "do", "execute"].iter().any(|kw| word(t, kw))) {
        return RawStatement::Anything;
    }
    if !writes.is_empty() && !is_locking_select(&tokens) {
        if mentioned.is_empty() {
            return RawStatement::Harmless;
        }
        let update_only = writes == ["update"] && first.is_some_and(|t| word(t, "update"));
        return if update_only {
            RawStatement::Update(mentioned)
        } else {
            RawStatement::OtherWrite(mentioned)
        };
    }
    if let Some(lock) = advisory(&tokens) {
        return lock;
    }
    if let Some(at) = tokens.iter().position(|t| word(t, "for")) {
        if let Some(lock) = row_lock(&tokens, at) {
            return lock;
        }
        if tokens[at..]
            .iter()
            .any(|t| word(t, "update") || word(t, "share"))
        {
            return RawStatement::OtherLock(
                "a row lock the extractor cannot read (only `SELECT ... FROM <table> WHERE <unique column> = $n FOR UPDATE` is modeled): left out",
            );
        }
    }
    if first.is_some_and(|t| word(t, "select") || word(t, "with") || word(t, "values")) {
        return RawStatement::Harmless;
    }
    if mentioned.is_empty() {
        RawStatement::Harmless
    } else {
        RawStatement::OtherWrite(mentioned)
    }
}

fn is_locking_select(tokens: &[Token]) -> bool {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    tokens.first().is_some_and(|t| word(t, "select"))
        && tokens
            .windows(2)
            .any(|w| word(&w[0], "for") && (word(&w[1], "update") || word(&w[1], "no")))
        && !tokens.iter().any(|t| {
            ["insert", "delete", "merge", "truncate"]
                .iter()
                .any(|kw| word(t, kw))
        })
}

fn advisory(tokens: &[Token]) -> Option<RawStatement> {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let mut saw_xact = false;
    for t in tokens {
        let name = match t {
            Token::Word(w) | Token::Quoted(w) => w,
            _ => continue,
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("pg_") && lower.contains("advisory") {
            if lower != "pg_advisory_xact_lock" {
                return Some(RawStatement::OtherLock(
                    "an advisory lock other than `pg_advisory_xact_lock` (session, shared or try variant): left out",
                ));
            }
            saw_xact = true;
        }
    }
    if !saw_xact {
        return None;
    }
    let func = "pg_advisory_xact_lock";
    // Exactly `SELECT pg_advisory_xact_lock( <key> )`, optionally aliased.
    if !(tokens.len() >= 4
        && word(&tokens[0], "select")
        && word(&tokens[1], func)
        && tokens[2] == Token::Punct('('))
    {
        return Some(RawStatement::KeyLock(None));
    }
    let close = matching(tokens, 2)?;
    let tail = &tokens[close + 1..];
    let alias_ok = match tail {
        [] => true,
        [Token::Word(a), Token::Word(_) | Token::Quoted(_)] => a.eq_ignore_ascii_case("as"),
        [Token::Word(_) | Token::Quoted(_)] => true,
        _ => false,
    };
    if !alias_ok {
        return Some(RawStatement::KeyLock(None));
    }
    Some(RawStatement::KeyLock(key_expr(&tokens[3..close])))
}

/// `hashtext(<concat>)` or `<concat>`, where `<concat>` joins string literals
/// and parameters with `||`.
fn key_expr(tokens: &[Token]) -> Option<KeyExpr> {
    if let [
        Token::Word(f),
        Token::Punct('('),
        inner @ ..,
        Token::Punct(')'),
    ] = tokens
        && matching(tokens, 1) == Some(tokens.len() - 1)
    {
        return Some(KeyExpr {
            func: Some(f.to_ascii_lowercase()),
            parts: concat(inner)?,
        });
    }
    Some(KeyExpr {
        func: None,
        parts: concat(tokens)?,
    })
}

fn concat(tokens: &[Token]) -> Option<Vec<KeyItem>> {
    let mut parts = Vec::new();
    let mut i = 0;
    loop {
        match tokens.get(i)? {
            Token::Str(s) => parts.push(KeyItem::Text(s.clone())),
            Token::Param(n) => parts.push(KeyItem::Param(*n)),
            _ => return None,
        }
        i += 1;
        if tokens.get(i) == Some(&Token::Cast) {
            // `$1::text`
            i += 2;
        }
        match tokens.get(i) {
            None => return Some(parts),
            Some(Token::Concat) => i += 1,
            Some(_) => return None,
        }
    }
}

fn select_col_name(t: &Token) -> Option<String> {
    match t {
        // PostgreSQL folds unquoted identifiers to lowercase in returned row keys;
        // double-quoted identifiers preserve exact case.
        Token::Word(w) => Some(w.to_ascii_lowercase()),
        Token::Quoted(q) => Some(q.clone()),
        _ => None,
    }
}

fn parse_select_cols(tokens: &[Token]) -> SelectCols {
    if tokens.is_empty() {
        return SelectCols::Other;
    }
    if matches!(
        tokens,
        [Token::Punct('*')] | [_, Token::Punct('.'), Token::Punct('*')]
    ) {
        return SelectCols::All;
    }
    let mut cols = Vec::new();
    for part in tokens.split(|t| *t == Token::Punct(',')) {
        match part {
            [col] => {
                let Some(name) = select_col_name(col) else {
                    return SelectCols::Other;
                };
                cols.push(name);
            }
            [_, Token::Punct('.'), col] => {
                let Some(name) = select_col_name(col) else {
                    return SelectCols::Other;
                };
                cols.push(name);
            }
            _ => return SelectCols::Other,
        }
    }
    if cols.is_empty() {
        SelectCols::Other
    } else {
        SelectCols::Columns(cols)
    }
}

/// Strips an optional string/UUID scalar type-cast suffix (`::uuid`, `::text`,
/// `::varchar`) from a single parameter token slice `[Param(n), ...]` and
/// returns `Some(n)` if it matches. Integer casts (`::int*`) are excluded
/// because PostgreSQL rounds non-integer inputs.
fn param_with_optional_cast(tokens: &[Token]) -> Option<usize> {
    let is_safe_cast_type = |t: &Token| match t {
        Token::Word(w) | Token::Quoted(w) => {
            matches!(w.to_ascii_lowercase().as_str(), "uuid" | "text" | "varchar")
        }
        _ => false,
    };
    match tokens {
        [Token::Param(n)] => Some(*n),
        [Token::Param(n), Token::Cast, ty] if is_safe_cast_type(ty) => Some(*n),
        _ => None,
    }
}

fn row_lock(tokens: &[Token], for_at: usize) -> Option<RawStatement> {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let lock = &tokens[for_at..];
    let plain = matches!(lock, [f, u] if word(f, "for") && word(u, "update"));
    let no_key = matches!(lock, [f, n, k, u] if word(f, "for") && word(n, "no") && word(k, "key") && word(u, "update"));
    if !(plain || no_key)
        || !word(tokens.first()?, "select")
        || tokens[..for_at].contains(&Token::Punct(';'))
    {
        return None;
    }
    let from = tokens.iter().position(|t| word(t, "from"))?;
    let where_at = tokens.iter().position(|t| word(t, "where"))?;
    if where_at <= from || for_at <= where_at {
        return None;
    }
    let select = parse_select_cols(&tokens[1..from]);
    let table = match &tokens[from + 1..where_at] {
        [t] | [t, _] => ident(t)?,
        [t, a, _] if word(a, "as") => ident(t)?,
        [_, Token::Punct('.'), t] | [_, Token::Punct('.'), t, _] => ident(t)?,
        [_, Token::Punct('.'), t, a, _] if word(a, "as") => ident(t)?,
        _ => return None,
    };
    let cond = &tokens[where_at + 1..for_at];
    let eq = cond.iter().position(|t| *t == Token::Punct('='))?;
    let (lhs, rhs) = (&cond[..eq], &cond[eq + 1..]);
    let col_of = |side: &[Token]| -> Option<String> {
        match side {
            [column] => ident(column),
            [_, Token::Punct('.'), column] => ident(column),
            _ => None,
        }
    };
    if let (Some(column), Some(param)) = (col_of(lhs), param_with_optional_cast(rhs)) {
        return Some(RawStatement::RowLock {
            table,
            column,
            param,
            select,
        });
    }
    if let (Some(param), Some(column)) = (param_with_optional_cast(lhs), col_of(rhs)) {
        return Some(RawStatement::RowLock {
            table,
            column,
            param,
            select,
        });
    }
    None
}

fn ident(t: &Token) -> Option<String> {
    match t {
        Token::Word(w) => Some(w.clone()),
        Token::Quoted(q) => Some(q.clone()),
        _ => None,
    }
}

fn matching(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn tokenize(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut depth = 1usize;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == '\'' || c == '"' {
            let mut s = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        s.push(c);
                        i += 2;
                        continue;
                    }
                    break;
                }
                s.push(chars[i]);
                i += 1;
            }
            i += 1;
            tokens.push(if c == '\'' {
                Token::Str(s)
            } else {
                Token::Quoted(s)
            });
        } else if c == '$' && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let n: String = chars[start..i].iter().collect();
            tokens.push(Token::Param(n.parse().unwrap_or(0)));
        } else if c == '|' && chars.get(i + 1) == Some(&'|') {
            tokens.push(Token::Concat);
            i += 2;
        } else if c == ':' && chars.get(i + 1) == Some(&':') {
            tokens.push(Token::Cast);
            i += 2;
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            tokens.push(Token::Word(chars[start..i].iter().collect()));
        } else {
            tokens.push(Token::Punct(c));
            i += 1;
        }
    }
    tokens
}

/// Strict positive allowlist for transaction-scoped lock statements whose
/// omission outside any transaction matches Postgres runtime semantics
/// exactly:
/// - `SELECT pg_advisory_xact_lock(<pure key>) [ [AS] <alias> ]`
/// - `SELECT <simple projections> FROM <single table> WHERE <col> = $n FOR [NO KEY] UPDATE`
///
/// Fails closed (`false`) on any lexical ambiguity (dollar-quoted strings,
/// escape/Unicode string literals, unclosed quotes or block comments, interior
/// semicolons) or any expression outside the allowlist (function calls,
/// subqueries, `INTO`, joins, casts outside known scalar types, extra clauses).
fn is_exact_lock_outside_tx(text: &str, row: Option<ExactRowLock<'_>>) -> bool {
    let Some(mut tokens) = strict_tokenize(text) else {
        return false;
    };
    while tokens.last() == Some(&Token::Punct(';')) {
        tokens.pop();
    }
    if tokens.is_empty() || tokens.contains(&Token::Punct(';')) {
        return false;
    }
    match row {
        None => is_strict_advisory_xact_lock(&tokens),
        Some(target) => is_strict_row_lock(&tokens, target),
    }
}

/// Fail-closed Postgres lexer for `is_exact_lock_outside_tx`.
fn strict_tokenize(text: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // Match Postgres `scan.l` exact ASCII whitespace `[ \t\n\r\f\v]`;
        // non-ASCII whitespace (e.g. U+00A0 NBSP) is identifier text in PG.
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C' | '\x0B') {
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut depth = 1usize;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return None;
            }
        } else if c == '\'' || c == '"' {
            // Reject Postgres prefixed literals/identifiers (`E'...'`, `U&'...'`,
            // `U&"..."`, `B'...'`, `X'...'`, `N'...'`) to avoid escape desync.
            if i > 0
                && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '&')
            {
                return None;
            }
            let mut s = String::new();
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if c == '\'' && chars[i] == '\\' {
                    // Reject backslashes in single-quoted literals so the check
                    // stays sound even under `standard_conforming_strings = off`.
                    return None;
                }
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        s.push(c);
                        i += 2;
                        continue;
                    }
                    closed = true;
                    i += 1;
                    break;
                }
                s.push(chars[i]);
                i += 1;
            }
            if !closed || (c == '"' && s.is_empty()) {
                return None;
            }
            tokens.push(if c == '\'' {
                Token::Str(s)
            } else {
                Token::Quoted(s)
            });
        } else if c == '$' {
            // Only positional parameters `$1..`; reject dollar-quoted strings
            // (`$$...$$`, `$tag$...$tag$`) and malformed `$` tokens.
            if !chars.get(i + 1).is_some_and(char::is_ascii_digit) {
                return None;
            }
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if chars
                .get(i)
                .is_some_and(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '$')
            {
                return None;
            }
            let n: usize = chars[start..i].iter().collect::<String>().parse().ok()?;
            if n == 0 {
                return None;
            }
            tokens.push(Token::Param(n));
        } else if c == '|' && chars.get(i + 1) == Some(&'|') {
            tokens.push(Token::Concat);
            i += 2;
        } else if c == ':' && chars.get(i + 1) == Some(&':') {
            tokens.push(Token::Cast);
            i += 2;
        } else if c.is_ascii_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            // Reject identifiers containing `$`, non-ASCII bytes (PG treats
            // `\200-\377` as identifier chars), or a quote prefix (`E'...'`, etc.).
            if chars
                .get(i)
                .is_some_and(|ch| *ch == '$' || *ch == '\'' || *ch == '"' || !ch.is_ascii())
            {
                return None;
            }
            tokens.push(Token::Word(chars[start..i].iter().collect()));
        } else if c.is_ascii() {
            tokens.push(Token::Punct(c));
            i += 1;
        } else {
            return None;
        }
    }
    Some(tokens)
}

fn is_strict_advisory_xact_lock(tokens: &[Token]) -> bool {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    if !(tokens.len() >= 4
        && word(&tokens[0], "select")
        && word(&tokens[1], "pg_advisory_xact_lock")
        && tokens[2] == Token::Punct('('))
    {
        return false;
    }
    let Some(close) = matching(tokens, 2) else {
        return false;
    };
    let tail = &tokens[close + 1..];
    let tail_ok = match tail {
        [] => true,
        [a, alias] if word(a, "as") => is_simple_alias(alias),
        [alias] => is_simple_alias(alias),
        _ => false,
    };
    if !tail_ok {
        return false;
    }
    let inner = &tokens[3..close];
    match inner {
        [
            Token::Word(f),
            Token::Punct('('),
            arg @ ..,
            Token::Punct(')'),
        ] if matching(inner, 1) == Some(inner.len() - 1) => {
            f.eq_ignore_ascii_case("hashtext") && is_strict_concat(arg)
        }
        _ => is_strict_concat(inner),
    }
}

fn is_strict_concat(tokens: &[Token]) -> bool {
    const SAFE_CAST_TYPES: &[&str] = &[
        "text", "varchar", "bpchar", "int", "int4", "int8", "bigint", "integer", "uuid",
    ];
    if tokens.is_empty() {
        return false;
    }
    let mut i = 0;
    loop {
        match tokens.get(i) {
            Some(Token::Str(_) | Token::Param(_)) => {}
            _ => return false,
        }
        i += 1;
        if tokens.get(i) == Some(&Token::Cast) {
            match tokens.get(i + 1) {
                Some(Token::Word(ty))
                    if SAFE_CAST_TYPES
                        .iter()
                        .any(|safe| ty.eq_ignore_ascii_case(safe)) =>
                {
                    i += 2;
                }
                _ => return false,
            }
        }
        match tokens.get(i) {
            None => return true,
            Some(Token::Concat) => i += 1,
            Some(_) => return false,
        }
    }
}

fn is_strict_row_lock(tokens: &[Token], row: ExactRowLock<'_>) -> bool {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    if !tokens.first().is_some_and(|t| word(t, "select")) {
        return false;
    }
    let Some(for_at) = tokens.iter().position(|t| word(t, "for")) else {
        return false;
    };
    let lock = &tokens[for_at..];
    let lock_ok = matches!(lock, [f, u] if word(f, "for") && word(u, "update"))
        || matches!(lock, [f, n, k, u] if word(f, "for") && word(n, "no") && word(k, "key") && word(u, "update"));
    if !lock_ok {
        return false;
    }
    let Some(from) = tokens.iter().position(|t| word(t, "from")) else {
        return false;
    };
    let Some(where_at) = tokens.iter().position(|t| word(t, "where")) else {
        return false;
    };
    if !(1 < from && from < where_at && where_at < for_at) {
        return false;
    }
    let (schema, table, qualifier) = match &tokens[from + 1..where_at] {
        [t] if is_ident_name(t) => (None, t, t),
        [t, alias] if is_ident_name(t) && is_simple_alias(alias) => (None, t, alias),
        [t, a, alias] if word(a, "as") && is_ident_name(t) && is_simple_alias(alias) => {
            (None, t, alias)
        }
        [s, Token::Punct('.'), t] if is_ident_name(s) && is_ident_name(t) => (Some(s), t, t),
        [s, Token::Punct('.'), t, alias]
            if is_ident_name(s) && is_ident_name(t) && is_simple_alias(alias) =>
        {
            (Some(s), t, alias)
        }
        [s, Token::Punct('.'), t, a, alias]
            if word(a, "as") && is_ident_name(s) && is_ident_name(t) && is_simple_alias(alias) =>
        {
            (Some(s), t, alias)
        }
        _ => return false,
    };
    if let Some(s) = schema
        && pg_ident_name(s).as_deref() != Some("public")
    {
        return false;
    }
    if pg_ident_name(table).as_deref() != Some(row.table) {
        return false;
    }
    if !is_strict_projection_list(&tokens[1..from], qualifier, row.columns) {
        return false;
    }
    match &tokens[where_at + 1..for_at] {
        [col, Token::Punct('='), Token::Param(_)] | [Token::Param(_), Token::Punct('='), col] => {
            is_known_column(col, row.columns)
        }
        [
            alias,
            Token::Punct('.'),
            col,
            Token::Punct('='),
            Token::Param(_),
        ]
        | [
            Token::Param(_),
            Token::Punct('='),
            alias,
            Token::Punct('.'),
            col,
        ] => same_pg_ident(alias, qualifier) && is_known_column(col, row.columns),
        _ => false,
    }
}

fn is_strict_projection_list(tokens: &[Token], qualifier: &Token, row_columns: &[&str]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    for item in tokens.split(|t| *t == Token::Punct(',')) {
        if item.is_empty() {
            return false;
        }
        let expr = if item.len() >= 3 && word(&item[item.len() - 2], "as") {
            if !is_simple_alias(&item[item.len() - 1]) {
                return false;
            }
            &item[..item.len() - 2]
        } else {
            item
        };
        let ok = match expr {
            [Token::Punct('*')] => true,
            [t, Token::Punct('.'), Token::Punct('*')] => same_pg_ident(t, qualifier),
            [t, Token::Punct('.'), col] => {
                same_pg_ident(t, qualifier) && is_known_column(col, row_columns)
            }
            [Token::Str(_)] => true,
            [Token::Word(w)] if w.chars().all(|c| c.is_ascii_digit()) => true,
            [Token::Word(w)]
                if w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false") =>
            {
                true
            }
            [t] => is_known_column(t, row_columns),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn pg_ident_name(t: &Token) -> Option<String> {
    match t {
        Token::Quoted(q) => Some(q.clone()),
        Token::Word(w) if !is_clause_keyword(w) => Some(w.to_ascii_lowercase()),
        _ => None,
    }
}

fn same_pg_ident(a: &Token, b: &Token) -> bool {
    match (pg_ident_name(a), pg_ident_name(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn is_known_column(t: &Token, row_columns: &[&str]) -> bool {
    let Some(name) = pg_ident_name(t) else {
        return false;
    };
    row_columns.iter().any(|col| *col == name)
}

fn is_ident_name(t: &Token) -> bool {
    match t {
        Token::Quoted(_) => true,
        Token::Word(w) => !is_clause_keyword(w),
        _ => false,
    }
}

fn is_simple_alias(t: &Token) -> bool {
    is_ident_name(t)
}

fn is_clause_keyword(w: &str) -> bool {
    const CLAUSES: &[&str] = &[
        "select",
        "from",
        "where",
        "into",
        "join",
        "inner",
        "left",
        "right",
        "full",
        "cross",
        "natural",
        "using",
        "on",
        "union",
        "intersect",
        "except",
        "group",
        "having",
        "order",
        "limit",
        "offset",
        "fetch",
        "for",
        "distinct",
        "with",
        "values",
        "as",
        "lateral",
        "returning",
    ];
    CLAUSES.iter().any(|k| w.eq_ignore_ascii_case(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_postgres_runs_stronger_is_recorded_as_the_one_it_runs() {
        let pg = &POSTGRES;
        assert_eq!(pg.default_isolation(), Isolation::ReadCommitted);
        let provided = |asked| pg.provided_isolation(asked);
        assert_eq!(
            provided(Isolation::ReadUncommitted),
            Isolation::ReadCommitted
        );
        assert_eq!(provided(Isolation::ReadCommitted), Isolation::ReadCommitted);
        assert_eq!(
            provided(Isolation::RepeatableRead),
            Isolation::RepeatableRead
        );
        assert_eq!(provided(Isolation::Serializable), Isolation::Serializable);
        assert_eq!(provided(Isolation::Snapshot), Isolation::Unknown);
        assert_eq!(provided(Isolation::Unknown), Isolation::Unknown);
    }

    fn tables() -> Vec<String> {
        vec!["Order".into(), "Ticket".into()]
    }

    #[test]
    fn advisory_lock_keys_keep_their_shape() {
        let class = classify("SELECT pg_advisory_xact_lock(hashtext($1))", &tables());
        assert_eq!(
            class,
            RawStatement::KeyLock(Some(KeyExpr {
                func: Some("hashtext".into()),
                parts: vec![KeyItem::Param(1)],
            }))
        );
        let class = classify(
            "select pg_advisory_xact_lock(hashtext('account:' || $1::text));",
            &tables(),
        );
        assert_eq!(
            class,
            RawStatement::KeyLock(Some(KeyExpr {
                func: Some("hashtext".into()),
                parts: vec![KeyItem::Text("account:".into()), KeyItem::Param(1)],
            }))
        );
        assert!(matches!(
            classify("SELECT pg_advisory_lock($1)", &tables()),
            RawStatement::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                "SELECT pg_advisory_xact_lock(1), pg_advisory_lock($1)",
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                "SELECT pg_advisory_xact_lock(pg_advisory_lock($1))",
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
    }

    #[test]
    fn for_update_on_a_single_row_is_a_row_lock_and_anything_else_is_not() {
        assert_eq!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 FOR UPDATE"#,
                &tables()
            ),
            RawStatement::RowLock {
                table: "Order".into(),
                column: "id".into(),
                param: 1,
                select: SelectCols::Columns(vec!["id".into()]),
            }
        );
        assert_eq!(
            classify(
                r#"SELECT "status", "amount" FROM "public"."Order" WHERE "id" = $1::uuid FOR UPDATE"#,
                &tables()
            ),
            RawStatement::RowLock {
                table: "Order".into(),
                column: "id".into(),
                param: 1,
                select: SelectCols::Columns(vec!["status".into(), "amount".into()]),
            }
        );
        assert_eq!(
            classify(
                r#"SELECT * FROM "public"."Order" WHERE "id" = $1 FOR UPDATE"#,
                &tables()
            ),
            RawStatement::RowLock {
                table: "Order".into(),
                column: "id".into(),
                param: 1,
                select: SelectCols::All,
            }
        );
        assert!(matches!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 AND status = 'PAID' FOR UPDATE"#,
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 FOR UPDATE SKIP LOCKED"#,
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                r#"SELECT 1; BEGIN; SELECT id FROM "Order" WHERE id = $1 FOR UPDATE"#,
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                r#"SELECT (SELECT 1 WHERE true) FROM "Order" WHERE id = $1 FOR UPDATE"#,
                &tables()
            ),
            RawStatement::OtherLock(_)
        ));
    }

    #[test]
    fn exact_lock_outside_tx_allowlist_rejects_comment_quote_schema_and_into_bypasses() {
        let cols: &[&str] = &["id", "status", "customer"];
        let order = Some(ExactRowLock {
            table: "Order",
            columns: cols,
        });
        // Sound plain locks outside a transaction:
        assert!(is_exact_lock_outside_tx(
            r#"SELECT id FROM "Order" WHERE id = $1 FOR UPDATE"#,
            order,
        ));
        assert!(is_exact_lock_outside_tx(
            r#"SELECT id FROM "Order" WHERE id = $1 FOR NO KEY UPDATE"#,
            order,
        ));
        assert!(is_exact_lock_outside_tx(
            r#"SELECT /* lock */ 1, o.id FROM public."Order" o WHERE o.id = $1 FOR UPDATE;"#,
            order,
        ));
        assert!(is_exact_lock_outside_tx(
            "SELECT pg_advisory_xact_lock(hashtext('account:' || $1::text))",
            None,
        ));
        assert!(is_exact_lock_outside_tx(
            "SELECT pg_advisory_xact_lock($1)",
            None,
        ));

        // Round 1 & Round 2 adversarial soundness bypasses (MUST ALL be false):
        for (unsafe_sql, kind) in [
            // 1a: unmatched quote inside comment hiding volatile function
            (
                r#"SELECT /* ' */ evil_fn(id) /* ' */ FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            (
                "SELECT pg_advisory_xact_lock(/* ' */ evil_fn($1) /* ' */)",
                None,
            ),
            // 1b: comment between function name and `(`
            (
                r#"SELECT evil_fn/* */(id) FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            ("SELECT pg_advisory_xact_lock(evil_fn/* */($1))", None),
            // 1c: quoted session-level advisory lock with comment before `(`
            (
                r#"SELECT "pg_advisory_lock"/* */(1) FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            // 2: dollar-quoted and E'...' escape string desyncs
            (
                r#"SELECT $$'$$, pg_advisory_lock(1), $$'$$ FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            (
                r#"SELECT E'\'a', pg_advisory_lock(1), E'a\'' FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            // 3: nested block comment desync
            (
                r#"SELECT /* /* */ id FROM "Order" WHERE id = $1 FOR UPDATE -- */ "pg_advisory_lock"/* */(1) FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            // 4: schema-qualified function sharing a built-in name
            (
                r#"SELECT my_schema.lower(id) FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            // 5: SELECT ... INTO DDL/DML write
            (
                r#"SELECT id INTO order_snapshot FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            // 6: Postgres composite-type field-style function call `o.evil_fn` (no parens!)
            (
                r#"SELECT o.evil_fn FROM "Order" o WHERE o.id = $1 FOR UPDATE"#,
                order,
            ),
            // 7: bare CR ending `--` comment in Postgres scan.l
            (
                "SELECT id FROM \"Order\" WHERE id = $1 FOR UPDATE -- \r ; SELECT pg_advisory_lock(1)",
                order,
            ),
            // 8: backslash inside single-quoted string (legacy standard_conforming_strings = off)
            (
                r#"SELECT pg_advisory_xact_lock(hashtext('a\' || $1))"#,
                None,
            ),
            // 9 (Round 2): non-ASCII whitespace U+00A0 NBSP is ident text in Postgres scan.l
            (
                "SELECT o.id\u{00A0}AS\u{00A0}x FROM \"Order\" o WHERE o.id = $1 FOR UPDATE",
                order,
            ),
            // 10 (Round 2): non-public schema or unquoted case-folded table mismatch
            (
                r#"SELECT id FROM other_schema."Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            (r#"SELECT id FROM "order" WHERE id = $1 FOR UPDATE"#, order),
            (r#"SELECT id FROM order WHERE id = $1 FOR UPDATE"#, order),
            // Additional fail-closed checks: unclosed comment, schema-qualified join, U& literal
            (
                r#"SELECT /* unclosed id FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            (
                r#"SELECT id FROM public."Order" JOIN "Ticket" ON true WHERE id = $1 FOR UPDATE"#,
                order,
            ),
            (
                r#"SELECT U&'a' FROM "Order" WHERE id = $1 FOR UPDATE"#,
                order,
            ),
        ] {
            assert!(
                !is_exact_lock_outside_tx(unsafe_sql, kind),
                "must reject unsafe SQL as non-exact: {unsafe_sql}"
            );
        }
    }

    #[test]
    fn writes_to_tracked_tables_are_found_and_others_are_harmless() {
        assert_eq!(
            classify(
                r#"UPDATE "Ticket" SET status = 'CLOSED' WHERE "updatedAt" < now() - interval '7 days'"#,
                &tables()
            ),
            RawStatement::Update(vec!["Ticket".into()])
        );
        assert_eq!(
            classify(r#"DELETE FROM "Order" WHERE id = $1"#, &tables()),
            RawStatement::OtherWrite(vec!["Order".into()])
        );
        assert_eq!(
            classify(r#"UPDATE "Audit" SET seen = true"#, &tables()),
            RawStatement::Harmless
        );
        assert_eq!(
            classify(r#"SELECT * FROM "Order""#, &tables()),
            RawStatement::Harmless
        );
        assert_eq!(
            classify("CALL close_everything()", &tables()),
            RawStatement::Anything
        );
        assert_eq!(
            classify(
                r#"WITH _ AS (SELECT pg_advisory_xact_lock(hashtext($1))) UPDATE "Order" SET status = 'CANCELLED' WHERE id = $2"#,
                &tables()
            ),
            RawStatement::OtherWrite(vec!["Order".into()])
        );
    }
}
