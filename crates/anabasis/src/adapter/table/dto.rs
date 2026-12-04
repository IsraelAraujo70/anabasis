//! Sound key-set analysis for opaque write payloads (`create`, `update`,
//! `upsert`, and nested writes, #57).
//!
//! When Prisma's `data` (or a nested relation payload such as
//! `items: { create: dto.items.map((i) => ({ ...i })) }`) is opaque to the
//! value interpreter, `nested_writes_in` normally fails closed by havocking
//! every tracked entity reachable from the target model.
//!
//! This module proves a sound finite upper bound on the runtime property keys
//! a payload may hold in two cases:
//! 1. A NestJS HTTP `@Body()` parameter typed by a concrete DTO class (and its
//!    nested DTO properties annotated with both `@ValidateNested` and `@Type`)
//!    when `ValidationPipe({ whitelist: true })` is provably active with no
//!    unverified pipe running after it, and no mutation/escape can inject
//!    relation keys.
//! 2. Internally constructed payloads: clean domain model instances
//!    (`new SomeModel(...)`), pure object literals/spreads, and `.map(...)`
//!    projections whose resulting keys are statically bounded and disjoint from
//!    the target model's relation fields.
//!
//! Every unverified shape, missing/unsafe `ValidationPipe`, index signature,
//! opaque inheritance, mutation, escape, or declared relation field fails
//! closed to [`PayloadKeys::Unknown`], preserving full havoc + `uncovered`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression, AssignmentTarget,
    BindingPattern, CallExpression, Class, ClassElement, Decorator, Expression, FormalParameter,
    Function, IdentifierReference, ImportDeclarationSpecifier, LogicalOperator, MemberExpression,
    MethodDefinition, MethodDefinitionKind, NewExpression, ObjectExpression, ObjectMethodKind,
    ObjectPropertyKind, Statement, TSType, TSTypeName,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, ScopeFlags, Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

use crate::extract::Extractor;
use crate::extract::interp::{constructor, key_name, prop_name, strip_parens};
use crate::extract::ops::{Name, Root};
use crate::extract::value::{ClassRef, Value};
use crate::ir::Loc;
use crate::project::{FileId, ImportName, Project};

const MAX_DEPTH: u32 = 8;

type CbLocals<'a> = Vec<(FileId, SymbolId, ElemOrigin<'a>)>;

/// An AST expression anchored to its file, call-stack frame, and any enclosing
/// `.map(...)` callback local bindings.
#[derive(Clone)]
pub(super) struct ExprCtx<'a> {
    pub file: FileId,
    pub frame: usize,
    pub expr: &'a Expression<'a>,
    pub cb_locals: CbLocals<'a>,
}

/// Proven runtime shape of an element bound by a `.map` callback parameter.
#[derive(Clone)]
pub(super) enum ElemOrigin<'a> {
    ValidatedDto(ClassRef<'a>),
    BoundedKeys(BTreeSet<String>),
    Opaque,
}

