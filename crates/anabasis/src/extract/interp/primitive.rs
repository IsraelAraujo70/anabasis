//! Primitive-type taint sanitization and runtime `typeof` narrowing (#229).
//!
//! Under contract assumptions H2–H3 (honest declared TypeScript types, no
//! built-in prototype or global tampering), a JavaScript primitive (`string`,
//! `number`, `boolean`, `bigint`, `null`, `undefined`) cannot carry a database
//! client, a closure reaching the database, or an object with DB-reaching
//! getters or `valueOf`/`[Symbol.toPrimitive]` hooks.
//!
//! When an imprecise abstract DB taint (`Value::Reaching` or a tainted
//! `Value::Mutable` that carries no concrete DB handle/client/function/instance)
//! flows into:
//! - a function parameter whose declared TypeScript type is strictly primitive,
//! - a function return value whose declared TypeScript return type is strictly
//!   primitive (or `Promise<primitive>` for `async`),
//! - a static property read whose declared TypeScript type (or Prisma scalar
//!   column type on a `Value::Row`) is strictly primitive, or
//! - a branch guarded at runtime by `typeof x === 'string' | 'number' |
//!   'boolean' | 'bigint'` (or the fallthrough of `typeof x !== ...`),
//!
//! the abstract taint is stripped to `Value::Unknown`.
//!
//! Soundness fail-closed rules:
//! - If `self.writes.builtin_proto_written || self.writes.symbol_tampered`,
//!   sanitization is disabled.
//! - If a value carries ANY concrete DB handle (`Value::Db`, `Delegate`,
//!   `DbDynamic`, `AmbientCtx`, `AfterCommit`, `Unresolved`, or a DB-reaching
//!   `Func`, `Instance`, `Class`, or container holding one), it is NEVER
//!   sanitized — even across a lying `as any` cast into a `string` parameter.
//! - Non-primitive types (`any`, `unknown`, `object`, `symbol`, interfaces,
//!   classes, functions, arrays, `Date`, `Decimal`, unresolved external types)
//!   are NEVER treated as primitive.

use std::collections::HashSet;
use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    BinaryOperator, ClassElement, Expression, LogicalOperator, StaticMemberExpression, TSSignature,
    TSType, TSTypeName, UnaryOperator,
};
use oxc_semantic::SymbolId;

use super::super::Extractor;
use super::super::value::{CondLeaf, CondObj, Value};
use super::{key_name, strip_parens};
use crate::project::FileId;

const MAX_TYPE_DEPTH: u32 = 12;

