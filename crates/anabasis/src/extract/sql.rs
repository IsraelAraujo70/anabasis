//! Raw SQL. v1 reads only what it must: advisory locks, `SELECT ... FOR
//! UPDATE` on one row, and whether a statement writes a tracked table. A write
//! it finds becomes a write of any status (or `havoc`) with an `uncovered`
//! entry; a lock it cannot read is left out, which can only add behaviours.

use oxc_span::Span;

use super::ops::{IKey, IKeyPart, IOp, IRow, IUpdate, IVal};
use super::prisma::name_of;
use super::value::{Handle, TPart, Value};
use super::{BindKind, Extractor};
use crate::ir::{OnNoMatch, To, Where};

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

/// What a raw statement is, as far as the model cares.
#[derive(Debug, PartialEq)]
pub(crate) enum RawClass {
    /// `SELECT pg_advisory_xact_lock(<key>)`; `None` when the key is not readable.
    AdvisoryLock(Option<KeyExpr>),
    /// `SELECT ... FROM <table> WHERE <column> = $n FOR UPDATE`.
    RowLock {
        table: String,
        column: String,
        param: usize,
    },
    /// A lock the extractor does not model.
    OtherLock(&'static str),
    /// Writes these tables with `UPDATE` only.
    Update(Vec<String>),
    /// Writes these tables some other way (or might).
    OtherWrite(Vec<String>),
    /// Can do anything (`CALL`, `DO`, ...).
    Anything,
    /// Reads, or writes only tables nobody tracks.
    Harmless,
}

#[derive(Debug, PartialEq)]
pub(crate) struct KeyExpr {
    pub func: Option<String>,
    pub parts: Vec<KeyItem>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum KeyItem {
    Text(String),
    Param(usize),
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// One raw statement with `$1..` placeholders bound to `params`.
    pub(crate) fn raw_sql(&mut self, span: Span, h: Handle, text: &str, params: &[Value<'a>]) {
        let tables: Vec<String> = self
            .ents
            .iter()
            .map(|e| self.p.schema.models[e.model].table.clone())
            .collect();
        let class = classify(text, &tables);
        let entity_of_table =
            |table: &str| tables.iter().position(|t| t.eq_ignore_ascii_case(table));
        match class {
            RawClass::Harmless => {}
            RawClass::AdvisoryLock(key) => {
                if self.txs.is_empty() {
                    self.uncover(
                        span,
                        "a lock taken outside any transaction is released when its statement ends: left out",
                    );
                    return;
                }
                if !self.handle_ok(h) {
                    self.uncover(
                        span,
                        "an advisory lock taken outside the transaction around it: not modeled",
                    );
                    return;
                }
                let key = match key {
                    Some(k) => self.key_of(&k, params),
                    None => IKey::Unknown,
                };
                let site = self.site(span);
                self.emit(IOp::LockAdvisory { key, site });
            }
            RawClass::RowLock {
                table,
                column,
                param,
            } => {
                let Some(entity) = entity_of_table(&table) else {
                    return;
                };
                let model = &self.p.schema.models[self.ents[entity].model];
                let Some(field) = model.unique_fields().find(|f| f.column == column) else {
                    self.uncover(
                        span,
                        "a row lock on a column that does not identify one row: not modeled",
                    );
                    return;
                };
                if self.txs.is_empty() {
                    self.uncover(
                        span,
                        "a lock taken outside any transaction is released when its statement ends: left out",
                    );
                    return;
                }
                if !self.handle_ok(h) {
                    self.uncover(
                        span,
                        "a row lock taken outside the transaction around it: not modeled",
                    );
                    return;
                }
                let value = params.get(param.wrapping_sub(1)).and_then(name_of);
                let row = IRow::Unique {
                    field: field.name.clone(),
                    value,
                };
                let site = self.site(span);
                self.emit(IOp::LockRow { entity, row, site });
            }
            RawClass::OtherLock(why) => self.uncover(span, why),
            RawClass::Update(tables) => {
                for table in tables {
                    let Some(entity) = entity_of_table(&table) else {
                        continue;
                    };
                    let name = self.entity_name(entity).to_owned();
                    let site = self.site(span);
                    let bind =
                        self.new_bind(BindKind::Write, Some(entity), Some("result".into()), None);
                    let ent = &self.ents[entity];
                    let to = ent.status_field.as_ref().map(|_| To::Unknown);
                    let set: Vec<(String, IUpdate)> = ent
                        .nums
                        .iter()
                        .map(|f| (f.clone(), IUpdate::Set(IVal::Unknown)))
                        .collect();
                    let what = if set.is_empty() {
                        "any status"
                    } else {
                        "any value"
                    };
                    self.emit(IOp::Write {
                        entity,
                        row: IRow::All,
                        filter: Where::Any,
                        matches: Vec::new(),
                        to,
                        set,
                        on_no_match: OnNoMatch::Noop,
                        bind,
                        site,
                    });
                    self.uncover(
                        span,
                        format!(
                            "raw SQL that writes the {name} table: modeled as a write of {what}"
                        ),
                    );
                }
            }
            RawClass::OtherWrite(tables) => {
                for table in tables {
                    if let Some(entity) = entity_of_table(&table) {
                        let name = self.entity_name(entity).to_owned();
                        self.havoc(
                            entity,
                            span,
                            format!("raw SQL that writes the {name} table: anything may happen to {name} rows here"),
                        );
                    }
                }
            }
            RawClass::Anything => self.havoc_all(
                span,
                "raw SQL that can run arbitrary code: anything may happen to tracked rows here",
            ),
        }
    }

    fn key_of(&self, key: &KeyExpr, params: &[Value<'a>]) -> IKey {
        let mut parts: Vec<IKeyPart> = Vec::new();
        let mut push = |part: IKeyPart| match (parts.last_mut(), part) {
            (Some(IKeyPart::Text(prev)), IKeyPart::Text(next)) => prev.push_str(&next),
            (_, part) => parts.push(part),
        };
        for item in &key.parts {
            match item {
                KeyItem::Text(t) => push(IKeyPart::Text(t.clone())),
                KeyItem::Param(n) => match params.get(n.wrapping_sub(1)) {
                    Some(Value::Str(s)) => push(IKeyPart::Text(s.clone())),
                    Some(Value::Num(n)) => push(IKeyPart::Text(n.to_string())),
                    Some(Value::Template(t)) => {
                        for part in t.iter() {
                            match part {
                                TPart::Text(s) => push(IKeyPart::Text(s.clone())),
                                TPart::Value(Value::Str(s)) => push(IKeyPart::Text(s.clone())),
                                TPart::Value(v) => push(IKeyPart::Value(name_of(v))),
                            }
                        }
                    }
                    Some(v) => push(IKeyPart::Value(name_of(v))),
                    None => return IKey::Unknown,
                },
            }
        }
        IKey::Known {
            func: key.func.clone(),
            parts,
        }
    }
}

/// Classifies one raw statement. `tables` are the tracked tables.
pub(crate) fn classify(text: &str, tables: &[String]) -> RawClass {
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
        return RawClass::Anything;
    }
    if !writes.is_empty() && !is_locking_select(&tokens) {
        if mentioned.is_empty() {
            return RawClass::Harmless;
        }
        let update_only = writes == ["update"] && first.is_some_and(|t| word(t, "update"));
        return if update_only {
            RawClass::Update(mentioned)
        } else {
            RawClass::OtherWrite(mentioned)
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
            return RawClass::OtherLock(
                "a row lock the extractor cannot read (only `SELECT ... FROM <table> WHERE <unique column> = $n FOR UPDATE` is modeled): left out",
            );
        }
    }
    if first.is_some_and(|t| word(t, "select") || word(t, "with") || word(t, "values")) {
        return RawClass::Harmless;
    }
    if mentioned.is_empty() {
        RawClass::Harmless
    } else {
        RawClass::OtherWrite(mentioned)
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

fn advisory(tokens: &[Token]) -> Option<RawClass> {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let func = tokens.iter().find_map(|t| match t {
        Token::Word(w)
            if w.to_ascii_lowercase().starts_with("pg_")
                && w.to_ascii_lowercase().contains("advisory") =>
        {
            Some(w.to_ascii_lowercase())
        }
        _ => None,
    })?;
    if func != "pg_advisory_xact_lock" {
        return Some(RawClass::OtherLock(
            "an advisory lock other than `pg_advisory_xact_lock` (session, shared or try variant): left out",
        ));
    }
    // Exactly `SELECT pg_advisory_xact_lock( <key> )`, optionally aliased.
    if !(tokens.len() >= 4
        && word(&tokens[0], "select")
        && word(&tokens[1], &func)
        && tokens[2] == Token::Punct('('))
    {
        return Some(RawClass::AdvisoryLock(None));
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
        return Some(RawClass::AdvisoryLock(None));
    }
    Some(RawClass::AdvisoryLock(key_expr(&tokens[3..close])))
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

fn row_lock(tokens: &[Token], for_at: usize) -> Option<RawClass> {
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let lock = &tokens[for_at..];
    let plain = matches!(lock, [f, u] if word(f, "for") && word(u, "update"));
    let no_key = matches!(lock, [f, n, k, u] if word(f, "for") && word(n, "no") && word(k, "key") && word(u, "update"));
    if !(plain || no_key) || !word(tokens.first()?, "select") {
        return None;
    }
    let from = tokens.iter().position(|t| word(t, "from"))?;
    let where_at = tokens.iter().position(|t| word(t, "where"))?;
    let table = match &tokens[from + 1..where_at] {
        [t] | [t, _] | [t, _, _] => ident(t)?,
        [_, Token::Punct('.'), t, ..] => ident(t)?,
        _ => return None,
    };
    match &tokens[where_at + 1..for_at] {
        [column, Token::Punct('='), Token::Param(n)]
        | [Token::Param(n), Token::Punct('='), column] => Some(RawClass::RowLock {
            table,
            column: ident(column)?,
            param: *n,
        }),
        [
            _,
            Token::Punct('.'),
            column,
            Token::Punct('='),
            Token::Param(n),
        ] => Some(RawClass::RowLock {
            table,
            column: ident(column)?,
            param: *n,
        }),
        _ => None,
    }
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
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tables() -> Vec<String> {
        vec!["Order".into(), "Ticket".into()]
    }

    #[test]
    fn advisory_lock_keys_keep_their_shape() {
        let class = classify("SELECT pg_advisory_xact_lock(hashtext($1))", &tables());
        assert_eq!(
            class,
            RawClass::AdvisoryLock(Some(KeyExpr {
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
            RawClass::AdvisoryLock(Some(KeyExpr {
                func: Some("hashtext".into()),
                parts: vec![KeyItem::Text("account:".into()), KeyItem::Param(1)],
            }))
        );
        assert!(matches!(
            classify("SELECT pg_advisory_lock($1)", &tables()),
            RawClass::OtherLock(_)
        ));
    }

    #[test]
    fn for_update_on_a_single_row_is_a_row_lock_and_anything_else_is_not() {
        assert_eq!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 FOR UPDATE"#,
                &tables()
            ),
            RawClass::RowLock {
                table: "Order".into(),
                column: "id".into(),
                param: 1
            }
        );
        assert!(matches!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 AND status = 'PAID' FOR UPDATE"#,
                &tables()
            ),
            RawClass::OtherLock(_)
        ));
        assert!(matches!(
            classify(
                r#"SELECT id FROM "Order" WHERE id = $1 FOR UPDATE SKIP LOCKED"#,
                &tables()
            ),
            RawClass::OtherLock(_)
        ));
    }

    #[test]
    fn writes_to_tracked_tables_are_found_and_others_are_harmless() {
        assert_eq!(
            classify(
                r#"UPDATE "Ticket" SET status = 'CLOSED' WHERE "updatedAt" < now() - interval '7 days'"#,
                &tables()
            ),
            RawClass::Update(vec!["Ticket".into()])
        );
        assert_eq!(
            classify(r#"DELETE FROM "Order" WHERE id = $1"#, &tables()),
            RawClass::OtherWrite(vec!["Order".into()])
        );
        assert_eq!(
            classify(r#"UPDATE "Audit" SET seen = true"#, &tables()),
            RawClass::Harmless
        );
        assert_eq!(
            classify(r#"SELECT * FROM "Order""#, &tables()),
            RawClass::Harmless
        );
        assert_eq!(
            classify("CALL close_everything()", &tables()),
            RawClass::Anything
        );
        assert_eq!(
            classify(
                r#"WITH _ AS (SELECT pg_advisory_xact_lock(hashtext($1))) UPDATE "Order" SET status = 'CANCELLED' WHERE id = $2"#,
                &tables()
            ),
            RawClass::OtherWrite(vec!["Order".into()])
        );
    }
}