/// Proven DTO origin of an expression.
#[derive(Clone, Copy)]
enum DtoOrigin<'a> {
    Single(ClassRef<'a>),
    Array(ClassRef<'a>),
}

/// Result of auditing a DTO class under `ValidationPipe({ whitelist: true })`.
#[derive(Clone)]
struct DtoAudit<'a> {
    /// Every declared own or inherited member name that may exist on the
    /// validated DTO at runtime.
    keys: BTreeSet<String>,
    /// Nested DTO properties validated by BOTH `@ValidateNested` and `@Type`:
    /// `prop_name -> (nested_class, is_each_array)`.
    nested: HashMap<String, (ClassRef<'a>, bool)>,
    /// At least one side-effect-free `class-validator` decorator is declared on
    /// this class or an audited superclass (required so `class-validator`
    /// actually runs whitelisting instead of returning early on empty metadata).
    has_validator_dec: bool,
}

/// A sound upper bound on the runtime keys of a payload object (or every
/// element of a payload array).
pub(super) enum PayloadKeys<'a> {
    /// Keys outside `keys` and `explicit` are provably absent at runtime.
    /// `explicit` carries relation-field properties explicitly written in an
    /// object literal and not overridden by any later spread that could hold
    /// that key.
    Bounded {
        keys: BTreeSet<String>,
        explicit: Vec<(String, Option<Value<'a>>, Option<ExprCtx<'a>>)>,
    },
    /// Cannot prove a finite bound — caller must fail closed to full havoc.
    Unknown,
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Extracts the AST expression for `key` (e.g. `"data"`, `"create"`,
    /// `"update"`) from a model call's first options argument.
    pub(super) fn call_arg_prop_expr(
        &self,
        call: &'a CallExpression<'a>,
        key: &str,
    ) -> Option<ExprCtx<'a>> {
        let arg = call.arguments.first()?.as_expression()?;
        let frame = self.frames.len().checked_sub(1)?;
        let root = ExprCtx {
            file: self.file(),
            frame,
            expr: arg,
            cb_locals: Vec::new(),
        };
        self.expr_prop(&root, key, call.span)
    }

    /// Extracts the AST expression for property `key` from `ctx` when `ctx`
    /// resolves to an object literal (following unmutated, unescaped local
    /// `const`s and frame parameters).
    pub(super) fn expr_prop(
        &self,
        ctx: &ExprCtx<'a>,
        key: &str,
        prisma_call_span: Span,
    ) -> Option<ExprCtx<'a>> {
        self.expr_prop_in(ctx, key, prisma_call_span, 0)
    }

    fn expr_prop_in(
        &self,
        ctx: &ExprCtx<'a>,
        key: &str,
        prisma_call_span: Span,
        depth: u32,
    ) -> Option<ExprCtx<'a>> {
        if depth > MAX_DEPTH {
            return None;
        }
        match strip_parens(ctx.expr) {
            Expression::ObjectExpression(obj) => {
                // Walk backwards because later properties override earlier ones.
                for prop in obj.properties.iter().rev() {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            // A computed key after an earlier property may
                            // override `key`; stop searching fail-closed.
                            let name = key_name(&p.key)?;
                            if name == key {
                                return Some(ExprCtx {
                                    file: ctx.file,
                                    frame: ctx.frame,
                                    expr: &p.value,
                                    cb_locals: ctx.cb_locals.clone(),
                                });
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(_) => {
                            // A spread after an earlier property might override
                            // `key`; stop looking before it.
                            return None;
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            // A getter/method with a computed key or matching
                            // `key` overrides any earlier property.
                            let name = key_name(&m.key)?;
                            if name == key {
                                return None;
                            }
                        }
                    }
                }
                None
            }
            Expression::Identifier(id) => {
                let next = self.follow_ident_expr_checked(ctx, id, prisma_call_span)?;
                self.expr_prop_in(&next, key, prisma_call_span, depth + 1)
            }
            Expression::CallExpression(c) if is_object_freeze(self.p, ctx.file, c) => {
                let arg = c.arguments.first()?.as_expression()?;
                let inner = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: arg,
                    cb_locals: ctx.cb_locals.clone(),
                };
                self.expr_prop_in(&inner, key, prisma_call_span, depth + 1)
            }
            _ => None,
        }
    }

    /// Soundly bounds the runtime keys of `data` / `data_expr` with respect to
    /// `relations` of the target Prisma model.
    ///
    /// Returns [`PayloadKeys::Bounded`] only when:
    /// - global soundness preconditions hold (no dynamic writes, no prototype
    ///   tampering, no writes/accessors to any relation field, no `eval`/`with`
    ///   /`Function`/`Proxy`), and
    /// - every key that could be present at runtime is accounted for in `keys`
    ///   or `explicit`, AND no un-overridden key in `keys` is a relation field
    ///   in `relations`.
    ///
    /// Otherwise returns [`PayloadKeys::Unknown`] so the caller fails closed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn analyze_nested_payload(
        &mut self,
        data: &Value<'a>,
        data_expr: Option<&ExprCtx<'a>>,
        relations: &[(String, usize, bool)],
        allow_array: bool,
        wrapper_data_keys: &[String],
        wrapper_or_whole: bool,
        prisma_call_span: Span,
    ) -> PayloadKeys<'a> {
        if !self.project_allows_dto_narrowing(relations) {
            return PayloadKeys::Unknown;
        }
        let rel_names: HashSet<&str> = relations.iter().map(|(f, ..)| f.as_str()).collect();
        let res = if let Some(ctx) = data_expr {
            self.analyze_expr_payload(
                ctx,
                Some(data),
                &rel_names,
                allow_array,
                wrapper_data_keys,
                wrapper_or_whole,
                prisma_call_span,
                0,
            )
        } else {
            self.analyze_value_only_payload(
                data,
                &rel_names,
                allow_array,
                wrapper_data_keys,
                prisma_call_span,
            )
        };
        // Enforce strict fail-closed if ANY un-overridden spread/DTO key is a
        // relation field of the target model (or a wrapper `data` key on an
        // unprojected `or_whole` nested update).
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

    /// Global preconditions required before trusting any DTO or domain-model
    /// key bound for `relations`.
    fn project_allows_dto_narrowing(&self, relations: &[(String, usize, bool)]) -> bool {
        if self.writes.writes_dynamic()
            || self.writes.writes("__proto__")
            || self.writes.writes("prototype")
            || self.writes.writes("constructor")
            || self.writes.writes("Object")
            || self.writes.writes("Array")
            || self.writes.writes("freeze")
            || self.writes.writes("assign")
            || self.writes.writes("isArray")
            || self.writes.writes("transform")
            || self.writes.writes("whitelist")
            || self.writes.writes("call")
            || self.writes.writes("apply")
            || self.writes.writes("bind")
            || self.writes.accessor("__proto__")
            || self.writes.accessor("prototype")
            || self.writes.accessor("constructor")
        {
            return false;
        }
        for (rel, ..) in relations {
            if self.writes.writes(rel) || self.writes.accessor(rel) {
                return false;
            }
        }
        !project_has_unsafe_meta(self.p)
    }

    /// Fallback when no AST expression is available (e.g. a payload passed as
    /// a `Value::Name` or `Value::Instance` without an inline options literal).
    fn analyze_value_only_payload(
        &mut self,
        data: &Value<'a>,
        rel_names: &HashSet<&str>,
        allow_array: bool,
        wrapper_data_keys: &[String],
        prisma_call_span: Span,
    ) -> PayloadKeys<'a> {
        if !wrapper_data_keys.is_empty() {
            // Without an AST wrapper we cannot safely project inner `data` keys.
            return PayloadKeys::Unknown;
        }
        match data {
            Value::Undefined | Value::Null => PayloadKeys::Bounded {
                keys: BTreeSet::new(),
                explicit: Vec::new(),
            },
            Value::Name(name) => match self.validated_dto_for_name(name, prisma_call_span) {
                Some(DtoOrigin::Single(cls)) => self.dto_to_bounded(cls, rel_names),
                Some(DtoOrigin::Array(cls)) if allow_array => self.dto_to_bounded(cls, rel_names),
                _ => PayloadKeys::Unknown,
            },
            _ => PayloadKeys::Unknown,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn analyze_expr_payload(
        &mut self,
        ctx: &ExprCtx<'a>,
        val_hint: Option<&Value<'a>>,
        rel_names: &HashSet<&str>,
        allow_array: bool,
        wrapper_data_keys: &[String],
        wrapper_or_whole: bool,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if depth > MAX_DEPTH {
            return PayloadKeys::Unknown;
        }
        let expr = strip_parens(ctx.expr);

        // Special case: `.map(...)` for a nested `update`/`upsert`/`connectOrCreate`
        // whose callback returns `{ where: ..., data: <payload> }`.
        if !wrapper_data_keys.is_empty() {
            if let Expression::CallExpression(call) = expr {
                return self.analyze_map_wrapper_call(
                    ctx,
                    call,
                    rel_names,
                    wrapper_data_keys,
                    wrapper_or_whole,
                    prisma_call_span,
                    depth,
                );
            }
            if !wrapper_or_whole {
                return PayloadKeys::Unknown;
            }
            // For `or_whole` without `.map`, fall through and analyze `expr` as
            // a direct payload; the caller rejects if `keys` contains any
            // `wrapper_data_keys`.
        }

        match expr {
            Expression::NullLiteral(_) => PayloadKeys::Bounded {
                keys: BTreeSet::new(),
                explicit: Vec::new(),
            },
            Expression::Identifier(id) => {
                if id.name == "undefined" && self.symbol_of(ctx.file, id).is_none() {
                    return PayloadKeys::Bounded {
                        keys: BTreeSet::new(),
                        explicit: Vec::new(),
                    };
                }
                let Some(sym) = self.symbol_of(ctx.file, id) else {
                    return PayloadKeys::Unknown;
                };
                // 1. Check `.map` callback local bindings first.
                if let Some((_, _, origin)) = ctx
                    .cb_locals
                    .iter()
                    .rev()
                    .find(|(f, s, _)| *f == ctx.file && *s == sym)
                {
                    return match origin {
                        ElemOrigin::ValidatedDto(cls) => self.dto_to_bounded(*cls, rel_names),
                        ElemOrigin::BoundedKeys(keys) => PayloadKeys::Bounded {
                            keys: keys.clone(),
                            explicit: Vec::new(),
                        },
                        ElemOrigin::Opaque => PayloadKeys::Unknown,
                    };
                }
                // 2. Check symbolic `Value::Name` in the active frame (validated DTO).
                if let Some(Value::Name(name)) = self.lookup_frame_local(ctx.frame, sym) {
                    match self.validated_dto_for_name(&name, prisma_call_span) {
                        Some(DtoOrigin::Single(cls)) => {
                            return self.dto_to_bounded(cls, rel_names);
                        }
                        Some(DtoOrigin::Array(cls)) if allow_array => {
                            return self.dto_to_bounded(cls, rel_names);
                        }
                        _ => {}
                    }
                }
                // 3. Follow unmutated, unescaped local `const` or caller parameter.
                if let Some(next) = self.follow_ident_expr_checked(ctx, id, prisma_call_span) {
                    return self.analyze_expr_payload(
                        &next,
                        val_hint,
                        rel_names,
                        allow_array,
                        &[],
                        false,
                        prisma_call_span,
                        depth + 1,
                    );
                }
                PayloadKeys::Unknown
            }
            Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_) => {
                let Some(member) = expr.as_member_expression() else {
                    return PayloadKeys::Unknown;
                };
                let Some(prop) = prop_name(member) else {
                    return PayloadKeys::Unknown;
                };
                if let Some(dto_origin) = self.resolve_dto_origin_expr(ctx, prisma_call_span, depth)
                {
                    return match dto_origin {
                        DtoOrigin::Single(cls) => self.dto_to_bounded(cls, rel_names),
                        DtoOrigin::Array(cls) if allow_array => self.dto_to_bounded(cls, rel_names),
                        DtoOrigin::Array(_) => PayloadKeys::Unknown,
                    };
                }
                // Member of an unescaped local closed object literal (`const x = { a: { ... } }; x.a`).
                let obj_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: member.object(),
                    cb_locals: ctx.cb_locals.clone(),
                };
                if let Some(prop_ctx) = self.expr_prop(&obj_ctx, prop, prisma_call_span) {
                    return self.analyze_expr_payload(
                        &prop_ctx,
                        val_hint,
                        rel_names,
                        allow_array,
                        &[],
                        false,
                        prisma_call_span,
                        depth + 1,
                    );
                }
                PayloadKeys::Unknown
            }
            Expression::ObjectExpression(obj) => {
                self.analyze_object_expr(ctx, obj, val_hint, rel_names, prisma_call_span, depth)
            }
            Expression::NewExpression(n) => {
                match self.audit_domain_model_new(
                    ctx.file,
                    ctx.frame,
                    n,
                    &ctx.cb_locals,
                    rel_names,
                    prisma_call_span,
                    depth,
                ) {
                    Some(keys) => PayloadKeys::Bounded {
                        keys,
                        explicit: Vec::new(),
                    },
                    None => PayloadKeys::Unknown,
                }
            }
            Expression::ArrayExpression(arr) if allow_array => {
                let mut combined_keys = BTreeSet::new();
                let mut combined_explicit = Vec::new();
                for el in &arr.elements {
                    match el {
                        ArrayExpressionElement::SpreadElement(s) => {
                            let inner = ExprCtx {
                                file: ctx.file,
                                frame: ctx.frame,
                                expr: &s.argument,
                                cb_locals: ctx.cb_locals.clone(),
                            };
                            match self.analyze_expr_payload(
                                &inner,
                                None,
                                rel_names,
                                true,
                                &[],
                                false,
                                prisma_call_span,
                                depth + 1,
                            ) {
                                PayloadKeys::Bounded { keys, explicit } => {
                                    combined_keys.extend(keys);
                                    combined_explicit.extend(explicit);
                                }
                                PayloadKeys::Unknown => return PayloadKeys::Unknown,
                            }
                        }
                        ArrayExpressionElement::Elision(_) => {}
                        other => {
                            let Some(e) = other.as_expression() else {
                                return PayloadKeys::Unknown;
                            };
                            let inner = ExprCtx {
                                file: ctx.file,
                                frame: ctx.frame,
                                expr: e,
                                cb_locals: ctx.cb_locals.clone(),
                            };
                            match self.analyze_expr_payload(
                                &inner,
                                None,
                                rel_names,
                                false,
                                &[],
                                false,
                                prisma_call_span,
                                depth + 1,
                            ) {
                                PayloadKeys::Bounded { keys, explicit } => {
                                    combined_keys.extend(keys);
                                    combined_explicit.extend(explicit);
                                }
                                PayloadKeys::Unknown => return PayloadKeys::Unknown,
                            }
                        }
                    }
                }
                PayloadKeys::Bounded {
                    keys: combined_keys,
                    explicit: combined_explicit,
                }
            }
            Expression::CallExpression(call) => {
                self.analyze_call_expr(ctx, call, rel_names, allow_array, prisma_call_span, depth)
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
                let a = self.analyze_expr_payload(
                    &then_ctx,
                    None,
                    rel_names,
                    allow_array,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                );
                let b = self.analyze_expr_payload(
                    &else_ctx,
                    None,
                    rel_names,
                    allow_array,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                );
                union_payload_keys(a, b, rel_names)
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
                let a = self.analyze_expr_payload(
                    &left_ctx,
                    None,
                    rel_names,
                    allow_array,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                );
                let b = self.analyze_expr_payload(
                    &right_ctx,
                    None,
                    rel_names,
                    allow_array,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                );
                union_payload_keys(a, b, rel_names)
            }
            _ => PayloadKeys::Unknown,
        }
    }

    fn analyze_object_expr(
        &mut self,
        ctx: &ExprCtx<'a>,
        obj: &'a ObjectExpression<'a>,
        val_hint: Option<&Value<'a>>,
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        let val_obj = match val_hint {
            Some(Value::Object(o)) => Some(o.clone()),
            _ => None,
        };
        let mut keys = BTreeSet::new();
        let mut explicit: Vec<(String, Option<Value<'a>>, Option<ExprCtx<'a>>)> = Vec::new();
        // Track whether a spread appeared after a given property index; only
        // when no spread appeared after `key` can we trust `val_obj.get(key)`.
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
                    // Explicit property overrides any prior spread/property of the same key.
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
                    match self.analyze_spread_expr(
                        &spread_ctx,
                        rel_names,
                        prisma_call_span,
                        depth + 1,
                    ) {
                        PayloadKeys::Bounded {
                            keys: sk,
                            explicit: se,
                        } => {
                            // Any key the spread may hold could override an
                            // earlier explicit property of the same name.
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

    /// Analyzes the argument of `{ ...expr }` as a single spreadable value.
    fn analyze_spread_expr(
        &mut self,
        ctx: &ExprCtx<'a>,
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if depth > MAX_DEPTH {
            return PayloadKeys::Unknown;
        }
        match strip_parens(ctx.expr) {
            Expression::NullLiteral(_) | Expression::BooleanLiteral(_) => PayloadKeys::Bounded {
                keys: BTreeSet::new(),
                explicit: Vec::new(),
            },
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                // In JS `{ ...(lhs && rhs) }`, every falsy `lhs` spreads 0
                // properties, and any truthy `lhs` spreads `rhs`.
                let rhs = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &l.right,
                    cb_locals: ctx.cb_locals.clone(),
                };
                self.analyze_spread_expr(&rhs, rel_names, prisma_call_span, depth + 1)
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
                let a = self.analyze_spread_expr(&then_ctx, rel_names, prisma_call_span, depth + 1);
                let b = self.analyze_spread_expr(&else_ctx, rel_names, prisma_call_span, depth + 1);
                union_payload_keys(a, b, rel_names)
            }
            _ => self.analyze_expr_payload(
                ctx,
                None,
                rel_names,
                false,
                &[],
                false,
                prisma_call_span,
                depth + 1,
            ),
        }
    }

    fn analyze_call_expr(
        &mut self,
        ctx: &ExprCtx<'a>,
        call: &'a CallExpression<'a>,
        rel_names: &HashSet<&str>,
        allow_array: bool,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if is_object_freeze(self.p, ctx.file, call) {
            let Some(arg) = call.arguments.first().and_then(Argument::as_expression) else {
                return PayloadKeys::Unknown;
            };
            let inner = ExprCtx {
                file: ctx.file,
                frame: ctx.frame,
                expr: arg,
                cb_locals: ctx.cb_locals.clone(),
            };
            return self.analyze_expr_payload(
                &inner,
                None,
                rel_names,
                allow_array,
                &[],
                false,
                prisma_call_span,
                depth + 1,
            );
        }
        if is_object_assign(self.p, ctx.file, call) {
            if call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return PayloadKeys::Unknown;
            }
            let Some(first) = call.arguments.first().and_then(Argument::as_expression) else {
                return PayloadKeys::Unknown;
            };
            // Only `Object.assign({}, ...)` with a fresh empty object literal target.
            let Expression::ObjectExpression(target) = strip_parens(first) else {
                return PayloadKeys::Unknown;
            };
            if !target.properties.is_empty() {
                return PayloadKeys::Unknown;
            }
            let mut keys = BTreeSet::new();
            let mut explicit: Vec<(String, Option<Value<'a>>, Option<ExprCtx<'a>>)> = Vec::new();
            for arg in call.arguments.iter().skip(1) {
                let Some(e) = arg.as_expression() else {
                    return PayloadKeys::Unknown;
                };
                let src = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: e,
                    cb_locals: ctx.cb_locals.clone(),
                };
                match self.analyze_spread_expr(&src, rel_names, prisma_call_span, depth + 1) {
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
            return PayloadKeys::Bounded { keys, explicit };
        }
        if !allow_array {
            return PayloadKeys::Unknown;
        }
        let Some(member) = strip_parens(&call.callee).as_member_expression() else {
            return PayloadKeys::Unknown;
        };
        let Some(method) = prop_name(member) else {
            return PayloadKeys::Unknown;
        };
        match method {
            "map" => self.analyze_map_call(ctx, call, member, rel_names, prisma_call_span, depth),
            "filter" | "slice" => {
                if !self.safe_array_method(method)
                    || !self.array_filter_or_slice_args_safe(
                        ctx.file,
                        method,
                        call,
                        Some(prisma_call_span),
                    )
                {
                    return PayloadKeys::Unknown;
                }
                let recv = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: member.object(),
                    cb_locals: ctx.cb_locals.clone(),
                };
                if !self.receiver_is_safe_array(&recv, prisma_call_span, depth) {
                    return PayloadKeys::Unknown;
                }
                self.analyze_expr_payload(
                    &recv,
                    None,
                    rel_names,
                    true,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                )
            }
            _ => PayloadKeys::Unknown,
        }
    }

    fn safe_array_method(&self, method: &str) -> bool {
        !self.writes.writes(method) && !self.writes.defines_method(method)
    }

    fn analyze_map_call(
        &mut self,
        ctx: &ExprCtx<'a>,
        call: &'a CallExpression<'a>,
        member: &'a MemberExpression<'a>,
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if !self.safe_array_method("map") || call.arguments.len() != 1 {
            return PayloadKeys::Unknown;
        }
        let Some(cb_expr) = call.arguments[0].as_expression() else {
            return PayloadKeys::Unknown;
        };
        let recv = ExprCtx {
            file: ctx.file,
            frame: ctx.frame,
            expr: member.object(),
            cb_locals: ctx.cb_locals.clone(),
        };
        if !self.receiver_is_safe_array(&recv, prisma_call_span, depth) {
            return PayloadKeys::Unknown;
        }
        let elem_origin = self.array_elem_origin(&recv, prisma_call_span, depth);
        let Some((returns, cb_locals)) =
            self.extract_pure_map_returns(ctx, cb_expr, elem_origin, prisma_call_span)
        else {
            return PayloadKeys::Unknown;
        };
        let mut acc: Option<PayloadKeys<'a>> = None;
        for ret_expr in returns {
            let ret_ctx = ExprCtx {
                file: ctx.file,
                frame: ctx.frame,
                expr: ret_expr,
                cb_locals: cb_locals.clone(),
            };
            let part = self.analyze_expr_payload(
                &ret_ctx,
                None,
                rel_names,
                false,
                &[],
                false,
                prisma_call_span,
                depth + 1,
            );
            acc = Some(match acc {
                Some(prev) => union_payload_keys(prev, part, rel_names),
                None => part,
            });
        }
        acc.unwrap_or(PayloadKeys::Unknown)
    }

    /// Analyzes `arr.map((i) => ({ where: ..., data: <inner> }))` for nested
    /// `update`/`upsert`/`connectOrCreate` payloads.
    #[allow(clippy::too_many_arguments)]
    fn analyze_map_wrapper_call(
        &mut self,
        ctx: &ExprCtx<'a>,
        call: &'a CallExpression<'a>,
        rel_names: &HashSet<&str>,
        wrapper_data_keys: &[String],
        wrapper_or_whole: bool,
        prisma_call_span: Span,
        depth: u32,
    ) -> PayloadKeys<'a> {
        if !self.safe_array_method("map") || call.arguments.len() != 1 {
            return PayloadKeys::Unknown;
        }
        let Some(member) = strip_parens(&call.callee).as_member_expression() else {
            return PayloadKeys::Unknown;
        };
        if prop_name(member) != Some("map") {
            return PayloadKeys::Unknown;
        }
        let Some(cb_expr) = call.arguments[0].as_expression() else {
            return PayloadKeys::Unknown;
        };
        let recv = ExprCtx {
            file: ctx.file,
            frame: ctx.frame,
            expr: member.object(),
            cb_locals: ctx.cb_locals.clone(),
        };
        if !self.receiver_is_safe_array(&recv, prisma_call_span, depth) {
            return PayloadKeys::Unknown;
        }
        let elem_origin = self.array_elem_origin(&recv, prisma_call_span, depth);
        let Some((returns, cb_locals)) =
            self.extract_pure_map_returns(ctx, cb_expr, elem_origin, prisma_call_span)
        else {
            return PayloadKeys::Unknown;
        };
        let mut acc: Option<PayloadKeys<'a>> = None;
        for ret_expr in returns {
            let ret_ctx = ExprCtx {
                file: ctx.file,
                frame: ctx.frame,
                expr: ret_expr,
                cb_locals: cb_locals.clone(),
            };
            let mut matched_count = 0usize;
            for key in wrapper_data_keys {
                if let Some(inner_ctx) = self.expr_prop(&ret_ctx, key, prisma_call_span) {
                    matched_count += 1;
                    let part = self.analyze_expr_payload(
                        &inner_ctx,
                        None,
                        rel_names,
                        false,
                        &[],
                        false,
                        prisma_call_span,
                        depth + 1,
                    );
                    acc = Some(match acc {
                        Some(prev) => union_payload_keys(prev, part, rel_names),
                        None => part,
                    });
                }
            }
            let matched_all = matched_count == wrapper_data_keys.len();
            if wrapper_or_whole {
                // Also inspect the outer object (for 1:1 `update` where the
                // whole object may be treated as a direct payload).
                let outer = self.analyze_expr_payload(
                    &ret_ctx,
                    None,
                    rel_names,
                    false,
                    &[],
                    false,
                    prisma_call_span,
                    depth + 1,
                );
                let outer = match outer {
                    PayloadKeys::Bounded { mut keys, explicit } => {
                        // The extracted wrapper `data` keys were already
                        // analyzed above; drop them here only when ALL wrapper
                        // keys were explicitly extracted, keeping any other
                        // sibling keys (including relation keys!).
                        if matched_all {
                            for k in wrapper_data_keys {
                                keys.remove(k);
                            }
                        }
                        PayloadKeys::Bounded { keys, explicit }
                    }
                    PayloadKeys::Unknown => PayloadKeys::Unknown,
                };
                acc = Some(match acc {
                    Some(prev) => union_payload_keys(prev, outer, rel_names),
                    None => outer,
                });
            } else if !matched_all {
                return PayloadKeys::Unknown;
            }
        }
        acc.unwrap_or(PayloadKeys::Unknown)
    }

    /// Whether `recv` is provably a real JavaScript `Array` (or a JSON-parsed
    /// HTTP `@Body()` value, which cannot contain functions and thus can only
    /// resolve `.map`/`.filter`/`.slice` through `Array.prototype`).
    fn receiver_is_safe_array(
        &mut self,
        recv: &ExprCtx<'a>,
        prisma_call_span: Span,
        depth: u32,
    ) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        if let Some(DtoOrigin::Array(_)) =
            self.resolve_dto_origin_expr(recv, prisma_call_span, depth)
        {
            return true;
        }
        match strip_parens(recv.expr) {
            Expression::ArrayExpression(_) => true,
            Expression::Identifier(id) => {
                let Some(sym) = self.symbol_of(recv.file, id) else {
                    return false;
                };
                if let Some(v) = self.lookup_frame_local(recv.frame, sym) {
                    match v {
                        Value::Array(_) | Value::Rows { .. } | Value::Filtered { .. } => {
                            let allowed_next =
                                self.frames.get(recv.frame + 1).and_then(|f| f.via.last());
                            let p_span =
                                (recv.frame + 1 == self.frames.len()).then_some(prisma_call_span);
                            if self.binding_is_unescaped(
                                recv.file,
                                sym,
                                allowed_next,
                                p_span,
                                false,
                            ) {
                                return true;
                            }
                        }
                        Value::Name(name)
                            if self.name_is_http_json_body(&name, prisma_call_span) =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                }
                if let Some(next) = self.follow_ident_expr_checked(recv, id, prisma_call_span) {
                    return self.receiver_is_safe_array(&next, prisma_call_span, depth + 1);
                }
                false
            }
            Expression::StaticMemberExpression(m) => {
                if let Some(name) = self.expr_to_name(recv)
                    && self.name_is_http_json_body(&name, prisma_call_span)
                {
                    return true;
                }
                let obj = ExprCtx {
                    file: recv.file,
                    frame: recv.frame,
                    expr: &m.object,
                    cb_locals: recv.cb_locals.clone(),
                };
                self.expr_prop(&obj, m.property.name.as_str(), prisma_call_span)
                    .is_some_and(|p| self.receiver_is_safe_array(&p, prisma_call_span, depth + 1))
            }
            Expression::CallExpression(c) => {
                let Some(m) = strip_parens(&c.callee).as_member_expression() else {
                    return false;
                };
                let Some(name) = prop_name(m) else {
                    return false;
                };
                if matches!(name, "map" | "filter" | "slice")
                    && self.safe_array_method(name)
                    && self.array_filter_or_slice_args_safe(
                        recv.file,
                        name,
                        c,
                        Some(prisma_call_span),
                    )
                {
                    let inner = ExprCtx {
                        file: recv.file,
                        frame: recv.frame,
                        expr: m.object(),
                        cb_locals: recv.cb_locals.clone(),
                    };
                    return self.receiver_is_safe_array(&inner, prisma_call_span, depth + 1);
                }
                false
            }
            _ => false,
        }
    }

    /// Checks arguments of `.map`, `.filter`, or `.slice` on an array receiver.
    fn array_filter_or_slice_args_safe(
        &self,
        file: FileId,
        method: &str,
        call: &'a CallExpression<'a>,
        prisma_call_span: Option<Span>,
    ) -> bool {
        match method {
            "map" | "filter" => {
                call.arguments.len() == 1
                    && call.arguments[0]
                        .as_expression()
                        .is_some_and(|cb| self.is_non_mutating_callback(file, cb, prisma_call_span))
            }
            "slice" => call.arguments.iter().all(|a| {
                a.as_expression()
                    .is_some_and(|e| !expr_may_mutate_or_call(e))
            }),
            _ => false,
        }
    }

    /// Whether `name` is rooted at an unescaped NestJS HTTP `@Body()` parameter
    /// of `frames[0]` with no custom/unverified pipe that could attach a custom
    /// `.map` method (JSON request body: contains no JS functions).
    fn name_is_http_json_body(&self, name: &Name, prisma_call_span: Span) -> bool {
        let Root::Param(param_name) = &name.root else {
            return false;
        };
        let Some(frame0) = self.frames.first() else {
            return false;
        };
        let Some(ctrl) = frame0.home else {
            return false;
        };
        let Some(method) = find_method_by_func(ctrl.class, frame0.func) else {
            return false;
        };
        if !self.is_pure_http_route(ctrl, method) {
            return false;
        }
        let Some(param) = method.value.params.items.iter().find(|p| {
            p.pattern
                .get_binding_identifier()
                .is_some_and(|id| id.name.as_str() == param_name.as_str())
                && self.has_plain_body_decorator(ctrl.file, p)
        }) else {
            return false;
        };
        if param.initializer.is_some() {
            return false;
        }
        let Some(param_sym) = param
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        if !self.dto_chain_unescaped(ctrl.file, param_sym, name, prisma_call_span) {
            return false;
        }
        // Fail closed if any custom/unverified pipe could transform the JSON
        // body into an object carrying a custom `.map` method.
        self.param_has_no_unverified_pipes(ctrl, method, param)
    }

    /// Whether no unverified pipe (global, controller, method, or param) can
    /// run on `param` (every active pipe is absent or a verified
    /// `ValidationPipe({ whitelist: true })`).
    fn param_has_no_unverified_pipes(
        &self,
        ctrl: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        param: &'a FormalParameter<'a>,
    ) -> bool {
        let Some(param_pipes) = self.body_pipe_args(ctrl.file, param) else {
            return false;
        };
        if !param_pipes
            .iter()
            .all(|e| self.is_verified_validation_pipe(ctrl.file, e, 0))
        {
            return false;
        }
        let Some(method_pipes) = self.use_pipes_args(ctrl.file, &method.decorators) else {
            return false;
        };
        if !method_pipes
            .iter()
            .all(|e| self.is_verified_validation_pipe(ctrl.file, e, 0))
        {
            return false;
        }
        let Some(ctrl_pipes) = self.use_pipes_args(ctrl.file, &ctrl.class.decorators) else {
            return false;
        };
        if !ctrl_pipes
            .iter()
            .all(|e| self.is_verified_validation_pipe(ctrl.file, e, 0))
        {
            return false;
        }
        self.project_has_no_unverified_global_pipes()
    }

    /// Whether every global pipe (`useGlobalPipes` / `APP_PIPE`) in the project
    /// is either absent or a verified `ValidationPipe({ whitelist: true })`.
    fn project_has_no_unverified_global_pipes(&self) -> bool {
        let mut verified_modules = HashSet::new();
        for (file, source) in self.p.files.iter().enumerate() {
            if !self.audit_app_pipe_providers_in_file(file, &mut verified_modules) {
                return false;
            }
            if !source.text.contains("useGlobalPipes") {
                continue;
            }
            for node in source.semantic.nodes().iter() {
                if let AstKind::CallExpression(c) = node.kind()
                    && strip_parens(&c.callee)
                        .as_member_expression()
                        .is_some_and(|m| prop_name(m) == Some("useGlobalPipes"))
                    && c.arguments.iter().any(|a| {
                        a.as_expression()
                            .is_none_or(|e| !self.is_verified_validation_pipe(file, e, 0))
                    })
                {
                    return false;
                }
            }
        }
        true
    }

    /// Computes the element origin of an array expression `recv` passed to
    /// `.map(...)`.
    fn array_elem_origin(
        &mut self,
        recv: &ExprCtx<'a>,
        prisma_call_span: Span,
        depth: u32,
    ) -> ElemOrigin<'a> {
        if depth > MAX_DEPTH {
            return ElemOrigin::Opaque;
        }
        if let Some(DtoOrigin::Array(cls)) =
            self.resolve_dto_origin_expr(recv, prisma_call_span, depth)
        {
            return ElemOrigin::ValidatedDto(cls);
        }
        match strip_parens(recv.expr) {
            Expression::ArrayExpression(arr) => {
                let mut keys = BTreeSet::new();
                let empty_rels = HashSet::new();
                for el in &arr.elements {
                    let Some(e) = el.as_expression() else {
                        return ElemOrigin::Opaque;
                    };
                    let item_ctx = ExprCtx {
                        file: recv.file,
                        frame: recv.frame,
                        expr: e,
                        cb_locals: recv.cb_locals.clone(),
                    };
                    match self.analyze_expr_payload(
                        &item_ctx,
                        None,
                        &empty_rels,
                        false,
                        &[],
                        false,
                        prisma_call_span,
                        depth + 1,
                    ) {
                        PayloadKeys::Bounded { keys: k, explicit } if explicit.is_empty() => {
                            keys.extend(k);
                        }
                        _ => return ElemOrigin::Opaque,
                    }
                }
                ElemOrigin::BoundedKeys(keys)
            }
            Expression::CallExpression(c) => {
                let Some(m) = strip_parens(&c.callee).as_member_expression() else {
                    return ElemOrigin::Opaque;
                };
                if let Some(method) = prop_name(m)
                    && matches!(method, "filter" | "slice")
                    && self.safe_array_method(method)
                    && self.array_filter_or_slice_args_safe(
                        recv.file,
                        method,
                        c,
                        Some(prisma_call_span),
                    )
                {
                    let inner = ExprCtx {
                        file: recv.file,
                        frame: recv.frame,
                        expr: m.object(),
                        cb_locals: recv.cb_locals.clone(),
                    };
                    return self.array_elem_origin(&inner, prisma_call_span, depth + 1);
                }
                ElemOrigin::Opaque
            }
            Expression::Identifier(id) => {
                if let Some(next) = self.follow_ident_expr_checked(recv, id, prisma_call_span) {
                    return self.array_elem_origin(&next, prisma_call_span, depth + 1);
                }
                ElemOrigin::Opaque
            }
            _ => ElemOrigin::Opaque,
        }
    }

    /// Extracts all return expressions from a pure `.map(...)` callback and
    /// extends `cb_locals` with its first parameter binding.
    fn extract_pure_map_returns(
        &self,
        ctx: &ExprCtx<'a>,
        cb_expr: &'a Expression<'a>,
        elem_origin: ElemOrigin<'a>,
        prisma_call_span: Span,
    ) -> Option<(Vec<&'a Expression<'a>>, CbLocals<'a>)> {
        let mut locals = ctx.cb_locals.clone();
        match strip_parens(cb_expr) {
            Expression::ArrowFunctionExpression(arrow) => {
                if arrow.r#async || arrow.params.rest.is_some() {
                    return None;
                }
                for (pi, p) in arrow.params.items.iter().enumerate() {
                    if p.initializer.is_some() || pattern_has_default(&p.pattern) {
                        return None;
                    }
                    if matches!(p.pattern, BindingPattern::ObjectPattern(ref op) if op.rest.is_some())
                    {
                        return None;
                    }
                    for id in p.pattern.get_binding_identifiers() {
                        let sym = id.symbol_id.get()?;
                        if !self.binding_is_unescaped(
                            ctx.file,
                            sym,
                            None,
                            Some(prisma_call_span),
                            true,
                        ) {
                            return None;
                        }
                    }
                    if pi == 0
                        && let Some(id) = p.pattern.get_binding_identifier()
                        && let Some(sym) = id.symbol_id.get()
                    {
                        locals.push((ctx.file, sym, elem_origin.clone()));
                    }
                }
                match &arrow.body {
                    ArrowFunctionBody::FunctionBody(body) => {
                        let mut rets = Vec::new();
                        if collect_pure_returns(&body.statements, &mut rets) != Some(true)
                            || rets.is_empty()
                        {
                            return None;
                        }
                        Some((rets, locals))
                    }
                    other => Some((vec![other.as_expression()?], locals)),
                }
            }
            Expression::FunctionExpression(f) => {
                if f.r#async || f.generator || f.params.rest.is_some() {
                    return None;
                }
                for (pi, p) in f.params.items.iter().enumerate() {
                    if p.initializer.is_some() || pattern_has_default(&p.pattern) {
                        return None;
                    }
                    if matches!(p.pattern, BindingPattern::ObjectPattern(ref op) if op.rest.is_some())
                    {
                        return None;
                    }
                    for id in p.pattern.get_binding_identifiers() {
                        let sym = id.symbol_id.get()?;
                        if !self.binding_is_unescaped(
                            ctx.file,
                            sym,
                            None,
                            Some(prisma_call_span),
                            true,
                        ) {
                            return None;
                        }
                    }
                    if pi == 0
                        && let Some(id) = p.pattern.get_binding_identifier()
                        && let Some(sym) = id.symbol_id.get()
                    {
                        locals.push((ctx.file, sym, elem_origin.clone()));
                    }
                }
                let body = f.body.as_ref()?;
                let mut rets = Vec::new();
                if collect_pure_returns(&body.statements, &mut rets) != Some(true)
                    || rets.is_empty()
                {
                    return None;
                }
                Some((rets, locals))
            }
            _ => None,
        }
    }

    // -------------------------------------------------------------------------
    // Validated DTO resolution & NestJS ValidationPipe audit
    // -------------------------------------------------------------------------

    fn dto_to_bounded(&mut self, cls: ClassRef<'a>, rel_names: &HashSet<&str>) -> PayloadKeys<'a> {
        let Some(audit) = self.audit_dto_class(cls, 0, &mut HashSet::new()) else {
            return PayloadKeys::Unknown;
        };
        if audit.keys.iter().any(|k| rel_names.contains(k.as_str())) {
            return PayloadKeys::Unknown;
        }
        PayloadKeys::Bounded {
            keys: audit.keys,
            explicit: Vec::new(),
        }
    }

    /// Resolves the validated DTO origin of an expression (a `@Body()` DTO
    /// parameter, a nested `@ValidateNested` + `@Type` property path on it, or
    /// a `.map` callback local bound to a validated DTO).
    fn resolve_dto_origin_expr(
        &mut self,
        ctx: &ExprCtx<'a>,
        prisma_call_span: Span,
        depth: u32,
    ) -> Option<DtoOrigin<'a>> {
        if depth > MAX_DEPTH {
            return None;
        }
        match strip_parens(ctx.expr) {
            Expression::Identifier(id) => {
                let sym = self.symbol_of(ctx.file, id)?;
                if let Some((_, _, origin)) = ctx
                    .cb_locals
                    .iter()
                    .rev()
                    .find(|(f, s, _)| *f == ctx.file && *s == sym)
                {
                    return match origin {
                        ElemOrigin::ValidatedDto(cls) => Some(DtoOrigin::Single(*cls)),
                        ElemOrigin::BoundedKeys(_) | ElemOrigin::Opaque => None,
                    };
                }
                if let Some(Value::Name(name)) = self.lookup_frame_local(ctx.frame, sym) {
                    return self.validated_dto_for_name(&name, prisma_call_span);
                }
                if let Some(next) = self.follow_ident_expr_checked(ctx, id, prisma_call_span) {
                    return self.resolve_dto_origin_expr(&next, prisma_call_span, depth + 1);
                }
                None
            }
            Expression::StaticMemberExpression(m) => {
                let obj_ctx = ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: &m.object,
                    cb_locals: ctx.cb_locals.clone(),
                };
                let parent = self.resolve_dto_origin_expr(&obj_ctx, prisma_call_span, depth + 1)?;
                let DtoOrigin::Single(parent_cls) = parent else {
                    return None;
                };
                let audit = self.audit_dto_class(parent_cls, 0, &mut HashSet::new())?;
                let (nested_cls, is_each) = audit.nested.get(m.property.name.as_str())?;
                Some(if *is_each {
                    DtoOrigin::Array(*nested_cls)
                } else {
                    DtoOrigin::Single(*nested_cls)
                })
            }
            Expression::CallExpression(c) => {
                let m = strip_parens(&c.callee).as_member_expression()?;
                let method = prop_name(m)?;
                if matches!(method, "filter" | "slice")
                    && self.safe_array_method(method)
                    && self.array_filter_or_slice_args_safe(
                        ctx.file,
                        method,
                        c,
                        Some(prisma_call_span),
                    )
                {
                    let obj_ctx = ExprCtx {
                        file: ctx.file,
                        frame: ctx.frame,
                        expr: m.object(),
                        cb_locals: ctx.cb_locals.clone(),
                    };
                    let origin =
                        self.resolve_dto_origin_expr(&obj_ctx, prisma_call_span, depth + 1)?;
                    if matches!(origin, DtoOrigin::Array(_)) {
                        return Some(origin);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Resolves a symbolic `Name` (`Param("dto").child("items")`) to its
    /// validated NestJS DTO origin when:
    /// 1. `frames[0]` is a NestJS HTTP controller route with `@Body() dto: DtoClass`,
    /// 2. `ValidationPipe({ whitelist: true })` is unconditionally active for
    ///    that parameter with no unverified pipe after it,
    /// 3. `dto` (and every intermediate binding along `self.frames`) is never
    ///    mutated or passed to an unknown function, and
    /// 4. every step in `name.path` traverses a property with BOTH
    ///    `@ValidateNested` and `@Type(() => NestedClass)`.
    fn validated_dto_for_name(
        &mut self,
        name: &Name,
        prisma_call_span: Span,
    ) -> Option<DtoOrigin<'a>> {
        let Root::Param(param_name) = &name.root else {
            return None;
        };
        let (root_cls, ctrl_file, param_sym) = self.entry_param_dto_class(param_name)?;
        // Audit escape/mutation of the DTO parameter and every binding carrying
        // `name` (or any prefix of `name`) across the active call stack!
        if !self.dto_chain_unescaped(ctrl_file, param_sym, name, prisma_call_span) {
            return None;
        }
        let mut cur = DtoOrigin::Single(root_cls);
        for seg in &name.path {
            let DtoOrigin::Single(cls) = cur else {
                return None;
            };
            let audit = self.audit_dto_class(cls, 0, &mut HashSet::new())?;
            let (nested_cls, is_each) = audit.nested.get(seg.as_str())?;
            cur = if *is_each {
                DtoOrigin::Array(*nested_cls)
            } else {
                DtoOrigin::Single(*nested_cls)
            };
        }
        Some(cur)
    }

    /// Verifies that the `@Body()` parameter `param_sym` in `frames[0]` and
    /// every frame local holding a prefix of `target_name` along `self.frames`
    /// never escapes to an unknown function or gets mutated.
    fn dto_chain_unescaped(
        &self,
        ctrl_file: FileId,
        param_sym: SymbolId,
        target_name: &Name,
        prisma_call_span: Span,
    ) -> bool {
        let next_call = self.frames.get(1).and_then(|f| f.via.last());
        let prisma_span = (self.frames.len() == 1).then_some(prisma_call_span);
        if !self.binding_is_unescaped(ctrl_file, param_sym, next_call, prisma_span, false) {
            return false;
        }
        for (fi, frame) in self.frames.iter().enumerate() {
            let allowed_next = self.frames.get(fi + 1).and_then(|f| f.via.last());
            let p_span = (fi + 1 == self.frames.len()).then_some(prisma_call_span);
            for (&sym, val) in &frame.locals {
                if fi == 0 && sym == param_sym {
                    continue;
                }
                if let Value::Name(n) = val
                    && n.root == target_name.root
                    && !self.binding_is_unescaped(frame.file, sym, allowed_next, p_span, false)
                {
                    return false;
                }
            }
        }
        true
    }

    /// Checks whether `param_name` in `frames[0]` is a NestJS HTTP `@Body()`
    /// parameter typed by a concrete DTO class AND protected by an active
    /// `ValidationPipe({ whitelist: true })`.
    fn entry_param_dto_class(&self, param_name: &str) -> Option<(ClassRef<'a>, FileId, SymbolId)> {
        if !tsconfig_enables_decorator_metadata(&self.p.root) {
            return None;
        }
        let frame0 = self.frames.first()?;
        let ctrl = frame0.home?;
        let method = find_method_by_func(ctrl.class, frame0.func)?;
        if !self.is_pure_http_route(ctrl, method) {
            return None;
        }
        let param = method.value.params.items.iter().find(|p| {
            p.pattern
                .get_binding_identifier()
                .is_some_and(|id| id.name.as_str() == param_name)
        })?;
        if param.initializer.is_some() {
            return None;
        }
        let id = param.pattern.get_binding_identifier()?;
        let sym = id.symbol_id.get()?;
        if self.p.files[ctrl.file]
            .semantic
            .scoping()
            .symbol_is_mutated(sym)
        {
            return None;
        }
        if !self.has_plain_body_decorator(ctrl.file, param) {
            return None;
        }
        let ty = param.type_annotation.as_deref()?;
        let dto_cls = self.resolve_concrete_value_class_type(ctrl.file, &ty.type_annotation)?;
        if !self.validation_pipe_protects_param(ctrl, method, param) {
            return None;
        }
        Some((dto_cls, ctrl.file, sym))
    }

    /// Whether `ctrl` + `method` is a pure NestJS HTTP controller route:
    /// no controller inheritance (avoids inherited `@UsePipes`), and every
    /// decorator on the controller and method is on a strict allowlist of
    /// NestJS HTTP / Swagger metadata decorators (rejecting `@UseInterceptors`,
    /// custom/composite `applyDecorators(...)`, and non-HTTP triggers).
    fn is_pure_http_route(&self, ctrl: ClassRef<'a>, method: &'a MethodDefinition<'a>) -> bool {
        if method.r#static
            || method.kind != MethodDefinitionKind::Method
            || ctrl.class.heritage.is_some()
        {
            return false;
        }
        let mut is_controller = false;
        for dec in &ctrl.class.decorators {
            let Some((pkg, name, _)) = self.dto_decorator_parts(ctrl.file, dec) else {
                return false;
            };
            match (pkg.as_str(), name.as_str()) {
                ("@nestjs/common", "Controller") => is_controller = true,
                (
                    "@nestjs/common",
                    "UsePipes" | "UseGuards" | "UseFilters" | "SetMetadata" | "SerializeOptions"
                    | "Version",
                ) => {}
                (
                    "@nestjs/swagger",
                    "ApiTags"
                    | "ApiBearerAuth"
                    | "ApiSecurity"
                    | "ApiHeader"
                    | "ApiHeaders"
                    | "ApiResponse"
                    | "ApiBadRequestResponse"
                    | "ApiUnauthorizedResponse"
                    | "ApiForbiddenResponse"
                    | "ApiNotFoundResponse"
                    | "ApiExtraModels"
                    | "ApiExcludeController",
                ) => {}
                _ => return false,
            }
        }
        if !is_controller {
            return false;
        }

        let mut has_http = false;
        for dec in &method.decorators {
            let Some((pkg, name, _)) = self.dto_decorator_parts(ctrl.file, dec) else {
                return false;
            };
            match (pkg.as_str(), name.as_str()) {
                (
                    "@nestjs/common",
                    "Get" | "Post" | "Put" | "Patch" | "Delete" | "Options" | "Head" | "All",
                ) => has_http = true,
                (
                    "@nestjs/common",
                    "UsePipes" | "UseGuards" | "UseFilters" | "HttpCode" | "Header" | "Redirect"
                    | "Render" | "Version" | "SetMetadata" | "SerializeOptions",
                ) => {}
                (
                    "@nestjs/swagger",
                    "ApiOperation"
                    | "ApiResponse"
                    | "ApiOkResponse"
                    | "ApiCreatedResponse"
                    | "ApiNoContentResponse"
                    | "ApiBadRequestResponse"
                    | "ApiUnauthorizedResponse"
                    | "ApiForbiddenResponse"
                    | "ApiNotFoundResponse"
                    | "ApiConflictResponse"
                    | "ApiBearerAuth"
                    | "ApiSecurity"
                    | "ApiParam"
                    | "ApiQuery"
                    | "ApiBody"
                    | "ApiHeader"
                    | "ApiHeaders"
                    | "ApiConsumes"
                    | "ApiProduces"
                    | "ApiExtraModels"
                    | "ApiExcludeEndpoint",
                ) => {}
                _ => return false,
            }
        }
        has_http
    }

    /// Whether `param` has `@Body(...)` from `@nestjs/common` and no other
    /// parameter decorator (such as custom decorators).
    fn has_plain_body_decorator(&self, file: FileId, param: &'a FormalParameter<'a>) -> bool {
        if param.decorators.len() != 1 {
            return false;
        }
        let decs = self.decorators(file, &param.decorators);
        decs.len() == 1 && decs[0].package == "@nestjs/common" && decs[0].name == "Body"
    }

    /// Verifies that a valid `ValidationPipe({ whitelist: true })` runs on
    /// `param` with NO unverified pipe running after it.
    fn validation_pipe_protects_param(
        &self,
        ctrl: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        param: &'a FormalParameter<'a>,
    ) -> bool {
        // Level 4: parameter-level pipes inside `@Body(...)`.
        let param_pipes = self.body_pipe_args(ctrl.file, param);
        if let Some(pipes) = param_pipes {
            if !pipes.is_empty() {
                return pipes
                    .last()
                    .is_some_and(|e| self.is_verified_validation_pipe(ctrl.file, e, 0));
            }
        } else {
            return false;
        }

        // Level 3: method-level `@UsePipes(...)`.
        let method_pipes = self.use_pipes_args(ctrl.file, &method.decorators);
        if let Some(pipes) = method_pipes {
            if !pipes.is_empty() {
                return pipes
                    .last()
                    .is_some_and(|e| self.is_verified_validation_pipe(ctrl.file, e, 0));
            }
        } else {
            return false;
        }

        // Level 2: controller-level `@UsePipes(...)`.
        let ctrl_pipes = self.use_pipes_args(ctrl.file, &ctrl.class.decorators);
        if let Some(pipes) = ctrl_pipes {
            if !pipes.is_empty() {
                return pipes
                    .last()
                    .is_some_and(|e| self.is_verified_validation_pipe(ctrl.file, e, 0));
            }
        } else {
            return false;
        }

        // Level 1: global `ValidationPipe({ whitelist: true })`.
        self.project_has_unconditional_global_validation_pipe()
    }

    /// Pipe arguments passed inside `@Body(...)` (after an optional string key).
    /// Returns `None` if an argument is a spread or non-string/non-pipe shape.
    fn body_pipe_args(
        &self,
        file: FileId,
        param: &'a FormalParameter<'a>,
    ) -> Option<Vec<&'a Expression<'a>>> {
        let dec = param.decorators.first()?;
        let Expression::CallExpression(call) = &dec.expression else {
            return Some(Vec::new());
        };
        let mut pipes = Vec::new();
        for (i, arg) in call.arguments.iter().enumerate() {
            let expr = arg.as_expression()?;
            if i == 0 && matches!(strip_parens(expr), Expression::StringLiteral(_)) {
                continue;
            }
            pipes.push(expr);
        }
        let _ = file;
        Some(pipes)
    }

    /// Pipe arguments collected from all `@UsePipes(...)` decorators on a class
    /// or method in runtime execution order (TypeScript applies decorators
    /// bottom-to-top and NestJS appends via `extendArrayMetadata`, so the
    /// bottom decorator executes first and the top decorator executes last).
    /// Returns `None` if any `@UsePipes` has spread arguments or cannot be read.
    fn use_pipes_args(
        &self,
        file: FileId,
        decorators: &'a [Decorator<'a>],
    ) -> Option<Vec<&'a Expression<'a>>> {
        let mut pipes = Vec::new();
        for dec in decorators.iter().rev() {
            let Expression::CallExpression(call) = &dec.expression else {
                continue;
            };
            let Expression::Identifier(id) = strip_parens(&call.callee) else {
                continue;
            };
            let Some(sym) = self.symbol_of(file, id) else {
                continue;
            };
            let Some(imp) = self.p.files[file].imports.get(&sym) else {
                continue;
            };
            if imp.specifier == "@nestjs/common"
                && matches!(&imp.name, ImportName::Named(n) if n == "UsePipes")
            {
                for arg in &call.arguments {
                    pipes.push(arg.as_expression()?);
                }
            }
        }
        Some(pipes)
    }

    /// Verifies that every `NestFactory.create(...)` bootstrap in the project
    /// unconditionally registers a verified `ValidationPipe({ whitelist: true })`
    /// as its final global pipe (via `app.useGlobalPipes(...)` or `APP_PIPE`),
    /// with no unverified `APP_PIPE` provider anywhere in the project.
    fn project_has_unconditional_global_validation_pipe(&self) -> bool {
        // First audit every `APP_PIPE` reference across the entire project:
        // any unverified `APP_PIPE` (ident, member, or string literal) could
        // register a pipe that runs after `ValidationPipe`, so fail closed.
        let mut verified_app_pipe_modules: HashSet<usize> = HashSet::new();
        for (file, source) in self.p.files.iter().enumerate() {
            if !source.text.contains("APP_PIPE") {
                continue;
            }
            if !self.audit_app_pipe_providers_in_file(file, &mut verified_app_pipe_modules) {
                return false;
            }
        }

        // Find every `NestFactory.create(...)` call in the project (including
        // namespace imports like `core.NestFactory.create(...)`).
        let mut factory_calls: Vec<(FileId, &'a CallExpression<'a>, NodeId)> = Vec::new();
        for (file, source) in self.p.files.iter().enumerate() {
            if !source.text.contains("NestFactory") {
                continue;
            }
            for node in source.semantic.nodes().iter() {
                if let AstKind::CallExpression(call) = node.kind()
                    && self.is_nest_factory_create(file, call)
                {
                    factory_calls.push((file, call, node.id()));
                }
            }
        }
        if factory_calls.is_empty() {
            return false;
        }
        factory_calls.iter().all(|&(file, call, call_node)| {
            self.bootstrap_registers_validation_pipe(
                file,
                call,
                call_node,
                &verified_app_pipe_modules,
            )
        })
    }

    fn is_nest_factory_create(&self, file: FileId, call: &'a CallExpression<'a>) -> bool {
        let Some(member) = strip_parens(&call.callee).as_member_expression() else {
            return false;
        };
        if prop_name(member) != Some("create") {
            return false;
        }
        match strip_parens(member.object()) {
            Expression::Identifier(id) => {
                let Some(sym) = self.symbol_of(file, id) else {
                    return false;
                };
                let Some(imp) = self.p.files[file].imports.get(&sym) else {
                    return false;
                };
                imp.specifier == "@nestjs/core"
                    && matches!(&imp.name, ImportName::Named(n) if n == "NestFactory")
            }
            // Namespace import: `import * as core from '@nestjs/core'; core.NestFactory.create(...)`
            Expression::StaticMemberExpression(outer) if outer.property.name == "NestFactory" => {
                let Expression::Identifier(ns) = strip_parens(&outer.object) else {
                    return false;
                };
                let Some(sym) = self.symbol_of(file, ns) else {
                    return false;
                };
                let Some(imp) = self.p.files[file].imports.get(&sym) else {
                    return false;
                };
                imp.specifier == "@nestjs/core" && matches!(&imp.name, ImportName::Namespace)
            }
            _ => false,
        }
    }

    fn bootstrap_registers_validation_pipe(
        &self,
        file: FileId,
        call: &'a CallExpression<'a>,
        call_node: NodeId,
        verified_app_pipe_modules: &HashSet<usize>,
    ) -> bool {
        // Check if `NestFactory.create(AppModule)` passes a root module that
        // unconditionally registers a verified `APP_PIPE`.
        let root_has_app_pipe = call
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .and_then(|e| match strip_parens(e) {
                Expression::Identifier(id) => self.resolve_class_ident(file, id),
                _ => None,
            })
            .is_some_and(|root_mod| verified_app_pipe_modules.contains(&root_mod.key()));

        // Locate `const app = await NestFactory.create(...)` in its enclosing
        // statement list.
        let sem = &self.p.files[file].semantic;
        let nodes = sem.nodes();
        let mut cur = call_node;
        let mut decl_sym: Option<SymbolId> = None;
        let mut var_stmt_span: Option<Span> = None;
        let mut stmts: Option<&'a [Statement<'a>]> = None;

        for _ in 0..8 {
            let parent = nodes.parent_id(cur);
            if parent == cur {
                break;
            }
            match nodes.kind(parent) {
                AstKind::AwaitExpression(_) | AstKind::ParenthesizedExpression(_) => {}
                AstKind::VariableDeclarator(d) => {
                    if let Some(id) = d.id.get_binding_identifier() {
                        decl_sym = id.symbol_id.get();
                    }
                }
                AstKind::VariableDeclaration(d) => {
                    var_stmt_span = Some(d.span);
                }
                AstKind::FunctionBody(body) => {
                    stmts = Some(&body.statements);
                    break;
                }
                AstKind::BlockStatement(block) => {
                    // Only accept top-level block of a function body; reject
                    // `NestFactory.create` inside conditional/loop blocks
                    // unless checked in its own straight-line block.
                    stmts = Some(&block.body);
                    break;
                }
                AstKind::Program(prog) => {
                    stmts = Some(&prog.body);
                    break;
                }
                _ => return false,
            }
            cur = parent;
        }

        let Some(app_sym) = decl_sym else {
            return root_has_app_pipe;
        };
        if sem.scoping().symbol_is_mutated(app_sym) {
            return false;
        }
        let (Some(stmts), Some(var_span)) = (stmts, var_stmt_span) else {
            return false;
        };

        // Walk straight-line statements after `const app = await NestFactory.create(...)`.
        // Reject any `useGlobalPipes` registered after `app.listen(...)`,
        // `app.init(...)`, `app.startAllMicroservices(...)`, early `return`/
        // `throw`, control-flow branches that may exit or initialize `app`, or
        // passing `app` into a helper call before `useGlobalPipes`.
        let mut top_level_pipe_calls: Vec<(Span, &'a CallExpression<'a>)> = Vec::new();
        let mut saw_boundary = false;
        let mut after_decl = false;
        for stmt in stmts {
            if stmt.span() == var_span {
                after_decl = true;
                continue;
            }
            if !after_decl {
                continue;
            }
            if let Some(pipe_call) = unconditional_use_global_pipes(sem, stmt, app_sym) {
                if saw_boundary {
                    return false;
                }
                top_level_pipe_calls.push((pipe_call.span, pipe_call));
                continue;
            }
            if stmt_is_bootstrap_boundary(sem, stmt, app_sym) {
                saw_boundary = true;
            }
        }

        // Verify no unverified `useGlobalPipes` call exists anywhere in the
        // project (including inside conditionals, loops, closures, or helper
        // files) that could append a custom pipe after `ValidationPipe`.
        let top_spans: HashSet<(FileId, Span)> = top_level_pipe_calls
            .iter()
            .map(|(s, _)| (file, *s))
            .collect();
        for (f_idx, src) in self.p.files.iter().enumerate() {
            if !src.text.contains("useGlobalPipes") {
                continue;
            }
            for node in src.semantic.nodes().iter() {
                if let AstKind::CallExpression(c) = node.kind()
                    && !top_spans.contains(&(f_idx, c.span))
                    && strip_parens(&c.callee)
                        .as_member_expression()
                        .is_some_and(|m| prop_name(m) == Some("useGlobalPipes"))
                {
                    return false;
                }
            }
        }

        if let Some((_, last_call)) = top_level_pipe_calls.last() {
            if last_call.arguments.is_empty()
                || last_call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return false;
            }
            return last_call
                .arguments
                .last()
                .and_then(Argument::as_expression)
                .is_some_and(|e| self.is_verified_validation_pipe(file, e, 0));
        }

        root_has_app_pipe
    }

    /// Audits every `APP_PIPE` reference in `file`.
    /// Returns `false` if ANY occurrence of `APP_PIPE` (identifier — including
    /// aliased imports `import { APP_PIPE as X } from '@nestjs/core'`, member
    /// access, string literal, or template literal) appears outside a verified
    /// `{ provide: APP_PIPE, useValue: <verified> }` entry inside `@Module({ providers })`.
    fn audit_app_pipe_providers_in_file(
        &self,
        file: FileId,
        verified_modules: &mut HashSet<usize>,
    ) -> bool {
        let source = &self.p.files[file];
        if !source.text.contains("APP_PIPE") {
            return true;
        }
        let sem = &source.semantic;
        let mut ok = true;
        let mut allowed_provide_val_spans: HashSet<Span> = HashSet::new();

        // Collect every SymbolId imported from `@nestjs/core` as `APP_PIPE`
        // (regardless of local alias, e.g. `import { APP_PIPE as GLOBAL_PIPE }`).
        let app_pipe_syms: HashSet<SymbolId> = source
            .imports
            .iter()
            .filter_map(|(&sym, imp)| {
                (imp.specifier == "@nestjs/core"
                    && matches!(&imp.name, ImportName::Named(n) if n == "APP_PIPE"))
                .then_some(sym)
            })
            .collect();

        for class in &self.classes.by_file[file] {
            for dec in &class.class.decorators {
                let Expression::CallExpression(call) = &dec.expression else {
                    continue;
                };
                let Expression::Identifier(id) = strip_parens(&call.callee) else {
                    continue;
                };
                let Some(sym) = self.symbol_of(file, id) else {
                    continue;
                };
                let Some(imp) = self.p.files[file].imports.get(&sym) else {
                    continue;
                };
                if imp.specifier != "@nestjs/common"
                    || !matches!(&imp.name, ImportName::Named(n) if n == "Module")
                {
                    continue;
                }
                let Some(Expression::ObjectExpression(meta)) = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(strip_parens)
                else {
                    continue;
                };
                let mut saw_providers = false;
                for prop in &meta.properties {
                    let ObjectPropertyKind::ObjectProperty(p) = prop else {
                        continue;
                    };
                    if key_name(&p.key).as_deref() != Some("providers") {
                        continue;
                    }
                    if saw_providers {
                        return false;
                    }
                    saw_providers = true;
                    let Expression::ArrayExpression(providers) = strip_parens(&p.value) else {
                        continue;
                    };
                    for el in &providers.elements {
                        let Some(Expression::ObjectExpression(prov)) =
                            el.as_expression().map(strip_parens)
                        else {
                            continue;
                        };
                        let Some(provide_val_span) = self.app_pipe_provider_val_span(file, prov)
                        else {
                            continue;
                        };
                        if self.is_verified_app_pipe_provider(file, prov) {
                            allowed_provide_val_spans.insert(provide_val_span);
                            verified_modules.insert(class.key());
                        } else {
                            ok = false;
                        }
                    }
                }
            }
        }

        // Fail closed on ANY `APP_PIPE` token reference (direct or aliased
        // identifier, member access, string literal, or template literal) not
        // strictly accounted for by a verified `@Module({ providers })` entry.
        for node in sem.nodes().iter() {
            match node.kind() {
                AstKind::IdentifierReference(id)
                    if (id.name == "APP_PIPE"
                        || self
                            .symbol_of(file, id)
                            .is_some_and(|s| app_pipe_syms.contains(&s)))
                        && !allowed_provide_val_spans.contains(&id.span) =>
                {
                    return false;
                }
                AstKind::StaticMemberExpression(m)
                    if m.property.name == "APP_PIPE"
                        && !allowed_provide_val_spans.contains(&m.span) =>
                {
                    return false;
                }
                AstKind::StringLiteral(s)
                    if s.value == "APP_PIPE" && !allowed_provide_val_spans.contains(&s.span) =>
                {
                    return false;
                }
                AstKind::TemplateLiteral(t)
                    if t.quasis.iter().any(|q| q.value.raw.contains("APP_PIPE")) =>
                {
                    return false;
                }
                _ => {}
            }
        }

        ok
    }

    fn app_pipe_provider_val_span(
        &self,
        file: FileId,
        obj: &'a ObjectExpression<'a>,
    ) -> Option<Span> {
        for p in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = p else {
                continue;
            };
            if key_name(&p.key).as_deref() != Some("provide") {
                continue;
            }
            let Expression::Identifier(id) = strip_parens(&p.value) else {
                continue;
            };
            let sym = self.symbol_of(file, id)?;
            let is_app_pipe = self.p.files[file].imports.get(&sym).is_some_and(|imp| {
                imp.specifier == "@nestjs/core"
                    && matches!(&imp.name, ImportName::Named(n) if n == "APP_PIPE")
            });
            if is_app_pipe {
                return Some(id.span);
            }
        }
        None
    }

    fn is_verified_app_pipe_provider(&self, file: FileId, obj: &'a ObjectExpression<'a>) -> bool {
        let mut saw_provide = false;
        let mut use_value: Option<&'a Expression<'a>> = None;
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return false;
            };
            let Some(k) = key_name(&p.key) else {
                return false;
            };
            match k.as_str() {
                "provide" => {
                    if saw_provide {
                        return false;
                    }
                    saw_provide = true;
                }
                "useValue" => {
                    if use_value.is_some() {
                        return false;
                    }
                    use_value = Some(&p.value);
                }
                _ => return false,
            }
        }
        saw_provide && use_value.is_some_and(|e| self.is_verified_validation_pipe(file, e, 0))
    }

    /// Checks whether `expr` in `file` is an inline `new ValidationPipe({ whitelist: true, ... })`
    /// imported from `@nestjs/common` with only safe literal options.
    /// Non-inline pipe/options variable indirection collapses conservatively to havoc.
    fn is_verified_validation_pipe(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        depth: u32,
    ) -> bool {
        if depth > 4 {
            return false;
        }
        match strip_parens(expr) {
            Expression::NewExpression(n) => {
                let Expression::Identifier(id) = strip_parens(&n.callee) else {
                    return false;
                };
                let Some(sym) = self.symbol_of(file, id) else {
                    return false;
                };
                let Some(imp) = self.p.files[file].imports.get(&sym) else {
                    return false;
                };
                if imp.specifier != "@nestjs/common"
                    || !matches!(&imp.name, ImportName::Named(name) if name == "ValidationPipe")
                {
                    return false;
                }
                if n.arguments.len() != 1 {
                    return false;
                }
                let Some(opt_expr) = n.arguments[0].as_expression() else {
                    return false;
                };
                self.is_verified_validation_pipe_options(opt_expr)
            }
            _ => false,
        }
    }

    fn is_verified_validation_pipe_options(&self, expr: &'a Expression<'a>) -> bool {
        let Expression::ObjectExpression(obj) = strip_parens(expr) else {
            return false;
        };
        let mut whitelist = false;
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return false;
            };
            let Some(key) = key_name(&p.key) else {
                return false;
            };
            let val = strip_parens(&p.value);
            match key.as_str() {
                "whitelist" => match val {
                    Expression::BooleanLiteral(b) => whitelist = b.value,
                    _ => return false,
                },
                "forbidNonWhitelisted"
                | "transform"
                | "stopAtFirstError"
                | "disableErrorMessages"
                | "dismissDefaultMessages" => {
                    if !matches!(val, Expression::BooleanLiteral(_)) {
                        return false;
                    }
                }
                "forbidUnknownValues" => {
                    if !matches!(val, Expression::BooleanLiteral(b) if b.value) {
                        return false;
                    }
                }
                "transformOptions" => {
                    let Expression::ObjectExpression(to) = val else {
                        return false;
                    };
                    for tp in &to.properties {
                        let ObjectPropertyKind::ObjectProperty(tp) = tp else {
                            return false;
                        };
                        match key_name(&tp.key).as_deref() {
                            Some("enableImplicitConversion") => {
                                if !matches!(strip_parens(&tp.value), Expression::BooleanLiteral(_))
                                {
                                    return false;
                                }
                            }
                            _ => return false,
                        }
                    }
                }
                _ => return false,
            }
        }
        whitelist
    }

    // -------------------------------------------------------------------------
    // DTO class auditor
    // -------------------------------------------------------------------------

    /// Audits a concrete DTO class (and its local `extends` chain) under
    /// `ValidationPipe({ whitelist: true })`.
    fn audit_dto_class(
        &mut self,
        class: ClassRef<'a>,
        depth: u32,
        seen: &mut HashSet<usize>,
    ) -> Option<DtoAudit<'a>> {
        if depth > 16 || !seen.insert(class.key()) {
            return None;
        }
        if class.class.declare || (depth == 0 && class.class.r#abstract) {
            return None;
        }
        // Any class decorator could wrap the constructor or inject properties.
        if !class.class.decorators.is_empty() {
            return None;
        }
        let mut keys = BTreeSet::new();
        let mut nested: HashMap<String, (ClassRef<'a>, bool)> = HashMap::new();
        let mut has_validator_dec = false;

        // Inheritance: must be absent or a clean local project class.
        if let Some(heritage) = &class.class.heritage {
            let Expression::Identifier(base_id) = strip_parens(&heritage.expression) else {
                return None;
            };
            let base = self.resolve_value_class_ident(class.file, base_id)?;
            let parent = self.audit_dto_class(base, depth + 1, seen)?;
            keys.extend(parent.keys);
            nested.extend(parent.nested);
            has_validator_dec |= parent.has_validator_dec;
        }

        for el in &class.class.body.body {
            match el {
                ClassElement::TSIndexSignature(_)
                | ClassElement::StaticBlock(_)
                | ClassElement::AccessorProperty(_) => return None,
                ClassElement::MethodDefinition(m) => {
                    if !m.decorators.is_empty() {
                        return None;
                    }
                    if m.kind == MethodDefinitionKind::Constructor {
                        if m.value.params.rest.is_some() {
                            return None;
                        }
                        if m.value
                            .body
                            .as_ref()
                            .is_some_and(|b| !b.statements.is_empty())
                        {
                            return None;
                        }
                        for param in &m.value.params.items {
                            if param.initializer.is_some()
                                || !param.decorators.is_empty()
                                || pattern_has_default(&param.pattern)
                            {
                                return None;
                            }
                            if param.accessibility.is_some() || param.readonly {
                                let id = param.pattern.get_binding_identifier()?;
                                let name = id.name.as_str();
                                if matches!(name, "__proto__" | "prototype" | "constructor") {
                                    return None;
                                }
                                keys.insert(name.to_owned());
                            }
                        }
                        continue;
                    }
                    if matches!(
                        m.kind,
                        MethodDefinitionKind::Get | MethodDefinitionKind::Set
                    ) {
                        return None;
                    }
                    if m.r#static {
                        continue;
                    }
                    let name = key_name(&m.key)?;
                    if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
                        return None;
                    }
                    keys.insert(name);
                }
                ClassElement::PropertyDefinition(p) => {
                    if p.r#static {
                        if !p.decorators.is_empty()
                            || p.value.as_ref().is_some_and(|v| expr_may_mutate_or_call(v))
                        {
                            return None;
                        }
                        continue;
                    }
                    let name = key_name(&p.key)?;
                    if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
                        return None;
                    }
                    if let Some(init) = &p.value
                        && expr_may_mutate_or_call(init)
                    {
                        return None;
                    }
                    let mut validate_nested: Option<bool> = None;
                    let mut type_target: Option<ClassRef<'a>> = None;

                    for dec in &p.decorators {
                        let (pkg, dec_name, args) = self.dto_decorator_parts(class.file, dec)?;
                        match pkg.as_str() {
                            "class-validator" => {
                                if dec_name == "ValidateNested" {
                                    if validate_nested.is_some() {
                                        return None;
                                    }
                                    let each = parse_validate_nested_each(args)?;
                                    validate_nested = Some(each);
                                    has_validator_dec = true;
                                } else if is_safe_class_validator_decorator(&dec_name)
                                    && validator_args_are_safe(args)
                                {
                                    has_validator_dec = true;
                                } else {
                                    // Reject `@Validate`, `@ValidateBy`, `@ValidateIf`,
                                    // `groups`/`always`/`context` options, callbacks,
                                    // and any unknown `class-validator` decorator.
                                    return None;
                                }
                            }
                            "class-transformer" => match dec_name.as_str() {
                                "Type" => {
                                    if type_target.is_some() {
                                        return None;
                                    }
                                    let target = self.parse_type_decorator(class.file, args)?;
                                    type_target = Some(target);
                                }
                                "Expose" => {
                                    // `@Expose({ name: 'rel' })` renames keys
                                    // during `instanceToPlain`: reject any args.
                                    if !args.is_empty() {
                                        return None;
                                    }
                                }
                                "Exclude" => {
                                    if !args.is_empty() {
                                        return None;
                                    }
                                }
                                // Reject `@Transform` unconditionally: with
                                // `transform: false`, NestJS runs
                                // `instanceToPlain(entity)` AFTER `validate`,
                                // so `@Transform` on ANY property can mutate
                                // `obj` post-whitelist!
                                _ => return None,
                            },
                            "@nestjs/swagger" => {
                                if !matches!(
                                    dec_name.as_str(),
                                    "ApiProperty" | "ApiPropertyOptional" | "ApiHideProperty"
                                ) {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                    }

                    keys.insert(name.clone());
                    nested.remove(&name);

                    if let (Some(each), Some(target_cls)) = (validate_nested, type_target)
                        && let Some(ts_ann) = p.type_annotation.as_deref()
                        && self.ts_type_matches_nested_dto(
                            class.file,
                            &ts_ann.type_annotation,
                            target_cls,
                            each,
                        )
                    {
                        nested.insert(name, (target_cls, each));
                    }
                }
            }
        }

        // At top level (`depth == 0`), require at least one `class-validator`
        // decorator so `class-validator` does not bail out before whitelisting
        // when `targetMetadatas` is empty.
        if depth == 0 && !has_validator_dec {
            return None;
        }

        Some(DtoAudit {
            keys,
            nested,
            has_validator_dec,
        })
    }

    fn dto_decorator_parts(
        &self,
        file: FileId,
        dec: &'a Decorator<'a>,
    ) -> Option<(String, String, &'a [Argument<'a>])> {
        let (callee, args): (&Expression<'a>, &'a [Argument<'a>]) = match &dec.expression {
            Expression::CallExpression(call) => (&call.callee, &call.arguments),
            other => (other, &[]),
        };
        let Expression::Identifier(id) = strip_parens(callee) else {
            return None;
        };
        let sym = self.symbol_of(file, id)?;
        let imp = self.p.files[file].imports.get(&sym)?;
        // Must come from an external package (never a project-local decorator).
        if self.p.resolve(file, &imp.specifier).is_some() {
            return None;
        }
        let ImportName::Named(name) = &imp.name else {
            return None;
        };
        Some((imp.specifier.clone(), name.clone(), args))
    }

    /// Parses `@Type(() => NestedDto)` (exactly 1 argument, no discriminator
    /// options) and resolves `NestedDto` to a concrete project class.
    fn parse_type_decorator(&self, file: FileId, args: &'a [Argument<'a>]) -> Option<ClassRef<'a>> {
        if args.len() != 1 {
            return None;
        }
        let expr = strip_parens(args[0].as_expression()?);
        let target_expr = match expr {
            Expression::ArrowFunctionExpression(a) if a.params.items.is_empty() => match &a.body {
                ArrowFunctionBody::FunctionBody(body) => {
                    if body.statements.len() != 1 {
                        return None;
                    }
                    let Statement::ReturnStatement(r) = &body.statements[0] else {
                        return None;
                    };
                    r.argument.as_ref()?
                }
                other => other.as_expression()?,
            },
            Expression::FunctionExpression(f) if f.params.items.is_empty() => {
                let body = f.body.as_ref()?;
                if body.statements.len() != 1 {
                    return None;
                }
                let Statement::ReturnStatement(r) = &body.statements[0] else {
                    return None;
                };
                r.argument.as_ref()?
            }
            _ => return None,
        };
        let Expression::Identifier(id) = strip_parens(target_expr) else {
            return None;
        };
        let cls = self.resolve_value_class_ident(file, id)?;
        (!cls.class.declare && !cls.class.r#abstract).then_some(cls)
    }

    /// Checks that a property's TS type annotation matches `NestedDto` (when
    /// `!each`) or `NestedDto[]` / `Array<NestedDto>` (when `each`), optionally
    /// unioned with `undefined`/`null`.
    fn ts_type_matches_nested_dto(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        expected: ClassRef<'a>,
        each: bool,
    ) -> bool {
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.ts_type_matches_nested_dto(file, &p.type_annotation, expected, each)
            }
            TSType::TSUnionType(u) => {
                let mut saw_target = false;
                for t in &u.types {
                    match t {
                        TSType::TSUndefinedKeyword(_) | TSType::TSNullKeyword(_) => {}
                        other => {
                            if !self.ts_type_matches_nested_dto(file, other, expected, each) {
                                return false;
                            }
                            saw_target = true;
                        }
                    }
                }
                saw_target
            }
            TSType::TSArrayType(a) if each => {
                self.ts_type_matches_nested_dto(file, &a.element_type, expected, false)
            }
            TSType::TSTypeReference(r) if each => {
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return false;
                };
                if !matches!(id.name.as_str(), "Array" | "ReadonlyArray")
                    || self.symbol_of(file, id).is_some()
                {
                    return false;
                }
                let Some(args) = &r.type_arguments else {
                    return false;
                };
                args.params.len() == 1
                    && self.ts_type_matches_nested_dto(file, &args.params[0], expected, false)
            }
            TSType::TSTypeReference(_) if !each => self
                .resolve_concrete_class_type(file, ty)
                .is_some_and(|cls| cls.key() == expected.key()),
            _ => false,
        }
    }

    /// Resolves a TS type annotation to a concrete project class imported as a
    /// runtime value (never `import type` / `export type`, which causes
    /// TypeScript to emit `design:paramtypes = [Object]` and disables NestJS
    /// `ValidationPipe`).
    fn resolve_concrete_value_class_type(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
    ) -> Option<ClassRef<'a>> {
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.resolve_concrete_value_class_type(file, &p.type_annotation)
            }
            TSType::TSTypeReference(r) => {
                if r.type_arguments.is_some() {
                    return None;
                }
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return None;
                };
                let cls = self.resolve_value_class_ident(file, id)?;
                (!cls.class.declare && !cls.class.r#abstract).then_some(cls)
            }
            _ => None,
        }
    }

    fn resolve_concrete_class_type(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
    ) -> Option<ClassRef<'a>> {
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.resolve_concrete_class_type(file, &p.type_annotation)
            }
            TSType::TSTypeReference(r) => {
                if r.type_arguments.is_some() {
                    return None;
                }
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return None;
                };
                let cls = self.resolve_class_ident(file, id)?;
                (!cls.class.declare && !cls.class.r#abstract).then_some(cls)
            }
            _ => None,
        }
    }

    /// Resolves `id` in `file` to a local project class while verifying that NO
    /// `import type` / `export type` edge appears along the import/barrel chain.
    fn resolve_value_class_ident(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<ClassRef<'a>> {
        let sym = self.symbol_of(file, id)?;
        self.resolve_value_class_sym(file, sym, 0)
    }

    fn resolve_value_class_sym(
        &self,
        file: FileId,
        sym: SymbolId,
        depth: u32,
    ) -> Option<ClassRef<'a>> {
        if depth > 16 {
            return None;
        }
        let source = &self.p.files[file];
        let sem = &source.semantic;
        if sem.scoping().symbol_redeclarations(sym).len() > 1 {
            return None;
        }
        if let AstKind::Class(c) = sem.symbol_declaration(sym).kind() {
            return Some(ClassRef { file, class: c });
        }
        // Must be a non-type-only import in `file`.
        let (target_file, exported_name) = find_value_import_target(self.p, file, sym)?;
        self.resolve_value_export(target_file, &exported_name, depth + 1)
    }

    fn resolve_value_export(
        &self,
        file: FileId,
        exported: &str,
        depth: u32,
    ) -> Option<ClassRef<'a>> {
        if depth > 16 {
            return None;
        }
        let source = &self.p.files[file];
        for stmt in &source.program.body {
            match stmt {
                Statement::ExportDeclaration(decl) => {
                    if let oxc_ast::ast::Declaration::ClassDeclaration(c) = &decl.declaration
                        && c.id.as_ref().is_some_and(|id| id.name.as_str() == exported)
                    {
                        return Some(ClassRef { file, class: c });
                    }
                }
                Statement::ExportNamedDeclaration(decl) => {
                    if decl.export_kind.is_type() {
                        continue;
                    }
                    for spec in &decl.specifiers {
                        if spec.export_kind.is_type() || spec.exported.name() != exported {
                            continue;
                        }
                        let local_name = spec.local.name().as_str();
                        let sym = source
                            .semantic
                            .scoping()
                            .get_root_binding(local_name.into())?;
                        return self.resolve_value_class_sym(file, sym, depth + 1);
                    }
                }
                Statement::ExportFromDeclaration(decl) => {
                    if decl.export_kind.is_type() {
                        continue;
                    }
                    for spec in &decl.specifiers {
                        if spec.export_kind.is_type() || spec.exported.name() != exported {
                            continue;
                        }
                        let next = self.p.resolve(file, decl.source.value.as_str()?)?;
                        return self.resolve_value_export(
                            next,
                            spec.local.name().as_str(),
                            depth + 1,
                        );
                    }
                }
                Statement::ExportDefaultDeclaration(decl) if exported == "default" => {
                    match &decl.declaration {
                        oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                            return Some(ClassRef { file, class: c });
                        }
                        oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) => {
                            return self.resolve_value_class_ident(file, id);
                        }
                        _ => return None,
                    }
                }
                Statement::ExportAllDeclaration(decl) => {
                    if decl.export_kind.is_type() || decl.exported.is_some() {
                        continue;
                    }
                    if let Some(spec) = decl.source.value.as_str()
                        && let Some(next) = self.p.resolve(file, spec)
                        && let Some(found) = self.resolve_value_export(next, exported, depth + 1)
                    {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn resolve_class_ident(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<ClassRef<'a>> {
        let (df, ds) = self.declaration_through_barrels(file, id)?;
        let sem = &self.p.files[df].semantic;
        if sem.scoping().symbol_redeclarations(ds).len() > 1 {
            return None;
        }
        match sem.symbol_declaration(ds).kind() {
            AstKind::Class(c) => Some(ClassRef { file: df, class: c }),
            _ => None,
        }
    }

    // -------------------------------------------------------------------------
    // Domain model (`new SomeModel(...)`) auditor
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn audit_domain_model_new(
        &mut self,
        file: FileId,
        frame: usize,
        new_expr: &'a NewExpression<'a>,
        cb_locals: &[(FileId, SymbolId, ElemOrigin<'a>)],
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        depth: u32,
    ) -> Option<BTreeSet<String>> {
        if depth > MAX_DEPTH {
            return None;
        }
        if new_expr
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return None;
        }
        let Expression::Identifier(id) = strip_parens(&new_expr.callee) else {
            return None;
        };
        let cls = self.resolve_class_ident(file, id)?;
        if cls.class.declare || cls.class.r#abstract {
            return None;
        }
        let arg_ctxs: Vec<Option<ExprCtx<'a>>> = new_expr
            .arguments
            .iter()
            .map(|a| {
                a.as_expression().map(|e| {
                    Some(ExprCtx {
                        file,
                        frame,
                        expr: e,
                        cb_locals: cb_locals.to_vec(),
                    })
                })
            })
            .collect::<Option<Vec<_>>>()?;

        let mut keys = BTreeSet::new();
        let mut seen = HashSet::new();
        self.audit_domain_class_chain(
            cls,
            &arg_ctxs,
            rel_names,
            prisma_call_span,
            &mut keys,
            &mut seen,
            depth,
        )?;
        if keys.iter().any(|k| rel_names.contains(k.as_str())) {
            return None;
        }
        Some(keys)
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_domain_class_chain(
        &mut self,
        cls: ClassRef<'a>,
        arg_ctxs: &[Option<ExprCtx<'a>>],
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        keys: &mut BTreeSet<String>,
        seen: &mut HashSet<usize>,
        depth: u32,
    ) -> Option<()> {
        if depth > MAX_DEPTH || !seen.insert(cls.key()) {
            return None;
        }
        if cls.class.declare || !cls.class.decorators.is_empty() {
            return None;
        }
        // Check class-scoped field writes from `WriteSet`; note `this_any` is
        // triggered by `Object.assign(this, init)` inside constructors, which
        // `audit_ctor_stmts` audits directly below, while unescaped instances
        // cannot be mutated by external methods.
        for (c, field) in &self.writes.this_fields {
            if c.key() == cls.key() && rel_names.contains(field.as_str()) {
                return None;
            }
        }

        let base_cls = match &cls.class.heritage {
            None => None,
            Some(h) => {
                let Expression::Identifier(id) = strip_parens(&h.expression) else {
                    return None;
                };
                Some(self.resolve_value_class_ident(cls.file, id)?)
            }
        };

        for el in &cls.class.body.body {
            match el {
                ClassElement::TSIndexSignature(_)
                | ClassElement::StaticBlock(_)
                | ClassElement::AccessorProperty(_) => return None,
                ClassElement::MethodDefinition(m) => {
                    if !m.decorators.is_empty() || key_name(&m.key).is_none() {
                        return None;
                    }
                    if m.kind == MethodDefinitionKind::Constructor {
                        continue;
                    }
                    if matches!(
                        m.kind,
                        MethodDefinitionKind::Get | MethodDefinitionKind::Set
                    ) {
                        return None;
                    }
                    if m.r#static {
                        continue;
                    }
                    let name = key_name(&m.key)?;
                    if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
                        return None;
                    }
                    keys.insert(name);
                }
                ClassElement::PropertyDefinition(p) => {
                    if !p.decorators.is_empty() || key_name(&p.key).is_none() {
                        return None;
                    }
                    if p.r#static {
                        if p.value.as_ref().is_some_and(|v| expr_may_mutate_or_call(v)) {
                            return None;
                        }
                        continue;
                    }
                    let name = key_name(&p.key)?;
                    if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
                        return None;
                    }
                    if let Some(init) = &p.value
                        && (expr_uses_this_or_mutates(init) || expr_may_mutate_or_call(init))
                    {
                        return None;
                    }
                    keys.insert(name);
                }
            }
        }

        if let Some(ctor) = constructor(cls) {
            if ctor.params.rest.is_some() {
                return None;
            }
            let sem = &self.p.files[cls.file].semantic;
            let mut param_map: HashMap<SymbolId, usize> = HashMap::new();
            for (i, param) in ctor.params.items.iter().enumerate() {
                if param.initializer.is_some()
                    || !param.decorators.is_empty()
                    || !matches!(param.pattern, BindingPattern::BindingIdentifier(_))
                {
                    return None;
                }
                let id = param.pattern.get_binding_identifier()?;
                let sym = id.symbol_id.get()?;
                if sem.scoping().symbol_is_mutated(sym) {
                    return None;
                }
                param_map.insert(sym, i);
                if param.accessibility.is_some() || param.readonly {
                    let name = id.name.as_str();
                    if matches!(name, "__proto__" | "prototype" | "constructor") {
                        return None;
                    }
                    keys.insert(name.to_owned());
                }
            }
            let body = ctor.body.as_ref()?;
            let mut saw_super = false;
            self.audit_ctor_stmts(
                cls,
                base_cls,
                &body.statements,
                &param_map,
                arg_ctxs,
                rel_names,
                prisma_call_span,
                keys,
                seen,
                &mut saw_super,
                depth,
            )?;
            // If `cls` has a superclass, require that `super(...)` was actually
            // audited as a top-level statement (never hidden inside an expr).
            if base_cls.is_some() && !saw_super {
                return None;
            }
        } else if let Some(base) = base_cls {
            // Default derived constructor forwards arguments directly to `super`.
            self.audit_domain_class_chain(
                base,
                arg_ctxs,
                rel_names,
                prisma_call_span,
                keys,
                seen,
                depth + 1,
            )?;
        }

        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_ctor_stmts(
        &mut self,
        cls: ClassRef<'a>,
        base_cls: Option<ClassRef<'a>>,
        stmts: &'a [Statement<'a>],
        param_map: &HashMap<SymbolId, usize>,
        arg_ctxs: &[Option<ExprCtx<'a>>],
        rel_names: &HashSet<&str>,
        prisma_call_span: Span,
        keys: &mut BTreeSet<String>,
        seen: &mut HashSet<usize>,
        saw_super: &mut bool,
        depth: u32,
    ) -> Option<()> {
        for stmt in stmts {
            match stmt {
                Statement::EmptyStatement(_) => {}
                Statement::ReturnStatement(r) => {
                    // A constructor returning an object replaces `this`!
                    if r.argument.is_some() {
                        return None;
                    }
                }
                Statement::ThrowStatement(t) => {
                    if expr_uses_this(&t.argument) || expr_may_mutate_or_call(&t.argument) {
                        return None;
                    }
                }
                Statement::BlockStatement(b) => {
                    self.audit_ctor_stmts(
                        cls,
                        base_cls,
                        &b.body,
                        param_map,
                        arg_ctxs,
                        rel_names,
                        prisma_call_span,
                        keys,
                        seen,
                        saw_super,
                        depth,
                    )?;
                }
                Statement::IfStatement(i) => {
                    if expr_uses_this(&i.test) || expr_may_mutate_or_call(&i.test) {
                        return None;
                    }
                    self.audit_ctor_stmts(
                        cls,
                        base_cls,
                        std::slice::from_ref(&i.consequent),
                        param_map,
                        arg_ctxs,
                        rel_names,
                        prisma_call_span,
                        keys,
                        seen,
                        saw_super,
                        depth,
                    )?;
                    if let Some(alt) = &i.alternate {
                        self.audit_ctor_stmts(
                            cls,
                            base_cls,
                            std::slice::from_ref(alt),
                            param_map,
                            arg_ctxs,
                            rel_names,
                            prisma_call_span,
                            keys,
                            seen,
                            saw_super,
                            depth,
                        )?;
                    }
                }
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
                            return None;
                        }
                        if let Some(init) = &d.init
                            && (expr_uses_this_or_mutates(init) || expr_may_mutate_or_call(init))
                        {
                            return None;
                        }
                    }
                }
                Statement::ExpressionStatement(es) => match strip_parens(&es.expression) {
                    Expression::AssignmentExpression(a) => {
                        let AssignmentTarget::StaticMemberExpression(m) = &a.left else {
                            return None;
                        };
                        if !matches!(strip_parens(&m.object), Expression::ThisExpression(_)) {
                            return None;
                        }
                        if expr_uses_this_or_mutates(&a.right) || expr_may_mutate_or_call(&a.right)
                        {
                            return None;
                        }
                        let prop = m.property.name.as_str();
                        if matches!(prop, "__proto__" | "prototype" | "constructor") {
                            return None;
                        }
                        keys.insert(prop.to_owned());
                    }
                    Expression::CallExpression(c)
                        if matches!(strip_parens(&c.callee), Expression::Super(_)) =>
                    {
                        let base = base_cls?;
                        if c.arguments
                            .iter()
                            .any(|a| matches!(a, Argument::SpreadElement(_)))
                        {
                            return None;
                        }
                        // Preserve exact argument positions with `Option<ExprCtx>`:
                        // non-forwarding arguments push `None` (never shift indices!).
                        let mut super_args: Vec<Option<ExprCtx<'a>>> = Vec::new();
                        for a in &c.arguments {
                            let e = a.as_expression()?;
                            if expr_uses_this(e) || expr_may_mutate_or_call(e) {
                                return None;
                            }
                            if let Expression::Identifier(id) = strip_parens(e)
                                && let Some(sym) = self.symbol_of(cls.file, id)
                                && let Some(&idx) = param_map.get(&sym)
                            {
                                super_args.push(arg_ctxs.get(idx).cloned().flatten());
                            } else {
                                super_args.push(None);
                            }
                        }
                        *saw_super = true;
                        self.audit_domain_class_chain(
                            base,
                            &super_args,
                            rel_names,
                            prisma_call_span,
                            keys,
                            seen,
                            depth + 1,
                        )?;
                    }
                    Expression::CallExpression(c) if is_object_assign(self.p, cls.file, c) => {
                        if c.arguments.len() < 2
                            || c.arguments
                                .iter()
                                .any(|a| matches!(a, Argument::SpreadElement(_)))
                        {
                            return None;
                        }
                        let target = c.arguments[0].as_expression()?;
                        if !matches!(strip_parens(target), Expression::ThisExpression(_)) {
                            return None;
                        }
                        for src in c.arguments.iter().skip(1) {
                            let e = strip_parens(src.as_expression()?);
                            match e {
                                Expression::ObjectExpression(o) => {
                                    for prop in &o.properties {
                                        let ObjectPropertyKind::ObjectProperty(p) = prop else {
                                            return None;
                                        };
                                        let k = key_name(&p.key)?;
                                        if matches!(
                                            k.as_str(),
                                            "__proto__" | "prototype" | "constructor"
                                        ) || expr_uses_this_or_mutates(&p.value)
                                            || expr_may_mutate_or_call(&p.value)
                                        {
                                            return None;
                                        }
                                        keys.insert(k);
                                    }
                                }
                                Expression::Identifier(id) => {
                                    let sym = self.symbol_of(cls.file, id)?;
                                    let &idx = param_map.get(&sym)?;
                                    let call_arg = arg_ctxs.get(idx)?.as_ref()?;
                                    match self.analyze_spread_expr(
                                        call_arg,
                                        rel_names,
                                        prisma_call_span,
                                        depth + 1,
                                    ) {
                                        PayloadKeys::Bounded {
                                            keys: arg_keys,
                                            explicit,
                                        } => {
                                            if !explicit.is_empty() {
                                                return None;
                                            }
                                            keys.extend(arg_keys);
                                        }
                                        PayloadKeys::Unknown => return None,
                                    }
                                }
                                _ => return None,
                            }
                        }
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
        Some(())
    }

    // -------------------------------------------------------------------------
    // Frame / local / escape resolution helpers
    // -------------------------------------------------------------------------

    fn lookup_frame_local(&self, frame_idx: usize, sym: SymbolId) -> Option<Value<'a>> {
        let frame = self.frames.get(frame_idx)?;
        frame
            .locals
            .get(&sym)
            .or_else(|| frame.env.as_ref().and_then(|e| e.get(&sym)))
            .cloned()
    }

    /// Converts an expression like `dto.items` to its symbolic `Name` if rooted
    /// in a frame local holding `Value::Name`.
    fn expr_to_name(&self, ctx: &ExprCtx<'a>) -> Option<Name> {
        match strip_parens(ctx.expr) {
            Expression::Identifier(id) => {
                let sym = self.symbol_of(ctx.file, id)?;
                match self.lookup_frame_local(ctx.frame, sym)? {
                    Value::Name(n) => Some(n),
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
                Some(self.expr_to_name(&inner)?.child(m.property.name.as_str()))
            }
            _ => None,
        }
    }

    /// Follows a local `const` initializer or a callee parameter back to its
    /// caller's argument expression (without escape checks — used only for
    /// structural lookup like `expr_prop`).
    fn follow_ident_expr(
        &self,
        ctx: &ExprCtx<'a>,
        id: &IdentifierReference<'a>,
    ) -> Option<ExprCtx<'a>> {
        let sym = self.symbol_of(ctx.file, id)?;
        let sem = &self.p.files[ctx.file].semantic;
        if sem.scoping().symbol_is_mutated(sym)
            || sem.scoping().symbol_redeclarations(sym).len() > 1
        {
            return None;
        }
        match sem.symbol_declaration(sym).kind() {
            AstKind::VariableDeclarator(d) => {
                if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
                    return None;
                }
                let init = d.init.as_ref()?;
                Some(ExprCtx {
                    file: ctx.file,
                    frame: ctx.frame,
                    expr: init,
                    cb_locals: ctx.cb_locals.clone(),
                })
            }
            AstKind::FormalParameter(_) => self.trace_param_to_caller(ctx.file, ctx.frame, sym),
            _ => None,
        }
    }

    /// Like [`Self::follow_ident_expr`], additionally verifying that `id`'s
    /// binding is unmutated and never escaped to an unknown call.
    fn follow_ident_expr_checked(
        &self,
        ctx: &ExprCtx<'a>,
        id: &IdentifierReference<'a>,
        prisma_call_span: Span,
    ) -> Option<ExprCtx<'a>> {
        let sym = self.symbol_of(ctx.file, id)?;
        let allowed_next = self.frames.get(ctx.frame + 1).and_then(|f| f.via.last());
        let p_span = (ctx.frame + 1 == self.frames.len()).then_some(prisma_call_span);
        if !self.binding_is_unescaped(ctx.file, sym, allowed_next, p_span, false) {
            return None;
        }
        self.follow_ident_expr(ctx, id)
    }

    /// Traces a parameter `sym` of `self.frames[frame]` back to the argument
    /// expression passed at the direct call site in `self.frames[frame - 1]`.
    /// Fails closed on `.call`/`.apply`/`.bind`, parameter defaults, rest/
    /// destructured parameters, or non-matching enclosing functions.
    fn trace_param_to_caller(
        &self,
        file: FileId,
        frame_idx: usize,
        sym: SymbolId,
    ) -> Option<ExprCtx<'a>> {
        if frame_idx == 0 || project_uses_function_bind(self.p) {
            return None;
        }
        let callee_frame = self.frames.get(frame_idx)?;
        let caller_frame = self.frames.get(frame_idx - 1)?;
        let call_loc = callee_frame.via.last()?;
        if call_loc.file != self.p.files[caller_frame.file].rel {
            return None;
        }
        // Verify `sym` is a plain, non-default parameter of the EXACT
        // `callee_frame.func` (not a nested callback or a param with a default).
        let param_idx =
            find_direct_param_index(&self.p.files[file].semantic, callee_frame.func, sym)?;
        // Find the UNIQUE CallExpression in `caller_frame.file` at `call_loc`.
        let caller_file = caller_frame.file;
        let call = find_call_at_loc(self.p, caller_file, call_loc)?;
        // Reject `.call`/`.apply`/`.bind` which shift argument indices.
        if strip_parens(&call.callee)
            .as_member_expression()
            .is_some_and(|m| matches!(prop_name(m), Some("call" | "apply" | "bind")))
        {
            return None;
        }
        if call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return None;
        }
        let arg = call.arguments.get(param_idx)?.as_expression()?;
        Some(ExprCtx {
            file: caller_file,
            frame: frame_idx - 1,
            expr: arg,
            cb_locals: Vec::new(),
        })
    }

    /// Lexical soundness audit on a local or parameter binding `sym` in `file`:
    /// ensures `sym` is never reassigned, never captured across nested
    /// closures, never mutated directly (property write, `delete`, array
    /// mutator like `.push`), and never passed to an external/unmodeled call
    /// (other than the exact next call on the active stack or the current
    /// Prisma call).
    fn binding_is_unescaped(
        &self,
        file: FileId,
        sym: SymbolId,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
    ) -> bool {
        let sem = &self.p.files[file].semantic;
        let scoping = sem.scoping();
        if scoping.symbol_is_mutated(sym)
            || scoping.symbol_redeclarations(sym).len() > 1
            || scoping.symbol_scope_id(sym) == scoping.root_scope_id()
        {
            return false;
        }
        let decl_id = scoping.symbol_declaration(sym);
        let decl_fn = enclosing_fn_node(sem, decl_id);
        let mut checked_syms = HashSet::new();
        checked_syms.insert(sym);
        self.check_sym_refs_unescaped(
            file,
            sym,
            decl_fn,
            allowed_call_loc,
            prisma_call_span,
            in_map_cb,
            &mut checked_syms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn check_sym_refs_unescaped(
        &self,
        file: FileId,
        sym: SymbolId,
        decl_fn: Option<NodeId>,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
        checked_syms: &mut HashSet<SymbolId>,
    ) -> bool {
        let sem = &self.p.files[file].semantic;
        let scoping = sem.scoping();
        for reference in scoping.get_resolved_references(sym) {
            if reference.is_write() {
                return false;
            }
            let ref_node = reference.node_id();
            let ref_fn = enclosing_fn_node(sem, ref_node);
            if ref_fn != decl_fn {
                // Allow capture ONLY inside a pure `.map` / `.filter` callback
                // that is itself inside `decl_fn` (e.g. `dto.items.map(i => ...)`
                // referencing `dto.customerId`!).
                if !is_inside_pure_array_cb(sem, ref_node, decl_fn) {
                    return false;
                }
            }
            if !self.check_use_node_safe(
                file,
                ref_node,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ) {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn check_use_node_safe(
        &self,
        file: FileId,
        node: NodeId,
        decl_fn: Option<NodeId>,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
        checked_syms: &mut HashSet<SymbolId>,
    ) -> bool {
        let sem = &self.p.files[file].semantic;
        let nodes = sem.nodes();
        let (cur, parent) = skip_transparent_parents(sem, node);
        if parent == cur {
            return false;
        }
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            // Spreading `{ ...x }` or `[...x]` is a SHALLOW copy whose nested
            // properties/elements alias `x`: check where the enclosing object/
            // array container flows!
            AstKind::SpreadElement(_) => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            // Property read `x.foo`: check how `x.foo` itself is used!
            AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => self
                .check_member_use_safe(
                    file,
                    parent,
                    m.property.name.as_str(),
                    decl_fn,
                    allowed_call_loc,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                ),
            // Computed read `x[i]`: must not be assigned or deleted, and check parent use.
            // Computed read `x[i]`: strip `allowed_call_loc` so an untracked
            // element reference like `dto.items[0]` can never be forwarded into
            // an intermediate helper call!
            AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => self
                .check_member_use_safe(
                    file,
                    parent,
                    "",
                    decl_fn,
                    None,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                ),
            // Property value inside an object literal `{ a: x }` — safe if the
            // enclosing object literal itself only flows to Prisma, a return,
            // an allowed call, or another safe object literal!
            AstKind::ObjectProperty(p) if p.value.span() == cur_span => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            AstKind::ArrayExpression(_) => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            // Aliasing or destructuring `const alias = x` / `const { a, b } = x`.
            AstKind::VariableDeclarator(d)
                if d.init.as_ref().is_some_and(|i| i.span() == cur_span) =>
            {
                self.check_binding_pattern_unescaped(
                    file,
                    &d.id,
                    decl_fn,
                    allowed_call_loc,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                )
            }
            // Passed as an argument to a call expression: allowed ONLY for the
            // exact next frame call (`allowed_call_loc`), the current Prisma
            // call (`prisma_call_span`), `Array.isArray(x)`, or `Object.freeze(x)`.
            AstKind::CallExpression(c) if c.callee.span() != cur_span => {
                if self.is_allowed_call_for_arg(file, c, allowed_call_loc, prisma_call_span) {
                    return true;
                }
                if is_array_is_array(self.p, file, c) {
                    return true;
                }
                if is_object_freeze(self.p, file, c) {
                    return self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                // `Object.assign({}, x, ...)` with a fresh empty target `{}`
                // reads own enumerable properties of `x` without mutating `x`;
                // strip `allowed_call_loc` so derived copies cannot enter
                // intermediate helper calls!
                if is_object_assign(self.p, file, c)
                    && !c
                        .arguments
                        .iter()
                        .any(|a| matches!(a, Argument::SpreadElement(_)))
                    && c.arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|t| {
                            t.span() != cur_span
                                && matches!(
                                    strip_parens(t),
                                    Expression::ObjectExpression(o) if o.properties.is_empty()
                                )
                        })
                {
                    return self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                false
            }
            // Passed to `new CleanModel(x)` ONLY when the class's constructor
            // cannot mutate its arguments AND the constructed instance itself
            // does not escape (nor enter an intermediate helper call)!
            AstKind::NewExpression(n) if n.callee.span() != cur_span => {
                if let Expression::Identifier(id) = strip_parens(&n.callee)
                    && let Some(cls) = self.resolve_value_class_ident(file, id)
                    && self.ctor_cannot_mutate_args(cls, 0)
                {
                    return self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                false
            }
            // Pure primitive-producing tests / comparisons (excluding
            // `instanceof`, which invokes `[Symbol.hasInstance](x)`!).
            AstKind::BinaryExpression(b)
                if b.operator != oxc_ast::ast::BinaryOperator::Instanceof =>
            {
                true
            }
            AstKind::UnaryExpression(oxc_ast::ast::UnaryExpression {
                operator:
                    oxc_ast::ast::UnaryOperator::LogicalNot | oxc_ast::ast::UnaryOperator::Typeof,
                ..
            }) => true,
            AstKind::IfStatement(i) if i.test.span() == cur_span => true,
            AstKind::ConditionalExpression(c) => {
                if c.test.span() == cur_span {
                    true
                } else {
                    self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        allowed_call_loc,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    )
                }
            }
            AstKind::LogicalExpression(_) => self.check_use_node_safe(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            AstKind::ReturnStatement(_)
                if in_map_cb && enclosing_fn_node(sem, parent) == decl_fn =>
            {
                true
            }
            AstKind::ArrowFunctionExpression(_) if in_map_cb && decl_fn == Some(parent) => true,
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_member_use_safe(
        &self,
        file: FileId,
        member_node: NodeId,
        prop: &str,
        decl_fn: Option<NodeId>,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
        checked_syms: &mut HashSet<SymbolId>,
    ) -> bool {
        let sem = &self.p.files[file].semantic;
        let nodes = sem.nodes();
        let (cur, parent) = skip_transparent_parents(sem, member_node);
        if parent == cur {
            return false;
        }
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            // Never allow writing or deleting a property on the DTO/model!
            AstKind::AssignmentExpression(a) if a.left.span() == cur_span => false,
            AstKind::UpdateExpression(_) => false,
            AstKind::UnaryExpression(u) if u.operator == oxc_ast::ast::UnaryOperator::Delete => {
                false
            }
            // Method call `x.method(...)`: allow ONLY read-only array/string
            // methods, and for `.map`/`.filter`/`.slice` verify BOTH the
            // callback/args AND that the returned shallow-copy array does not
            // escape!
            AstKind::CallExpression(c) if c.callee.span() == cur_span => {
                if !self.safe_array_method(prop) {
                    return false;
                }
                match prop {
                    "map" | "filter" | "slice" => {
                        self.array_filter_or_slice_args_safe(file, prop, c, prisma_call_span)
                            && self.check_use_node_safe(
                                file,
                                parent,
                                decl_fn,
                                None,
                                prisma_call_span,
                                in_map_cb,
                                checked_syms,
                            )
                    }
                    "includes" | "indexOf" | "join" | "trim" | "toLowerCase" | "toUpperCase"
                    | "startsWith" | "endsWith" | "toString" => true,
                    _ => false,
                }
            }
            // Chained member read `dto.items.length`, `dto.items.map(...)`
            AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => self
                .check_member_use_safe(
                    file,
                    parent,
                    m.property.name.as_str(),
                    decl_fn,
                    allowed_call_loc,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                ),
            // Computed read `x[i]`: strip `allowed_call_loc` so an untracked
            // element reference like `dto.items[0]` can never be forwarded into
            // an intermediate helper call!
            AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => self
                .check_member_use_safe(
                    file,
                    parent,
                    "",
                    decl_fn,
                    None,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                ),
            // Spread `{ ...dto.item }` is a shallow copy: check where container flows!
            AstKind::SpreadElement(_) => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            // Property value inside an object/array literal must NOT escape to
            // an external mutating call (`externalMutate({ items: dto.items })`).
            AstKind::ObjectProperty(p) if p.value.span() == cur_span => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            AstKind::ArrayExpression(_) => self.check_container_use(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            AstKind::BinaryExpression(b)
                if b.operator != oxc_ast::ast::BinaryOperator::Instanceof =>
            {
                true
            }
            AstKind::TemplateLiteral(_)
            | AstKind::UnaryExpression(oxc_ast::ast::UnaryExpression {
                operator:
                    oxc_ast::ast::UnaryOperator::LogicalNot
                    | oxc_ast::ast::UnaryOperator::Typeof
                    | oxc_ast::ast::UnaryOperator::UnaryPlus
                    | oxc_ast::ast::UnaryOperator::UnaryNegation
                    | oxc_ast::ast::UnaryOperator::BitwiseNot,
                ..
            }) => true,
            AstKind::IfStatement(i) if i.test.span() == cur_span => true,
            AstKind::ConditionalExpression(c) => {
                if c.test.span() == cur_span {
                    true
                } else {
                    self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        allowed_call_loc,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    )
                }
            }
            AstKind::LogicalExpression(_) => self.check_use_node_safe(
                file,
                parent,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ),
            AstKind::ReturnStatement(_)
                if in_map_cb && enclosing_fn_node(sem, parent) == decl_fn =>
            {
                true
            }
            AstKind::ArrowFunctionExpression(_) if in_map_cb && decl_fn == Some(parent) => true,
            AstKind::VariableDeclarator(d)
                if d.init.as_ref().is_some_and(|i| i.span() == cur_span) =>
            {
                self.check_binding_pattern_unescaped(
                    file,
                    &d.id,
                    decl_fn,
                    allowed_call_loc,
                    prisma_call_span,
                    in_map_cb,
                    checked_syms,
                )
            }
            AstKind::CallExpression(c) if c.callee.span() != cur_span => {
                if self.is_allowed_call_for_arg(file, c, allowed_call_loc, prisma_call_span)
                    || is_array_is_array(self.p, file, c)
                {
                    return true;
                }
                if is_object_assign(self.p, file, c)
                    && !c
                        .arguments
                        .iter()
                        .any(|a| matches!(a, Argument::SpreadElement(_)))
                    && c.arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|t| {
                            t.span() != cur_span
                                && matches!(
                                    strip_parens(t),
                                    Expression::ObjectExpression(o) if o.properties.is_empty()
                                )
                        })
                {
                    return self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                false
            }
            AstKind::NewExpression(n) if n.callee.span() != cur_span => {
                if let Expression::Identifier(id) = strip_parens(&n.callee)
                    && let Some(cls) = self.resolve_value_class_ident(file, id)
                    && self.ctor_cannot_mutate_args(cls, 0)
                {
                    return self.check_use_node_safe(
                        file,
                        parent,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                false
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_container_use(
        &self,
        file: FileId,
        mut node: NodeId,
        decl_fn: Option<NodeId>,
        _allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
        checked_syms: &mut HashSet<SymbolId>,
    ) -> bool {
        let sem = &self.p.files[file].semantic;
        let nodes = sem.nodes();
        for _ in 0..24 {
            let (cur, parent) = skip_transparent_parents(sem, node);
            if parent == cur {
                return false;
            }
            let cur_span = nodes.kind(cur).span();
            match nodes.kind(parent) {
                AstKind::ObjectExpression(_)
                | AstKind::ObjectProperty(_)
                | AstKind::ArrayExpression(_)
                | AstKind::SpreadElement(_) => {
                    node = parent;
                }
                AstKind::CallExpression(c) if c.callee.span() != cur_span => {
                    // For wrapped containers (`[dto]`, `{ arr: dto }`), ONLY
                    // allow passing directly into the current Prisma call
                    // itself — NEVER into an intermediate helper call where
                    // the callee's wrapped parameter wouldn't be tracked by
                    // `dto_chain_unescaped`!
                    if prisma_call_span.is_some_and(|ps| c.span == ps) {
                        return true;
                    }
                    if is_object_freeze(self.p, file, c) {
                        node = parent;
                        continue;
                    }
                    if is_object_assign(self.p, file, c)
                        && !c
                            .arguments
                            .iter()
                            .any(|a| matches!(a, Argument::SpreadElement(_)))
                        && c.arguments
                            .first()
                            .and_then(Argument::as_expression)
                            .is_some_and(|t| {
                                t.span() != cur_span
                                    && matches!(
                                        strip_parens(t),
                                        Expression::ObjectExpression(o) if o.properties.is_empty()
                                    )
                            })
                    {
                        node = parent;
                        continue;
                    }
                    return false;
                }
                AstKind::NewExpression(n) if n.callee.span() != cur_span => {
                    if let Expression::Identifier(id) = strip_parens(&n.callee)
                        && let Some(cls) = self.resolve_value_class_ident(file, id)
                        && self.ctor_cannot_mutate_args(cls, 0)
                    {
                        node = parent;
                        continue;
                    }
                    return false;
                }
                AstKind::VariableDeclarator(d) => {
                    // Strip `allowed_call_loc` to `None`: a wrapped container
                    // assigned to a local (`const box = [dto]`) must NEVER be
                    // forwarded to an intermediate helper call!
                    return self.check_binding_pattern_unescaped(
                        file,
                        &d.id,
                        decl_fn,
                        None,
                        prisma_call_span,
                        in_map_cb,
                        checked_syms,
                    );
                }
                AstKind::ReturnStatement(_)
                    if in_map_cb && enclosing_fn_node(sem, parent) == decl_fn =>
                {
                    return true;
                }
                AstKind::ArrowFunctionExpression(_) if in_map_cb && decl_fn == Some(parent) => {
                    return true;
                }
                _ => return false,
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn check_binding_pattern_unescaped(
        &self,
        file: FileId,
        pattern: &BindingPattern<'a>,
        decl_fn: Option<NodeId>,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
        in_map_cb: bool,
        checked_syms: &mut HashSet<SymbolId>,
    ) -> bool {
        for id in pattern.get_binding_identifiers() {
            let Some(sym) = id.symbol_id.get() else {
                return false;
            };
            if !checked_syms.insert(sym) {
                continue;
            }
            let sem = &self.p.files[file].semantic;
            if sem.scoping().symbol_is_mutated(sym)
                || sem.scoping().symbol_redeclarations(sym).len() > 1
            {
                return false;
            }
            if !self.check_sym_refs_unescaped(
                file,
                sym,
                decl_fn,
                allowed_call_loc,
                prisma_call_span,
                in_map_cb,
                checked_syms,
            ) {
                return false;
            }
        }
        true
    }

    fn is_allowed_call_for_arg(
        &self,
        file: FileId,
        call: &CallExpression<'_>,
        allowed_call_loc: Option<&Loc>,
        prisma_call_span: Option<Span>,
    ) -> bool {
        if let Some(ps) = prisma_call_span
            && call.span == ps
        {
            return true;
        }
        if let Some(loc) = allowed_call_loc
            && let Some(unique_call) = find_call_at_loc(self.p, file, loc)
            && unique_call.span == call.span
        {
            return true;
        }
        false
    }

    /// Whether `cls`'s constructor chain can only read its arguments (no calls
    /// other than `super(...)` / `Object.assign(this, ...)`, no writes to its
    /// arguments, no setters/accessors/static blocks/decorators/initializers,
    /// no external superclass).
    fn ctor_cannot_mutate_args(&self, cls: ClassRef<'a>, depth: u32) -> bool {
        if depth > MAX_DEPTH || cls.class.declare || !cls.class.decorators.is_empty() {
            return false;
        }
        if let Some(h) = &cls.class.heritage {
            let Expression::Identifier(id) = strip_parens(&h.expression) else {
                return false;
            };
            let Some(base) = self.resolve_value_class_ident(cls.file, id) else {
                return false;
            };
            if !self.ctor_cannot_mutate_args(base, depth + 1) {
                return false;
            }
        }
        for el in &cls.class.body.body {
            match el {
                ClassElement::TSIndexSignature(_)
                | ClassElement::StaticBlock(_)
                | ClassElement::AccessorProperty(_) => return false,
                ClassElement::MethodDefinition(m) => {
                    if !m.decorators.is_empty()
                        || key_name(&m.key).is_none()
                        || matches!(
                            m.kind,
                            MethodDefinitionKind::Get | MethodDefinitionKind::Set
                        )
                    {
                        return false;
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if !p.decorators.is_empty()
                        || key_name(&p.key).is_none()
                        || p.value.as_ref().is_some_and(|v| expr_may_mutate_or_call(v))
                    {
                        return false;
                    }
                }
            }
        }
        let Some(ctor) = constructor(cls) else {
            return true;
        };
        if ctor.params.rest.is_some()
            || ctor.params.items.iter().any(|p| {
                p.initializer.is_some()
                    || !p.decorators.is_empty()
                    || !matches!(p.pattern, BindingPattern::BindingIdentifier(_))
            })
        {
            return false;
        }
        let Some(body) = ctor.body.as_ref() else {
            return true;
        };
        stmts_cannot_mutate_args(self.p, cls.file, &body.statements)
    }

    /// Whether `cb` passed to `.map`/`.filter` on a DTO array cannot mutate or
    /// escape any of its parameters (including destructured patterns).
    fn is_non_mutating_callback(
        &self,
        file: FileId,
        cb: &'a Expression<'a>,
        prisma_call_span: Option<Span>,
    ) -> bool {
        match strip_parens(cb) {
            Expression::ArrowFunctionExpression(a) => {
                if a.r#async || a.params.rest.is_some() {
                    return false;
                }
                for p in &a.params.items {
                    if p.initializer.is_some() || pattern_has_default(&p.pattern) {
                        return false;
                    }
                    for id in p.pattern.get_binding_identifiers() {
                        let Some(sym) = id.symbol_id.get() else {
                            return false;
                        };
                        if !self.binding_is_unescaped(file, sym, None, prisma_call_span, true) {
                            return false;
                        }
                    }
                }
                match &a.body {
                    ArrowFunctionBody::FunctionBody(body) => {
                        let mut rets = Vec::new();
                        collect_pure_returns(&body.statements, &mut rets).is_some()
                            && rets.iter().all(|e| self.expr_pure_in_callback(file, e))
                    }
                    other => other
                        .as_expression()
                        .is_some_and(|e| self.expr_pure_in_callback(file, e)),
                }
            }
            Expression::FunctionExpression(f) => {
                if f.r#async || f.generator || f.params.rest.is_some() {
                    return false;
                }
                for p in &f.params.items {
                    if p.initializer.is_some() || pattern_has_default(&p.pattern) {
                        return false;
                    }
                    for id in p.pattern.get_binding_identifiers() {
                        let Some(sym) = id.symbol_id.get() else {
                            return false;
                        };
                        if !self.binding_is_unescaped(file, sym, None, prisma_call_span, true) {
                            return false;
                        }
                    }
                }
                let Some(body) = f.body.as_ref() else {
                    return false;
                };
                let mut rets = Vec::new();
                collect_pure_returns(&body.statements, &mut rets).is_some()
                    && rets.iter().all(|e| self.expr_pure_in_callback(file, e))
            }
            _ => false,
        }
    }

    /// Whether `expr` inside a `.map`/`.filter` callback return value cannot
    /// mutate any object or call any untrusted function.
    fn expr_pure_in_callback(&self, file: FileId, expr: &'a Expression<'a>) -> bool {
        struct Check<'r, 'p, 'a> {
            ext: &'r Extractor<'p, 'a>,
            file: FileId,
            impure: bool,
        }
        impl<'a> Visit<'a> for Check<'_, '_, 'a> {
            fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {
                self.impure = true;
            }
            fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
                self.impure = true;
            }
            fn visit_expression(&mut self, it: &Expression<'a>) {
                if self.impure {
                    return;
                }
                match it {
                    Expression::AssignmentExpression(_)
                    | Expression::UpdateExpression(_)
                    | Expression::AwaitExpression(_)
                    | Expression::TaggedTemplateExpression(_)
                    | Expression::YieldExpression(_)
                    | Expression::Super(_) => {
                        self.impure = true;
                        return;
                    }
                    Expression::UnaryExpression(u)
                        if u.operator == oxc_ast::ast::UnaryOperator::Delete =>
                    {
                        self.impure = true;
                        return;
                    }
                    Expression::CallExpression(c) => {
                        let safe = is_object_freeze(self.ext.p, self.file, c)
                            || is_array_is_array(self.ext.p, self.file, c)
                            || (is_object_assign(self.ext.p, self.file, c)
                                && !c
                                    .arguments
                                    .iter()
                                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                                && c.arguments
                                    .first()
                                    .and_then(Argument::as_expression)
                                    .is_some_and(|t| {
                                        matches!(
                                            strip_parens(t),
                                            Expression::ObjectExpression(o) if o.properties.is_empty()
                                        )
                                    }));
                        if !safe {
                            self.impure = true;
                            return;
                        }
                    }
                    Expression::NewExpression(n) => {
                        let safe = matches!(strip_parens(&n.callee), Expression::Identifier(id)
                            if self.ext.resolve_value_class_ident(self.file, id)
                                .is_some_and(|cls| self.ext.ctor_cannot_mutate_args(cls, 0)));
                        if !safe {
                            self.impure = true;
                            return;
                        }
                    }
                    _ => {}
                }
                walk::walk_expression(self, it);
            }
        }
        let mut c = Check {
            ext: self,
            file,
            impure: false,
        };
        c.visit_expression(expr);
        !c.impure
    }
}

fn stmts_cannot_mutate_args(p: &Project<'_>, file: FileId, stmts: &[Statement<'_>]) -> bool {
    for stmt in stmts {
        match stmt {
            Statement::EmptyStatement(_) => {}
            Statement::ReturnStatement(r) => {
                if r.argument.is_some() {
                    return false;
                }
            }
            Statement::ThrowStatement(t) => {
                if expr_uses_this_or_mutates(&t.argument) || expr_may_mutate_or_call(&t.argument) {
                    return false;
                }
            }
            Statement::BlockStatement(b) => {
                if !stmts_cannot_mutate_args(p, file, &b.body) {
                    return false;
                }
            }
            Statement::IfStatement(i) => {
                if expr_uses_this_or_mutates(&i.test)
                    || expr_may_mutate_or_call(&i.test)
                    || !stmts_cannot_mutate_args(p, file, std::slice::from_ref(&i.consequent))
                    || i.alternate.as_ref().is_some_and(|alt| {
                        !stmts_cannot_mutate_args(p, file, std::slice::from_ref(alt))
                    })
                {
                    return false;
                }
            }
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
                        return false;
                    }
                    if let Some(init) = &d.init
                        && expr_may_mutate_or_call(init)
                    {
                        return false;
                    }
                }
            }
            Statement::ExpressionStatement(es) => match strip_parens(&es.expression) {
                Expression::AssignmentExpression(a) => {
                    let AssignmentTarget::StaticMemberExpression(m) = &a.left else {
                        return false;
                    };
                    if !matches!(strip_parens(&m.object), Expression::ThisExpression(_))
                        || expr_may_mutate_or_call(&a.right)
                    {
                        return false;
                    }
                }
                Expression::CallExpression(c)
                    if matches!(strip_parens(&c.callee), Expression::Super(_)) =>
                {
                    if c.arguments
                        .iter()
                        .any(|a| a.as_expression().is_none_or(expr_may_mutate_or_call))
                    {
                        return false;
                    }
                }
                Expression::CallExpression(c) if is_object_assign(p, file, c) => {
                    let Some(target) = c.arguments.first().and_then(Argument::as_expression) else {
                        return false;
                    };
                    if !matches!(strip_parens(target), Expression::ThisExpression(_))
                        || c.arguments
                            .iter()
                            .skip(1)
                            .any(|a| a.as_expression().is_none_or(expr_may_mutate_or_call))
                    {
                        return false;
                    }
                }
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

// =============================================================================
// Pure AST helpers
// =============================================================================

fn union_payload_keys<'a>(
    a: PayloadKeys<'a>,
    b: PayloadKeys<'a>,
    rel_names: &HashSet<&str>,
) -> PayloadKeys<'a> {
    let (
        PayloadKeys::Bounded {
            keys: mut ka,
            explicit: ea,
        },
        PayloadKeys::Bounded {
            keys: kb,
            explicit: eb,
        },
    ) = (a, b)
    else {
        return PayloadKeys::Unknown;
    };
    ka.extend(kb);
    // If either branch has an explicit relation property, fail closed unless
    // both branches agree (simplest and 100% sound: any explicit relation prop
    // in a conditional union falls back to `Unknown`).
    if ea.iter().any(|(k, ..)| rel_names.contains(k.as_str()))
        || eb.iter().any(|(k, ..)| rel_names.contains(k.as_str()))
    {
        return PayloadKeys::Unknown;
    }
    PayloadKeys::Bounded {
        keys: ka,
        explicit: Vec::new(),
    }
}

fn find_method_by_func<'a>(
    class: &'a Class<'a>,
    func_ptr: usize,
) -> Option<&'a MethodDefinition<'a>> {
    class.body.body.iter().find_map(|el| match el {
        ClassElement::MethodDefinition(m) if std::ptr::from_ref(&*m.value) as usize == func_ptr => {
            Some(&**m)
        }
        _ => None,
    })
}

/// Finds `sym`'s parameter index on the EXACT function/arrow identified by
/// `func_ptr`, requiring no default initializer, no rest parameter, and plain
/// identifier parameters up to `sym`.
fn find_direct_param_index(sem: &Semantic<'_>, func_ptr: usize, sym: SymbolId) -> Option<usize> {
    let decl = sem.scoping().symbol_declaration(sym);
    let nodes = sem.nodes();
    let mut cur = decl;
    for _ in 0..6 {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            break;
        }
        let params = match nodes.kind(parent) {
            AstKind::Function(f) if std::ptr::from_ref(f) as usize == func_ptr => &f.params,
            AstKind::ArrowFunctionExpression(a) if std::ptr::from_ref(a) as usize == func_ptr => {
                &a.params
            }
            _ => {
                cur = parent;
                continue;
            }
        };
        if params.rest.is_some() {
            return None;
        }
        for (i, p) in params.items.iter().enumerate() {
            if let Some(id) = p.pattern.get_binding_identifier()
                && id.symbol_id.get() == Some(sym)
            {
                if p.initializer.is_some() {
                    return None;
                }
                return Some(i);
            }
        }
        return None;
    }
    None
}

/// Whether any file in the project calls `.bind(...)`, which can shift argument
/// positions when tracing parameters across call frames.
fn project_uses_function_bind(p: &Project<'_>) -> bool {
    for source in &p.files {
        if !source.text.contains("bind") {
            continue;
        }
        for node in source.semantic.nodes().iter() {
            if let AstKind::CallExpression(c) = node.kind()
                && strip_parens(&c.callee)
                    .as_member_expression()
                    .is_some_and(|m| prop_name(m) == Some("bind"))
            {
                return true;
            }
        }
    }
    false
}

/// Returns the UNIQUE `CallExpression` in `file` starting at `loc`.
/// Fails closed (`None`) if zero or more than one `CallExpression` share
/// `span.start` (e.g. chained `externalMutate(dto, svc).save(dto)`!).
fn find_call_at_loc<'a>(
    p: &Project<'a>,
    file: FileId,
    loc: &Loc,
) -> Option<&'a CallExpression<'a>> {
    let mut found: Option<&'a CallExpression<'a>> = None;
    for node in p.files[file].semantic.nodes().iter() {
        if let AstKind::CallExpression(call) = node.kind()
            && p.loc(file, call.span.start) == *loc
        {
            if found.is_some() {
                return None;
            }
            found = Some(call);
        }
    }
    found
}

fn parse_validate_nested_each(args: &[Argument<'_>]) -> Option<bool> {
    match args {
        [] => Some(false),
        [arg] => {
            let Expression::ObjectExpression(obj) = strip_parens(arg.as_expression()?) else {
                return None;
            };
            let mut each = false;
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                match key_name(&p.key).as_deref() {
                    Some("each") => match strip_parens(&p.value) {
                        Expression::BooleanLiteral(b) => each = b.value,
                        _ => return None,
                    },
                    Some("message") => {}
                    // Reject `groups`, `always`, `context`, or any unknown option.
                    _ => return None,
                }
            }
            Some(each)
        }
        _ => None,
    }
}

/// Checks whether any project file uses meta-programming or prototype-tampering
/// channels: `eval`, `Function`, `with`, `Proxy`, `Reflect`, unshadowed
/// `globalThis`/`global`/`window`, `.constructor` member reads, or
/// `getPrototypeOf`/`setPrototypeOf`/`defineProperty`/`defineProperties`/
/// `__defineGetter__`/`__defineSetter__`.
fn project_has_unsafe_meta(p: &Project<'_>) -> bool {
    const UNSAFE_MEMBERS: &[&str] = &[
        "eval",
        "Function",
        "Proxy",
        "Reflect",
        "constructor",
        "getPrototypeOf",
        "setPrototypeOf",
        "defineProperty",
        "defineProperties",
        "__defineGetter__",
        "__defineSetter__",
    ];
    struct MetaFinder<'s> {
        sem: &'s Semantic<'s>,
        unsafe_meta: bool,
    }
    impl<'a> Visit<'a> for MetaFinder<'_> {
        fn visit_with_statement(&mut self, _: &oxc_ast::ast::WithStatement<'a>) {
            self.unsafe_meta = true;
        }
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            if self.unsafe_meta {
                return;
            }
            if matches!(
                it.name.as_str(),
                "eval" | "Function" | "Proxy" | "Reflect" | "globalThis" | "global" | "window"
            ) {
                let unshadowed = it
                    .reference_id
                    .get()
                    .is_some_and(|r| self.sem.scoping().get_reference(r).symbol_id().is_none());
                if unshadowed {
                    self.unsafe_meta = true;
                }
            }
        }
        fn visit_static_member_expression(
            &mut self,
            it: &oxc_ast::ast::StaticMemberExpression<'a>,
        ) {
            if self.unsafe_meta {
                return;
            }
            if UNSAFE_MEMBERS.contains(&it.property.name.as_str()) {
                self.unsafe_meta = true;
                return;
            }
            walk::walk_static_member_expression(self, it);
        }
        fn visit_computed_member_expression(
            &mut self,
            it: &oxc_ast::ast::ComputedMemberExpression<'a>,
        ) {
            if self.unsafe_meta {
                return;
            }
            if let Expression::StringLiteral(s) = strip_parens(&it.expression)
                && s.value
                    .as_str()
                    .is_some_and(|v| UNSAFE_MEMBERS.contains(&v))
            {
                self.unsafe_meta = true;
                return;
            }
            walk::walk_computed_member_expression(self, it);
        }
    }
    for source in &p.files {
        let t = source.text;
        if !t.contains("eval")
            && !t.contains("Function")
            && !t.contains("Proxy")
            && !t.contains("Reflect")
            && !t.contains("with")
            && !t.contains("globalThis")
            && !t.contains("global")
            && !t.contains("window")
            && !t.contains("constructor")
            && !t.contains("PrototypeOf")
            && !t.contains("definePropert")
            && !t.contains("__define")
        {
            continue;
        }
        let mut finder = MetaFinder {
            sem: &source.semantic,
            unsafe_meta: false,
        };
        finder.visit_program(source.program);
        if finder.unsafe_meta {
            return true;
        }
    }
    false
}

/// Returns `true` if `stmt` between `NestFactory.create(...)` and
/// `app.useGlobalPipes(...)` could start listening/init, exit early, branch
/// conditionally, or alias/pass `app` (anything other than a direct benign
/// `app.<configMethod>(...)` call where `app_sym` appears ONLY as the receiver).
fn stmt_is_bootstrap_boundary(sem: &Semantic<'_>, stmt: &Statement<'_>, app_sym: SymbolId) -> bool {
    match stmt {
        Statement::ReturnStatement(_)
        | Statement::ThrowStatement(_)
        | Statement::IfStatement(_)
        | Statement::ForStatement(_)
        | Statement::ForInStatement(_)
        | Statement::ForOfStatement(_)
        | Statement::WhileStatement(_)
        | Statement::DoWhileStatement(_)
        | Statement::SwitchStatement(_)
        | Statement::TryStatement(_) => return true,
        _ => {}
    }
    // Check if `stmt` is a direct top-level `(await) app.<method>(...)` where
    // `<method>` is not `listen`/`init`/`startAllMicroservices`. If so, record
    // the exact receiver identifier span as the ONLY permitted `app_sym` use.
    let allowed_receiver_span: Option<Span> = match stmt {
        Statement::ExpressionStatement(es) => {
            let expr = match strip_parens(&es.expression) {
                Expression::AwaitExpression(a) => strip_parens(&a.argument),
                other => other,
            };
            if let Expression::CallExpression(call) = expr
                && let Some(m) = strip_parens(&call.callee).as_member_expression()
                && !matches!(
                    prop_name(m),
                    Some("listen" | "init" | "startAllMicroservices") | None
                )
                && let Expression::Identifier(id) = strip_parens(m.object())
                && id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                    == Some(app_sym)
            {
                Some(id.span)
            } else {
                None
            }
        }
        _ => None,
    };

    struct Finder<'s> {
        sem: &'s Semantic<'s>,
        app_sym: SymbolId,
        allowed_span: Option<Span>,
        boundary: bool,
    }
    impl<'a> Visit<'a> for Finder<'_> {
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            if self.boundary {
                return;
            }
            let is_app = it
                .reference_id
                .get()
                .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                == Some(self.app_sym);
            if is_app && self.allowed_span != Some(it.span) {
                self.boundary = true;
            }
        }
    }
    let mut f = Finder {
        sem,
        app_sym,
        allowed_span: allowed_receiver_span,
        boundary: false,
    };
    f.visit_statement(stmt);
    f.boundary
}

