//! Sound TypeScript-type key-set narrowing for opaque internal Prisma write
//! payloads (#228).
//!
//! Under contract assumptions H2–H3 (honest developers writing idiomatic
//! TypeScript, no runtime prototype tampering), when a Prisma `create`,
//! `update`, or `upsert` payload is opaque to the value interpreter and not an
//! unvalidated HTTP `@Body()` payload:
//!
//! - If the expression's declared TypeScript type (after subtracting keys
//!   removed by object rest destructuring `const { rel, ...data } = model`,
//!   unwrapping `Partial<T>`/`Omit<T, K>`/`Pick<T, K>`/`Readonly<T>`/`Required<T>`,
//!   or intersecting/unioning closed object types) resolves to a closed finite
//!   key set with no index signature, no `any`/`unknown`/`Record<string, ...>`/
//!   `Prisma.*Input`, no unsafe class constructor (`return other` or
//!   `Object.assign(this, open)`), no local escape/mutation, and no static
//!   in-memory writes/accessors targeting the model's relation fields, and
//! - none of the resulting keys is a relation field of the target Prisma model,
//!
//! then no nested write is possible and the write does not havoc reachable
//! related entities.
//!
//! Every unvalidated HTTP `@Body()` payload (still guarded by `dto.rs` +
//! `ValidationPipe({ whitelist: true })`), declared relation field, index
//! signature, `any`/`unknown`, `Prisma.*CreateInput`/`UpdateInput`, opaque
//! heritage, or unsafe cast (`as`) fails closed to [`PayloadKeys::Unknown`].

use std::collections::{BTreeSet, HashSet};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    AssignmentTarget, BindingPattern, CallExpression, Class, ClassElement, Expression,
    FormalParameter, IdentifierReference, LogicalOperator, MethodDefinitionKind, ObjectMethodKind,
    ObjectPropertyKind, PropertyKey, ReturnStatement, TSSignature, TSType, TSTypeName,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ScopeFlags, SymbolId};
use oxc_span::{GetSpan, Span};

use super::dto::{ExprCtx, PayloadKeys};
use crate::extract::Extractor;
use crate::extract::interp::{constructor, key_name, prop_name, strip_parens};
use crate::extract::ops::Root;
use crate::extract::value::Value;
use crate::project::FileId;

const MAX_DEPTH: u32 = 12;