impl<'p, 'a> Extractor<'p, 'a> {
    /// True when `ty` in `file` is provably a JavaScript primitive type
    /// (`string`, `number`, `boolean`, `bigint`, `null`, `undefined`, `void`,
    /// `never`, literal/template-literal types, enums, or unions/aliases of
    /// them). Returns `false` for `any`, `unknown`, `object`, `symbol`,
    /// interfaces, classes, functions, arrays, `Date`, `Decimal`, or
    /// unresolved external types.
    pub(crate) fn is_strict_primitive_ts_type(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> bool {
        if depth > MAX_TYPE_DEPTH {
            return false;
        }
        match ty {
            TSType::TSStringKeyword(_)
            | TSType::TSNumberKeyword(_)
            | TSType::TSBooleanKeyword(_)
            | TSType::TSBigIntKeyword(_)
            | TSType::TSNullKeyword(_)
            | TSType::TSUndefinedKeyword(_)
            | TSType::TSVoidKeyword(_)
            | TSType::TSNeverKeyword(_)
            | TSType::TSLiteralType(_)
            | TSType::TSTemplateLiteralType(_) => true,
            TSType::TSParenthesizedType(p) => {
                self.is_strict_primitive_ts_type(file, &p.type_annotation, seen, depth + 1)
            }
            TSType::TSUnionType(u) => {
                !u.types.is_empty()
                    && u.types
                        .iter()
                        .all(|t| self.is_strict_primitive_ts_type(file, t, seen, depth + 1))
            }
            TSType::TSTypeReference(tr) => match &tr.type_name {
                TSTypeName::IdentifierReference(id) => {
                    let sym = id.reference_id.get().and_then(|r| {
                        self.p.files[file]
                            .semantic
                            .scoping()
                            .get_reference(r)
                            .symbol_id()
                    });
                    if let Some(sym) = sym {
                        if let Some((tf, tsym)) =
                            self.resolve_type_decl_through_imports(file, sym, 0)
                        {
                            if !seen.insert((tf, tsym)) {
                                return false;
                            }
                            let res =
                                match self.p.files[tf].semantic.symbol_declaration(tsym).kind() {
                                    AstKind::TSEnumDeclaration(_) => true,
                                    AstKind::TSTypeAliasDeclaration(alias) => self
                                        .is_strict_primitive_ts_type(
                                            tf,
                                            &alias.type_annotation,
                                            seen,
                                            depth + 1,
                                        ),
                                    _ => false,
                                };
                            seen.remove(&(tf, tsym));
                            return res;
                        }
                        // Imported from an external package: only Prisma schema
                        // enums are known string primitives.
                        return self.p.schema.enum_def(id.name.as_str()).is_some();
                    }
                    self.p.schema.enum_def(id.name.as_str()).is_some()
                }
                TSTypeName::QualifiedName(q) => {
                    self.p.schema.enum_def(q.right.name.as_str()).is_some()
                }
                TSTypeName::ThisExpression(_) => false,
            },
            _ => false,
        }
    }

    /// True when `ty` is `Promise<T>` (or a union with `T`) where `T` is
    /// strictly primitive.
    pub(crate) fn is_promise_of_strict_primitive(&self, file: FileId, ty: &'a TSType<'a>) -> bool {
        let mut seen = HashSet::new();
        if self.is_strict_primitive_ts_type(file, ty, &mut seen, 0) {
            return true;
        }
        let TSType::TSTypeReference(tr) = ty else {
            return false;
        };
        let TSTypeName::IdentifierReference(id) = &tr.type_name else {
            return false;
        };
        if id.name != "Promise" {
            return false;
        }
        let Some(inner) = tr.type_arguments.as_deref().and_then(|a| a.params.first()) else {
            return false;
        };
        self.is_strict_primitive_ts_type(file, inner, &mut seen, 0)
    }

    /// Pure structural check: true only when `v` contains an abstract taint
    /// node (`Value::Reaching` or `Value::Mutable`) that `strip_abstract_taint`
    /// could remove. Zero side effects on `lost_queues` or taint memos.
    pub(crate) fn value_has_abstract_taint(v: &Value<'a>) -> bool {
        match v {
            Value::Reaching(_) | Value::Mutable(_) => true,
            Value::OneOf(alts) => alts.iter().any(Self::value_has_abstract_taint),
            Value::Guarded {
                value, fallback, ..
            } => Self::value_has_abstract_taint(value) || Self::value_has_abstract_taint(fallback),
            _ => false,
        }
    }

    /// Side-effect-free wrapper around `value_reaches_db_in_ctx`: restores
    /// `self.lost_queues` so pure precision queries never falsely mark an
    /// active transaction's `afterCommit` queue as escaped.
    fn pure_value_reaches_db_in_ctx(&mut self, v: &Value<'a>) -> bool {
        let saved = self.lost_queues.clone();
        let res = self.value_reaches_db_in_ctx(v);
        self.lost_queues = saved;
        res
    }

    /// True when `v` carries any concrete database client, delegate,
    /// DB-reaching function/instance/class, or summary-arg marker. Abstract
    /// taints (`Value::Reaching` or containers without concrete handles)
    /// return `false`.
    pub(crate) fn has_concrete_db_handle(&mut self, v: &Value<'a>) -> bool {
        if !self.summarizing.is_empty() && self.has_summary_arg(v) {
            return true;
        }
        let mut seen = HashSet::new();
        self.has_concrete_db_handle_in(v, &mut seen, 0)
    }

    fn has_concrete_db_handle_in(
        &mut self,
        v: &Value<'a>,
        seen: &mut HashSet<(u8, usize)>,
        depth: u32,
    ) -> bool {
        if depth > 24 {
            return true;
        }
        match v {
            Value::Db(_)
            | Value::Delegate(..)
            | Value::DbDynamic(..)
            | Value::AmbientCtx(_)
            | Value::AfterCommit(_)
            | Value::Unresolved(_) => true,
            Value::Func(_) | Value::Instance(_) | Value::Class(_) => {
                self.pure_value_reaches_db_in_ctx(v)
            }
            Value::Reaching(_) => false,
            Value::OneOf(alts) => {
                let ptr = Rc::as_ptr(alts) as usize;
                if !seen.insert((1, ptr)) {
                    return false;
                }
                let alts = alts.clone();
                alts.iter()
                    .any(|a| self.has_concrete_db_handle_in(a, seen, depth + 1))
            }
            Value::Object(o) => {
                let ptr = Rc::as_ptr(o) as usize;
                if !seen.insert((2, ptr)) {
                    return false;
                }
                let o = o.clone();
                o.props
                    .iter()
                    .any(|(_, pv)| self.has_concrete_db_handle_in(pv, seen, depth + 1))
            }
            Value::CondObj(c) => self.cond_obj_has_concrete_db(c, seen, depth + 1),
            Value::Array(items) => {
                let ptr = Rc::as_ptr(items) as usize;
                if !seen.insert((4, ptr)) {
                    return false;
                }
                let items = items.clone();
                items
                    .iter()
                    .any(|iv| self.has_concrete_db_handle_in(iv, seen, depth + 1))
            }
            Value::Guarded {
                value, fallback, ..
            } => {
                let value = value.clone();
                let fallback = fallback.clone();
                self.has_concrete_db_handle_in(&value, seen, depth + 1)
                    || self.has_concrete_db_handle_in(&fallback, seen, depth + 1)
            }
            Value::Mutable(id) => {
                if !seen.insert((5, *id as usize)) {
                    return false;
                }
                if self.process_db.class_containers.contains(id) {
                    return true;
                }
                if let Some(sites) = self.process_db.container_sites.get(id).cloned() {
                    return sites
                        .iter()
                        .any(|s| self.has_concrete_db_handle_in(s, seen, depth + 1));
                }
                false
            }
            _ => false,
        }
    }

    fn cond_obj_has_concrete_db(
        &mut self,
        c: &Rc<CondObj<'a>>,
        seen: &mut HashSet<(u8, usize)>,
        depth: u32,
    ) -> bool {
        if depth > 24 {
            return true;
        }
        if !seen.insert((3, Rc::as_ptr(c) as usize)) {
            return false;
        }
        let c = c.clone();
        match c.as_ref() {
            CondObj::Leaf(CondLeaf::Obj(o)) => o
                .props
                .iter()
                .any(|(_, pv)| self.has_concrete_db_handle_in(pv, seen, depth + 1)),
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => {
                self.cond_obj_has_concrete_db(then, seen, depth + 1)
                    || self.cond_obj_has_concrete_db(otherwise, seen, depth + 1)
            }
        }
    }

    /// Strips purely abstract DB taint (`Value::Reaching` / tainted
    /// `Value::Mutable` without concrete DB handles) from a value proven to be
    /// a JS primitive. Leaves concrete DB handles and non-tainted values
    /// untouched.
    pub(crate) fn sanitize_primitive_value(&mut self, v: Value<'a>) -> Value<'a> {
        if self.writes.builtin_proto_written
            || self.writes.symbol_tampered
            || !Self::value_has_abstract_taint(&v)
        {
            return v;
        }
        if !self.pure_value_reaches_db_in_ctx(&v) || self.has_concrete_db_handle(&v) {
            return v;
        }
        self.strip_abstract_taint(v)
    }

    fn strip_abstract_taint(&mut self, v: Value<'a>) -> Value<'a> {
        match v {
            Value::Reaching(_) => Value::Unknown,
            Value::Mutable(_) => Value::Unknown,
            Value::OneOf(alts) => {
                let cleaned: Vec<Value<'a>> = alts
                    .iter()
                    .map(|a| self.strip_abstract_taint(a.clone()))
                    .collect();
                super::one_of(cleaned)
            }
            Value::Guarded {
                cond,
                value,
                fallback,
                prim,
            } => Value::Guarded {
                cond,
                value: Rc::new(self.strip_abstract_taint((*value).clone())),
                fallback: Rc::new(self.strip_abstract_taint((*fallback).clone())),
                prim,
            },
            other => other,
        }
    }

    /// True when reading scalar property `prop` on a Prisma `Value::Row`
    /// targets a primitive schema column (`String`, `Int`, `Float`, `Boolean`,
    /// `BigInt`, or schema enum), never a relation, `Json`, `Bytes`, or
    /// `DateTime`.
    pub(crate) fn row_field_is_primitive_scalar(&self, bind: usize, prop: &str) -> bool {
        if self.writes.builtin_proto_written
            || self.writes.symbol_tampered
            || self.writes.writes_prop_or_accessor_static(prop)
        {
            return false;
        }
        let Some(entity) = self.binds.get(bind).and_then(|b| b.entity) else {
            return false;
        };
        let Some(model) = self.p.schema.model(&self.ents[entity].name) else {
            return false;
        };
        let Some(field) = model.field(prop) else {
            return false;
        };
        if field.list || field.relation.is_some() || !field.relation_fields.is_empty() {
            return false;
        }
        matches!(
            field.ty.as_str(),
            "String" | "Int" | "Float" | "Boolean" | "BigInt"
        ) || self.p.schema.enum_def(&field.ty).is_some()
    }

    /// True when the static member access `s` (`obj.prop`) is provably typed as
    /// a strict JS primitive from `s.object`'s declared TypeScript type, and
    /// `prop` has no static writes/accessors in memory.
    pub(crate) fn static_member_is_strict_primitive(
        &self,
        s: &'a StaticMemberExpression<'a>,
        prop: &str,
    ) -> bool {
        if self.writes.builtin_proto_written
            || self.writes.symbol_tampered
            || self.writes.writes_prop_or_accessor_static(prop)
        {
            return false;
        }
        let file = self.file();
        let Some((tf, prop_ty)) = self.expr_member_ts_type_in(file, &s.object, prop, 0) else {
            return false;
        };
        let mut seen = HashSet::new();
        self.is_strict_primitive_ts_type(tf, prop_ty, &mut seen, 0)
    }

    /// True when `expr` in the current file has a declared TypeScript type that
    /// is strictly primitive (e.g. `cpf: string`, `const doc = normalize(...)`
    /// where `normalize(...): string`, or `value ?? ''`).
    pub(crate) fn expr_is_strict_primitive_ts(&self, expr: &'a Expression<'a>) -> bool {
        if self.writes.builtin_proto_written || self.writes.symbol_tampered {
            return false;
        }
        self.expr_is_strict_primitive_ts_in(self.file(), expr, 0)
    }

    fn expr_is_strict_primitive_ts_in(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        depth: u32,
    ) -> bool {
        if depth > MAX_TYPE_DEPTH {
            return false;
        }
        match strip_parens(expr) {
            Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::TemplateLiteral(_) => true,
            Expression::Identifier(id) => {
                let sem = &self.p.files[file].semantic;
                let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                else {
                    return false;
                };
                match sem.symbol_declaration(sym).kind() {
                    AstKind::FormalParameter(p) => p.type_annotation.as_deref().is_some_and(|ta| {
                        let mut seen = HashSet::new();
                        self.is_strict_primitive_ts_type(file, &ta.type_annotation, &mut seen, 0)
                    }),
                    AstKind::VariableDeclarator(d) => {
                        if let Some(ta) = d.type_annotation.as_deref() {
                            let mut seen = HashSet::new();
                            return self.is_strict_primitive_ts_type(
                                file,
                                &ta.type_annotation,
                                &mut seen,
                                0,
                            );
                        }
                        d.init.as_ref().is_some_and(|init| {
                            self.expr_is_strict_primitive_ts_in(file, init, depth + 1)
                        })
                    }
                    _ => false,
                }
            }
            Expression::CallExpression(call) => {
                let Expression::Identifier(id) = strip_parens(&call.callee) else {
                    return false;
                };
                let sem = &self.p.files[file].semantic;
                let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                else {
                    return false;
                };
                let Some((tf, tsym)) = self.resolve_type_decl_through_imports(file, sym, 0) else {
                    return false;
                };
                match self.p.files[tf].semantic.symbol_declaration(tsym).kind() {
                    AstKind::Function(f) if !f.r#async => {
                        f.return_type.as_deref().is_some_and(|rt| {
                            let mut seen = HashSet::new();
                            self.is_strict_primitive_ts_type(tf, &rt.type_annotation, &mut seen, 0)
                        })
                    }
                    _ => false,
                }
            }
            Expression::LogicalExpression(l)
                if matches!(l.operator, LogicalOperator::Coalesce | LogicalOperator::Or) =>
            {
                self.expr_is_strict_primitive_ts_in(file, &l.left, depth + 1)
                    && self.expr_is_strict_primitive_ts_in(file, &l.right, depth + 1)
            }
            Expression::StaticMemberExpression(s) => {
                let prop = s.property.name.as_str();
                if self.writes.writes_prop_or_accessor_static(prop) {
                    return false;
                }
                self.expr_member_ts_type_in(file, &s.object, prop, depth + 1)
                    .is_some_and(|(tf, ty)| {
                        let mut seen = HashSet::new();
                        self.is_strict_primitive_ts_type(tf, ty, &mut seen, 0)
                    })
            }
            _ => false,
        }
    }

    /// True when indexing `expr[i]` is guaranteed to yield a JS primitive
    /// (`expr` is typed as a primitive such as `string`, or an array of strict
    /// primitives `string[]` / `readonly number[]` / `Array<string>`).
    pub(crate) fn expr_element_is_strict_primitive_ts(&self, expr: &'a Expression<'a>) -> bool {
        if self.writes.builtin_proto_written || self.writes.symbol_tampered {
            return false;
        }
        if self.expr_is_strict_primitive_ts(expr) {
            return true;
        }
        let file = self.file();
        let Expression::Identifier(id) = strip_parens(expr) else {
            return false;
        };
        let sem = &self.p.files[file].semantic;
        let Some(sym) = id
            .reference_id
            .get()
            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
        else {
            return false;
        };
        let ty = match sem.symbol_declaration(sym).kind() {
            AstKind::FormalParameter(p) => p.type_annotation.as_deref().map(|t| &t.type_annotation),
            AstKind::VariableDeclarator(d) => {
                d.type_annotation.as_deref().map(|t| &t.type_annotation)
            }
            _ => None,
        };
        ty.is_some_and(|t| self.is_primitive_array_ts_type(file, t, 0))
    }

    fn is_primitive_array_ts_type(&self, file: FileId, ty: &'a TSType<'a>, depth: u32) -> bool {
        if depth > MAX_TYPE_DEPTH {
            return false;
        }
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.is_primitive_array_ts_type(file, &p.type_annotation, depth + 1)
            }
            TSType::TSTypeOperatorType(op)
                if op.operator == oxc_ast::ast::TSTypeOperatorOperator::Readonly =>
            {
                self.is_primitive_array_ts_type(file, &op.type_annotation, depth + 1)
            }
            TSType::TSArrayType(arr) => {
                let mut seen = HashSet::new();
                self.is_strict_primitive_ts_type(file, &arr.element_type, &mut seen, 0)
            }
            TSType::TSTypeReference(tr) => {
                let TSTypeName::IdentifierReference(id) = &tr.type_name else {
                    return false;
                };
                if matches!(id.name.as_str(), "Array" | "ReadonlyArray")
                    && let Some(inner) = tr.type_arguments.as_deref().and_then(|a| a.params.first())
                {
                    let mut seen = HashSet::new();
                    return self.is_strict_primitive_ts_type(file, inner, &mut seen, 0);
                }
                false
            }
            _ => false,
        }
    }