/// Resolves `sym` in `file` to its non-type-only import `(target_file, exported_name)`.
/// Returns `None` for `import type` or `import { type X }`.
fn find_value_import_target(
    p: &Project<'_>,
    file: FileId,
    sym: SymbolId,
) -> Option<(FileId, String)> {
    let source = &p.files[file];
    for stmt in &source.program.body {
        let Statement::ImportDeclaration(decl) = stmt else {
            continue;
        };
        if decl.import_kind.is_type() {
            continue;
        }
        let Some(specs) = &decl.specifiers else {
            continue;
        };
        for spec in specs {
            match spec {
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    if s.local.symbol_id.get() == Some(sym) {
                        if s.import_kind.is_type() {
                            return None;
                        }
                        let target = p.resolve(file, decl.source.value.as_str()?)?;
                        return Some((target, s.imported.name().to_string()));
                    }
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    if s.local.symbol_id.get() == Some(sym) {
                        let target = p.resolve(file, decl.source.value.as_str()?)?;
                        return Some((target, "default".to_owned()));
                    }
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {}
            }
        }
    }
    None
}

/// Checks whether the project's `tsconfig.json` (following `"extends"` up to 8
/// hops) enables BOTH `experimentalDecorators: true` AND
/// `emitDecoratorMetadata: true` (required for NestJS `ValidationPipe` to read
/// `design:paramtypes` on `@Body()` DTO classes).
fn tsconfig_enables_decorator_metadata(root: &Path) -> bool {
    let mut cur = root.join("tsconfig.json");
    let mut experimental: Option<bool> = None;
    let mut emit_meta: Option<bool> = None;
    let mut visited: HashSet<PathBuf> = HashSet::new();

    for _ in 0..8 {
        let Ok(canon) = std::fs::canonicalize(&cur) else {
            break;
        };
        if !visited.insert(canon.clone()) {
            break;
        }
        let Ok(raw) = std::fs::read_to_string(&canon) else {
            break;
        };
        let cleaned = strip_jsonc(&raw);
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
            return false;
        };
        if let Some(co) = val.get("compilerOptions").and_then(|v| v.as_object()) {
            if experimental.is_none()
                && let Some(b) = co.get("experimentalDecorators").and_then(|v| v.as_bool())
            {
                experimental = Some(b);
            }
            if emit_meta.is_none()
                && let Some(b) = co.get("emitDecoratorMetadata").and_then(|v| v.as_bool())
            {
                emit_meta = Some(b);
            }
        }
        if experimental.is_some() && emit_meta.is_some() {
            break;
        }
        let Some(ext) = val.get("extends").and_then(|v| v.as_str()) else {
            break;
        };
        let Some(dir) = canon.parent() else {
            break;
        };
        let mut next = dir.join(ext);
        if !next.exists() && next.extension().is_none() {
            next.set_extension("json");
        }
        cur = next;
    }
    experimental == Some(true) && emit_meta == Some(true)
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing
/// commas before `}` / `]` so `serde_json` can parse `tsconfig.json`.
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            let ch = bytes[i] as char;
            no_comments.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                no_comments.push(bytes[i] as char);
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            no_comments.push('"');
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            no_comments.push(ch);
            i += ch.len_utf8();
        }
    }
    // Strip trailing commas before `}` or `]`.
    let mut out = String::with_capacity(no_comments.len());
    let chars: Vec<char> = no_comments.chars().collect();
    let mut j = 0;
    in_str = false;
    while j < chars.len() {
        let c = chars[j];
        if in_str {
            out.push(c);
            if c == '\\' && j + 1 < chars.len() {
                j += 1;
                out.push(chars[j]);
            } else if c == '"' {
                in_str = false;
            }
            j += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            j += 1;
            continue;
        }
        if c == ',' {
            let mut k = j + 1;
            while k < chars.len() && chars[k].is_whitespace() {
                k += 1;
            }
            if k < chars.len() && matches!(chars[k], '}' | ']') {
                j += 1;
                continue;
            }
        }
        out.push(c);
        j += 1;
    }
    out
}

