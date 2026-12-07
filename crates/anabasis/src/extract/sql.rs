//! Raw SQL. The database adapter reads what a statement means (a key lock, a
//! lock on one row, which tracked tables it writes); this turns that meaning
//! into IR operations. A write becomes a write of any status (or `havoc`)
//! with an `uncovered` entry; a lock it cannot read is left out, which can
//! only add behaviours.

use std::collections::BTreeSet;
use std::rc::Rc;

use oxc_span::Span;

use super::ops::{IKey, IKeyPart, IOp, IRow, IUpdate, IVal};
use super::value::{Handle, RowVal, TPart, Value, name_of};
use super::{BindKind, Extractor};
use crate::adapter::{ExactRowLock, KeyExpr, KeyItem, RawStatement, SelectCols};
use crate::ir::{OnNoMatch, To, Where};

impl<'p, 'a> Extractor<'p, 'a> {
    /// One raw statement with `$1..` placeholders bound to `params`.
    /// When `is_query` is true (`$queryRaw` / `$queryRawUnsafe`) and the
    /// statement is a `SELECT ... FOR UPDATE` on a tracked entity inside an
    /// active transaction projecting status or tracked numeric columns, also
    /// emits a `Read` and returns `[RowVal]` so destructuring
    /// `const [row] = await tx.$queryRaw\`SELECT ... FOR UPDATE\`` binds the
    /// locked row's fields.
    pub(crate) fn raw_sql(
        &mut self,
        span: Span,
        h: Handle,
        text: &str,
        params: &[Value<'a>],
        is_query: bool,
    ) -> Value<'a> {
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
                        if let Some(model) = self.p.schema.models.iter().position(|x| x.name == *m)
                        {
                            self.parent_rekeyed(model, None);
                        }
                    }
                }
            }
        }
        let entity_of_table =
            |table: &str| tables.iter().position(|t| t.eq_ignore_ascii_case(table));
        match class {
            RawStatement::Harmless => {}
            RawStatement::KeyLock(key) => {
                if !self.handle_ok(h) {
                    self.uncover(
                        span,
                        "an advisory lock taken outside the transaction around it: not modeled",
                    );
                    return Value::Unknown;
                }
                if self.txs.is_empty() {
                    if key.is_some() && self.p.database.is_exact_lock_outside_tx(text, None) {
                        self.uncover_exact(
                            span,
                            "a lock taken outside any transaction is released when its statement ends: left out",
                        );
                    } else {
                        self.uncover(
                            span,
                            "an advisory lock statement outside any transaction that the extractor cannot prove side-effect-free: not modeled",
                        );
                    }
                    return Value::Unknown;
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
                select,
            } => {
                // A row lock on a table that is no entity may still be on
                // the parent of an entity's row (`FOR UPDATE` of the
                // transfer, by `payout.transferId`).
                let Some(entity) = entity_of_table(&table) else {
                    self.parent_lock(span, h, &table, &column, params.get(param.wrapping_sub(1)));
                    return Value::Unknown;
                };
                let model = &self.p.schema.models[self.ents[entity].model];
                let Some(field) = model.unique_fields().find(|f| f.column == column) else {
                    self.uncover(
                        span,
                        "a row lock on a column that does not identify one row: not modeled",
                    );
                    return Value::Unknown;
                };
                if !self.handle_ok(h) {
                    self.uncover(
                        span,
                        "a row lock taken outside the transaction around it: not modeled",
                    );
                    return Value::Unknown;
                }
                if self.txs.is_empty() {
                    const SCALAR_TYPES: &[&str] = &[
                        "String", "Boolean", "Int", "BigInt", "Float", "Decimal", "DateTime",
                        "Json", "Bytes",
                    ];
                    let cols: Vec<&str> = model
                        .fields
                        .iter()
                        .filter(|f| {
                            f.relation.is_none()
                                && (SCALAR_TYPES.contains(&f.ty.as_str())
                                    || self.p.schema.enum_def(&f.ty).is_some())
                        })
                        .map(|f| f.column.as_str())
                        .collect();
                    let target = ExactRowLock {
                        table: model.table.as_str(),
                        columns: &cols,
                    };
                    if self.p.database.is_exact_lock_outside_tx(text, Some(target)) {
                        self.uncover_exact(
                            span,
                            "a lock taken outside any transaction is released when its statement ends: left out",
                        );
                    } else {
                        self.uncover(
                            span,
                            "a row lock statement outside any transaction that the extractor cannot prove side-effect-free: not modeled",
                        );
                    }
                    return Value::Unknown;
                }
                let value = params.get(param.wrapping_sub(1)).and_then(name_of);
                let row = IRow::Unique {
                    field: field.name.clone(),
                    value,
                };
                let site = self.site(span);
                self.emit(IOp::LockRow {
                    entity,
                    row: row.clone(),
                    throws: false,
                    site: site.clone(),
                });
                if is_query && !matches!(select, SelectCols::Other) {
                    // Raw SQL (`$queryRaw`) keys each returned row by Postgres
                    // column name, not Prisma field name. Only bind a field
                    // when its Prisma field name equals its SQL column name
                    // (no `@map(...)` rename) and the projection selects it.
                    let selects_field = |field_name: &str| -> bool {
                        let Some(field) = model.fields.iter().find(|f| f.name == field_name) else {
                            return false;
                        };
                        if field.column != field.name {
                            return false;
                        }
                        match &select {
                            SelectCols::All => true,
                            SelectCols::Columns(cols) => cols.iter().any(|c| c == &field.column),
                            SelectCols::Other => false,
                        }
                    };
                    let status_field_name = self.ents[entity].status_field.as_deref();
                    let status_enum_mapped = status_field_name
                        .and_then(|sf| model.fields.iter().find(|f| f.name == sf))
                        .and_then(|f| self.p.schema.enum_def(&f.ty))
                        .is_some_and(|e| e.has_mapped_values);
                    let has_status =
                        !status_enum_mapped && status_field_name.is_some_and(selects_field);
                    let nums: BTreeSet<String> = self.ents[entity]
                        .nums
                        .iter()
                        .filter(|n| selects_field(n))
                        .cloned()
                        .collect();
                    if has_status || !nums.is_empty() {
                        let bind = self.new_bind(
                            BindKind::Read,
                            Some(entity),
                            Some(self.entity_name(entity).to_lowercase()),
                            None,
                        );
                        self.emit(IOp::Read {
                            entity,
                            row: row.clone(),
                            filter: Where::Any,
                            matches: Vec::new(),
                            exact: true,
                            bind,
                            on_no_match: OnNoMatch::Noop,
                            site,
                        });
                        // A unique-key `SELECT ... FOR UPDATE` returns either 0
                        // or 1 row (`rows.length` is 0 or 1, never constant 1).
                        let one_row = Value::Array(Rc::new(vec![Value::Row(Rc::new(RowVal {
                            bind,
                            entity,
                            row,
                            has_status,
                            nums: Rc::new(nums),
                            written_epoch: self.process_db.written_epoch,
                            created_fields: None,
                        }))]));
                        let empty = Value::Array(Rc::new(Vec::new()));
                        return Value::OneOf(Rc::new(vec![one_row, empty]));
                    }
                }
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
                    self.moved_keys.insert((entity, None));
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
        Value::Unknown
    }

    /// `FOR UPDATE` of a row of a model that is no entity, by a foreign key
    /// read from an entity's row (`payout.transferId`): a lock on a key, the
    /// parent of that row, so every run that locks the parent of the same
    /// row the same way waits for the others. Anything else protects nothing
    /// the model tracks, and is left out. The key stops being one parent
    /// when code may change the foreign key (see `drop_moved_parent_locks`).
    fn parent_lock(
        &mut self,
        span: Span,
        h: Handle,
        table: &str,
        column: &str,
        param: Option<&Value<'a>>,
    ) {
        // Without foreign keys in the database, a required relation does not
        // prove the parent row exists: the lock may find none.
        if self.txs.is_empty() || !self.handle_ok(h) || self.p.schema.emulated_relations {
            return;
        }
        let Some(parent) = self
            .p
            .schema
            .models
            .iter()
            .find(|m| m.table.eq_ignore_ascii_case(table))
        else {
            return;
        };
        let Some(locked) = parent
            .fields
            .iter()
            .find(|f| f.column == column && (f.id || f.unique))
        else {
            return;
        };
        let Some(Value::Name(name)) = param else {
            return;
        };
        let (super::ops::Root::Bind(b), [fk]) = (&name.root, name.path.as_slice()) else {
            return;
        };
        let info = &self.binds[*b];
        let (
            BindKind::Read,
            Some(entity),
            Some(super::ops::IRow::Unique {
                value: Some(row), ..
            }),
        ) = (info.kind, info.entity, info.row.clone())
        else {
            return;
        };
        let child = &self.p.schema.models[self.ents[entity].model];
        // A required foreign key to that field: the parent row exists. A
        // null one would lock no row at all.
        let related = child.relations().into_iter().any(|(f, target, refd)| {
            f.name == *fk && !f.optional && target == parent.name && refd == locked.name
        });
        if !related {
            return;
        }
        let text = crate::ir::parent_lock_text(&child.name, fk, &parent.name, &locked.name);
        self.parent_locks.insert(text.clone(), (entity, fk.clone()));
        let key = IKey::Known {
            func: None,
            parts: vec![IKeyPart::Text(text), IKeyPart::Value(Some(row))],
        };
        let site = self.site(span);
        self.emit(IOp::LockKey { key, site });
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