impl<'p, 'a> Extractor<'p, 'a> {
    /// Proves a sound finite upper bound on the runtime keys of an opaque
    /// internal Prisma write payload using declared TypeScript types (#228).
    ///
    /// Fails closed to [`PayloadKeys::Unknown`] for unvalidated HTTP `@Body()`
    /// payloads (handled by [`Self::analyze_nested_payload`]), wrapper payloads,
    /// index signatures, `any`/`unknown`/`Prisma.*Input`, unsafe class
    /// constructors, local escapes/mutations, or any key colliding with
    /// `relations`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn typed_payload_keys(
        &self,
        data: &Value<'a>,
        data_expr: Option<&ExprCtx<'a>>,
        relations: &[(String, usize, bool)],
        allow_array: bool,
        wrapper_data_keys: &[String],
        wrapper_or_whole: bool,
        prisma_call_span: Span,
    ) -> PayloadKeys<'a> {
        if !wrapper_data_keys.is_empty() && !wrapper_or_whole {
            return PayloadKeys::Unknown;
        }
        if self.writes.symbol_tampered
            || self.writes.writes_prop_or_accessor_static("__proto__")
            || self.writes.writes_prop_or_accessor_static("prototype")
        {
            return PayloadKeys::Unknown;
        }
        let Some(ctx) = data_expr else {
            return PayloadKeys::Unknown;
        };
        let rel_names: HashSet<&str> = relations.iter().map(|(f, ..)| f.as_str()).collect();
        let res = self.typed_expr_payload(
            ctx,
            Some(data),
            &rel_names,
            allow_array,
            prisma_call_span,
            0,
        );
        match res {
            PayloadKeys::Bounded { keys, explicit } => {
                if keys.iter().any(|k| rel_names.contains(k.as_str())) {
                    return PayloadKeys::Unknown;
                }
                if wrapper_or_whole
                    && !wrapper_data_keys.is_empty()
                    && keys.iter().any(|k| wrapper_data_keys.contains(k))
                {
                    return PayloadKeys::Unknown;
                }
                PayloadKeys::Bounded { keys, explicit }
            }
            PayloadKeys::Unknown => PayloadKeys::Unknown,
        }
    }

    fn typed_expr_payload(
        &self,
        ctx: &ExprCtx<'a>,
        val_hint: Option<&Value<'a>>,
        rel_names: &HashSet<&str>,
        allow_array: bool,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if depth > MAX_DEPTH {
            return PayloadKeys::Unknown;
        }
        let expr = strip_parens_no_as(ctx.expr);
        // Never trust `as` / `<T>` type assertions (they can lie about runtime keys).
        if matches!(
            expr,
            Expression::TSAsExpression(_) | Expression::TSTypeAssertion(_)
        ) {
            return PayloadKeys::Unknown;
        }
        match expr {
            Expression::NullLiteral(_) | Expression::BooleanLiteral(_) => PayloadKeys::Bounded {
                keys: BTreeSet::new(),
                explicit: Vec::new(),
            },
            Expression::Identifier(id) => {
                if id.name == "undefined" && self.typed_symbol_of(ctx.file, id).is_none() {
                    return PayloadKeys::Bounded {
                        keys: BTreeSet::new(),
                        explicit: Vec::new(),
                    };
                }
                if self.is_http_body_expr(ctx) {
                    return PayloadKeys::Unknown;
                }
                let Some(sym) = self.typed_symbol_of(ctx.file, id) else {
                    return PayloadKeys::Unknown;
                };
                self.typed_ident_payload(ctx, sym, rel_names, allow_array, prisma_call_span, depth)
            }
            Expression::ObjectExpression(obj) => {
                let val_obj = match val_hint {
                    Some(Value::Object(o)) => Some(o.clone()),
                    _ => None,
                };
                let mut keys = BTreeSet::new();
                let mut explicit: Vec<(String, Option<Value<'a>>, Option<ExprCtx<'a>>)> =
                    Vec::new();
                let last_spread_idx = obj
                    .properties
                    .iter()
                    .rposition(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)));

                for (idx, prop) in obj.properties.iter().enumerate() {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            let Some(key) = key_name(&p.key) else {
                                return PayloadKeys::Unknown;
                            };
                            if key == "__proto__" {
                                return PayloadKeys::Unknown;
                            }
                            keys.remove(&key);
                            explicit.retain(|(k, ..)| k != &key);
                            if rel_names.contains(key.as_str()) {
                                let prop_val = val_obj
                                    .as_ref()
                                    .filter(|_| last_spread_idx.is_none_or(|si| idx > si))
                                    .map(|o| o.get(&key));
                                let prop_ctx = ExprCtx {
                                    file: ctx.file,
                                    frame: ctx.frame,
                                    expr: &p.value,
                                    cb_locals: ctx.cb_locals.clone(),
                                };
                                explicit.push((key, prop_val, Some(prop_ctx)));
                            } else {
                                keys.insert(key);
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(s) => {
                            let spread_ctx = ExprCtx {
                                file: ctx.file,
                                frame: ctx.frame,
                                expr: &s.argument,
                                cb_locals: ctx.cb_locals.clone(),
                            };
                            match self.typed_spread_payload(
                                &spread_ctx,
                                rel_names,
                                prisma_call_span,
                                depth + 1,
                            ) {
                                PayloadKeys::Bounded {
                                    keys: sk,
                                    explicit: se,
                                } => {
                                    for k in &sk {
                                        explicit.retain(|(ek, ..)| ek != k);
                                        keys.insert(k.clone());
                                    }
                                    for (ek, ev, ec) in se {
                                        keys.remove(&ek);
                                        explicit.retain(|(prev, ..)| prev != &ek);
                                        explicit.push((ek, ev, ec));
                                    }
                                }
                                PayloadKeys::Unknown => return PayloadKeys::Unknown,
                            }
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            if m.kind != ObjectMethodKind::Method {
                                return PayloadKeys::Unknown;
                            }
                            let Some(key) = key_name(&m.key) else {
                                return PayloadKeys::Unknown;
                            };
                            if key == "__proto__" {
                                return PayloadKeys::Unknown;
                            }
                            explicit.retain(|(k, ..)| k != &key);
                            keys.insert(key);
                        }
                    }
                }
                PayloadKeys::Bounded { keys, explicit }
            }
            Expression::StaticMemberExpression(m) => {
                if self.is_http_body_expr(ctx) {
                    return PayloadKeys::Unknown;
                }
                let obj_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &m.object,
                    cb_locals: ctx.cb_locals.clone(),
                };
                if let Some((tf, prop_ty)) = self.resolve_expr_member_ts_type(
                    &obj_ctx,
                    m.property.name.as_str(),
                    prisma_call_span,
                    depth + 1,
                ) {
                    let mut seen = HashSet::new();
                    if let Some(keys) =
                        self.ts_type_closed_keys(tf, prop_ty, allow_array, &mut seen, depth + 1)
                    {
                        return PayloadKeys::Bounded {
                            keys,
                            explicit: Vec::new(),
                        };
                    }
                }
                PayloadKeys::Unknown
            }
            Expression::ConditionalExpression(c) => {
                let then_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &c.consequent,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let else_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &c.alternate,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let a = self.typed_expr_payload(
                    &then_ctx,
                    None,
                    rel_names,
                    allow_array,
                    prisma_call_span,
                    depth + 1,
                );
                let b = self.typed_expr_payload(
                    &else_ctx,
                    None,
                    rel_names,
                    allow_array,
                    prisma_call_span,
                    depth + 1,
                );
                union_typed_keys(a, b, rel_names)
            }
            Expression::LogicalExpression(l)
                if matches!(l.operator, LogicalOperator::Coalesce | LogicalOperator::Or) =>
            {
                let left_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &l.left,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let right_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &l.right,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let a = self.typed_expr_payload(
                    &left_ctx,
                    None,
                    rel_names,
                    allow_array,
                    prisma_call_span,
                    depth + 1,
                );
                let b = self.typed_expr_payload(
                    &right_ctx,
                    None,
                    rel_names,
                    allow_array,
                    prisma_call_span,
                    depth + 1,
                );
                union_typed_keys(a, b, rel_names)
            }
            Expression::CallExpression(call) if allow_array => {
                self.typed_map_call_payload(ctx, call, rel_names, prisma_call_span, depth)
            }
            _ => PayloadKeys::Unknown,
        }
    }

    fn typed_spread_payload(
        &self,
        ctx: &ExprCtx<'a>,
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if depth > MAX_DEPTH {
            return PayloadKeys::Unknown;
        }
        let expr = strip_parens_no_as(ctx.expr);
        if matches!(
            expr,
            Expression::TSAsExpression(_) | Expression::TSTypeAssertion(_)
        ) {
            return PayloadKeys::Unknown;
        }
        match expr {
            Expression::NullLiteral(_) | Expression::BooleanLiteral(_) => PayloadKeys::Bounded {
                keys: BTreeSet::new(),
                explicit: Vec::new(),
            },
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                let rhs = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &l.right,
                    cb_locals: ctx.cb_locals.clone(),
                };
                self.typed_spread_payload(&rhs, rel_names, prisma_call_span, depth + 1)
            }
            Expression::ConditionalExpression(c) => {
                let then_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &c.consequent,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let else_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &c.alternate,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let a =
                    self.typed_spread_payload(&then_ctx, rel_names, prisma_call_span, depth + 1);
                let b =
                    self.typed_spread_payload(&else_ctx, rel_names, prisma_call_span, depth + 1);
                union_typed_keys(a, b, rel_names)
            }
            _ => self.typed_expr_payload(ctx, None, rel_names, false, prisma_call_span, depth + 1),
        }
    }

    fn typed_ident_payload(
        &self,
        ctx: &ExprCtx<'a>,
        sym: SymbolId,
        rel_names: &HashSet<&str>,
        allow_array: bool,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        let sem = &self.p.files[ctx.file].semantic;
        let scoping = sem.scoping();
        if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
            return PayloadKeys::Unknown;
        }
        if !self.typed_binding_clean(ctx.file, sym, prisma_call_span) {
            return PayloadKeys::Unknown;
        }
        match sem.symbol_declaration(sym).kind() {
            AstKind::FormalParameter(param) => {
                // Reject HTTP `@Body()` parameters directly.
                if self.param_has_body_decorator(ctx.file, param) {
                    return PayloadKeys::Unknown;
                }
                let Some(ta) = param.type_annotation.as_deref() else {
                    return PayloadKeys::Unknown;
                };
                let mut seen = HashSet::new();
                match self.ts_type_closed_keys(
                    ctx.file,
                    &ta.type_annotation,
                    allow_array,
                    &mut seen,
                    depth + 1,
                ) {
                    Some(keys) => PayloadKeys::Bounded {
                        keys,
                        explicit: Vec::new(),
                    },
                    None => PayloadKeys::Unknown,
                }
            }
            AstKind::VariableDeclarator(decl) => match &decl.id {
                BindingPattern::BindingIdentifier(_) => {
                    if let Some(ta) = decl.type_annotation.as_deref() {
                        let mut seen = HashSet::new();
                        if let Some(keys) = self.ts_type_closed_keys(
                            ctx.file,
                            &ta.type_annotation,
                            allow_array,
                            &mut seen,
                            depth + 1,
                        ) {
                            return PayloadKeys::Bounded {
                                keys,
                                explicit: Vec::new(),
                            };
                        }
                    }
                    let Some(init) = decl.init.as_ref() else {
                        return PayloadKeys::Unknown;
                    };
                    let init_ctx = ExprCtx {
                        file: ctx.file,
                        frame: ctx.frame,
                        expr: init,
                        cb_locals: ctx.cb_locals.clone(),
                    };
                    self.typed_expr_payload(
                        &init_ctx,
                        None,
                        rel_names,
                        allow_array,
                        prisma_call_span,
                        depth + 1,
                    )
                }
                BindingPattern::ObjectPattern(pat) => {
                    let Some(init) = decl.init.as_ref() else {
                        return PayloadKeys::Unknown;
                    };
                    let init_ctx = ExprCtx {
                        file: ctx.file,
                        frame: ctx.frame,
                        expr: init,
                        cb_locals: ctx.cb_locals.clone(),
                    };
                    // Case 1: `const { rel1, rel2, ...rest } = source;`
                    if let Some(rest) = &pat.rest
                        && rest
                            .argument
                            .get_binding_identifier()
                            .and_then(|id| id.symbol_id.get())
                            == Some(sym)
                    {
                        let mut omitted: HashSet<String> = HashSet::new();
                        for prop in &pat.properties {
                            if let Some(k) = key_name(&prop.key) {
                                omitted.insert(k);
                            }
                        }
                        // Resolve the source's closed keys; pass an empty
                        // `rel_names` so that relation keys present on `source`
                        // are collected in `keys` and then removed if `omitted`
                        // stripped them.
                        let empty_rels = HashSet::new();
                        return match self.typed_expr_payload(
                            &init_ctx,
                            None,
                            &empty_rels,
                            false,
                            prisma_call_span,
                            depth + 1,
                        ) {
                            PayloadKeys::Bounded { mut keys, .. } => {
                                keys.retain(|k| !omitted.contains(k));
                                PayloadKeys::Bounded {
                                    keys,
                                    explicit: Vec::new(),
                                }
                            }
                            PayloadKeys::Unknown => PayloadKeys::Unknown,
                        };
                    }
                    // Case 2: `const { prop } = source;`
                    for prop in &pat.properties {
                        let bound_sym = match &prop.value {
                            BindingPattern::BindingIdentifier(id) => id.symbol_id.get(),
                            BindingPattern::AssignmentPattern(ap) => ap
                                .left
                                .get_binding_identifier()
                                .and_then(|id| id.symbol_id.get()),
                            _ => None,
                        };
                        if bound_sym == Some(sym) {
                            let Some(prop_key) = key_name(&prop.key) else {
                                return PayloadKeys::Unknown;
                            };
                            if let Some((tf, prop_ty)) = self.resolve_expr_member_ts_type(
                                &init_ctx,
                                &prop_key,
                                prisma_call_span,
                                depth + 1,
                            ) {
                                let mut seen = HashSet::new();
                                if let Some(keys) = self.ts_type_closed_keys(
                                    tf,
                                    prop_ty,
                                    allow_array,
                                    &mut seen,
                                    depth + 1,
                                ) {
                                    return PayloadKeys::Bounded {
                                        keys,
                                        explicit: Vec::new(),
                                    };
                                }
                            }
                            return PayloadKeys::Unknown;
                        }
                    }
                    PayloadKeys::Unknown
                }
                _ => PayloadKeys::Unknown,
            },
            _ => PayloadKeys::Unknown,
        }
    }

    /// Resolves the TypeScript type of property `member` on the expression `ctx`.
    fn resolve_expr_member_ts_type(
        &self,
        ctx: &ExprCtx<'a>,
        member: &str,
        prisma_call_span: Span,
        depth: u32,
    ) -> Option<(FileId, &'a TSType<'a>)> {
        if depth > MAX_DEPTH || self.is_http_body_expr(ctx) {
            return None;
        }
        let expr = strip_parens_no_as(ctx.expr);
        match expr {
            Expression::Identifier(id) => {
                let sym = self.typed_symbol_of(ctx.file, id)?;
                if !self.typed_binding_clean(ctx.file, sym, prisma_call_span) {
                    return None;
                }
                let sem = &self.p.files[ctx.file].semantic;
                match sem.symbol_declaration(sym).kind() {
                    AstKind::FormalParameter(p) => {
                        if self.param_has_body_decorator(ctx.file, p) {
                            return None;
                        }
                        let ta = p.type_annotation.as_deref()?;
                        let mut seen = HashSet::new();
                        self.ts_type_member_type(
                            ctx.file,
                            &ta.type_annotation,
                            member,
                            &mut seen,
                            depth + 1,
                        )
                    }
                    AstKind::VariableDeclarator(d) => {
                        if let Some(ta) = d.type_annotation.as_deref() {
                            let mut seen = HashSet::new();
                            return self.ts_type_member_type(
                                ctx.file,
                                &ta.type_annotation,
                                member,
                                &mut seen,
                                depth + 1,
                            );
                        }
                        let init = d.init.as_ref()?;
                        let next = ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: init,
                            cb_locals: ctx.cb_locals.clone(),
                        };
                        self.resolve_expr_member_ts_type(&next, member, prisma_call_span, depth + 1)
                    }
                    _ => None,
                }
            }
            Expression::StaticMemberExpression(m) => {
                let inner = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &m.object,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let (tf, parent_ty) = self.resolve_expr_member_ts_type(
                    &inner,
                    m.property.name.as_str(),
                    prisma_call_span,
                    depth + 1,
                )?;
                let mut seen = HashSet::new();
                self.ts_type_member_type(tf, parent_ty, member, &mut seen, depth + 1)
            }
            _ => None,
        }
    }

    fn ts_type_member_type(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        member: &str,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<(FileId, &'a TSType<'a>)> {
        if depth > MAX_DEPTH {
            return None;
        }
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.ts_type_member_type(file, &p.type_annotation, member, seen, depth + 1)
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
                    let next = self.ts_type_member_type(file, t, member, seen, depth + 1)?;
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
                if matches!(id.name.as_str(), "Partial" | "Required" | "Readonly")
                    && self.typed_symbol_of(file, id).is_none()
                {
                    let inner = tr.type_arguments.as_deref()?.params.first()?;
                    return self.ts_type_member_type(file, inner, member, seen, depth + 1);
                }
                let sym = self.typed_symbol_of(file, id)?;
                let (tf, tsym) = self.resolve_type_decl_through_imports(file, sym, 0)?;
                if !seen.insert((tf, tsym)) {
                    return None;
                }
                let sem = &self.p.files[tf].semantic;
                match sem.symbol_declaration(tsym).kind() {
                    AstKind::TSInterfaceDeclaration(iface) => {
                        for sig in &iface.body.body {
                            if let TSSignature::TSPropertySignature(p) = sig
                                && key_name(&p.key).as_deref() == Some(member)
                            {
                                return p
                                    .type_annotation
                                    .as_deref()
                                    .map(|ta| (tf, &ta.type_annotation));
                            }
                        }
                        None
                    }
                    AstKind::TSTypeAliasDeclaration(alias) => self.ts_type_member_type(
                        tf,
                        &alias.type_annotation,
                        member,
                        seen,
                        depth + 1,
                    ),
                    AstKind::Class(cls) => {
                        for el in &cls.body.body {
                            if let ClassElement::PropertyDefinition(p) = el
                                && !p.r#static
                                && key_name(&p.key).as_deref() == Some(member)
                            {
                                return p
                                    .type_annotation
                                    .as_deref()
                                    .map(|ta| (tf, &ta.type_annotation));
                            }
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Resolves a TypeScript type to a closed finite set of own/inherited
    /// property names. Returns `None` (fail closed) on `any`, `unknown`,
    /// `object`, index signatures, `Prisma.*` types, unresolved external types,
    /// opaque heritage, or classes whose constructors can inject arbitrary keys.
    pub(super) fn ts_type_closed_keys(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        allow_array: bool,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<BTreeSet<String>> {
        if depth > MAX_DEPTH {
            return None;
        }
        match ty {
            TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_) | TSType::TSVoidKeyword(_) => {
                Some(BTreeSet::new())
            }
            TSType::TSParenthesizedType(p) => {
                self.ts_type_closed_keys(file, &p.type_annotation, allow_array, seen, depth + 1)
            }
            TSType::TSTypeOperatorType(op)
                if op.operator == oxc_ast::ast::TSTypeOperatorOperator::Readonly =>
            {
                self.ts_type_closed_keys(file, &op.type_annotation, allow_array, seen, depth + 1)
            }
            TSType::TSArrayType(arr) if allow_array => {
                self.ts_type_closed_keys(file, &arr.element_type, false, seen, depth + 1)
            }
            TSType::TSTypeLiteral(lit) => {
                let mut keys = BTreeSet::new();
                for sig in &lit.members {
                    match sig {
                        TSSignature::TSPropertySignature(p) => {
                            let k = key_name(&p.key)?;
                            keys.insert(k);
                        }
                        TSSignature::TSMethodSignature(m) => {
                            let k = key_name(&m.key)?;
                            keys.insert(k);
                        }
                        TSSignature::TSIndexSignature(_)
                        | TSSignature::TSCallSignatureDeclaration(_)
                        | TSSignature::TSConstructSignatureDeclaration(_) => return None,
                    }
                }
                Some(keys)
            }
            TSType::TSUnionType(u) => {
                let mut out = BTreeSet::new();
                let mut has_obj = false;
                for t in &u.types {
                    if matches!(
                        t,
                        TSType::TSNullKeyword(_)
                            | TSType::TSUndefinedKeyword(_)
                            | TSType::TSVoidKeyword(_)
                    ) {
                        continue;
                    }
                    has_obj = true;
                    let part = self.ts_type_closed_keys(file, t, allow_array, seen, depth + 1)?;
                    out.extend(part);
                }
                has_obj.then_some(out)
            }
            TSType::TSIntersectionType(inter) => {
                let mut out = BTreeSet::new();
                if inter.types.is_empty() {
                    return None;
                }
                for t in &inter.types {
                    let part = self.ts_type_closed_keys(file, t, allow_array, seen, depth + 1)?;
                    out.extend(part);
                }
                Some(out)
            }
            TSType::TSTypeReference(tr) => {
                // Qualified names like `Prisma.OrderCreateInput` always fail closed.
                let TSTypeName::IdentifierReference(id) = &tr.type_name else {
                    return None;
                };
                let name = id.name.as_str();
                if self.typed_symbol_of(file, id).is_none() {
                    // Built-in TypeScript utility types.
                    let args = tr.type_arguments.as_deref()?;
                    match name {
                        "Partial" | "Required" | "Readonly" => {
                            let inner = args.params.first()?;
                            return self.ts_type_closed_keys(
                                file,
                                inner,
                                allow_array,
                                seen,
                                depth + 1,
                            );
                        }
                        "Array" | "ReadonlyArray" if allow_array => {
                            let inner = args.params.first()?;
                            return self.ts_type_closed_keys(file, inner, false, seen, depth + 1);
                        }
                        "Omit" => {
                            let inner = args.params.first()?;
                            let mut keys = self.ts_type_closed_keys(
                                file,
                                inner,
                                allow_array,
                                seen,
                                depth + 1,
                            )?;
                            if let Some(omit_ty) = args.params.get(1)
                                && let Some(omitted) = self.ts_type_string_literals(file, omit_ty)
                            {
                                for k in omitted {
                                    keys.remove(&k);
                                }
                            }
                            return Some(keys);
                        }
                        "Pick" => {
                            let inner = args.params.first()?;
                            if let Some(pick_ty) = args.params.get(1)
                                && let Some(picked) = self.ts_type_string_literals(file, pick_ty)
                            {
                                return Some(picked);
                            }
                            // Over-approximation when K is not a simple literal union
                            // (e.g. `(typeof FIELDS)[number]`): still bounded by keys(T).
                            return self.ts_type_closed_keys(
                                file,
                                inner,
                                allow_array,
                                seen,
                                depth + 1,
                            );
                        }
                        "Record" => {
                            let key_ty = args.params.first()?;
                            return self.ts_type_string_literals(file, key_ty);
                        }
                        _ => return None,
                    }
                }
                let sym = self.typed_symbol_of(file, id)?;
                let (tf, tsym) = self.resolve_type_decl_through_imports(file, sym, 0)?;
                if !seen.insert((tf, tsym)) {
                    return None;
                }
                let result = self.decl_closed_keys(tf, tsym, allow_array, seen, depth + 1);
                seen.remove(&(tf, tsym));
                result
            }
            _ => None,
        }
    }

    fn decl_closed_keys(
        &self,
        file: FileId,
        sym: SymbolId,
        allow_array: bool,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<BTreeSet<String>> {
        let sem = &self.p.files[file].semantic;
        match sem.symbol_declaration(sym).kind() {
            AstKind::TSTypeAliasDeclaration(alias) => {
                self.ts_type_closed_keys(file, &alias.type_annotation, allow_array, seen, depth + 1)
            }
            AstKind::TSInterfaceDeclaration(iface) => {
                let mut keys = BTreeSet::new();
                for ext in &iface.extends {
                    let TSTypeName::IdentifierReference(id) = &ext.type_name else {
                        return None;
                    };
                    let esym = self.typed_symbol_of(file, id)?;
                    let (ef, esym) = self.resolve_type_decl_through_imports(file, esym, 0)?;
                    if !seen.insert((ef, esym)) {
                        return None;
                    }
                    let parent = self.decl_closed_keys(ef, esym, false, seen, depth + 1);
                    seen.remove(&(ef, esym));
                    keys.extend(parent?);
                }
                for sig in &iface.body.body {
                    match sig {
                        TSSignature::TSPropertySignature(p) => {
                            keys.insert(key_name(&p.key)?);
                        }
                        TSSignature::TSMethodSignature(m) => {
                            keys.insert(key_name(&m.key)?);
                        }
                        TSSignature::TSIndexSignature(_)
                        | TSSignature::TSCallSignatureDeclaration(_)
                        | TSSignature::TSConstructSignatureDeclaration(_) => return None,
                    }
                }
                Some(keys)
            }
            AstKind::Class(cls) => self.class_closed_keys(file, cls, seen, depth + 1),
            _ => None,
        }
    }

    fn class_closed_keys(
        &self,
        file: FileId,
        cls: &'a Class<'a>,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<BTreeSet<String>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut keys = BTreeSet::new();
        if let Some(heritage) = &cls.heritage {
            let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
                return None;
            };
            let ssym = self.typed_symbol_of(file, id)?;
            let (sf, ssym) = self.resolve_type_decl_through_imports(file, ssym, 0)?;
            if !seen.insert((sf, ssym)) {
                return None;
            }
            let parent = self.decl_closed_keys(sf, ssym, false, seen, depth + 1);
            seen.remove(&(sf, ssym));
            keys.extend(parent?);
        }
        if !self.class_ctor_is_closed(file, cls, seen, depth + 1) {
            return None;
        }
        for el in &cls.body.body {
            match el {
                ClassElement::PropertyDefinition(p) if !p.r#static => {
                    if let PropertyKey::PrivateIdentifier(_) = &p.key {
                        continue;
                    }
                    keys.insert(key_name(&p.key)?);
                }
                ClassElement::AccessorProperty(p) if !p.r#static => {
                    if let PropertyKey::PrivateIdentifier(_) = &p.key {
                        continue;
                    }
                    keys.insert(key_name(&p.key)?);
                }
                ClassElement::MethodDefinition(m)
                    if !m.r#static && m.kind == MethodDefinitionKind::Get =>
                {
                    if let PropertyKey::PrivateIdentifier(_) = &m.key {
                        continue;
                    }
                    keys.insert(key_name(&m.key)?);
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    for param in &m.value.params.items {
                        if (param.accessibility.is_some() || param.readonly || param.r#override)
                            && let Some(id) = param.pattern.get_binding_identifier()
                        {
                            keys.insert(id.name.to_string());
                        }
                    }
                }
                ClassElement::TSIndexSignature(_) => return None,
                _ => {}
            }
        }
        Some(keys)
    }

    /// Rejects classes whose constructor can return a foreign object or copy
    /// arbitrary dynamic keys onto `this` (`Object.assign(this, open)`,
    /// `this[k] = v`).
    fn class_ctor_is_closed(
        &self,
        file: FileId,
        cls: &'a Class<'a>,
        seen: &mut HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> bool {
        let Some(ctor) = constructor(crate::extract::value::ClassRef { file, class: cls }) else {
            return true;
        };
        let Some(body) = &ctor.body else {
            return true;
        };
        let sem = &self.p.files[file].semantic;
        struct CtorAudit<'s> {
            sem: &'s oxc_semantic::Semantic<'s>,
            unsafe_ctor: bool,
            assign_source_syms: Vec<SymbolId>,
        }
        impl<'a> Visit<'a> for CtorAudit<'_> {
            fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: ScopeFlags) {}
            fn visit_arrow_function_expression(
                &mut self,
                _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
            ) {
            }
            fn visit_class(&mut self, _: &Class<'a>) {}
            fn visit_return_statement(&mut self, r: &ReturnStatement<'a>) {
                if r.argument.is_some() {
                    self.unsafe_ctor = true;
                }
            }
            fn visit_assignment_expression(&mut self, a: &oxc_ast::ast::AssignmentExpression<'a>) {
                if let AssignmentTarget::ComputedMemberExpression(c) = &a.left
                    && matches!(strip_parens(&c.object), Expression::ThisExpression(_))
                    && !matches!(strip_parens(&c.expression), Expression::StringLiteral(_))
                {
                    self.unsafe_ctor = true;
                }
                walk::walk_assignment_expression(self, a);
            }
            fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
                if let Some(m) = strip_parens(&c.callee).as_member_expression()
                    && prop_name(m) == Some("assign")
                    && matches!(strip_parens(m.object()), Expression::Identifier(id) if id.name == "Object")
                    && c.arguments
                        .first()
                        .and_then(|a| a.as_expression())
                        .is_some_and(|e| matches!(strip_parens(e), Expression::ThisExpression(_)))
                {
                    for arg in c.arguments.iter().skip(1) {
                        let Some(e) = arg.as_expression() else {
                            self.unsafe_ctor = true;
                            continue;
                        };
                        let Expression::Identifier(id) = strip_parens(e) else {
                            self.unsafe_ctor = true;
                            continue;
                        };
                        let Some(sym) = id
                            .reference_id
                            .get()
                            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                        else {
                            self.unsafe_ctor = true;
                            continue;
                        };
                        self.assign_source_syms.push(sym);
                    }
                }
                walk::walk_call_expression(self, c);
            }
        }
        let mut audit = CtorAudit {
            sem,
            unsafe_ctor: false,
            assign_source_syms: Vec::new(),
        };
        for stmt in &body.statements {
            audit.visit_statement(stmt);
            if audit.unsafe_ctor {
                return false;
            }
        }
        // Any `Object.assign(this, src)` must have a closed source type.
        for sym in audit.assign_source_syms {
            let AstKind::FormalParameter(p) = sem.symbol_declaration(sym).kind() else {
                return false;
            };
            let Some(ta) = p.type_annotation.as_deref() else {
                return false;
            };
            if self
                .ts_type_closed_keys(file, &ta.type_annotation, false, seen, depth + 1)
                .is_none()
            {
                return false;
            }
        }
        true
    }

    fn ts_type_string_literals(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
    ) -> Option<BTreeSet<String>> {
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.ts_type_string_literals(file, &p.type_annotation)
            }
            TSType::TSLiteralType(lit) => match &lit.literal {
                oxc_ast::ast::TSLiteral::StringLiteral(s) => {
                    let mut out = BTreeSet::new();
                    out.insert(s.value.as_str()?.to_owned());
                    Some(out)
                }
                _ => None,
            },
            TSType::TSUnionType(u) => {
                let mut out = BTreeSet::new();
                for t in &u.types {
                    out.extend(self.ts_type_string_literals(file, t)?);
                }
                Some(out)
            }
            TSType::TSTypeReference(tr) => {
                let TSTypeName::IdentifierReference(id) = &tr.type_name else {
                    return None;
                };
                let sym = self.typed_symbol_of(file, id)?;
                let (tf, tsym) = self.resolve_type_decl_through_imports(file, sym, 0)?;
                let AstKind::TSTypeAliasDeclaration(alias) =
                    self.p.files[tf].semantic.symbol_declaration(tsym).kind()
                else {
                    return None;
                };
                self.ts_type_string_literals(tf, &alias.type_annotation)
            }
            _ => None,
        }
    }

    /// True when `ctx` resolves to a NestJS HTTP `@Body()` parameter (or a
    /// property of one) of `frames[0]`, which carries untrusted wire JSON and
    /// must stay gated on `ValidationPipe({ whitelist: true })` in `dto.rs`.
    fn is_http_body_expr(&self, ctx: &ExprCtx<'a>) -> bool {
        let Some(frame0) = self.frames.first() else {
            return false;
        };
        let Some(ctrl) = frame0.home else {
            return false;
        };
        let Some(method) = find_method_by_func_in(ctrl.class, frame0.func) else {
            return false;
        };
        let Some(name) = self.typed_expr_to_name(ctx) else {
            return false;
        };
        let Root::Param(param_name) = &name.root else {
            return false;
        };
        method.value.params.items.iter().any(|p| {
            p.pattern
                .get_binding_identifier()
                .is_some_and(|id| id.name.as_str() == param_name.as_str())
                && self.param_has_body_decorator(ctrl.file, p)
        })
    }

    fn typed_expr_to_name(&self, ctx: &ExprCtx<'a>) -> Option<crate::extract::ops::Name> {
        match strip_parens(ctx.expr) {
            Expression::Identifier(id) => {
                let sym = self.typed_symbol_of(ctx.file, id)?;
                let frame = self.frames.get(ctx.frame)?;
                let v = frame
                    .locals
                    .get(&sym)
                    .or_else(|| frame.env.as_ref().and_then(|e| e.get(&sym)))?;
                match v {
                    Value::Name(n) => Some(n.clone()),
                    _ => None,
                }
            }
            Expression::StaticMemberExpression(m) => {
                let inner = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &m.object,
                    cb_locals: ctx.cb_locals.clone(),
                };
                Some(
                    self.typed_expr_to_name(&inner)?
                        .child(m.property.name.as_str()),
                )
            }
            _ => None,
        }
    }

    fn param_has_body_decorator(&self, file: FileId, param: &FormalParameter<'a>) -> bool {
        param.decorators.iter().any(|dec| {
            let callee = match strip_parens(&dec.expression) {
                Expression::CallExpression(c) => strip_parens(&c.callee),
                other => other,
            };
            let Expression::Identifier(id) = callee else {
                return false;
            };
            let Some(sym) = self.typed_symbol_of(file, id) else {
                return id.name == "Body";
            };
            self.p.files[file].imports.get(&sym).is_some_and(|imp| {
                imp.specifier == "@nestjs/common"
                    && matches!(&imp.name, crate::project::ImportName::Named(n) if n == "Body")
            })
        })
    }

    /// Checks that a local/parameter/top-level const binding `sym` is never
    /// directly mutated (`sym.x = ...`, `delete sym.x`) or passed directly to
    /// an unknown call (e.g. `externalMutate(draft)`) outside the active Prisma
    /// call or enclosing object literal/spread.
    fn typed_binding_clean(&self, file: FileId, sym: SymbolId, prisma_call_span: Span) -> bool {
        let sem = &self.p.files[file].semantic;
        let scoping = sem.scoping();
        if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
            return false;
        }
        let nodes = sem.nodes();
        for r in scoping.get_resolved_references(sym) {
            if r.is_write() {
                return false;
            }
            let ref_id = r.node_id();
            let ref_span = nodes.kind(ref_id).span();
            // Any reference inside the active Prisma call itself is fine.
            if ref_span.start >= prisma_call_span.start && ref_span.end <= prisma_call_span.end {
                continue;
            }
            let parent = nodes.parent_id(ref_id);
            match nodes.kind(parent) {
                // Direct property write or delete on `sym`.
                AstKind::StaticMemberExpression(_) | AstKind::ComputedMemberExpression(_) => {
                    let gp = nodes.parent_id(parent);
                    if matches!(
                        nodes.kind(gp),
                        AstKind::AssignmentExpression(a) if a.left.span().contains_inclusive(nodes.kind(parent).span())
                    ) || matches!(
                        nodes.kind(gp),
                        AstKind::UnaryExpression(u) if u.operator == oxc_ast::ast::UnaryOperator::Delete
                    ) {
                        return false;
                    }
                }
                // Passed directly as an argument to another call (`externalMutate(draft)`):
                // reject unless it's `Object.freeze(sym)`.
                AstKind::CallExpression(c) => {
                    let is_callee = c.callee.span().contains_inclusive(ref_span);
                    if !is_callee && !is_object_freeze_call(self.p, file, c) {
                        return false;
                    }
                }
                AstKind::NewExpression(_) => return false,
                _ => {}
            }
        }
        true
    }

    fn typed_symbol_of(&self, file: FileId, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        let ref_id = id.reference_id.get()?;
        self.p.files[file]
            .semantic
            .scoping()
            .get_reference(ref_id)
            .symbol_id()
    }

    /// Analyzes `arr.map((item) => ({ ... }))` where the callback returns an
    /// explicit closed object literal (no spreads of untyped elements, no
    /// custom `map` method defined in the project).
    fn typed_map_call_payload(
        &self,
        ctx: &ExprCtx<'a>,
        call: &'a CallExpression<'a>,
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if self.writes.writes_prop_or_accessor_static("map")
            || self.writes.defines_method("map")
            || call.arguments.len() != 1
        {
            return PayloadKeys::Unknown;
        }
        let Some(member) = strip_parens(&call.callee).as_member_expression() else {
            return PayloadKeys::Unknown;
        };
        if prop_name(member) != Some("map") {
            return PayloadKeys::Unknown;
        }
        let recv_ctx = ExprCtx {
            file: ctx.file,
            frame: ctx.frame,
            expr: member.object(),
            cb_locals: ctx.cb_locals.clone(),
        };
        if self.is_http_body_expr(&recv_ctx)
            || !self.typed_array_receiver_clean(&recv_ctx, prisma_call_span, depth + 1)
        {
            return PayloadKeys::Unknown;
        }
        let Some(cb) = call.arguments[0].as_expression().map(strip_parens) else {
            return PayloadKeys::Unknown;
        };
        let ret_expr = match cb {
            Expression::ArrowFunctionExpression(a) if !a.r#async => match &a.body {
                oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => {
                    if body.statements.len() == 1
                        && let oxc_ast::ast::Statement::ReturnStatement(r) = &body.statements[0]
                    {
                        r.argument.as_ref()
                    } else {
                        None
                    }
                }
                other => other.as_expression(),
            },
            _ => None,
        };
        let Some(ret_expr) = ret_expr else {
            return PayloadKeys::Unknown;
        };
        // Only narrow when the callback returns a literal object directly (e.g.
        // `(offer) => ({ id, name, amount, paymentMethods: ... })`).
        let ret_ctx = ExprCtx {
            file: ctx.file,
            frame: ctx.frame,
            expr: ret_expr,
            cb_locals: ctx.cb_locals.clone(),
        };
        self.typed_expr_payload(
            &ret_ctx,
            None,
            rel_names,
            false,
            prisma_call_span,
            depth + 1,
        )
    }

    fn typed_array_receiver_clean(
        &self,
        ctx: &ExprCtx<'a>,
        prisma_call_span: Span,
        depth: u32,
    ) -> bool {
        if depth > MAX_DEPTH || self.is_http_body_expr(ctx) {
            return false;
        }
        match strip_parens_no_as(ctx.expr) {
            Expression::ArrayExpression(_) => true,
            Expression::Identifier(id) => self
                .typed_symbol_of(ctx.file, id)
                .is_some_and(|sym| self.typed_binding_clean(ctx.file, sym, prisma_call_span)),
            Expression::StaticMemberExpression(m) => {
                let inner = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &m.object,
                    cb_locals: ctx.cb_locals.clone(),
                };
                self.typed_array_receiver_clean(&inner, prisma_call_span, depth + 1)
            }
            _ => false,
        }
    }
}