/// Strict allowlist of side-effect-free built-in `class-validator` decorators
/// (explicitly excluding `@Validate`, `@ValidateBy`, `@ValidateIf`, and any
/// custom/unknown decorator that could run user code post-whitelist).
fn is_safe_class_validator_decorator(name: &str) -> bool {
    matches!(
        name,
        "IsDefined"
            | "IsOptional"
            | "Allow"
            | "IsString"
            | "IsNumber"
            | "IsInt"
            | "IsBoolean"
            | "IsDate"
            | "IsDateString"
            | "IsArray"
            | "IsEnum"
            | "IsUUID"
            | "IsEmail"
            | "IsUrl"
            | "IsNotEmpty"
            | "IsEmpty"
            | "Min"
            | "Max"
            | "MinLength"
            | "MaxLength"
            | "Length"
            | "ArrayMinSize"
            | "ArrayMaxSize"
            | "ArrayNotEmpty"
            | "ArrayUnique"
            | "IsPositive"
            | "IsNegative"
            | "IsIn"
            | "IsNotIn"
            | "IsObject"
            | "IsNumberString"
            | "IsBooleanString"
            | "IsAlpha"
            | "IsAlphanumeric"
            | "IsAscii"
            | "IsDecimal"
            | "IsHexColor"
            | "IsISO8601"
            | "IsJSON"
            | "IsJWT"
            | "IsLatLong"
            | "IsLowercase"
            | "IsUppercase"
            | "IsPhoneNumber"
            | "IsPostalCode"
            | "IsPort"
            | "IsSemVer"
            | "Matches"
            | "Contains"
            | "NotContains"
            | "Equals"
            | "NotEquals"
    )
}