    fn expr_member_ts_type_in(
        &self,
        file: FileId,
        obj_expr: &'a Expression<'a>,
        member: &str,
        depth: u32,
    ) -> Option<(FileId, &'a TSType<'a>)> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        match strip_parens(obj_expr) {
            Expression::Identifier(id) => {
                let sem = &self.p.files[file].semantic;
                let sym = id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())?;
                match sem.symbol_declaration(sym).kind() {
                    AstKind::FormalParameter(p) => {
                        let ta = p.type_annotation.as_deref()?;
                        let mut seen = HashSet::new();
                        self.lookup_member_ts_type(
                            file,
                            &ta.type_annotation,
                            member,
                            &mut seen,
                            depth + 1,
                        )
                    }
                    AstKind::VariableDeclarator(d) => {
                        if let Some(ta) = d.type_annotation.as_deref() {
                            let mut seen = HashSet::new();
                            return self.lookup_member_ts_type(
                                file,
                                &ta.type_annotation,
                                member,
                                &mut seen,
                                depth + 1,
                            );
                        }
                        let init = d.init.as_ref()?;
                        self.expr_member_ts_type_in(file, init, member, depth + 1)
                    }
                    _ => None,
                }
            }
            Expression::StaticMemberExpression(m) => {
                let (tf, parent_ty) = self.expr_member_ts_type_in(
                    file,
                    &m.object,
                    m.property.name.as_str(),
                    depth + 1,
                )?;
                let mut seen = HashSet::new();
                self.lookup_member_ts_type(tf, parent_ty, member, &mut seen, depth + 1)
            }
            _ => None,
        }
    }

    fn lookup_member_ts_type(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        member: &str,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<(FileId, &'a TSType<'a>)> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.lookup_member_ts_type(file, &p.type_annotation, member, seen, depth + 1)
            }
            TSType::TSTypeLiteral(lit) => {
                for sig in &lit.members {
                    if let TSSignature::TSPropertySignature(p) = sig
                        && key_name(&p.key).as_deref() == Some(member)
                    {
                        return p
                            .type_annotation
                            .as_deref()
                            .map(|ta| (file, &ta.type_annotation));
                    }
                }
                None
            }
            TSType::TSUnionType(u) => {
                let mut found: Option<(FileId, &'a TSType<'a>)> = None;
                for t in &u.types {
                    if matches!(
                        t,
                        TSType::TSNullKeyword(_)
                            | TSType::TSUndefinedKeyword(_)
                            | TSType::TSVoidKeyword(_)
                    ) {
                        continue;
                    }
                    let next = self.lookup_member_ts_type(file, t, member, seen, depth + 1)?;
                    if found.is_some() {
                        return None;
                    }
                    found = Some(next);
                }
                found
            }
            TSType::TSTypeReference(tr) => {
                let TSTypeName::IdentifierReference(id) = &tr.type_name else {
                    return None;
                };
                let sym = id.reference_id.get().and_then(|r| {
                    self.p.files[file]
                        .semantic
                        .scoping()
                        .get_reference(r)
                        .symbol_id()
                });
                if sym.is_none() {
                    if matches!(
                        id.name.as_str(),
                        "Partial" | "Required" | "Readonly" | "Pick" | "Omit"
                    ) {
                        let inner = tr.type_arguments.as_deref()?.params.first()?;
                        return self.lookup_member_ts_type(file, inner, member, seen, depth + 1);
                    }
                    return None;
                }
                let (tf, tsym) = self.resolve_type_decl_through_imports(file, sym?, 0)?;
                if !seen.insert((tf, tsym)) {
                    return None;
                }
                let res = match self.p.files[tf].semantic.symbol_declaration(tsym).kind() {
                    AstKind::TSInterfaceDeclaration(iface) => {
                        let mut found = None;
                        for sig in &iface.body.body {
                            if let TSSignature::TSPropertySignature(p) = sig
                                && key_name(&p.key).as_deref() == Some(member)
                            {
                                found = p
                                    .type_annotation
                                    .as_deref()
                                    .map(|ta| (tf, &ta.type_annotation));
                                break;
                            }
                        }
                        if found.is_none() {
                            for ext in &iface.extends {
                                if let TSTypeName::IdentifierReference(eid) = &ext.type_name
                                    && let Some(esym) = eid.reference_id.get().and_then(|r| {
                                        self.p.files[tf]
                                            .semantic
                                            .scoping()
                                            .get_reference(r)
                                            .symbol_id()
                                    })
                                    && let Some((ef, esym)) =
                                        self.resolve_type_decl_through_imports(tf, esym, 0)
                                    && seen.insert((ef, esym))
                                {
                                    if let AstKind::TSInterfaceDeclaration(base) =
                                        self.p.files[ef].semantic.symbol_declaration(esym).kind()
                                    {
                                        for sig in &base.body.body {
                                            if let TSSignature::TSPropertySignature(p) = sig
                                                && key_name(&p.key).as_deref() == Some(member)
                                            {
                                                found = p
                                                    .type_annotation
                                                    .as_deref()
                                                    .map(|ta| (ef, &ta.type_annotation));
                                                break;
                                            }
                                        }
                                    }
                                    seen.remove(&(ef, esym));
                                    if found.is_some() {
                                        break;
                                    }
                                }
                            }
                        }
                        found
                    }
                    AstKind::TSTypeAliasDeclaration(alias) => self.lookup_member_ts_type(
                        tf,
                        &alias.type_annotation,
                        member,
                        seen,
                        depth + 1,
                    ),
                    AstKind::Class(cls) => {
                        let mut found = None;
                        for el in &cls.body.body {
                            if let ClassElement::PropertyDefinition(p) = el
                                && !p.r#static
                                && key_name(&p.key).as_deref() == Some(member)
                            {
                                found = p
                                    .type_annotation
                                    .as_deref()
                                    .map(|ta| (tf, &ta.type_annotation));
                                break;
                            }
                        }
                        found
                    }
                    _ => None,
                };
                seen.remove(&(tf, tsym));
                res
            }
            _ => None,
        }
    }

    /// Collects local `SymbolId`s proven at runtime to be JS primitives
    /// (`string` | `number` | `boolean` | `bigint`) when `expr` evaluates to
    /// `when_true` (`true` for `typeof x === 'string' && ...` / `if (typeof x === 'string')`,
    /// `false` for `typeof x !== 'string' || ...` / fallthrough after early-return `if`).
    pub(crate) fn typeof_primitive_syms(
        &self,
        expr: &'a Expression<'a>,
        when_true: bool,
    ) -> Vec<SymbolId> {
        let mut out = Vec::new();
        self.collect_typeof_primitive_syms(expr, when_true, &mut out);
        out
    }

    fn collect_typeof_primitive_syms(
        &self,
        expr: &'a Expression<'a>,
        when_true: bool,
        out: &mut Vec<SymbolId>,
    ) {
        match strip_parens(expr) {
            Expression::LogicalExpression(l)
                if (when_true && l.operator == LogicalOperator::And)
                    || (!when_true && l.operator == LogicalOperator::Or) =>
            {
                self.collect_typeof_primitive_syms(&l.left, when_true, out);
                self.collect_typeof_primitive_syms(&l.right, when_true, out);
            }
            Expression::BinaryExpression(b) => {
                let op_matches = if when_true {
                    matches!(
                        b.operator,
                        BinaryOperator::Equality | BinaryOperator::StrictEquality
                    )
                } else {
                    matches!(
                        b.operator,
                        BinaryOperator::Inequality | BinaryOperator::StrictInequality
                    )
                };
                if !op_matches {
                    return;
                }
                let (unary, lit) = match (strip_parens(&b.left), strip_parens(&b.right)) {
                    (Expression::UnaryExpression(u), Expression::StringLiteral(s))
                    | (Expression::StringLiteral(s), Expression::UnaryExpression(u))
                        if u.operator == UnaryOperator::Typeof =>
                    {
                        (u, s)
                    }
                    _ => return,
                };
                if matches!(
                    lit.value.as_str(),
                    Some("string" | "number" | "boolean" | "bigint")
                ) && let Expression::Identifier(id) = strip_parens(&unary.argument)
                    && let Some(sym) = self.symbol_of(self.file(), id)
                {
                    out.push(sym);
                }
            }
            _ => {}
        }
    }

    /// Sanitizes abstract DB taint on `syms` in the current frame (used inside
    /// `typeof x === 'string'` branches and `||`/`&&` short-circuit arms).
    /// Returns saved `(sym, old_val)` pairs for restoration if needed.
    pub(crate) fn narrow_primitive_syms(
        &mut self,
        syms: &[SymbolId],
    ) -> Vec<(SymbolId, Value<'a>)> {
        let mut saved = Vec::new();
        if self.writes.builtin_proto_written || self.writes.symbol_tampered {
            return saved;
        }
        for &sym in syms {
            let Some(old) = self.frame().locals.get(&sym).cloned() else {
                continue;
            };
            if Self::value_has_abstract_taint(&old)
                && self.pure_value_reaches_db_in_ctx(&old)
                && !self.has_concrete_db_handle(&old)
            {
                let cleaned = self.strip_abstract_taint(old.clone());
                self.frame_mut().locals.insert(sym, cleaned);
                saved.push((sym, old));
            }
        }
        saved
    }
}
