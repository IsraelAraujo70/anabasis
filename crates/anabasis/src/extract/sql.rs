//! Raw SQL. The database adapter reads what a statement means (a key lock, a
//! lock on one row, which tracked tables it writes); this turns that meaning
//! into IR operations. A write becomes a write of any status (or `havoc`)
//! with an `uncovered` entry; a lock it cannot read is left out, which can
//! only add behaviours.

use oxc_span::Span;

use super::ops::{IKey, IKeyPart, IOp, IRow, IUpdate, IVal};
use super::prisma::name_of;
use super::value::{Handle, TPart, Value};
use super::{BindKind, Extractor};
use crate::adapter::{KeyExpr, KeyItem, RawStatement};
use crate::ir::{OnNoMatch, To, Where};

impl<'p, 'a> Extractor<'p, 'a> {
    /// One raw statement with `$1..` placeholders bound to `params`.
    pub(crate) fn raw_sql(&mut self, span: Span, h: Handle, text: &str, params: &[Value<'a>]) {
        let tables: Vec<String> = self
            .ents
            .iter()
            .map(|e| self.p.schema.models[e.model].table.clone())
            .collect();
        let class = self.p.database.classify(text, &tables);
        // Writes of tables that are not entities, which may be markers.
        let others: Vec<(String, String)> = self
            .p
            .schema
            .models
            .iter()
            .enumerate()
            .filter(|(i, _)| self.model_entity[*i].is_none())
            .map(|(_, m)| (m.table.clone(), m.name.clone()))
            .collect();
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(|(t, _)| t.clone()).collect();
            if let RawStatement::Update(ts) | RawStatement::OtherWrite(ts) =
                self.p.database.classify(text, &names)
            {
                for t in ts {
                    if let Some((_, m)) = others.iter().find(|(x, _)| x.eq_ignore_ascii_case(&t)) {
                        let at = self.loc(span);
                        self.untracked_writes.push((m.clone(), at));
                    }
                }
            }
        }
        let entity_of_table =
            |table: &str| tables.iter().position(|t| t.eq_ignore_ascii_case(table));
        match class {
            RawStatement::Harmless => {}
            RawStatement::KeyLock(key) => {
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
                self.emit(IOp::LockKey { key, site });
            }
            RawStatement::RowLock {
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
                self.emit(IOp::LockRow {
                    entity,
                    row,
                    throws: false,
                    site,
                });
            }
            RawStatement::OtherLock(why) => self.uncover(span, why),
            RawStatement::Update(tables) => {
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
                        .chain(ent.rels.iter().map(|(f, _)| f))
                        .chain(&ent.times)
                        .map(|f| (f.clone(), IUpdate::Set(IVal::Unknown)))
                        .collect();
                    let what = if set.is_empty() {
                        "any status"
                    } else {
                        "any value"
                    };
                    // It may give any field a value.
                    self.ents[entity].set_later.clear();
                    self.emit(IOp::Write {
                        entity,
                        row: IRow::All,
                        filter: Where::Any,
                        matches: Vec::new(),
                        to,
                        set,
                        sets: Vec::new(),
                        same_as: None,
                        related: Vec::new(),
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
            RawStatement::OtherWrite(tables) => {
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
            RawStatement::Anything => self.havoc_all(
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