/// Ensures arguments to a built-in `class-validator` decorator contain no
/// callbacks, calls, spreads, or `groups`/`always`/`context` options.
fn validator_args_are_safe(args: &[Argument<'_>]) -> bool {
    struct ArgCheck(bool);
    impl<'a> Visit<'a> for ArgCheck {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {
            self.0 = true;
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
            self.0 = true;
        }
        fn visit_call_expression(&mut self, _: &CallExpression<'a>) {
            self.0 = true;
        }
        fn visit_new_expression(&mut self, _: &NewExpression<'a>) {
            self.0 = true;
        }
        fn visit_spread_element(&mut self, _: &oxc_ast::ast::SpreadElement<'a>) {
            self.0 = true;
        }
        fn visit_object_property(&mut self, it: &oxc_ast::ast::ObjectProperty<'a>) {
            if matches!(
                key_name(&it.key).as_deref(),
                Some("groups" | "always" | "context")
            ) {
                self.0 = true;
                return;
            }
            walk::walk_object_property(self, it);
        }
    }
    for arg in args {
        let Some(e) = arg.as_expression() else {
            return false;
        };
        let mut c = ArgCheck(false);
        c.visit_expression(e);
        if c.0 {
            return false;
        }
    }
    true
}

fn pattern_has_default(pat: &BindingPattern<'_>) -> bool {
    struct Check(bool);
    impl<'a> Visit<'a> for Check {
        fn visit_assignment_pattern(&mut self, _: &oxc_ast::ast::AssignmentPattern<'a>) {
            self.0 = true;
        }
    }
    let mut c = Check(false);
    c.visit_binding_pattern(pat);
    c.0
}

fn unconditional_use_global_pipes<'a>(
    sem: &Semantic<'a>,
    stmt: &'a Statement<'a>,
    app_sym: SymbolId,
) -> Option<&'a CallExpression<'a>> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let expr = match strip_parens(&es.expression) {
        Expression::AwaitExpression(a) => strip_parens(&a.argument),
        other => other,
    };
    let Expression::CallExpression(call) = expr else {
        return None;
    };
    call_is_method_on_sym(sem, call, app_sym, "useGlobalPipes").then_some(call)
}