fn strip_parens_no_as<'a>(mut e: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match e {
            Expression::ParenthesizedExpression(p) => e = &p.expression,
            Expression::TSNonNullExpression(n) => e = &n.expression,
            Expression::TSSatisfiesExpression(s) => e = &s.expression,
            _ => return e,
        }
    }
}

fn find_method_by_func_in<'a>(
    class: &'a Class<'a>,
    func_key: usize,
) -> Option<&'a oxc_ast::ast::MethodDefinition<'a>> {
    class.body.body.iter().find_map(|el| match el {
        ClassElement::MethodDefinition(m)
            if std::ptr::from_ref(m.value.as_ref()) as usize == func_key =>
        {
            Some(m.as_ref())
        }
        _ => None,
    })
}

fn is_object_freeze_call(
    p: &crate::project::Project<'_>,
    file: FileId,
    c: &CallExpression<'_>,
) -> bool {
    let Some(m) = strip_parens(&c.callee).as_member_expression() else {
        return false;
    };
    if prop_name(m) != Some("freeze") {
        return false;
    }
    let Expression::Identifier(id) = strip_parens(m.object()) else {
        return false;
    };
    id.name == "Object"
        && id.reference_id.get().is_some_and(|r| {
            p.files[file]
                .semantic
                .scoping()
                .get_reference(r)
                .symbol_id()
                .is_none()
        })
}

fn union_typed_keys<'a>(
    a: PayloadKeys<'a>,
    b: PayloadKeys<'a>,
    rel_names: &HashSet<&str>,
) -> PayloadKeys<'a> {
    match (a, b) {
        (
            PayloadKeys::Bounded {
                mut keys,
                mut explicit,
            },
            PayloadKeys::Bounded {
                keys: bk,
                explicit: be,
            },
        ) => {
            for k in bk {
                if rel_names.contains(k.as_str()) {
                    return PayloadKeys::Unknown;
                }
                explicit.retain(|(ek, ..)| ek != &k);
                keys.insert(k);
            }
            for (ek, ev, ec) in be {
                if keys.contains(&ek) {
                    return PayloadKeys::Unknown;
                }
                if explicit.iter().any(|(prev, ..)| prev == &ek) {
                    return PayloadKeys::Unknown;
                }
                explicit.push((ek, ev, ec));
            }
            PayloadKeys::Bounded { keys, explicit }
        }
        _ => PayloadKeys::Unknown,
    }
}