fn call_is_method_on_sym(
    sem: &Semantic<'_>,
    call: &CallExpression<'_>,
    sym: SymbolId,
    method: &str,
) -> bool {
    let Some(m) = strip_parens(&call.callee).as_member_expression() else {
        return false;
    };
    if prop_name(m) != Some(method) {
        return false;
    }
    let Expression::Identifier(id) = strip_parens(m.object()) else {
        return false;
    };
    id.reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
        == Some(sym)
}

fn is_global_static_method(
    p: &Project<'_>,
    file: FileId,
    call: &CallExpression<'_>,
    obj: &str,
    method: &str,
) -> bool {
    let Some(m) = strip_parens(&call.callee).as_member_expression() else {
        return false;
    };
    if prop_name(m) != Some(method) {
        return false;
    }
    let Expression::Identifier(id) = strip_parens(m.object()) else {
        return false;
    };
    if id.name != obj {
        return false;
    }
    id.reference_id.get().is_some_and(|r| {
        p.files[file]
            .semantic
            .scoping()
            .get_reference(r)
            .symbol_id()
            .is_none()
    })
}

fn is_object_freeze(p: &Project<'_>, file: FileId, call: &CallExpression<'_>) -> bool {
    is_global_static_method(p, file, call, "Object", "freeze")
}

fn is_object_assign(p: &Project<'_>, file: FileId, call: &CallExpression<'_>) -> bool {
    is_global_static_method(p, file, call, "Object", "assign")
}

fn is_array_is_array(p: &Project<'_>, file: FileId, call: &CallExpression<'_>) -> bool {
    is_global_static_method(p, file, call, "Array", "isArray")
}

fn expr_uses_this(e: &Expression<'_>) -> bool {
    struct Check(bool);
    impl<'a> Visit<'a> for Check {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.0 = true;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.0 = true;
        }
    }
    let mut c = Check(false);
    c.visit_expression(e);
    c.0
}

fn expr_may_mutate_or_call(e: &Expression<'_>) -> bool {
    struct Check(bool);
    impl<'a> Visit<'a> for Check {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {
            self.0 = true;
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
            self.0 = true;
        }
        fn visit_class(&mut self, _: &Class<'a>) {
            self.0 = true;
        }
        fn visit_object_property_kind(&mut self, it: &ObjectPropertyKind<'a>) {
            if matches!(it, ObjectPropertyKind::MethodProperty(_)) {
                self.0 = true;
                return;
            }
            walk::walk_object_property_kind(self, it);
        }
        fn visit_expression(&mut self, it: &Expression<'a>) {
            if self.0 {
                return;
            }
            if matches!(
                it,
                Expression::CallExpression(_)
                    | Expression::NewExpression(_)
                    | Expression::AssignmentExpression(_)
                    | Expression::UpdateExpression(_)
                    | Expression::AwaitExpression(_)
                    | Expression::TaggedTemplateExpression(_)
                    | Expression::YieldExpression(_)
                    | Expression::Super(_)
            ) {
                self.0 = true;
                return;
            }
            if let Expression::UnaryExpression(u) = it
                && u.operator == oxc_ast::ast::UnaryOperator::Delete
            {
                self.0 = true;
                return;
            }
            walk::walk_expression(self, it);
        }
    }
    let mut c = Check(false);
    c.visit_expression(e);
    c.0
}

fn expr_uses_this_or_mutates(e: &Expression<'_>) -> bool {
    struct Check(bool);
    impl<'a> Visit<'a> for Check {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {
            self.0 = true;
        }
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {
            self.0 = true;
        }
        fn visit_class(&mut self, _: &Class<'a>) {
            self.0 = true;
        }
        fn visit_object_property_kind(&mut self, it: &ObjectPropertyKind<'a>) {
            if matches!(it, ObjectPropertyKind::MethodProperty(_)) {
                self.0 = true;
                return;
            }
            walk::walk_object_property_kind(self, it);
        }
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.0 = true;
        }
        fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
            self.0 = true;
        }
        fn visit_assignment_expression(&mut self, _: &oxc_ast::ast::AssignmentExpression<'a>) {
            self.0 = true;
        }
        fn visit_update_expression(&mut self, _: &oxc_ast::ast::UpdateExpression<'a>) {
            self.0 = true;
        }
        fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
            if it.operator == oxc_ast::ast::UnaryOperator::Delete {
                self.0 = true;
                return;
            }
            walk::walk_unary_expression(self, it);
        }
    }
    let mut c = Check(false);
    c.visit_expression(e);
    c.0
}

/// Collects all returned expressions from a pure block body (straight-line
/// `const` declarations + `if/else` + `throw` + `return expr;`, no loops, no
/// calls/mutations, no fallthrough without `return`).
///
/// Returns:
/// - `None` if ANY statement is impure or unsupported (must fail closed
///   immediately — never swallowed by an enclosing `if` or block!),
/// - `Some(true)` if pure AND every path exits via `return`/`throw`,
/// - `Some(false)` if pure AND control may fall through.
fn collect_pure_returns<'a>(
    stmts: &'a [Statement<'a>],
    out: &mut Vec<&'a Expression<'a>>,
) -> Option<bool> {
    let mut always_exits = false;
    for stmt in stmts {
        match stmt {
            Statement::EmptyStatement(_) => {}
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
                        return None;
                    }
                    if let Some(init) = &d.init
                        && (expr_uses_this_or_mutates(init) || expr_may_mutate_or_call(init))
                    {
                        return None;
                    }
                }
            }
            Statement::ReturnStatement(r) => {
                let arg = r.argument.as_ref()?;
                out.push(arg);
                always_exits = true;
                break;
            }
            Statement::ThrowStatement(t) => {
                if expr_uses_this_or_mutates(&t.argument) || expr_may_mutate_or_call(&t.argument) {
                    return None;
                }
                always_exits = true;
                break;
            }
            Statement::BlockStatement(b) => {
                if collect_pure_returns(&b.body, out)? {
                    always_exits = true;
                    break;
                }
            }
            Statement::IfStatement(i) => {
                if expr_uses_this_or_mutates(&i.test) || expr_may_mutate_or_call(&i.test) {
                    return None;
                }
                let then_exits = collect_pure_returns(std::slice::from_ref(&i.consequent), out)?;
                let else_exits = match &i.alternate {
                    Some(alt) => collect_pure_returns(std::slice::from_ref(alt), out)?,
                    None => false,
                };
                if then_exits && else_exits {
                    always_exits = true;
                    break;
                }
            }
            _ => return None,
        }
    }
    Some(always_exits)
}

fn enclosing_fn_node(sem: &Semantic<'_>, mut node: NodeId) -> Option<NodeId> {
    let nodes = sem.nodes();
    for _ in 0..64 {
        let parent = nodes.parent_id(node);
        if parent == node {
            return None;
        }
        match nodes.kind(parent) {
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => return Some(parent),
            _ => node = parent,
        }
    }
    None
}

fn is_inside_pure_array_cb(sem: &Semantic<'_>, node: NodeId, target_fn: Option<NodeId>) -> bool {
    let Some(cb_fn) = enclosing_fn_node(sem, node) else {
        return false;
    };
    let nodes = sem.nodes();
    let (_, parent) = skip_transparent_parents(sem, cb_fn);
    let AstKind::CallExpression(call) = nodes.kind(parent) else {
        return false;
    };
    let Some(m) = strip_parens(&call.callee).as_member_expression() else {
        return false;
    };
    if !matches!(prop_name(m), Some("map" | "filter")) {
        return false;
    }
    enclosing_fn_node(sem, parent) == target_fn
}

fn skip_transparent_parents(sem: &Semantic<'_>, mut node: NodeId) -> (NodeId, NodeId) {
    let nodes = sem.nodes();
    loop {
        let parent = nodes.parent_id(node);
        if parent == node {
            return (node, node);
        }
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::TSInstantiationExpression(_)
            | AstKind::ChainExpression(_) => {
                node = parent;
            }
            _ => return (node, parent),
        }
    }
}
