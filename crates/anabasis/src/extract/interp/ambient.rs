//! Transaction wrappers, ambient `AsyncLocalStorage` stores, after-commit
//! hooks, and the AST shape checks that validate them.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, AssignmentOperator, AssignmentTarget,
    BinaryOperator, BindingPattern, CallExpression, ChainElement, ClassElement, Expression,
    IdentifierReference, MethodDefinition, MethodDefinitionKind, ObjectPropertyKind, Statement,
    StaticMemberExpression, TSAccessibility, UnaryOperator, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

use super::super::ops::{self, IOp};
use super::super::value::{ClassRef, Func, FuncKind, Handle, Value};
use super::super::{BindKind, Extractor, Frame};
use super::call::func_params;
use super::{chain_opaque, key_name, prop_name, strip_parens};
use crate::adapter::table::TableAccess;
use crate::ir::Isolation;
use crate::project::{Export, FileId, ImportName};

impl<'p, 'a> Extractor<'p, 'a> {
    /// The configured transaction wrapper this function is, if any.
    pub(super) fn wrapper_name(&self, name: Option<&str>) -> Option<String> {
        let name = name?;
        let last = name.rsplit('.').next().unwrap_or(name);
        self.p
            .config
            .transactions
            .wrappers
            .iter()
            .find(|w| w.as_str() == name || w.as_str() == last)
            .cloned()
    }
    /// Inlines a configured wrapper, then files the transaction it opened
    /// under the wrapper's call site.
    pub(super) fn wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        func: Rc<Func<'a>>,
        wrapper: String,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        if let Some((at, work, arity)) = self.ambient_callback(&args) {
            match arity {
                CallbackArity::Zero => {
                    let Some((store, tx_open)) =
                        self.ambient_shape_ok(&func, func.bound.len() + at)
                    else {
                        return self.ambient_shape_havoc(call, &func, &wrapper);
                    };
                    return self
                        .ambient_wrapper_call(call, &func, args, &work, wrapper, store, tx_open);
                }
                CallbackArity::One => {
                    if let Some((store, tx_open)) =
                        self.ambient_shape_ok(&func, func.bound.len() + at)
                    {
                        if store.passes_tx {
                            return self.ambient_wrapper_call(
                                call, &func, args, &work, wrapper, store, tx_open,
                            );
                        }
                        // Wrapper invokes `work()` with 0 args while caller
                        // expects `(tx)`: fail closed rather than binding `tx`.
                        return self.ambient_shape_havoc(call, &func, &wrapper);
                    }
                    if self.is_ambient_wrapper_candidate(&func) {
                        return self.ambient_shape_havoc(call, &func, &wrapper);
                    }
                }
                CallbackArity::Other => {
                    if self.is_ambient_wrapper_candidate(&func) {
                        return self.ambient_shape_havoc(call, &func, &wrapper);
                    }
                }
            }
        } else if !self.p.config.transactions.ambient.is_empty()
            && self.is_ambient_wrapper_candidate(&func)
        {
            return self.ambient_shape_havoc(call, &func, &wrapper);
        }
        let start = self.block.len();
        let value = self.call_func(&func, args, call.span);
        let site = self.site(call.span);
        let opened: Vec<usize> = (start..self.block.len())
            .filter(|&i| matches!(self.block[i], IOp::Tx { .. }))
            .collect();
        if let [index] = opened.as_slice()
            && let IOp::Tx {
                site: tx_site,
                wrapper: tx_wrapper,
                ..
            } = &mut self.block[*index]
        {
            *tx_site = site;
            *tx_wrapper = Some(wrapper);
        }
        value
    }

    fn ambient_shape_havoc(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        wrapper: &str,
    ) -> Value<'a> {
        self.mark_arg_sites(&call.arguments);
        self.mark_value_sites(&Value::Func(func.clone()));
        for init in func_params(func.kind)
            .items
            .iter()
            .filter_map(|p| p.initializer.as_deref())
        {
            self.mark_sites(init);
        }
        self.havoc_all(
            call.span,
            format!("the ambient wrapper `{wrapper}` is not `if (store.getStore()) return work(); return client.<open a transaction>((tx) => store.run(tx, work), options);`, nor that with a context `{{ client: tx, queue }}` and the queue's hooks run after the commit: anything may happen to tracked rows here"),
        );
        Value::Unknown
    }

    /// Whether `func` looks like an ambient wrapper (declared on an ambient
    /// client subclass, called on `Handle::Ambient`, or mentioning `super.`,
    /// `getStore`, or `AsyncLocalStorage`): a `(tx) => ...` call to such a
    /// wrapper that fails `ambient_shape_ok` must fail closed instead of
    /// falling through to non-ambient inlining.
    fn is_ambient_wrapper_candidate(&self, func: &Rc<Func<'a>>) -> bool {
        if matches!(func.this, Value::Db(Handle::Ambient)) {
            return true;
        }
        if func.home.is_some_and(|c| {
            c.class.id.as_ref().is_some_and(|id| {
                self.p
                    .config
                    .transactions
                    .ambient
                    .iter()
                    .any(|a| a == id.name.as_str())
            })
        }) {
            return true;
        }
        let mut scan = AmbientHintScan { found: false };
        match func.kind {
            FuncKind::Function(f) => {
                if let Some(b) = &f.body {
                    for s in &b.statements {
                        scan.visit_statement(s);
                    }
                }
            }
            FuncKind::Arrow(a) => match &a.body {
                ArrowFunctionBody::FunctionBody(b) => {
                    for s in &b.statements {
                        scan.visit_statement(s);
                    }
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        scan.visit_expression(e);
                    }
                }
            },
        }
        scan.found
    }

    /// The callback of a call to a configured wrapper when the project names
    /// ambient clients: accepts `() => ...` (ambient-only) and `(tx) => ...`
    /// (ambient wrapper that also forwards `tx`, #213).
    fn ambient_callback(&self, args: &[Value<'a>]) -> Option<(usize, Rc<Func<'a>>, CallbackArity)> {
        if self.p.config.transactions.ambient.is_empty() {
            return None;
        }
        args.iter().enumerate().find_map(|(i, a)| match a {
            Value::Func(f) => {
                if matches!(f.kind, FuncKind::Function(fn_ast) if fn_ast.generator) {
                    return Some((i, f.clone(), CallbackArity::Other));
                }
                let params = func_params(f.kind);
                let arity = if params.rest.is_none() && params.items.is_empty() {
                    CallbackArity::Zero
                } else if params.rest.is_none() && params.items.len() == 1 {
                    CallbackArity::One
                } else {
                    CallbackArity::Other
                };
                Some((i, f.clone(), arity))
            }
            _ => None,
        })
    }

    /// Whether `class` is a verified `AsyncLocalStorage` ambient store helper
    /// class whose static method `key` is untouched by static/dynamic writes
    /// (allowing `TxContext.hasTransaction()` / `getStore()` to resolve
    /// cleanly even outside an active transaction, e.g. in `afterCommit` hooks).
    pub(super) fn is_verified_ambient_store_class_method(
        &mut self,
        class: ClassRef<'a>,
        key: &str,
    ) -> bool {
        if self.p.config.transactions.ambient.is_empty()
            || self.ambient_pending.is_some()
            || self.pure > 0
            || self.writes.symbol_tampered
            || self.writes.writes_dynamic()
            || self.writes.writes_prop_or_field_static(key)
            || self.writes.accessor(key)
        {
            return false;
        }
        let Some(class_sym) = class.class.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            return false;
        };
        let Some(field) = self.find_store_field_name(class.file, class.class) else {
            return false;
        };
        let Some(info) = self.classify_store_class(class.file, class_sym, class.class, &field)
        else {
            return false;
        };
        if matches!(info.helpers.get(key), Some(StoreHelperKind::Run { .. })) {
            return false;
        }
        let owner = (class.file, class_sym);
        for i in 0..self.classes.all.len() {
            let c = self.classes.all[i];
            let name_matches = c.class.id.as_ref().is_some_and(|id| {
                self.p
                    .config
                    .transactions
                    .ambient
                    .iter()
                    .any(|a| a == id.name.as_str())
            });
            if name_matches
                && self.extends_client(c)
                && self.proxy_store_is_sound(owner, Some(&field), Some(&info), c)
            {
                return true;
            }
        }
        false
    }

    /// Whether `class` is the helper class holding the active ambient
    /// transaction's verified `AsyncLocalStorage` store (already audited via
    /// `module_references` as unmutated and unescaped).
    pub(super) fn is_active_ambient_store_class(&self, class: ClassRef<'a>) -> bool {
        let Some((store, _)) = &self.ambient_ctx else {
            return false;
        };
        if store.store.field.is_none() {
            return false;
        }
        let Some(sym) = class.class.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            return false;
        };
        store.store.owner == (class.file, sym)
    }

    /// Checks that an `AsyncLocalStorage` binding or helper class `owner` used
    /// inside `client_class`'s constructor `Proxy` `get` trap is unmutated,
    /// cannot be poisoned via `enterWith` or external `.run(...)`, and only
    /// calls `.run(...)` inside configured wrapper methods on `client_class`.
    fn proxy_store_is_sound(
        &self,
        owner: (FileId, SymbolId),
        field: Option<&str>,
        class_info: Option<&StoreClassInfo>,
        client_class: ClassRef<'a>,
    ) -> bool {
        if self.is_mutated(owner.0, owner.1) {
            return false;
        }
        let wrapper_spans: Vec<Span> = client_class
            .class
            .body
            .body
            .iter()
            .filter_map(|elem| {
                let ClassElement::MethodDefinition(m) = elem else {
                    return None;
                };
                let name = m.key.static_name()?;
                let name = name.as_str()?;
                let full = format!("{}.{name}", client_class.name());
                self.wrapper_name(Some(&full)).map(|_| m.span)
            })
            .collect();
        if wrapper_spans.is_empty() {
            return false;
        }
        let Some(refs) = self.module_references(owner.0, owner.1) else {
            return false;
        };
        let owner_class_span = class_decl(&self.p.files[owner.0].semantic, owner.1).map(|c| c.span);
        let run_keys = class_info.and_then(|info| {
            info.helpers.values().find_map(|h| match h {
                StoreHelperKind::Run { keys, .. } => keys.clone(),
                _ => None,
            })
        });
        let store_read_ok = |at: FileId, sem: &Semantic<'_>, call: NodeId, span: Span| {
            let inside_owner =
                at == owner.0 && owner_class_span.is_some_and(|s| s.contains_inclusive(span));
            let inside_wrapper =
                at == client_class.file && wrapper_spans.iter().any(|s| s.contains_inclusive(span));
            if inside_owner || inside_wrapper {
                return true;
            }
            match &run_keys {
                Some((ck, qk)) => context_use_ok(sem, call, ck, qk, 0),
                None => true,
            }
        };
        for (at, node) in refs {
            let sem = &self.p.files[at].semantic;
            let nodes = sem.nodes();
            let id_span = nodes.kind(node).span();
            let member = nodes.parent_id(node);
            let AstKind::StaticMemberExpression(m) = nodes.kind(member) else {
                return false;
            };
            if m.object.span() != id_span || is_member_mutated(sem, member) {
                return false;
            }
            match field {
                None => {
                    let call = nodes.parent_id(member);
                    let AstKind::CallExpression(c) = nodes.kind(call) else {
                        return false;
                    };
                    if c.callee.span() != m.span {
                        return false;
                    }
                    let ok = match m.property.name.as_str() {
                        "getStore" => c.arguments.is_empty(),
                        "run" => {
                            at == client_class.file
                                && wrapper_spans.iter().any(|s| s.contains_inclusive(c.span))
                        }
                        _ => false,
                    };
                    if !ok {
                        return false;
                    }
                }
                Some(f) if m.property.name == f => {
                    let outer = nodes.parent_id(member);
                    let AstKind::StaticMemberExpression(o) = nodes.kind(outer) else {
                        return false;
                    };
                    if o.object.span() != m.span || is_member_mutated(sem, outer) {
                        return false;
                    }
                    let call = nodes.parent_id(outer);
                    let AstKind::CallExpression(c) = nodes.kind(call) else {
                        return false;
                    };
                    if c.callee.span() != o.span {
                        return false;
                    }
                    let ok = match o.property.name.as_str() {
                        "getStore" => {
                            c.arguments.is_empty() && store_read_ok(at, sem, call, c.span)
                        }
                        "run" => {
                            (at == owner.0
                                && owner_class_span.is_some_and(|s| s.contains_inclusive(c.span)))
                                || (at == client_class.file
                                    && wrapper_spans.iter().any(|s| s.contains_inclusive(c.span)))
                        }
                        _ => false,
                    };
                    if !ok {
                        return false;
                    }
                }
                Some(_) => {
                    let Some(info) = class_info else {
                        return false;
                    };
                    let Some(helper) = info.helpers.get(m.property.name.as_str()) else {
                        return false;
                    };
                    match helper {
                        StoreHelperKind::GetStore => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return false;
                            };
                            if c.callee.span() != m.span
                                || !c.arguments.is_empty()
                                || !store_read_ok(at, sem, call, c.span)
                            {
                                return false;
                            }
                        }
                        StoreHelperKind::HasTransaction { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return false;
                            };
                            if c.callee.span() != m.span || !c.arguments.is_empty() {
                                return false;
                            }
                        }
                        StoreHelperKind::GetClient { .. } => {}
                        StoreHelperKind::AfterCommit { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return false;
                            };
                            if c.callee.span() != m.span
                                || c.arguments.len() != 1
                                || matches!(c.arguments[0], Argument::SpreadElement(_))
                            {
                                return false;
                            }
                        }
                        StoreHelperKind::Run { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return false;
                            };
                            if c.callee.span() != m.span
                                || at != client_class.file
                                || !wrapper_spans.iter().any(|s| s.contains_inclusive(c.span))
                            {
                                return false;
                            }
                        }
                    }
                }
            }
        }
        true
    }

    fn store_class_client_key(info: &StoreClassInfo) -> Option<String> {
        for helper in info.helpers.values() {
            match helper {
                StoreHelperKind::Run {
                    keys: Some((ck, _)),
                    ..
                } => return Some(ck.clone()),
                StoreHelperKind::GetClient { client_key } => return Some(client_key.clone()),
                _ => {}
            }
        }
        None
    }

    /// If `call` inside `client_class`'s constructor proxy is a verified 0-arg
    /// `getStore()` call on a sound `AsyncLocalStorage` store or helper class,
    /// returns `Some(expected_client_key)` (`Some(Some(k))` for a context object
    /// with client property `k`, `Some(None)` for a bare store).
    pub(super) fn verified_proxy_store_get_call(
        &self,
        file: FileId,
        client_class: ClassRef<'a>,
        call: &CallExpression<'a>,
    ) -> Option<Option<String>> {
        if !call.arguments.is_empty() || call.optional {
            return None;
        }
        let m = unwrap_static_member(&call.callee)?;
        match strip_parens(&m.object) {
            Expression::Identifier(id) => {
                let owner = self.declaration_through_barrels(file, id)?;
                let method = m.property.name.as_str();
                if let Some(class) = class_decl(&self.p.files[owner.0].semantic, owner.1) {
                    let field = self.find_store_field_name(owner.0, class)?;
                    let info = self.classify_store_class(owner.0, owner.1, class, &field)?;
                    if info.helpers.get(method) != Some(&StoreHelperKind::GetStore) {
                        return None;
                    }
                    if !self.proxy_store_is_sound(owner, Some(&field), Some(&info), client_class) {
                        return None;
                    }
                    return Some(Self::store_class_client_key(&info));
                }
                if method == "getStore"
                    && self
                        .store_decl_info(&StoreRef { owner, field: None })
                        .is_some()
                    && self.proxy_store_is_sound(owner, None, None, client_class)
                {
                    return Some(None);
                }
                None
            }
            Expression::StaticMemberExpression(f) if m.property.name == "getStore" => {
                let Expression::Identifier(id) = strip_parens(&f.object) else {
                    return None;
                };
                let owner = self.declaration_through_barrels(file, id)?;
                let field = f.property.name.as_str();
                let Some(Some(info)) = self.store_decl_info(&StoreRef {
                    owner,
                    field: Some(field.to_owned()),
                }) else {
                    return None;
                };
                if !self.proxy_store_is_sound(owner, Some(field), Some(&info), client_class) {
                    return None;
                }
                Some(Self::store_class_client_key(&info))
            }
            _ => None,
        }
    }

    /// Whether `call` inside `client_class`'s constructor proxy is a verified
    /// 0-arg `hasTransaction()` call on a sound `AsyncLocalStorage` helper class.
    pub(super) fn verified_proxy_store_has_tx_call(
        &self,
        file: FileId,
        client_class: ClassRef<'a>,
        call: &CallExpression<'a>,
    ) -> bool {
        if !call.arguments.is_empty() || call.optional {
            return false;
        }
        let Some(m) = unwrap_static_member(&call.callee) else {
            return false;
        };
        let Expression::Identifier(id) = strip_parens(&m.object) else {
            return false;
        };
        let Some(owner) = self.declaration_through_barrels(file, id) else {
            return false;
        };
        let Some(class) = class_decl(&self.p.files[owner.0].semantic, owner.1) else {
            return false;
        };
        let Some(field) = self.find_store_field_name(owner.0, class) else {
            return false;
        };
        let Some(info) = self.classify_store_class(owner.0, owner.1, class, &field) else {
            return false;
        };
        matches!(
            info.helpers.get(m.property.name.as_str()),
            Some(StoreHelperKind::HasTransaction { .. })
        ) && self.proxy_store_is_sound(owner, Some(&field), Some(&info), client_class)
    }

    /// Models reading a verified `GetClient` static getter on an
    /// `AsyncLocalStorage` store helper class (e.g. `TxContext.tx`):
    /// - inside the matching active ambient transaction -> `Handle::Tx(tx_id)`
    /// - outside any transaction (and not summarizing) when the store class is
    ///   verified sound (`proxy_store_is_sound` + `audit_runtime_base_imports`)
    ///   -> `Value::Undefined`
    /// - otherwise (inside a non-ambient `$transaction`, summarizing, another
    ///   ambient store, or unverified store) -> `Value::Reaching` (fail closed).
    pub(super) fn ambient_store_get_client(
        &mut self,
        class: ClassRef<'a>,
        key: &str,
    ) -> Option<Value<'a>> {
        let class_sym = class.class.id.as_ref()?.symbol_id.get()?;
        let field = self.find_store_field_name(class.file, class.class)?;
        let info = self.classify_store_class(class.file, class_sym, class.class, &field)?;
        let Some(StoreHelperKind::GetClient { client_key }) = info.helpers.get(key) else {
            return None;
        };
        let store_unwritten = !self.writes.symbol_tampered
            && !self.writes.writes_prop_or_accessor_static("getStore")
            && !self.writes.writes_prop_or_accessor_static("run")
            && !self.writes.writes_prop_or_field_static(key)
            && !self.writes.writes_prop_or_field_static(client_key)
            && self.audit_runtime_base_imports();
        if !store_unwritten {
            return Some(Value::Reaching(Rc::new(Vec::new())));
        }
        if let Some((store, tx_id)) = &self.ambient_ctx
            && store.store.owner == (class.file, class_sym)
            && store.store.field.as_deref() == Some(field.as_str())
            && store.client_key.as_deref() == Some(client_key.as_str())
        {
            return Some(Value::Db(Handle::Tx(*tx_id)));
        }
        if self.ambient.is_none()
            && self.ambient_ctx.is_none()
            && self.ambient_pending.is_none()
            && self.pure == 0
            && !self.p.config.transactions.ambient.is_empty()
        {
            let owner = (class.file, class_sym);
            for i in 0..self.classes.all.len() {
                let c = self.classes.all[i];
                let name_matches = c.class.id.as_ref().is_some_and(|id| {
                    self.p
                        .config
                        .transactions
                        .ambient
                        .iter()
                        .any(|a| a == id.name.as_str())
                });
                if name_matches
                    && self.extends_client(c)
                    && self.proxy_store_is_sound(owner, Some(&field), Some(&info), c)
                {
                    return Some(Value::Undefined);
                }
            }
        }
        Some(Value::Reaching(Rc::new(Vec::new())))
    }

    /// Whether `<id>.<prop>` inside `client_class`'s constructor proxy is a
    /// verified `GetClient` static getter on a sound `AsyncLocalStorage` helper
    /// class (e.g. `TxContext.tx`).
    pub(super) fn verified_proxy_store_client_getter(
        &self,
        file: FileId,
        client_class: ClassRef<'a>,
        id: &IdentifierReference<'a>,
        prop: &str,
    ) -> bool {
        let Some(owner) = self.declaration_through_barrels(file, id) else {
            return false;
        };
        let Some(class) = class_decl(&self.p.files[owner.0].semantic, owner.1) else {
            return false;
        };
        let Some(field) = self.find_store_field_name(owner.0, class) else {
            return false;
        };
        let Some(info) = self.classify_store_class(owner.0, owner.1, class, &field) else {
            return false;
        };
        matches!(
            info.helpers.get(prop),
            Some(StoreHelperKind::GetClient { .. })
        ) && self.proxy_store_is_sound(owner, Some(&field), Some(&info), client_class)
    }

    /// Whether `func` is an ambient wrapper in a shape modeled
    /// (`ambient_shape`), with its `work` parameter never reassigned and every
    /// `<store>` receiver one `new AsyncLocalStorage()` kept as a constant
    /// (the store the ambient clients read, which `anabasis.toml` vouches
    /// for): a module constant, or the static field of a helper class
    /// (`StoreRef`). The store gives what `getStore()` returns inside the
    /// transaction.
    fn ambient_shape_ok(
        &mut self,
        func: &Rc<Func<'a>>,
        work_at: usize,
    ) -> Option<(AmbientStore, TxOpen<'a>)> {
        let shape = ambient_shape(func, work_at, self.p.data)?;
        let file = func.file;
        let semantic = &self.p.files[file].semantic;
        let scoping = semantic.scoping();

        // Validate symbol reference counts and immutability inside the wrapper.
        let work = shape.work?;
        let uses = |symbol: SymbolId| scoping.get_resolved_reference_ids(symbol).len();
        let expected_work_uses = usize::from(shape.joins) + 1;
        if uses(work) != expected_work_uses
            || scoping.symbol_is_mutated(work)
            || shape.current.is_some_and(|(cur, expected)| {
                uses(cur) != expected || scoping.symbol_is_mutated(cur)
            })
            || shape
                .tx_param
                .is_some_and(|(tx, expected)| uses(tx) != expected || scoping.symbol_is_mutated(tx))
            || shape
                .res
                .is_some_and(|res| uses(res) != 1 || scoping.symbol_is_mutated(res))
            || shape.queue.as_ref().is_some_and(|q| {
                uses(q.symbol) != 2
                    || uses(q.hook) != 1
                    || scoping.symbol_is_mutated(q.hook)
                    || (!q.reassigned && scoping.symbol_is_mutated(q.symbol))
            })
            || shape
                .result
                .is_some_and(|r| uses(r) != 1 || scoping.symbol_is_mutated(r))
        {
            return None;
        }
        if shape.joins && shape.join_passes_tx != shape.passes_tx {
            return None;
        }

        // Validate the transaction opener (`super.$transaction` or private
        // same-class forwarding helper `this.openTransaction(...)`).
        let tx_open = match shape.tx_open {
            ShapeTxOpen::Direct => TxOpen::Direct,
            ShapeTxOpen::Super { call, method } => {
                let class = func.home?;
                if !self.extends_client(class) || self.super_class(class).is_some() {
                    return None;
                }
                if (self.writes.writes_field(&method) || self.field_written(&method, class))
                    && !self.ambient_wrapper_method_unwritten(class, &method)
                {
                    return None;
                }
                TxOpen::Super { call, method }
            }
            ShapeTxOpen::ThisHelper { outer_call, name } => {
                let class = func.home?;
                self.validate_private_tx_helper(class, outer_call, &name)?
            }
        };

        // Resolve every `<store>` receiver to one `StoreRef`.
        let mut resolved_decls: Vec<StoreRef> = Vec::with_capacity(shape.stores.len());
        let mut run_helper_keys: Option<(String, String)> = None;
        for s in &shape.stores {
            let (store_ref, maybe_keys) = self.store_ref(file, *s)?;
            if let Some(k) = maybe_keys {
                run_helper_keys = Some(k);
            }
            resolved_decls.push(store_ref);
        }
        let store = resolved_decls.first()?.clone();
        if resolved_decls.iter().any(|d| d != &store)
            || self.is_mutated(store.owner.0, store.owner.1)
        {
            return None;
        }

        // Fill in `client_key` / `queue_key` when `TxContext.run(tx, cb)`
        // encapsulates the `{ tx, afterCommit: [] }` literal inside the helper class.
        let (client_key, queue_key) = match (&shape.client_key, &shape.queue, run_helper_keys) {
            (Some(ck), Some(q), None) => (Some(ck.clone()), Some(q.key.clone())),
            (None, Some(q), Some((ck, qk))) => {
                if q.key != qk {
                    return None;
                }
                (Some(ck), Some(qk))
            }
            (Some(ck), Some(q), Some((rck, rqk))) => {
                if ck != &rck || q.key != rqk {
                    return None;
                }
                (Some(rck), Some(rqk))
            }
            (None, None, None) => (None, None),
            (None, None, Some((rck, rqk))) => {
                // `TxContext.run` creates a queue, so the wrapper must replay it.
                let _ = (rck, rqk);
                return None;
            }
            _ => return None,
        };
        if let Some(ref jck) = shape.join_client_key
            && client_key.as_deref() != Some(jck.as_str())
        {
            return None;
        }

        // Validate the store declaration (module `const` or helper class).
        let used_run_helper = shape.stores.iter().find_map(|s| match s {
            StoreExpr::RunHelper(_, helper) => Some(*helper),
            _ => None,
        });
        let class_info = self.store_decl_info(&store)?;
        if let Some(info) = &class_info {
            for (helper_name, helper) in &info.helpers {
                match helper {
                    StoreHelperKind::GetClient {
                        client_key: hck, ..
                    } => {
                        if client_key.as_deref() != Some(hck.as_str()) {
                            return None;
                        }
                    }
                    StoreHelperKind::AfterCommit { queue_key: hqk } => {
                        if queue_key.as_deref() != Some(hqk.as_str()) {
                            return None;
                        }
                    }
                    StoreHelperKind::Run { keys, .. } => {
                        if used_run_helper != Some(helper_name.as_str()) {
                            return None;
                        }
                        let expected = match (&client_key, &queue_key) {
                            (Some(ck), Some(qk)) => Some((ck.clone(), qk.clone())),
                            (None, None) => None,
                            _ => return None,
                        };
                        if keys != &expected {
                            return None;
                        }
                    }
                    StoreHelperKind::HasTransaction {
                        client_key: Some(hck),
                    } => {
                        if client_key.as_deref() != Some(hck.as_str()) {
                            return None;
                        }
                    }
                    StoreHelperKind::GetStore
                    | StoreHelperKind::HasTransaction { client_key: None } => {}
                }
            }
        }

        let context_ok = |sem: &Semantic<'_>, call: NodeId| match (&client_key, &queue_key) {
            (Some(client), Some(queue)) => context_use_ok(sem, call, client, queue, 0),
            _ => true,
        };
        let run_at = shape.run_store_id_span?;
        let snapshot_call_span = shape.snapshot_store_call_span;
        let owner = store.owner;
        let class_span = class_decl(&self.p.files[owner.0].semantic, owner.1).map(|c| c.span);
        let run_helper_spans: Vec<Span> = class_info
            .as_ref()
            .map(|info| {
                info.helpers
                    .values()
                    .filter_map(|h| match h {
                        StoreHelperKind::Run { span, .. } => Some(*span),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let references = self.module_references(owner.0, owner.1)?;
        for (at, node) in references {
            let sem = &self.p.files[at].semantic;
            let nodes = sem.nodes();
            let id_span = nodes.kind(node).span();
            let member = nodes.parent_id(node);
            let AstKind::StaticMemberExpression(m) = nodes.kind(member) else {
                return None;
            };
            if m.object.span() != id_span || is_member_mutated(sem, member) {
                return None;
            }
            let store_member = match &store.field {
                None => member,
                Some(field) if m.property.name == field.as_str() => {
                    let outer = nodes.parent_id(member);
                    match nodes.kind(outer) {
                        AstKind::StaticMemberExpression(o)
                            if o.object.span() == m.span && !is_member_mutated(sem, outer) =>
                        {
                            outer
                        }
                        _ => return None,
                    }
                }
                Some(_) => {
                    let info = class_info.as_ref()?;
                    let helper = info.helpers.get(m.property.name.as_str())?;
                    match helper {
                        StoreHelperKind::GetStore => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return None;
                            };
                            if c.callee.span() != m.span || !c.arguments.is_empty() {
                                return None;
                            }
                            let inside_class = at == owner.0
                                && class_span.is_some_and(|s| s.contains_inclusive(c.span));
                            let is_snapshot = at == file && snapshot_call_span == Some(c.span);
                            if !inside_class && !is_snapshot && !context_ok(sem, call) {
                                return None;
                            }
                            continue;
                        }
                        StoreHelperKind::GetClient { .. } => {
                            // `TxContext.tx` is modeled directly by `static_member`
                            // via `ambient_store_get_client` (`Handle::Tx(tx)` inside
                            // the active ambient tx, `Undefined` outside when verified
                            // sound, `Reaching` otherwise). Mutation is already
                            // rejected above (`is_member_mutated`).
                            continue;
                        }
                        StoreHelperKind::HasTransaction { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return None;
                            };
                            if c.callee.span() != m.span || !c.arguments.is_empty() {
                                return None;
                            }
                            continue;
                        }
                        StoreHelperKind::Run { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return None;
                            };
                            if c.callee.span() != m.span || at != file || id_span != run_at {
                                return None;
                            }
                            continue;
                        }
                        StoreHelperKind::AfterCommit { .. } => {
                            let call = nodes.parent_id(member);
                            let AstKind::CallExpression(c) = nodes.kind(call) else {
                                return None;
                            };
                            if c.callee.span() != m.span
                                || c.arguments.len() != 1
                                || matches!(c.arguments[0], Argument::SpreadElement(_))
                            {
                                return None;
                            }
                            continue;
                        }
                    }
                }
            };
            let AstKind::StaticMemberExpression(sm) = nodes.kind(store_member) else {
                return None;
            };
            let call = nodes.parent_id(store_member);
            let AstKind::CallExpression(c) = nodes.kind(call) else {
                return None;
            };
            if c.callee.span() != sm.span {
                return None;
            }
            let allowed = match sm.property.name.as_str() {
                "getStore" => {
                    c.arguments.is_empty()
                        && ((at == owner.0
                            && class_span.is_some_and(|s| s.contains_inclusive(c.span)))
                            || (at == file && snapshot_call_span == Some(c.span))
                            || context_ok(sem, call))
                }
                "run" => {
                    (at == file && id_span == run_at)
                        || (at == owner.0
                            && run_helper_spans
                                .iter()
                                .any(|s| s.contains_inclusive(c.span)))
                }
                _ => false,
            };
            if !allowed {
                return None;
            }
        }
        Some((
            AmbientStore {
                store,
                joins: shape.joins,
                passes_tx: shape.passes_tx,
                client_key,
                queue_key,
            },
            tx_open,
        ))
    }

    /// Validates a private same-class helper `this.<name>(cb, opts?)` that
    /// directly forwards to `super.$transaction(cb, opts?)` or
    /// `this.$transaction(cb, opts?)` (#213).
    fn validate_private_tx_helper(
        &mut self,
        class: ClassRef<'a>,
        outer_call: &'a CallExpression<'a>,
        name: &str,
    ) -> Option<TxOpen<'a>> {
        if !self.extends_client(class) {
            return None;
        }
        if outer_call.arguments.is_empty()
            || outer_call.arguments.len() > 2
            || outer_call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return None;
        }
        let mut matches = Vec::new();
        for element in &class.class.body.body {
            match element {
                ClassElement::MethodDefinition(m) => {
                    let is_match = if let Some(priv_name) = name.strip_prefix('#') {
                        matches!(
                            &m.key,
                            oxc_ast::ast::PropertyKey::PrivateIdentifier(p)
                                if p.name == priv_name
                        )
                    } else {
                        m.key.is_specific_static_name(name)
                    };
                    if is_match {
                        matches.push(m);
                    }
                }
                ClassElement::PropertyDefinition(p) if p.key.is_specific_static_name(name) => {
                    return None;
                }
                ClassElement::AccessorProperty(p) if p.key.is_specific_static_name(name) => {
                    return None;
                }
                _ => {}
            }
        }
        let [m] = matches.as_slice() else {
            return None;
        };
        let is_private = m.accessibility == Some(TSAccessibility::Private)
            || matches!(&m.key, oxc_ast::ast::PropertyKey::PrivateIdentifier(_));
        if !is_private
            || m.r#static
            || m.kind != MethodDefinitionKind::Method
            || !m.decorators.is_empty()
            || m.value.generator
            || m.value.params.rest.is_some()
        {
            return None;
        }
        // Check that `name` is not overwritten anywhere.
        if !name.starts_with('#')
            && (self.writes.writes_field(name) || self.field_written(name, class))
            && !self.ambient_wrapper_method_unwritten(class, name)
        {
            return None;
        }
        let params = &m.value.params.items;
        if !(1..=2).contains(&params.len()) || params.iter().any(|p| p.initializer.is_some()) {
            return None;
        }
        let cb_id = params[0].pattern.get_binding_identifier()?;
        let cb_param = cb_id.symbol_id.get()?;
        let opts_id = match params.get(1) {
            Some(p) => Some(p.pattern.get_binding_identifier()?),
            None => None,
        };
        let opts_param = match opts_id {
            Some(id) => Some(id.symbol_id.get()?),
            None => None,
        };
        if opts_id.is_some_and(|o| o.name == cb_id.name) {
            return None;
        }
        // Body must be a single `return super.$transaction(cb, opts?)` or
        // `return this.$transaction(cb, opts?)`.
        let [Statement::ReturnStatement(r)] = m.value.body.as_ref()?.statements.as_slice() else {
            return None;
        };
        let Expression::CallExpression(inner_call) = unwrap_await(r.argument.as_ref()?) else {
            return None;
        };
        let member = strip_parens(&inner_call.callee).as_member_expression()?;
        let tx_method = prop_name(member)?;
        if !self.p.data.opens_transaction(tx_method) {
            return None;
        }
        let _is_super = match strip_parens(member.object()) {
            Expression::Super(_) => {
                // `super` must directly be the library's `PrismaClient` (no
                // project parent class overriding `$transaction`).
                if self.super_class(class).is_some() {
                    return None;
                }
                if (self.writes.writes_field(tx_method) || self.field_written(tx_method, class))
                    && !self.ambient_wrapper_method_unwritten(class, tx_method)
                {
                    return None;
                }
                true
            }
            Expression::ThisExpression(_) => {
                // `this.$transaction`: ensure no project client subclass (or
                // dynamic-heritage class) overrides it, and `$transaction` is
                // never overwritten at run time.
                for i in 0..self.classes.all.len() {
                    let c = self.classes.all[i];
                    let maybe_client = match c
                        .class
                        .heritage
                        .as_ref()
                        .map(|h| strip_parens(&h.expression))
                    {
                        None => false,
                        Some(Expression::Identifier(_)) => self.extends_client(c),
                        Some(_) => true,
                    };
                    if maybe_client
                        && c.class.body.body.iter().any(|e| match e {
                            ClassElement::MethodDefinition(md) => {
                                md.key.is_specific_static_name(tx_method)
                                    || (!matches!(
                                        &md.key,
                                        oxc_ast::ast::PropertyKey::PrivateIdentifier(_)
                                    ) && md.key.static_name().is_none())
                                    || (md.kind == MethodDefinitionKind::Constructor
                                        && md.value.params.items.iter().any(|p| {
                                            p.has_modifier()
                                                && p.pattern
                                                    .get_binding_identifier()
                                                    .is_some_and(|id| id.name == tx_method)
                                        }))
                            }
                            ClassElement::PropertyDefinition(pd) => {
                                pd.key.is_specific_static_name(tx_method)
                                    || (!matches!(
                                        &pd.key,
                                        oxc_ast::ast::PropertyKey::PrivateIdentifier(_)
                                    ) && pd.key.static_name().is_none())
                            }
                            ClassElement::AccessorProperty(ap) => {
                                ap.key.is_specific_static_name(tx_method)
                                    || (!matches!(
                                        &ap.key,
                                        oxc_ast::ast::PropertyKey::PrivateIdentifier(_)
                                    ) && ap.key.static_name().is_none())
                            }
                            ClassElement::TSIndexSignature(_) => true,
                            _ => false,
                        })
                    {
                        return None;
                    }
                }
                if (self.writes.writes_field(tx_method) || self.field_written(tx_method, class))
                    && !self.ambient_wrapper_method_unwritten(class, tx_method)
                {
                    return None;
                }
                false
            }
            _ => return None,
        };
        if inner_call.arguments.is_empty()
            || inner_call.arguments.len() > 2
            || inner_call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return None;
        }
        // Arg 0 must be `cb_id`.
        if !matches!(
            inner_call.arguments[0].as_expression().map(strip_parens),
            Some(Expression::Identifier(id)) if id.name == cb_id.name
        ) {
            return None;
        }
        // If caller passed options (`outer_call.arguments.len() == 2`), helper
        // must accept and forward `opts_id` directly as Arg 1.
        if outer_call.arguments.len() == 2 {
            let opts_name = opts_id?.name.as_str();
            if !matches!(
                inner_call.arguments.get(1).and_then(Argument::as_expression).map(strip_parens),
                Some(Expression::Identifier(id)) if id.name == opts_name
            ) {
                return None;
            }
        } else if let Some(arg1) = inner_call.arguments.get(1) {
            // Caller omitted options: Arg 1 may be `opts_id` (undefined) or a
            // side-effect-free expression (e.g. `{ isolationLevel: ... }`).
            let e = arg1.as_expression()?;
            let is_opts_id = opts_id.is_some_and(
                |o| matches!(strip_parens(e), Expression::Identifier(id) if id.name == o.name),
            );
            if !is_opts_id && super::expr::expr_has_side_effect(e) {
                return None;
            }
        }
        let sem = &self.p.files[class.file].semantic;
        if sem.scoping().symbol_is_mutated(cb_param)
            || sem.scoping().get_resolved_reference_ids(cb_param).len() != 1
        {
            return None;
        }
        if let Some(op) = opts_param {
            let expected_opt_uses = usize::from(inner_call.arguments.len() == 2);
            if sem.scoping().symbol_is_mutated(op)
                || sem.scoping().get_resolved_reference_ids(op).len() != expected_opt_uses
            {
                return None;
            }
        }
        Some(TxOpen::PrivateHelper {
            outer_call,
            inner_call,
            method: tx_method.to_owned(),
            cb_param,
            opts_param,
            helper_is_async: m.value.r#async,
        })
    }

    /// The store a receiver of the wrapper's body names, plus `(client_key,
    /// queue_key)` when the receiver is a `TxContext.run(...)` helper.
    fn store_ref(
        &self,
        file: FileId,
        receiver: StoreExpr<'a>,
    ) -> Option<(StoreRef, Option<(String, String)>)> {
        let owner = self.declaration_through_barrels(file, receiver.id())?;
        match receiver {
            StoreExpr::Const(_) => {
                if let Some((field, StoreHelperKind::GetStore)) =
                    self.store_helper(owner, "getStore")
                {
                    Some((
                        StoreRef {
                            owner,
                            field: Some(field),
                        },
                        None,
                    ))
                } else {
                    Some((StoreRef { owner, field: None }, None))
                }
            }
            StoreExpr::Field(_, field) => Some((
                StoreRef {
                    owner,
                    field: Some(field.to_owned()),
                },
                None,
            )),
            StoreExpr::GetStoreHelper(_, helper) => {
                let (field, kind) = self.store_helper(owner, helper)?;
                match kind {
                    StoreHelperKind::GetStore => Some((
                        StoreRef {
                            owner,
                            field: Some(field),
                        },
                        None,
                    )),
                    _ => None,
                }
            }
            StoreExpr::JoinTestHelper(_, helper) => {
                let (field, kind) = self.store_helper(owner, helper)?;
                match kind {
                    StoreHelperKind::GetStore | StoreHelperKind::HasTransaction { .. } => Some((
                        StoreRef {
                            owner,
                            field: Some(field),
                        },
                        None,
                    )),
                    _ => None,
                }
            }
            StoreExpr::ClientGetter(_, helper) => {
                let (field, kind) = self.store_helper(owner, helper)?;
                match kind {
                    StoreHelperKind::GetClient { .. } => Some((
                        StoreRef {
                            owner,
                            field: Some(field),
                        },
                        None,
                    )),
                    _ => None,
                }
            }
            StoreExpr::RunHelper(_, helper) => {
                if let Some((field, kind)) = self.store_helper(owner, helper) {
                    match kind {
                        StoreHelperKind::Run { keys, .. } => Some((
                            StoreRef {
                                owner,
                                field: Some(field),
                            },
                            keys,
                        )),
                        _ => None,
                    }
                } else if helper == "run" {
                    Some((StoreRef { owner, field: None }, None))
                } else {
                    None
                }
            }
        }
    }

    /// Finds the store field name and `StoreHelperKind` of static member `name`
    /// on helper class `owner`.
    fn store_helper(
        &self,
        owner: (FileId, SymbolId),
        name: &str,
    ) -> Option<(String, StoreHelperKind)> {
        let semantic = &self.p.files[owner.0].semantic;
        let class = class_decl(semantic, owner.1)?;
        let field = self.find_store_field_name(owner.0, class)?;
        let info = self.classify_store_class(owner.0, owner.1, class, &field)?;
        let kind = info.helpers.get(name)?.clone();
        Some((field, kind))
    }

    fn find_store_field_name(
        &self,
        file: FileId,
        class: &oxc_ast::ast::Class<'a>,
    ) -> Option<String> {
        let mut found = None;
        for element in &class.body.body {
            if let ClassElement::PropertyDefinition(p) = element
                && p.r#static
                && !p.declare
                && p.decorators.is_empty()
                && self.is_new_store(file, p.value.as_ref())
            {
                let name = key_name(&p.key)?;
                if found.is_some() {
                    return None;
                }
                found = Some(name);
            }
        }
        found
    }

    /// Whether a store is declared as `new AsyncLocalStorage()` (from
    /// `node:async_hooks`) and nothing else can reach it: a module binding,
    /// or the static field of a helper class with no decorator and no
    /// parent, whose other members are only verified static helpers
    /// (`getStore`, `get tx`, `hasTransaction`, `run`, `afterCommit`) and an
    /// optional empty constructor.
    fn store_decl_info(&self, store: &StoreRef) -> Option<Option<StoreClassInfo>> {
        let (file, symbol) = store.owner;
        let semantic = &self.p.files[file].semantic;
        if semantic.scoping().symbol_redeclarations(symbol).len() > 1 {
            return None;
        }
        let Some(field) = &store.field else {
            return matches!(
                semantic.symbol_declaration(symbol).kind(),
                AstKind::VariableDeclarator(d) if self.is_new_store(file, d.init.as_ref())
            )
            .then_some(None);
        };
        let class = class_decl(semantic, symbol)?;
        let info = self.classify_store_class(file, symbol, class, field)?;
        Some(Some(info))
    }

    fn classify_store_class(
        &self,
        file: FileId,
        symbol: SymbolId,
        class: &oxc_ast::ast::Class<'a>,
        field: &str,
    ) -> Option<StoreClassInfo> {
        let semantic = &self.p.files[file].semantic;
        if !class.decorators.is_empty() || class.heritage.is_some() {
            return None;
        }
        let mut fields = 0usize;
        let mut seen_names: HashSet<String> = HashSet::new();
        seen_names.insert(field.to_owned());
        let mut get_store_helpers: HashSet<String> = HashSet::new();
        let mut client_getters: HashMap<String, String> = HashMap::new();
        let mut methods: Vec<(String, &MethodDefinition<'a>)> = Vec::new();

        for element in &class.body.body {
            match element {
                ClassElement::PropertyDefinition(p) => {
                    fields += 1;
                    let ok = p.r#static
                        && !p.declare
                        && p.decorators.is_empty()
                        && p.key.is_specific_static_name(field)
                        && self.is_new_store(file, p.value.as_ref());
                    if !ok {
                        return None;
                    }
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    let ok = m.value.params.items.is_empty()
                        && m.value.params.rest.is_none()
                        && m.decorators.is_empty()
                        && m.value
                            .body
                            .as_ref()
                            .is_some_and(|b| b.statements.is_empty());
                    if !ok {
                        return None;
                    }
                }
                ClassElement::MethodDefinition(m) => {
                    if !m.r#static
                        || !m.decorators.is_empty()
                        || m.kind == MethodDefinitionKind::Set
                    {
                        return None;
                    }
                    let name = key_name(&m.key)?;
                    if !seen_names.insert(name.clone()) {
                        return None;
                    }
                    methods.push((name, m));
                }
                _ => return None,
            }
        }
        if fields != 1 {
            return None;
        }

        // Pass 1: identify `getStore()` helpers and direct `get tx()` getters.
        let mut helpers: HashMap<String, StoreHelperKind> = HashMap::new();
        for (name, m) in &methods {
            if helper_field(m, semantic, symbol).as_deref() == Some(field) {
                get_store_helpers.insert(name.clone());
                helpers.insert(name.clone(), StoreHelperKind::GetStore);
            }
        }
        for (name, m) in &methods {
            if helpers.contains_key(name) {
                continue;
            }
            if let Some(client_key) =
                client_getter_key(m, semantic, symbol, field, &get_store_helpers)
            {
                client_getters.insert(name.clone(), client_key.clone());
                helpers.insert(name.clone(), StoreHelperKind::GetClient { client_key });
            }
        }

        // Pass 2: classify remaining static methods (`hasTransaction`, `run`, `afterCommit`).
        for (name, m) in &methods {
            if helpers.contains_key(name) {
                continue;
            }
            if let Some(client_key) = is_has_transaction_helper(
                m,
                semantic,
                symbol,
                field,
                &get_store_helpers,
                &client_getters,
            ) {
                helpers.insert(name.clone(), StoreHelperKind::HasTransaction { client_key });
            } else if let Some(keys) = run_helper_keys(m, semantic, symbol, field) {
                helpers.insert(name.clone(), StoreHelperKind::Run { keys, span: m.span });
            } else {
                let queue_key =
                    after_commit_helper_key(m, semantic, symbol, field, &get_store_helpers)?;
                helpers.insert(name.clone(), StoreHelperKind::AfterCommit { queue_key });
            }
        }

        Some(StoreClassInfo { helpers })
    }

    /// `new AsyncLocalStorage()`, imported from `node:async_hooks`.
    fn is_new_store(&self, file: FileId, init: Option<&Expression<'a>>) -> bool {
        let Some(Expression::NewExpression(n)) = init.map(strip_parens) else {
            return false;
        };
        // `new AsyncLocalStorage({ defaultValue })` is never empty.
        let Expression::Identifier(c) = strip_parens(&n.callee) else {
            return false;
        };
        if !n.arguments.is_empty() {
            return false;
        }
        self.symbol_of(file, c)
            .and_then(|s| self.p.files[file].imports.get(&s))
            .is_some_and(|import| {
                matches!(
                    import.specifier.as_str(),
                    "node:async_hooks" | "async_hooks"
                ) && import.name == ImportName::Named("AsyncLocalStorage".into())
            })
    }

    /// Every value reference to the module binding `symbol` of `file`, in it
    /// and through every import of it, re-exports (barrel files) followed;
    /// `None` when some may escape this list (a namespace import or
    /// re-export, a load by `import()`, a direct `eval`).
    pub(super) fn module_references(
        &self,
        file: FileId,
        symbol: SymbolId,
    ) -> Option<Vec<(FileId, oxc_semantic::NodeId)>> {
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(symbol) != scoping.root_scope_id()
            || super::escape::loads_unseen(self.p, file)
        {
            return None;
        }
        // A type reference is gone at run time.
        let refs = |at: FileId, s: SymbolId| {
            self.p.files[at]
                .semantic
                .scoping()
                .get_resolved_references(s)
                .filter(|r| r.is_value())
                .map(move |r| (at, r.node_id()))
                .collect::<Vec<_>>()
        };
        let mut out = refs(file, symbol);
        // Each module that exports the binding, and under which name.
        let mut exported: Vec<(FileId, String)> = self.p.files[file]
            .exports
            .iter()
            .filter(|(_, e)| matches!(e, Export::Local(s) if *s == symbol))
            .map(|(n, _)| (file, n.clone()))
            .collect();
        let mut next = 0;
        while let Some((from, name)) = exported.get(next).cloned() {
            next += 1;
            if exported.len() > 64 || (from != file && super::escape::loads_unseen(self.p, from)) {
                return None;
            }
            for (other, source) in self.p.files.iter().enumerate() {
                let mut found = Vec::new();
                for (as_name, e) in &source.exports {
                    if let Export::From { specifier, name: n } = e
                        && self.p.resolve(other, specifier) == Some(from)
                    {
                        match n {
                            ImportName::Namespace => return None,
                            ImportName::Named(n) if *n == name => found.push(as_name.clone()),
                            ImportName::Default if name == "default" => found.push(as_name.clone()),
                            _ => {}
                        }
                    }
                }
                if name != "default"
                    && source
                        .star_exports
                        .iter()
                        .any(|s| self.p.resolve(other, s) == Some(from))
                {
                    found.push(name.clone());
                }
                for n in found {
                    if !exported.contains(&(other, n.clone())) {
                        exported.push((other, n));
                    }
                }
                for (local, import) in &source.imports {
                    if self.p.resolve(other, &import.specifier) != Some(from) {
                        continue;
                    }
                    let imported = match &import.name {
                        ImportName::Named(n) => n.as_str(),
                        ImportName::Default => "default",
                        ImportName::Namespace => return None,
                    };
                    if imported == name {
                        out.extend(refs(other, *local));
                    }
                }
            }
        }
        Some(out)
    }

    /// What `<store>.getStore()` (or `<TxContext>.getStore()`) returns here:
    /// inside the ambient transaction whose wrapper keeps its context in
    /// `<store>`, that context; `None` elsewhere (an unknown call, as before).
    pub(super) fn ambient_context(&mut self, receiver: &Expression<'a>) -> Option<Value<'a>> {
        let Some((store, tx)) = self.ambient_ctx.clone() else {
            // Outside every ambient transaction (e.g. direct call, inside an
            // `afterCommit` hook, or inside a detached `void` summary started
            // outside any transaction), `getStore()` on a verified
            // `AsyncLocalStorage` store helper class is guaranteed to return
            // `undefined` (since `proxy_store_is_sound` proves no `enterWith`
            // or external `.run`).
            if self.ambient.is_none()
                && self.ambient_pending.is_none()
                && self.pure == 0
                && !self.p.config.transactions.ambient.is_empty()
                && !self.writes.symbol_tampered
                && !self.writes.writes_dynamic()
                && !self.writes.writes_prop_or_accessor_static("getStore")
                && !self.writes.writes_prop_or_accessor_static("run")
                && self.audit_runtime_base_imports()
            {
                let (owner, req_field) = match strip_parens(receiver) {
                    Expression::Identifier(id) => {
                        (self.declaration_through_barrels(self.file(), id)?, None)
                    }
                    Expression::ThisExpression(_) => match &self.frame().this {
                        Value::Class(c) => ((c.file, c.class.id.as_ref()?.symbol_id.get()?), None),
                        _ => return None,
                    },
                    Expression::StaticMemberExpression(m) => {
                        let owner = match strip_parens(&m.object) {
                            Expression::Identifier(id) => {
                                self.declaration_through_barrels(self.file(), id)?
                            }
                            Expression::ThisExpression(_) => match &self.frame().this {
                                Value::Class(c) => (c.file, c.class.id.as_ref()?.symbol_id.get()?),
                                _ => return None,
                            },
                            _ => return None,
                        };
                        (owner, Some(m.property.name.as_str()))
                    }
                    _ => return None,
                };
                let class_node = class_decl(&self.p.files[owner.0].semantic, owner.1)?;
                let field = self.find_store_field_name(owner.0, class_node)?;
                if let Some(rf) = req_field
                    && rf != field
                {
                    return None;
                }
                let info = self.classify_store_class(owner.0, owner.1, class_node, &field)?;
                if req_field.is_none()
                    && !matches!(
                        info.helpers.get("getStore"),
                        Some(StoreHelperKind::GetStore)
                    )
                {
                    return None;
                }
                for i in 0..self.classes.all.len() {
                    let c = self.classes.all[i];
                    let name_matches = c.class.id.as_ref().is_some_and(|id| {
                        self.p
                            .config
                            .transactions
                            .ambient
                            .iter()
                            .any(|a| a == id.name.as_str())
                    });
                    if name_matches
                        && self.extends_client(c)
                        && self.proxy_store_is_sound(owner, Some(&field), Some(&info), c)
                    {
                        return Some(Value::Undefined);
                    }
                }
            }
            return None;
        };
        let matched = match strip_parens(receiver) {
            Expression::Identifier(id) => {
                let owner = self.declaration_through_barrels(self.file(), id)?;
                if store.store.field.is_none() {
                    owner == store.store.owner
                } else {
                    // `TxContext.getStore()` static helper on the store's class.
                    owner == store.store.owner
                        && self.store_helper(owner, "getStore").is_some_and(|(f, k)| {
                            Some(f.as_str()) == store.store.field.as_deref()
                                && k == StoreHelperKind::GetStore
                        })
                }
            }
            Expression::ThisExpression(_) => {
                // `this.getStore()` inside `TxContext`'s own static helper.
                let owner = match &self.frame().this {
                    Value::Class(c) => (c.file, c.class.id.as_ref()?.symbol_id.get()?),
                    _ => return None,
                };
                store.store.field.is_some()
                    && owner == store.store.owner
                    && self.store_helper(owner, "getStore").is_some_and(|(f, k)| {
                        Some(f.as_str()) == store.store.field.as_deref()
                            && k == StoreHelperKind::GetStore
                    })
            }
            Expression::StaticMemberExpression(m) => {
                let owner = match strip_parens(&m.object) {
                    Expression::Identifier(id) => {
                        self.declaration_through_barrels(self.file(), id)?
                    }
                    Expression::ThisExpression(_) => match &self.frame().this {
                        Value::Class(c) => (c.file, c.class.id.as_ref()?.symbol_id.get()?),
                        _ => return None,
                    },
                    _ => return None,
                };
                StoreRef {
                    owner,
                    field: Some(m.property.name.as_str().to_owned()),
                } == store.store
            }
            _ => false,
        };
        if !matched {
            return None;
        }
        Some(match &store.client_key {
            None => Value::Db(Handle::Tx(tx)),
            Some(_) => Value::AmbientCtx(tx),
        })
    }

    /// A property of the context `getStore()` returned inside the ambient
    /// transaction `tx`.
    pub(super) fn ambient_member(&self, tx: u32, key: &str) -> Value<'a> {
        match &self.ambient_ctx {
            Some((store, id)) if *id == tx => {
                if store.client_key.as_deref() == Some(key) {
                    Value::Db(Handle::Tx(tx))
                } else if store.queue_key.as_deref() == Some(key) {
                    Value::AfterCommit(tx)
                } else {
                    Value::Unknown
                }
            }
            _ => Value::Reaching(Rc::new(Vec::new())),
        }
    }

    /// An ambient wrapper: inside an open ambient transaction it joins it;
    /// otherwise its body opens one through the client, and `work` runs in
    /// it with ambient clients sent there (and `tx` passed as the 1st argument
    /// when `store.passes_tx` is true).
    #[allow(clippy::too_many_arguments)]
    fn ambient_wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        work: &Rc<Func<'a>>,
        wrapper: String,
        store: AmbientStore,
        tx_open: TxOpen<'a>,
    ) -> Value<'a> {
        if self.ambient.is_some() {
            // Joining is only the store's own transaction: another store
            // is empty here, and the wrapper would open a second
            // transaction on its own connection.
            if store.joins
                && let Some((s, tx_id)) = &self.ambient_ctx
                && s.store == store.store
            {
                let call_args = if store.passes_tx {
                    vec![Value::Db(Handle::Tx(*tx_id))]
                } else {
                    Vec::new()
                };
                return self.call_func(work, call_args, call.span);
            }
            self.mark_value_sites(&Value::Func(work.clone()));
            self.havoc_all(
                call.span,
                format!("the ambient wrapper `{wrapper}` inside a transaction it does not join (another store, or no `getStore()` join): it opens a second one on its own connection, so anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let has_queue = store.queue_key.is_some();
        let saved = self.ambient_pending.replace((work.clone(), false));
        let saved_depth = self.ambient_body_depth.replace(self.frames.len() + 1);
        let saved_store = self.ambient_store.replace(store);
        let saved_opened = self.ambient_opened.take();
        let mut value = Value::Unknown;
        let mut body = match tx_open {
            TxOpen::Direct => self.capture(|x| value = x.call_func(func, args, call.span)),
            TxOpen::Super {
                call: tx_call,
                method,
            } => self.capture(|x| {
                value = x.run_ambient_super_open(call, func, args, tx_call, &method);
            }),
            TxOpen::PrivateHelper {
                outer_call,
                inner_call,
                method,
                cb_param,
                opts_param,
                helper_is_async,
            } => self.capture(|x| {
                value = x.run_ambient_helper_open(
                    call,
                    func,
                    args,
                    outer_call,
                    inner_call,
                    &method,
                    cb_param,
                    opts_param,
                    helper_is_async,
                );
            }),
        };
        let opened = self.ambient_pending.as_ref().is_some_and(|(_, o)| *o);
        let tx = std::mem::replace(&mut self.ambient_opened, saved_opened);
        self.ambient_pending = saved;
        self.ambient_body_depth = saved_depth;
        self.ambient_store = saved_store;
        if !opened {
            self.block.append(&mut body);
            self.mark_arg_sites(&call.arguments);
            self.havoc_all(
                call.span,
                format!("the ambient wrapper `{wrapper}` opens no transaction the extractor can follow: anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let site = self.site(call.span);
        let havocs = match ops::only_transaction(body) {
            Ok(IOp::Tx {
                isolation, body, ..
            }) => {
                let h = ops::has_havoc(&body);
                self.emit(IOp::Tx {
                    isolation,
                    wrapper: Some(wrapper.clone()),
                    site,
                    body,
                });
                h
            }
            Ok(other) => {
                let h = ops::has_havoc(std::slice::from_ref(&other));
                self.emit(other);
                h
            }
            Err(mut body) => {
                let h = ops::has_havoc(&body);
                self.block.append(&mut body);
                h
            }
        };
        if has_queue && let Some(tx) = tx {
            self.after_commit_hooks(call, tx, havocs, &wrapper);
        }
        value
    }

    fn push_ambient_wrapper_frame(
        &mut self,
        call_span: Span,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
    ) {
        let is_async = match func.kind {
            FuncKind::Function(f) => f.r#async,
            FuncKind::Arrow(a) => a.r#async,
        };
        if is_async {
            self.ran_async = true;
        }
        let via = match &func.lexical_via {
            Some(via) => via.clone(),
            None => {
                let mut via = self.frame().via.to_vec();
                via.push(self.loc(call_span));
                Rc::new(via)
            }
        };
        let exit = self.fresh_id();
        self.frames.push(Frame {
            file: func.file,
            locals: HashMap::new(),
            env: func.env.clone(),
            this: func.this.clone(),
            via,
            exit,
            returns: Vec::new(),
            func: func.key(),
            breakables: Vec::new(),
            home: func.home,
        });
        let all_args: Vec<Value<'a>> = func.bound.iter().cloned().chain(args).collect();
        let params = func_params(func.kind);
        for (i, param) in params.items.iter().enumerate() {
            let mut val = all_args.get(i).cloned().unwrap_or(Value::Undefined);
            if matches!(val, Value::Undefined)
                && let Some(init) = &param.initializer
            {
                val = self.eval(init);
            }
            if let BindingPattern::BindingIdentifier(id) = &param.pattern
                && let Some(sym) = id.symbol_id.get()
                && !self.is_mutated(func.file, sym)
            {
                self.frame_mut().locals.insert(sym, val);
            } else {
                self.bind_pattern(&param.pattern, val);
            }
        }
    }

    fn run_ambient_super_open(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        tx_call: &'a CallExpression<'a>,
        method: &str,
    ) -> Value<'a> {
        let Value::Db(raw_h) = func.this else {
            return Value::Unknown;
        };
        let h = self.here(raw_h);
        self.push_ambient_wrapper_frame(call.span, func, args);
        let data = self.p.data;
        let value = data.client_call(self, tx_call, h, method);
        self.frames.pop();
        value
    }

    #[allow(clippy::too_many_arguments)]
    fn run_ambient_helper_open(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        outer_call: &'a CallExpression<'a>,
        inner_call: &'a CallExpression<'a>,
        method: &str,
        cb_param: SymbolId,
        opts_param: Option<SymbolId>,
        helper_is_async: bool,
    ) -> Value<'a> {
        let Value::Db(raw_h) = func.this else {
            return Value::Unknown;
        };
        let h = self.here(raw_h);
        self.push_ambient_wrapper_frame(call.span, func, args);
        if helper_is_async {
            self.ran_async = true;
        }
        let opts_val = match outer_call
            .arguments
            .get(1)
            .and_then(Argument::as_expression)
        {
            Some(e) => self.eval(e),
            None => Value::Undefined,
        };
        let via = self.frame().via.clone();
        let exit = self.fresh_id();
        let mut locals = HashMap::new();
        locals.insert(cb_param, Value::Unknown);
        if let Some(op) = opts_param {
            locals.insert(op, opts_val);
        }
        self.frames.push(Frame {
            file: func.file,
            locals,
            env: None,
            this: func.this.clone(),
            via,
            exit,
            returns: Vec::new(),
            func: std::ptr::from_ref(inner_call) as usize,
            breakables: Vec::new(),
            home: func.home,
        });
        let data = self.p.data;
        let value = data.client_call(self, inner_call, h, method);
        self.frames.pop();
        self.frames.pop();
        value
    }

    /// The hooks the transaction `tx` queued, run in order after it
    /// commits, outside it. Code the extractor does not follow inside the
    /// transaction (a havoc), or code it does not follow that got the queue,
    /// may have queued anything: then whatever runs after the commit is a
    /// havoc.
    fn after_commit_hooks(
        &mut self,
        call: &'a CallExpression<'a>,
        tx: u32,
        havocs: bool,
        wrapper: &str,
    ) {
        let hooks = self.after_commit.remove(&tx).unwrap_or_default();
        if self.lost_queues.remove(&tx) || havocs {
            self.havoc_all(
                call.span,
                format!("the hooks queued to run after the commit of `{wrapper}`'s transaction: code the extractor does not follow may have queued some, so anything may happen to tracked rows here"),
            );
            return;
        }
        // A hook may be queued under a condition or in a loop, so each runs
        // any number of times, in any order: one loop over the alternatives.
        let hooks: Vec<Vec<IOp>> = hooks.into_iter().filter(|h| !h.is_empty()).collect();
        if hooks.is_empty() {
            return;
        }
        let site = self.site(call.span);
        let body = chain_opaque(&site, hooks);
        let bind = self.new_bind(BindKind::Element, None, Some("hook".to_owned()), None);
        self.clock += 1;
        self.emit(IOp::ForEach {
            source: None,
            bind,
            site,
            body,
        });
        self.clock += 1;
    }

    /// What a hook queued on an after-commit queue does, run where it is
    /// queued (the code it closes over is still in scope) as it will run:
    /// after the commit, outside every transaction.
    pub(super) fn after_commit_run(&mut self, hook: &Rc<Func<'a>>, span: Span) -> Vec<IOp> {
        let saved = (
            self.ambient.take(),
            self.ambient_ctx.take(),
            self.ambient_store.take(),
            self.ambient_pending.take(),
            self.ambient_body_depth.take(),
            std::mem::take(&mut self.txs),
        );
        // After-commit hooks execute AFTER the transaction callback (and every
        // enclosing helper that queued the hook) has returned, so on the
        // outermost `after_commit_run` (`after_commit_depth == 0`) pre-hook
        // stack frames are no longer active calls for recursion detection
        // (while remaining on `self.frames` for lexical closure reads). Nested
        // `after_commit_run` calls keep `f.func` intact so truly recursive
        // after-commit hooks (e.g. `ship` queuing `afterCommit(() => this.ship())`)
        // hit the normal recursion guard instead of overflowing the stack.
        let saved_funcs: Option<Vec<usize>> = if self.after_commit_depth == 0 {
            let funcs: Vec<usize> = self.frames.iter().map(|f| f.func).collect();
            for f in &mut self.frames {
                f.func = 0;
            }
            Some(funcs)
        } else {
            None
        };
        self.after_commit_depth += 1;
        let ops = self.capture(|x| {
            x.call_func(hook, Vec::new(), span);
        });
        self.after_commit_depth -= 1;
        if let Some(funcs) = saved_funcs {
            for (f, func_id) in self.frames.iter_mut().zip(funcs) {
                f.func = func_id;
            }
        }
        (
            self.ambient,
            self.ambient_ctx,
            self.ambient_store,
            self.ambient_pending,
            self.ambient_body_depth,
            self.txs,
        ) = saved;
        ops
    }

    /// The transaction an ambient wrapper's body opens: `work` runs in it,
    /// and ambient clients send their calls to it (and `tx` is passed as the
    /// first argument when the wrapper passes `tx` to `work`).
    pub(crate) fn ambient_transaction(
        &mut self,
        work: &Rc<Func<'a>>,
        isolation: Isolation,
        site: ops::Site,
        span: Span,
    ) -> Value<'a> {
        let id = self.fresh_id();
        self.txs.push(id);
        let saved = self.ambient.replace(id);
        let saved_loops = std::mem::replace(&mut self.ambient_loops, self.loops);
        let passes_tx = self.ambient_store.as_ref().is_some_and(|s| s.passes_tx);
        let saved_ctx = match self.ambient_store.clone() {
            Some(store) => self.ambient_ctx.replace((store, id)),
            None => self.ambient_ctx.take(),
        };
        let work_args = if passes_tx {
            vec![Value::Db(Handle::Tx(id))]
        } else {
            Vec::new()
        };
        let mut value = Value::Unknown;
        let body = self.capture(|x| value = x.call_func(work, work_args, span));
        self.ambient = saved;
        self.ambient_ctx = saved_ctx;
        self.ambient_loops = saved_loops;
        self.ambient_opened = Some(id);
        self.txs.pop();
        self.emit(IOp::Tx {
            isolation,
            wrapper: None,
            site,
            body,
        });
        value
    }

    /// A configured wrapper the extractor cannot read (a package): its
    /// callback runs in a transaction of unknown isolation.
    pub(super) fn external_wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        wrapper: String,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        let Some(Value::Func(callback)) =
            args.iter().find(|a| matches!(a, Value::Func(_))).cloned()
        else {
            return self.unknown_call(call, None);
        };
        let site = self.site(call.span);
        self.run_transaction(
            &callback,
            Isolation::Unknown,
            Some(wrapper),
            site,
            call.span,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallbackArity {
    Zero,
    One,
    Other,
}

struct AmbientHintScan {
    found: bool,
}

impl<'a> Visit<'a> for AmbientHintScan {
    fn visit_super(&mut self, _: &oxc_ast::ast::Super) {
        self.found = true;
    }
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if it.name == "AsyncLocalStorage" {
            self.found = true;
        }
    }
    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if it.property.name == "getStore" {
            self.found = true;
        }
        if !self.found {
            walk::walk_static_member_expression(self, it);
        }
    }
}

/// How the ambient wrapper opens the underlying transaction.
enum ShapeTxOpen<'a> {
    Direct,
    Super {
        call: &'a CallExpression<'a>,
        method: String,
    },
    ThisHelper {
        outer_call: &'a CallExpression<'a>,
        name: String,
    },
}

enum TxOpen<'a> {
    Direct,
    Super {
        call: &'a CallExpression<'a>,
        method: String,
    },
    PrivateHelper {
        outer_call: &'a CallExpression<'a>,
        inner_call: &'a CallExpression<'a>,
        method: String,
        cb_param: SymbolId,
        opts_param: Option<SymbolId>,
        helper_is_async: bool,
    },
}

/// An ambient wrapper in a shape the extractor models: an optional join
/// (`if (<store>.getStore()) return work();` or `const current =
/// <store>.getStore()?.<client>; if (current) return work(current);`), then
/// opening a transaction (directly via `<client>.$transaction`, via
/// `super.$transaction`, or via a private same-class forwarding helper
/// `this.openTransaction(...)`) with either no queue, a pre-allocated
/// `const <queue> = []`, or a post-work snapshot
/// `let <queue> = []; ... <queue> = [...<store>.getStore()!.<queue_key>];`.
struct Shape<'a> {
    work: Option<SymbolId>,
    joins: bool,
    join_passes_tx: bool,
    join_client_key: Option<String>,
    join_client_getter_spans: Vec<Span>,
    current: Option<(SymbolId, usize)>,
    passes_tx: bool,
    tx_param: Option<(SymbolId, usize)>,
    res: Option<SymbolId>,
    stores: Vec<StoreExpr<'a>>,
    run_store_id_span: Option<Span>,
    snapshot_store_call_span: Option<Span>,
    client_key: Option<String>,
    queue: Option<Queue>,
    result: Option<SymbolId>,
    tx_open: ShapeTxOpen<'a>,
}

struct Queue {
    symbol: SymbolId,
    hook: SymbolId,
    key: String,
    reassigned: bool,
}

/// Where an ambient wrapper's async-local store is declared: a module
/// binding (`const store = new AsyncLocalStorage()`), or the static `field`
/// of a helper class (`class TxContext { private static storage = new
/// AsyncLocalStorage(); }`).
#[derive(Clone, PartialEq, Eq)]
struct StoreRef {
    /// The binding: the store's, or the class's.
    owner: (FileId, SymbolId),
    field: Option<String>,
}

struct StoreClassInfo {
    helpers: HashMap<String, StoreHelperKind>,
}

#[derive(Clone, PartialEq, Eq)]
enum StoreHelperKind {
    GetStore,
    GetClient {
        client_key: String,
    },
    HasTransaction {
        client_key: Option<String>,
    },
    Run {
        keys: Option<(String, String)>,
        span: Span,
    },
    AfterCommit {
        queue_key: String,
    },
}

/// A receiver an ambient wrapper's body reaches its store through.
#[derive(Clone, Copy)]
enum StoreExpr<'a> {
    Const(&'a IdentifierReference<'a>),
    Field(&'a IdentifierReference<'a>, &'a str),
    GetStoreHelper(&'a IdentifierReference<'a>, &'a str),
    JoinTestHelper(&'a IdentifierReference<'a>, &'a str),
    ClientGetter(&'a IdentifierReference<'a>, &'a str),
    RunHelper(&'a IdentifierReference<'a>, &'a str),
}

impl<'a> StoreExpr<'a> {
    fn id(self) -> &'a IdentifierReference<'a> {
        match self {
            StoreExpr::Const(id)
            | StoreExpr::Field(id, _)
            | StoreExpr::GetStoreHelper(id, _)
            | StoreExpr::JoinTestHelper(id, _)
            | StoreExpr::ClientGetter(id, _)
            | StoreExpr::RunHelper(id, _) => id,
        }
    }
}

/// The class a module binding declares.
fn class_decl<'a>(
    semantic: &Semantic<'a>,
    symbol: SymbolId,
) -> Option<&'a oxc_ast::ast::Class<'a>> {
    match semantic.symbol_declaration(symbol).kind() {
        AstKind::Class(c) => Some(c),
        _ => None,
    }
}

fn is_own_class_ref(e: &Expression<'_>, semantic: &Semantic<'_>, class: SymbolId) -> bool {
    match strip_parens(e) {
        Expression::ThisExpression(_) => true,
        Expression::Identifier(id) => {
            id.reference_id
                .get()
                .and_then(|r| semantic.scoping().get_reference(r).symbol_id())
                == Some(class)
        }
        _ => false,
    }
}

fn unwrap_static_member<'b, 'a>(e: &'b Expression<'a>) -> Option<&'b StaticMemberExpression<'a>> {
    match strip_parens(e) {
        Expression::StaticMemberExpression(m) => Some(m),
        Expression::ChainExpression(c) => match &c.expression {
            ChainElement::StaticMemberExpression(m) => Some(m),
            _ => None,
        },
        _ => None,
    }
}

fn unwrap_call<'b, 'a>(e: &'b Expression<'a>) -> Option<&'b CallExpression<'a>> {
    match strip_parens(e) {
        Expression::CallExpression(c) => Some(c),
        Expression::ChainExpression(c) => match &c.expression {
            ChainElement::CallExpression(c) => Some(c),
            _ => None,
        },
        _ => None,
    }
}

fn is_own_get_store_call(
    e: &Expression<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
    field: &str,
    get_store_helpers: &HashSet<String>,
) -> bool {
    let Some(c) = unwrap_call(e) else {
        return false;
    };
    if !c.arguments.is_empty() || c.optional {
        return false;
    }
    let Some(m) = unwrap_static_member(&c.callee) else {
        return false;
    };
    if m.property.name == "getStore"
        && let Some(f) = unwrap_static_member(&m.object)
        && f.property.name == field
        && is_own_class_ref(&f.object, semantic, class)
    {
        return true;
    }
    get_store_helpers.contains(m.property.name.as_str())
        && is_own_class_ref(&m.object, semantic, class)
}

/// The field of a static helper `static <name>() { return
/// <this or the class>.<field>.getStore(); }` of the class `class`.
fn helper_field(
    m: &MethodDefinition<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
) -> Option<String> {
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Method
        || m.value.r#async
        || m.value.generator
        || !m.value.params.items.is_empty()
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let [Statement::ReturnStatement(r)] = m.value.body.as_ref()?.statements.as_slice() else {
        return None;
    };
    let Expression::CallExpression(c) = strip_parens(r.argument.as_ref()?) else {
        return None;
    };
    let Expression::StaticMemberExpression(get) = strip_parens(&c.callee) else {
        return None;
    };
    let Expression::StaticMemberExpression(field) = strip_parens(&get.object) else {
        return None;
    };
    let own = is_own_class_ref(&field.object, semantic, class);
    (own && c.arguments.is_empty() && !c.optional && get.property.name == "getStore")
        .then(|| field.property.name.as_str().to_owned())
}

/// `static get tx() { return this.storage.getStore()?.tx; }` (or via a
/// `getStore()` helper of the same class): returns the `client_key`.
fn client_getter_key(
    m: &MethodDefinition<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
    field: &str,
    get_store_helpers: &HashSet<String>,
) -> Option<String> {
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Get
        || m.value.r#async
        || m.value.generator
        || !m.value.params.items.is_empty()
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let [Statement::ReturnStatement(r)] = m.value.body.as_ref()?.statements.as_slice() else {
        return None;
    };
    let mem = unwrap_static_member(r.argument.as_ref()?)?;
    is_own_get_store_call(&mem.object, semantic, class, field, get_store_helpers)
        .then(|| mem.property.name.as_str().to_owned())
}

/// `static hasTransaction() { return !!this.tx; }` (or boolean presence check
/// on `this.storage.getStore()`, `this.getStore()`, or `getStore()?.tx`).
/// Returns `Some(Some(client_key))` when testing a property on the store
/// object (or `this.<client_getter>`), `Some(None)` when testing the store
/// itself, or `None` if invalid.
fn is_has_transaction_helper(
    m: &MethodDefinition<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
    field: &str,
    get_store_helpers: &HashSet<String>,
    client_getters: &HashMap<String, String>,
) -> Option<Option<String>> {
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Method
        || m.value.r#async
        || m.value.generator
        || !m.value.params.items.is_empty()
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let body = m.value.body.as_ref()?;
    let [Statement::ReturnStatement(r)] = body.statements.as_slice() else {
        return None;
    };
    let arg = r.argument.as_ref()?;
    let presence_target = |e: &Expression<'_>| -> Option<Option<String>> {
        if is_own_get_store_call(e, semantic, class, field, get_store_helpers) {
            return Some(None);
        }
        if let Some(mem) = unwrap_static_member(e) {
            if let Some(ck) = client_getters.get(mem.property.name.as_str())
                && is_own_class_ref(&mem.object, semantic, class)
            {
                return Some(Some(ck.clone()));
            }
            if is_own_get_store_call(&mem.object, semantic, class, field, get_store_helpers) {
                return Some(Some(mem.property.name.as_str().to_owned()));
            }
        }
        None
    };
    match strip_parens(arg) {
        // `!!target`
        Expression::UnaryExpression(u1) if u1.operator == UnaryOperator::LogicalNot => {
            match strip_parens(&u1.argument) {
                Expression::UnaryExpression(u2) if u2.operator == UnaryOperator::LogicalNot => {
                    presence_target(&u2.argument)
                }
                _ => None,
            }
        }
        // `Boolean(target)`
        Expression::CallExpression(c) => {
            let is_boolean = matches!(
                strip_parens(&c.callee),
                Expression::Identifier(id)
                    if id.name == "Boolean"
                        && id
                            .reference_id
                            .get()
                            .and_then(|r| semantic.scoping().get_reference(r).symbol_id())
                            .is_none()
            );
            if !is_boolean || c.arguments.len() != 1 {
                return None;
            }
            presence_target(c.arguments[0].as_expression()?)
        }
        // `target !== undefined` or `target != null` / `target != undefined`
        // (NEVER `!== null`, since `getStore()` returns `undefined`, making
        // `undefined !== null` always `true`!)
        Expression::BinaryExpression(b)
            if matches!(
                b.operator,
                BinaryOperator::Inequality | BinaryOperator::StrictInequality
            ) =>
        {
            let is_valid_empty = |e: &Expression<'_>| match strip_parens(e) {
                Expression::NullLiteral(_) => b.operator == BinaryOperator::Inequality,
                Expression::Identifier(id) => {
                    id.name == "undefined"
                        && id
                            .reference_id
                            .get()
                            .and_then(|r| semantic.scoping().get_reference(r).symbol_id())
                            .is_none()
                }
                _ => false,
            };
            if is_valid_empty(&b.right) {
                presence_target(&b.left)
            } else if is_valid_empty(&b.left) {
                presence_target(&b.right)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `static run(tx, cb) { return this.storage.run({ tx, afterCommit: [] }, cb); }`
/// (or `this.storage.run(tx, cb)` without a queue).
fn run_helper_keys(
    m: &MethodDefinition<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
    field: &str,
) -> Option<Option<(String, String)>> {
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Method
        || m.value.r#async
        || m.value.generator
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let [p_tx, p_cb] = m.value.params.items.as_slice() else {
        return None;
    };
    if p_tx.initializer.is_some() || p_cb.initializer.is_some() {
        return None;
    }
    let tx_id = p_tx.pattern.get_binding_identifier()?;
    let cb_id = p_cb.pattern.get_binding_identifier()?;
    if tx_id.name == cb_id.name {
        return None;
    }
    let [Statement::ReturnStatement(r)] = m.value.body.as_ref()?.statements.as_slice() else {
        return None;
    };
    let Expression::CallExpression(c) = strip_parens(r.argument.as_ref()?) else {
        return None;
    };
    if c.optional {
        return None;
    }
    let Expression::StaticMemberExpression(run_m) = strip_parens(&c.callee) else {
        return None;
    };
    let Expression::StaticMemberExpression(fld_m) = strip_parens(&run_m.object) else {
        return None;
    };
    if run_m.property.name != "run"
        || fld_m.property.name != field
        || !is_own_class_ref(&fld_m.object, semantic, class)
    {
        return None;
    }
    let [arg0, arg1] = c.arguments.as_slice() else {
        return None;
    };
    let Some(Expression::Identifier(cb_ref)) = arg1.as_expression().map(strip_parens) else {
        return None;
    };
    if cb_ref.name != cb_id.name {
        return None;
    }
    match arg0.as_expression().map(strip_parens)? {
        Expression::Identifier(tx_ref) if tx_ref.name == tx_id.name => Some(None),
        Expression::ObjectExpression(o) => {
            let mut client_key = None;
            let mut queue_key = None;
            for prop in &o.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                let k = key_name(&p.key)?;
                match strip_parens(&p.value) {
                    Expression::Identifier(id) if id.name == tx_id.name && client_key.is_none() => {
                        client_key = Some(k);
                    }
                    Expression::ArrayExpression(arr)
                        if arr.elements.is_empty() && queue_key.is_none() =>
                    {
                        queue_key = Some(k);
                    }
                    _ => return None,
                }
            }
            Some(Some((client_key?, queue_key?)))
        }
        _ => None,
    }
}

/// `static [async] afterCommit(cb) { const store = this.storage.getStore(); if (!store) return cb(); store.<queue>.push(cb); }`:
/// returns `<queue>`.
fn after_commit_helper_key(
    m: &MethodDefinition<'_>,
    semantic: &Semantic<'_>,
    class: SymbolId,
    field: &str,
    get_store_helpers: &HashSet<String>,
) -> Option<String> {
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Method
        || m.value.generator
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let [p_cb] = m.value.params.items.as_slice() else {
        return None;
    };
    if p_cb.initializer.is_some() {
        return None;
    }
    let cb_id = p_cb.pattern.get_binding_identifier()?;
    let cb_sym = cb_id.symbol_id.get()?;
    if semantic.scoping().symbol_is_mutated(cb_sym) {
        return None;
    }
    let [s_decl, s_if, s_push] = m.value.body.as_ref()?.statements.as_slice() else {
        return None;
    };
    let (store_id, store_init) = const_binding(s_decl)?;
    let store_sym = store_id.symbol_id.get()?;
    if semantic.scoping().symbol_is_mutated(store_sym)
        || !is_own_get_store_call(store_init?, semantic, class, field, get_store_helpers)
    {
        return None;
    }
    let Statement::IfStatement(if_stmt) = s_if else {
        return None;
    };
    if if_stmt.alternate.is_some() {
        return None;
    }
    let neg_store = matches!(
        strip_parens(&if_stmt.test),
        Expression::UnaryExpression(u)
            if u.operator == UnaryOperator::LogicalNot
                && matches!(strip_parens(&u.argument), Expression::Identifier(id) if id.name == store_id.name)
    );
    if !neg_store {
        return None;
    }
    let Statement::ReturnStatement(ret) = single_stmt(&if_stmt.consequent)? else {
        return None;
    };
    if !is_call_of(ret.argument.as_ref()?, cb_id.name.as_str()) {
        return None;
    }
    let Statement::ExpressionStatement(expr_stmt) = s_push else {
        return None;
    };
    let Expression::CallExpression(push_call) = strip_parens(&expr_stmt.expression) else {
        return None;
    };
    let [push_arg] = push_call.arguments.as_slice() else {
        return None;
    };
    if !matches!(
        push_arg.as_expression().map(strip_parens),
        Some(Expression::Identifier(id)) if id.name == cb_id.name
    ) {
        return None;
    }
    let push_mem = unwrap_static_member(&push_call.callee)?;
    if push_mem.property.name != "push" {
        return None;
    }
    let queue_mem = unwrap_static_member(&push_mem.object)?;
    if !matches!(
        strip_parens(&queue_mem.object),
        Expression::Identifier(id) if id.name == store_id.name
    ) {
        return None;
    }
    Some(queue_mem.property.name.as_str().to_owned())
}

/// The async-local store an ambient wrapper keeps its context in, and the
/// context's shape: the transaction client itself (`client_key` none), or
/// an object with it under `client_key` and the after-commit queue under
/// `queue_key`.
#[derive(Clone)]
pub(crate) struct AmbientStore {
    store: StoreRef,
    /// The body joins an open transaction (`if (<store>.getStore()) return work();`
    /// or `const current = <store>.getStore()?.tx; if (current) return work(current);`).
    joins: bool,
    /// The wrapper passes the transaction client as the 1st argument to `work`.
    passes_tx: bool,
    client_key: Option<String>,
    queue_key: Option<String>,
}

fn ambient_shape<'a>(func: &Func<'a>, work_at: usize, data: &TableAccess) -> Option<Shape<'a>> {
    let (params, body) = match func.kind {
        FuncKind::Function(f) => {
            if f.generator {
                return None;
            }
            (&f.params, Body::Stmts(&f.body.as_ref()?.statements))
        }
        FuncKind::Arrow(a) => (&a.params, Body::of_arrow(&a.body)),
    };
    if params.rest.is_some() || params.items.iter().any(|p| p.initializer.is_some()) {
        return None;
    }
    let work_param = params.items.get(work_at)?;
    let id = work_param.pattern.get_binding_identifier()?;
    let work = id.name.as_str();
    let mut stores = Vec::new();
    let mut shape = Shape {
        work: id.symbol_id.get(),
        joins: false,
        join_passes_tx: false,
        join_client_key: None,
        join_client_getter_spans: Vec::new(),
        current: None,
        passes_tx: false,
        tx_param: None,
        res: None,
        stores: Vec::new(),
        run_store_id_span: None,
        snapshot_store_call_span: None,
        client_key: None,
        queue: None,
        result: None,
        tx_open: ShapeTxOpen::Direct,
    };
    let stmts = match body {
        Body::Expr(e) => {
            let parsed = store_transaction(e, work, QueueMode::None, data)?;
            shape.run_store_id_span = Some(parsed.run_store.id().span);
            stores.push(parsed.run_store);
            shape.passes_tx = parsed.passes_tx;
            shape.tx_param = parsed.tx_param;
            shape.tx_open = parsed.tx_open;
            shape.stores = stores;
            return Some(shape);
        }
        Body::Stmts(stmts) => stmts,
    };

    // Optional join prefix (1 statement or 2 statements).
    let rest = if let Some((join_info, rest)) = parse_join_prefix(stmts, work) {
        shape.joins = true;
        shape.join_passes_tx = join_info.passes_tx;
        shape.join_client_key = join_info.client_key;
        shape.join_client_getter_spans = join_info.client_getter_spans;
        shape.current = join_info.current;
        stores.extend(join_info.stores);
        rest
    } else {
        stmts
    };

    match rest {
        [Statement::ReturnStatement(r)] => {
            let parsed = store_transaction(r.argument.as_ref()?, work, QueueMode::None, data)?;
            shape.run_store_id_span = Some(parsed.run_store.id().span);
            stores.push(parsed.run_store);
            shape.passes_tx = parsed.passes_tx;
            shape.tx_param = parsed.tx_param;
            shape.tx_open = parsed.tx_open;
        }
        [queue, result, hooks, Statement::ReturnStatement(r)] => {
            let (queue_id, queue_init, is_let) = binding_const_or_let(queue)?;
            if !matches!(strip_parens(queue_init?), Expression::ArrayExpression(a) if a.elements.is_empty())
            {
                return None;
            }
            let (result_id, result_init) = const_binding(result)?;
            let queue_name = queue_id.name.as_str();
            let mode = if is_let {
                QueueMode::Snapshot(queue_name)
            } else {
                QueueMode::PreAllocated(queue_name)
            };
            let parsed = store_transaction(result_init?, work, mode, data)?;
            shape.run_store_id_span = Some(parsed.run_store.id().span);
            stores.push(parsed.run_store);
            if let Some(snap_store) = parsed.snapshot_store {
                stores.push(snap_store);
            }
            shape.snapshot_store_call_span = parsed.snapshot_store_call_span;
            shape.passes_tx = parsed.passes_tx;
            shape.tx_param = parsed.tx_param;
            shape.res = parsed.res;
            shape.tx_open = parsed.tx_open;
            let queue_key = parsed.queue_key?;
            let hook = hooks_loop(hooks, queue_name)?;
            if !matches!(r.argument.as_ref().map(strip_parens), Some(Expression::Identifier(i)) if i.name == result_id.name)
            {
                return None;
            }
            shape.client_key = parsed.client_key;
            shape.queue = Some(Queue {
                symbol: queue_id.symbol_id.get()?,
                hook: hook.symbol_id.get()?,
                key: queue_key,
                reassigned: is_let,
            });
            shape.result = Some(result_id.symbol_id.get()?);
        }
        _ => return None,
    }
    shape.stores = stores;
    Some(shape)
}

/// `const <name> = <init>;`, one plain binding.
fn const_binding<'b, 'a>(
    stmt: &'b Statement<'a>,
) -> Option<(
    &'b oxc_ast::ast::BindingIdentifier<'a>,
    Option<&'b Expression<'a>>,
)> {
    let (id, init, is_let) = binding_const_or_let(stmt)?;
    (!is_let).then_some((id, init))
}

/// `const` or `let` single plain identifier binding.
fn binding_const_or_let<'b, 'a>(
    stmt: &'b Statement<'a>,
) -> Option<(
    &'b oxc_ast::ast::BindingIdentifier<'a>,
    Option<&'b Expression<'a>>,
    bool,
)> {
    let Statement::VariableDeclaration(d) = stmt else {
        return None;
    };
    let [decl] = d.declarations.as_slice() else {
        return None;
    };
    let is_let = match d.kind {
        VariableDeclarationKind::Const => false,
        VariableDeclarationKind::Let => true,
        _ => return None,
    };
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    Some((id, decl.init.as_ref(), is_let))
}

/// The one statement `stmt` holds, unwrapping a single-statement block.
fn single_stmt<'b, 'a>(stmt: &'b Statement<'a>) -> Option<&'b Statement<'a>> {
    match stmt {
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [only] => Some(only),
            _ => None,
        },
        other => Some(other),
    }
}

/// `for (const <hook> of <queue>) await <hook>();`: the hook.
fn hooks_loop<'b, 'a>(
    stmt: &'b Statement<'a>,
    queue: &str,
) -> Option<&'b oxc_ast::ast::BindingIdentifier<'a>> {
    let Statement::ForOfStatement(f) = stmt else {
        return None;
    };
    if f.r#await || !matches!(strip_parens(&f.right), Expression::Identifier(q) if q.name == queue)
    {
        return None;
    }
    let oxc_ast::ast::ForStatementLeft::VariableDeclaration(d) = &f.left else {
        return None;
    };
    let [decl] = d.declarations.as_slice() else {
        return None;
    };
    let BindingPattern::BindingIdentifier(hook) = &decl.id else {
        return None;
    };
    let body = single_stmt(&f.body)?;
    let Statement::ExpressionStatement(e) = body else {
        return None;
    };
    (matches!(strip_parens(&e.expression), Expression::AwaitExpression(_))
        && is_call_of(&e.expression, hook.name.as_str()))
    .then_some(hook)
}

/// A function's body: statements, or the expression an arrow returns.
enum Body<'b, 'a> {
    Stmts(&'b [Statement<'a>]),
    Expr(&'b Expression<'a>),
}

impl<'b, 'a> Body<'b, 'a> {
    fn of_arrow(body: &'b ArrowFunctionBody<'a>) -> Self {
        match body {
            ArrowFunctionBody::FunctionBody(b) => Body::Stmts(&b.statements),
            other => match other.as_expression() {
                Some(e) => Body::Expr(e),
                None => Body::Stmts(&[]),
            },
        }
    }
    /// The one value it returns, when that is all it does.
    fn only_return(&self) -> Option<&'b Expression<'a>> {
        match self {
            Body::Expr(e) => Some(e),
            Body::Stmts([Statement::ReturnStatement(r)]) => r.argument.as_ref(),
            Body::Stmts(_) => None,
        }
    }
}

fn unwrap_await<'b, 'a>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    match strip_parens(e) {
        Expression::AwaitExpression(a) => unwrap_await(&a.argument),
        other => other,
    }
}

/// `work()`, awaited or not.
fn is_call_of(e: &Expression<'_>, work: &str) -> bool {
    matches!(unwrap_await(e), Expression::CallExpression(c)
        if c.arguments.is_empty()
            && matches!(strip_parens(&c.callee), Expression::Identifier(id) if id.name == work))
}

/// `work(arg)` where `arg` is `ident_name`, awaited or not.
fn is_call_of_one_ident(e: &Expression<'_>, work: &str, arg_name: &str) -> bool {
    matches!(unwrap_await(e), Expression::CallExpression(c)
        if matches!(strip_parens(&c.callee), Expression::Identifier(id) if id.name == work)
            && matches!(c.arguments.as_slice(), [arg] if matches!(arg.as_expression().map(strip_parens), Some(Expression::Identifier(a)) if a.name == arg_name)))
}

/// `<store>.<method>(...)` with `<store>` a plain identifier or a static
/// field of one (`TxContext.storage`): the call and the receiver.
fn store_call<'a>(
    e: &'a Expression<'a>,
    method: &str,
) -> Option<(&'a CallExpression<'a>, StoreExpr<'a>)> {
    let Expression::CallExpression(c) = unwrap_await(e) else {
        return None;
    };
    let member = strip_parens(&c.callee).as_member_expression()?;
    if prop_name(member) != Some(method) {
        return None;
    }
    match strip_parens(member.object()) {
        Expression::Identifier(id) => Some((c, StoreExpr::Const(id))),
        Expression::StaticMemberExpression(f) => match strip_parens(&f.object) {
            Expression::Identifier(id) => Some((c, StoreExpr::Field(id, f.property.name.as_str()))),
            _ => None,
        },
        _ => None,
    }
}

/// `<store>.getStore()` or `<Class>.<getStoreHelper>()`: the call and receiver.
fn store_get_call<'a>(e: &'a Expression<'a>) -> Option<(&'a CallExpression<'a>, StoreExpr<'a>)> {
    if let Some((c, s)) = store_call(e, "getStore") {
        return c.arguments.is_empty().then_some((c, s));
    }
    let c = unwrap_call(e)?;
    if !c.arguments.is_empty() {
        return None;
    }
    let m = unwrap_static_member(&c.callee)?;
    let Expression::Identifier(id) = strip_parens(&m.object) else {
        return None;
    };
    Some((c, StoreExpr::GetStoreHelper(id, m.property.name.as_str())))
}

/// Whether `member_node` is mutated or deleted (walking through casts/parens).
fn is_member_mutated(sem: &Semantic<'_>, member_node: NodeId) -> bool {
    let nodes = sem.nodes();
    let mut cur = member_node;
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return false;
        }
        let span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_) => {
                cur = parent;
            }
            AstKind::AssignmentExpression(a) => return a.left.span() == span,
            AstKind::UpdateExpression(_)
            | AstKind::ArrayAssignmentTarget(_)
            | AstKind::ObjectAssignmentTarget(_)
            | AstKind::AssignmentTargetRest(_)
            | AstKind::AssignmentTargetWithDefault(_)
            | AstKind::AssignmentTargetPropertyProperty(_)
            | AstKind::ForInStatement(_)
            | AstKind::ForOfStatement(_) => return true,
            AstKind::UnaryExpression(u) => return u.operator == UnaryOperator::Delete,
            _ => return false,
        }
    }
}

/// Whether the context `<store>.getStore()` gives at `node` (the call, or a
/// reference to a `const` holding it) is only tested (`if (ctx)`, `!ctx`),
/// read for its transaction client (never written), or used to queue a hook
/// (`ctx.<queue>.push(...)`): then the extractor sees every hook queued and
/// nothing replaces the client or the queue (#98).
fn context_use_ok(sem: &Semantic<'_>, node: NodeId, client: &str, queue: &str, depth: u32) -> bool {
    let nodes = sem.nodes();
    let mut node = node;
    let mut parent = nodes.parent_id(node);
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::ChainExpression(_)
    ) {
        node = parent;
        parent = nodes.parent_id(node);
    }
    let span = nodes.kind(node).span();
    match nodes.kind(parent) {
        AstKind::IfStatement(i) => i.test.span() == span,
        AstKind::UnaryExpression(u) => u.operator == UnaryOperator::LogicalNot,
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            let key = m.property.name.as_str();
            let written = is_member_mutated(sem, parent);
            if key == client {
                return !written;
            }
            if key != queue || written {
                return false;
            }
            let push = nodes.parent_id(parent);
            matches!(nodes.kind(push), AstKind::StaticMemberExpression(p)
                if p.property.name == "push" && p.object.span() == m.span)
                && matches!(nodes.parent_kind(push), AstKind::CallExpression(c)
                    if c.callee.span() == nodes.kind(push).span())
        }
        AstKind::VariableDeclarator(d)
            if depth == 0 && d.init.as_ref().is_some_and(|i| i.span() == span) =>
        {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                return false;
            };
            let Some(symbol) = id.symbol_id.get() else {
                return false;
            };
            !sem.scoping().symbol_is_mutated(symbol)
                && sem
                    .scoping()
                    .get_resolved_references(symbol)
                    .all(|r| context_use_ok(sem, r.node_id(), client, queue, depth + 1))
        }
        _ => false,
    }
}

struct JoinInfo<'a> {
    stores: Vec<StoreExpr<'a>>,
    passes_tx: bool,
    client_key: Option<String>,
    client_getter_spans: Vec<Span>,
    current: Option<(SymbolId, usize)>,
}

/// Matches the optional join prefix at the start of an ambient wrapper:
/// - 1-stmt: `if (<store>.getStore()) return work();`,
///   `if (<Class>.<helper>()) return work();`,
///   `if (<Class>.<txGetter>) return work(<Class>.<txGetter>);`
/// - 2-stmt: `const current = <store>.getStore()?.<client>; if (current) return work(current);`,
///   `const current = <Class>.<txGetter>; if (current) return work(current);`,
///   `const current = <store>.getStore(); if (current) return work(current.<client>);` (or `work()`)
fn parse_join_prefix<'a>(
    stmts: &'a [Statement<'a>],
    work: &str,
) -> Option<(JoinInfo<'a>, &'a [Statement<'a>])> {
    // 1-statement join.
    if let Some((first @ Statement::IfStatement(s), rest)) = stmts.split_first()
        && !rest.is_empty()
    {
        if let Some(store) = join_store(first, work) {
            return Some((
                JoinInfo {
                    stores: vec![store],
                    passes_tx: false,
                    client_key: None,
                    client_getter_spans: Vec::new(),
                    current: None,
                },
                rest,
            ));
        }
        // `if (TxContext.tx) return work(TxContext.tx);`
        if s.alternate.is_none()
            && let Some(test_mem) = unwrap_static_member(&s.test)
            && let Expression::Identifier(test_cls) = strip_parens(&test_mem.object)
            && let Some(Statement::ReturnStatement(r)) = single_stmt(&s.consequent)
            && let Some(Expression::CallExpression(call)) = r.argument.as_ref().map(unwrap_await)
            && matches!(strip_parens(&call.callee), Expression::Identifier(id) if id.name == work)
            && let [arg] = call.arguments.as_slice()
            && let Some(arg_mem) = arg.as_expression().and_then(unwrap_static_member)
            && let Expression::Identifier(arg_cls) = strip_parens(&arg_mem.object)
            && arg_cls.name == test_cls.name
            && arg_mem.property.name == test_mem.property.name
        {
            return Some((
                JoinInfo {
                    stores: vec![
                        StoreExpr::ClientGetter(test_cls, test_mem.property.name.as_str()),
                        StoreExpr::ClientGetter(arg_cls, arg_mem.property.name.as_str()),
                    ],
                    passes_tx: true,
                    client_key: None,
                    client_getter_spans: vec![test_mem.span, arg_mem.span],
                    current: None,
                },
                rest,
            ));
        }
    }

    // 2-statement join: `const current = ...; if (current) return callback(current);`
    if stmts.len() >= 3
        && let (decl, Statement::IfStatement(s), rest) = (&stmts[0], &stmts[1], &stmts[2..])
        && s.alternate.is_none()
        && let Some((cur_id, Some(cur_init))) = const_binding(decl)
        && let Some(cur_sym) = cur_id.symbol_id.get()
        && let Some(Statement::ReturnStatement(r)) = single_stmt(&s.consequent)
        && let Some(ret_expr) = r.argument.as_ref()
    {
        let cur_name = cur_id.name.as_str();
        // Case A: `const current = <store>.getStore()?.<client_key>` or `TxContext.tx`
        //         `if (current) return callback(current);` (or `return callback();`)
        if matches!(strip_parens(&s.test), Expression::Identifier(id) if id.name == cur_name) {
            if let Some(mem) = unwrap_static_member(cur_init) {
                if let Some((_, store)) = store_get_call(&mem.object) {
                    let client_key = mem.property.name.as_str().to_owned();
                    if is_call_of_one_ident(ret_expr, work, cur_name) {
                        return Some((
                            JoinInfo {
                                stores: vec![store],
                                passes_tx: true,
                                client_key: Some(client_key),
                                client_getter_spans: Vec::new(),
                                current: Some((cur_sym, 2)),
                            },
                            rest,
                        ));
                    }
                    if is_call_of(ret_expr, work) {
                        return Some((
                            JoinInfo {
                                stores: vec![store],
                                passes_tx: false,
                                client_key: Some(client_key),
                                client_getter_spans: Vec::new(),
                                current: Some((cur_sym, 1)),
                            },
                            rest,
                        ));
                    }
                } else if let Expression::Identifier(cls_id) = strip_parens(&mem.object) {
                    // `const current = TxContext.tx;`
                    let store = StoreExpr::ClientGetter(cls_id, mem.property.name.as_str());
                    if is_call_of_one_ident(ret_expr, work, cur_name) {
                        return Some((
                            JoinInfo {
                                stores: vec![store],
                                passes_tx: true,
                                client_key: None,
                                client_getter_spans: vec![mem.span],
                                current: Some((cur_sym, 2)),
                            },
                            rest,
                        ));
                    }
                    if is_call_of(ret_expr, work) {
                        return Some((
                            JoinInfo {
                                stores: vec![store],
                                passes_tx: false,
                                client_key: None,
                                client_getter_spans: vec![mem.span],
                                current: Some((cur_sym, 1)),
                            },
                            rest,
                        ));
                    }
                }
            }
            // Case B: `const current = <store>.getStore();`
            //         `if (current) return callback(current.<client_key>);` or `return callback();`
            if let Some((_, store)) = store_get_call(cur_init) {
                if is_call_of(ret_expr, work) {
                    return Some((
                        JoinInfo {
                            stores: vec![store],
                            passes_tx: false,
                            client_key: None,
                            client_getter_spans: Vec::new(),
                            current: Some((cur_sym, 1)),
                        },
                        rest,
                    ));
                }
                if let Expression::CallExpression(c) = unwrap_await(ret_expr)
                    && matches!(strip_parens(&c.callee), Expression::Identifier(id) if id.name == work)
                    && let [arg] = c.arguments.as_slice()
                    && let Some(arg_mem) = arg.as_expression().and_then(unwrap_static_member)
                    && matches!(strip_parens(&arg_mem.object), Expression::Identifier(id) if id.name == cur_name)
                {
                    return Some((
                        JoinInfo {
                            stores: vec![store],
                            passes_tx: true,
                            client_key: Some(arg_mem.property.name.as_str().to_owned()),
                            client_getter_spans: Vec::new(),
                            current: Some((cur_sym, 2)),
                        },
                        rest,
                    ));
                }
            }
        }
    }

    None
}

/// `if (<store>.getStore()) return work();`, or `if (<class>.<helper>())`
/// with a static helper of the store's class: the store.
fn join_store<'a>(stmt: &'a Statement<'a>, work: &str) -> Option<StoreExpr<'a>> {
    let Statement::IfStatement(s) = stmt else {
        return None;
    };
    let (call, store) = store_get_call(&s.test)?;
    let store = match store {
        StoreExpr::GetStoreHelper(id, h) => StoreExpr::JoinTestHelper(id, h),
        other => other,
    };
    let body = single_stmt(&s.consequent)?;
    let returns_work = matches!(body, Statement::ReturnStatement(r)
        if r.argument.as_ref().is_some_and(|e| is_call_of(e, work)));
    (call.arguments.is_empty() && s.alternate.is_none() && returns_work).then_some(store)
}

enum QueueMode<'a> {
    None,
    PreAllocated(&'a str),
    Snapshot(&'a str),
}

struct ParsedTx<'a> {
    run_store: StoreExpr<'a>,
    snapshot_store: Option<StoreExpr<'a>>,
    snapshot_store_call_span: Option<Span>,
    client_key: Option<String>,
    queue_key: Option<String>,
    passes_tx: bool,
    tx_param: Option<(SymbolId, usize)>,
    res: Option<SymbolId>,
    tx_open: ShapeTxOpen<'a>,
}

/// Parses `<tx_open>(<tx_cb>, options?)` where `<tx_open>` is:
/// - `<client>.<open a transaction>` (existing),
/// - `super.<open a transaction>`, or
/// - `this.<private_helper>` (validated later by `validate_private_tx_helper`).
fn store_transaction<'a>(
    e: &'a Expression<'a>,
    work: &str,
    mode: QueueMode<'a>,
    data: &TableAccess,
) -> Option<ParsedTx<'a>> {
    // When there is a queue, the transaction call must be awaited so the
    // after-commit loop runs after the commit.
    if !matches!(mode, QueueMode::None)
        && !matches!(strip_parens(e), Expression::AwaitExpression(_))
    {
        return None;
    }
    let Expression::CallExpression(call) = unwrap_await(e) else {
        return None;
    };
    if call.arguments.is_empty()
        || call.arguments.len() > 2
        || call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }
    let member = strip_parens(&call.callee).as_member_expression()?;
    let tx_open = match strip_parens(member.object()) {
        Expression::Super(_) => {
            let method = prop_name(member)?;
            if !data.opens_transaction(method) {
                return None;
            }
            ShapeTxOpen::Super {
                call,
                method: method.to_owned(),
            }
        }
        Expression::ThisExpression(_) => {
            if let Some(method) = prop_name(member) {
                if data.opens_transaction(method) {
                    ShapeTxOpen::Direct
                } else {
                    ShapeTxOpen::ThisHelper {
                        outer_call: call,
                        name: method.to_owned(),
                    }
                }
            } else if let oxc_ast::ast::MemberExpression::PrivateFieldExpression(p) = member {
                ShapeTxOpen::ThisHelper {
                    outer_call: call,
                    name: format!("#{}", p.field.name),
                }
            } else {
                return None;
            }
        }
        _ => {
            let method = prop_name(member)?;
            if !data.opens_transaction(method) {
                return None;
            }
            ShapeTxOpen::Direct
        }
    };

    let (params, body) = match &call.arguments[0] {
        Argument::ArrowFunctionExpression(a) => (&a.params, Body::of_arrow(&a.body)),
        Argument::FunctionExpression(f) => {
            if f.generator {
                return None;
            }
            (&f.params, Body::Stmts(&f.body.as_ref()?.statements))
        }
        _ => return None,
    };
    if params.rest.is_some() {
        return None;
    }
    let [param] = params.items.as_slice() else {
        return None;
    };
    if param.initializer.is_some() {
        return None;
    }
    let tx_id = param.pattern.get_binding_identifier()?;
    let tx = tx_id.name.as_str();
    let tx_sym = tx_id.symbol_id.get()?;
    let run_expr = body.only_return()?;

    match mode {
        QueueMode::None => {
            // Direct `<store>.run(tx, work)` or `<store>.run(tx, () => work(tx))`
            // or `<TxContext>.run(tx, () => work(tx))`.
            let (run_call, run_store, is_helper) = parse_run_call(run_expr)?;
            let [context, arg_cb] = run_call.arguments.as_slice() else {
                return None;
            };
            if !matches!(
                context.as_expression().map(strip_parens),
                Some(Expression::Identifier(a)) if a.name == tx
            ) {
                return None;
            }
            let _ = is_helper;
            let passes_tx = match_simple_work_arg(arg_cb, work, tx)?;
            let tx_uses = if passes_tx { 2 } else { 1 };
            Some(ParsedTx {
                run_store,
                snapshot_store: None,
                snapshot_store_call_span: None,
                client_key: None,
                queue_key: None,
                passes_tx,
                tx_param: Some((tx_sym, tx_uses)),
                res: None,
                tx_open,
            })
        }
        QueueMode::PreAllocated(queue) => {
            let (run_call, run_store) = store_call(run_expr, "run")?;
            let [context, arg_cb] = run_call.arguments.as_slice() else {
                return None;
            };
            let Argument::ObjectExpression(o) = context else {
                return None;
            };
            let (client_key, queue_key) = parse_context_obj(o, tx, ContextQueue::Ident(queue))?;
            let passes_tx = match_simple_work_arg(arg_cb, work, tx)?;
            let tx_uses = if passes_tx { 2 } else { 1 };
            Some(ParsedTx {
                run_store,
                snapshot_store: None,
                snapshot_store_call_span: None,
                client_key: Some(client_key),
                queue_key: Some(queue_key),
                passes_tx,
                tx_param: Some((tx_sym, tx_uses)),
                res: None,
                tx_open,
            })
        }
        QueueMode::Snapshot(queue) => {
            let (run_call, run_store, is_helper) = parse_run_call(run_expr)?;
            let [context, arg_cb] = run_call.arguments.as_slice() else {
                return None;
            };
            let (client_key, run_queue_key) = if is_helper {
                if !matches!(
                    context.as_expression().map(strip_parens),
                    Some(Expression::Identifier(a)) if a.name == tx
                ) {
                    return None;
                }
                (None, None)
            } else {
                let Argument::ObjectExpression(o) = context else {
                    return None;
                };
                let (ck, qk) = parse_context_obj(o, tx, ContextQueue::EmptyArray)?;
                (Some(ck), Some(qk))
            };
            // `arg_cb` must be `async () => { const res = await work(tx?); queue = [...store.getStore()!.<queue_key>]; return res; }`
            let (cb_params, cb_stmts) = match arg_cb {
                Argument::ArrowFunctionExpression(a) => match &a.body {
                    ArrowFunctionBody::FunctionBody(b) => (&a.params, b.statements.as_slice()),
                    _ => return None,
                },
                Argument::FunctionExpression(f) => {
                    if f.generator {
                        return None;
                    }
                    (&f.params, f.body.as_ref()?.statements.as_slice())
                }
                _ => return None,
            };
            if !cb_params.items.is_empty() || cb_params.rest.is_some() {
                return None;
            }
            let [s_res, s_snap, Statement::ReturnStatement(s_ret)] = cb_stmts else {
                return None;
            };
            let (res_id, res_init) = const_binding(s_res)?;
            let res_init = res_init?;
            // Must be awaited so the snapshot happens after `work` settles.
            if !matches!(strip_parens(res_init), Expression::AwaitExpression(_)) {
                return None;
            }
            let passes_tx = if is_call_of_one_ident(res_init, work, tx) {
                true
            } else if is_call_of(res_init, work) {
                false
            } else {
                return None;
            };
            // `afterCommit = [...TxContext.getStore()!.afterCommit];`
            let Statement::ExpressionStatement(snap_stmt) = s_snap else {
                return None;
            };
            let Expression::AssignmentExpression(assign) = strip_parens(&snap_stmt.expression)
            else {
                return None;
            };
            if assign.operator != AssignmentOperator::Assign {
                return None;
            }
            let AssignmentTarget::AssignmentTargetIdentifier(lhs_id) = &assign.left else {
                return None;
            };
            if lhs_id.name != queue {
                return None;
            }
            let Expression::ArrayExpression(arr) = strip_parens(&assign.right) else {
                return None;
            };
            let [ArrayExpressionElement::SpreadElement(spread)] = arr.elements.as_slice() else {
                return None;
            };
            let snap_mem = unwrap_static_member(&spread.argument)?;
            let (snap_call, snap_store) = store_get_call(&snap_mem.object)?;
            let snap_queue_key = snap_mem.property.name.as_str().to_owned();
            if let Some(ref rqk) = run_queue_key
                && rqk != &snap_queue_key
            {
                return None;
            }
            if !matches!(
                s_ret.argument.as_ref().map(strip_parens),
                Some(Expression::Identifier(r)) if r.name == res_id.name
            ) {
                return None;
            }
            let tx_uses = if passes_tx { 2 } else { 1 };
            Some(ParsedTx {
                run_store,
                snapshot_store: Some(snap_store),
                snapshot_store_call_span: Some(snap_call.span),
                client_key,
                queue_key: Some(snap_queue_key),
                passes_tx,
                tx_param: Some((tx_sym, tx_uses)),
                res: res_id.symbol_id.get(),
                tx_open,
            })
        }
    }
}

/// Parses either `<store>.run(...)` (direct `AsyncLocalStorage.run`,
/// `is_helper = false`) or `<Class>.<runHelper>(...)` (`is_helper = true`).
fn parse_run_call<'a>(
    e: &'a Expression<'a>,
) -> Option<(&'a CallExpression<'a>, StoreExpr<'a>, bool)> {
    let Expression::CallExpression(c) = unwrap_await(e) else {
        return None;
    };
    let member = strip_parens(&c.callee).as_member_expression()?;
    let method = prop_name(member)?;
    match strip_parens(member.object()) {
        Expression::StaticMemberExpression(f) if method == "run" => {
            if let Expression::Identifier(id) = strip_parens(&f.object) {
                return Some((c, StoreExpr::Field(id, f.property.name.as_str()), false));
            }
            None
        }
        Expression::Identifier(id) => {
            if method == "run" {
                // Ambiguous syntactically between `constStore.run(...)` and
                // `TxContext.run(...)`: check `RunHelper` vs `Const` by
                // inspecting argument 0? No: `store_ref` distinguishes `Const`
                // from `RunHelper`! Distinguish by whether arg0 is an object
                // literal (`constStore.run({ ... }, cb)`) or whether the target
                // is a class in `store_ref`. Here, if `store_call` matches
                // `Const`, wait: `TxContext.run(tx, cb)` ALSO has `id` + `"run"`!
                // Wait: in `QueueMode::Snapshot`, `TxContext.run(tx, cb)` has
                // Identifier arg0 (`is_helper = true`), while `constStore.run({ ... }, cb)`
                // has ObjectExpression arg0 (`is_helper = false`)!
                let is_helper = matches!(
                    c.arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .map(strip_parens),
                    Some(Expression::Identifier(_))
                );
                let expr = if is_helper {
                    StoreExpr::RunHelper(id, method)
                } else {
                    StoreExpr::Const(id)
                };
                Some((c, expr, is_helper))
            } else {
                Some((c, StoreExpr::RunHelper(id, method), true))
            }
        }
        _ => None,
    }
}

/// Matches either `work` (`passes_tx = false`), `() => work()` (`passes_tx = false`),
/// or `() => work(tx)` (`passes_tx = true`).
fn match_simple_work_arg(arg: &Argument<'_>, work: &str, tx: &str) -> Option<bool> {
    match arg {
        Argument::Identifier(w) if w.name == work => Some(false),
        Argument::ArrowFunctionExpression(a) => {
            if !a.params.items.is_empty() || a.params.rest.is_some() {
                return None;
            }
            let ret = Body::of_arrow(&a.body).only_return()?;
            if is_call_of_one_ident(ret, work, tx) {
                Some(true)
            } else if is_call_of(ret, work) {
                Some(false)
            } else {
                None
            }
        }
        Argument::FunctionExpression(f) => {
            if f.generator || !f.params.items.is_empty() || f.params.rest.is_some() {
                return None;
            }
            let ret = Body::Stmts(&f.body.as_ref()?.statements).only_return()?;
            if is_call_of_one_ident(ret, work, tx) {
                Some(true)
            } else if is_call_of(ret, work) {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

enum ContextQueue<'b> {
    Ident(&'b str),
    EmptyArray,
}

fn parse_context_obj(
    o: &oxc_ast::ast::ObjectExpression<'_>,
    tx: &str,
    queue: ContextQueue<'_>,
) -> Option<(String, String)> {
    let ident = |e: &Expression<'_>, name: &str| matches!(strip_parens(e), Expression::Identifier(i) if i.name == name);
    let mut client_key = None;
    let mut queue_key = None;
    for prop in &o.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = key_name(&p.key)?;
        if ident(&p.value, tx) && client_key.is_none() {
            client_key = Some(key);
        } else {
            let is_queue = match queue {
                ContextQueue::Ident(q) => ident(&p.value, q),
                ContextQueue::EmptyArray => {
                    matches!(strip_parens(&p.value), Expression::ArrayExpression(a) if a.elements.is_empty())
                }
            };
            if is_queue && queue_key.is_none() {
                queue_key = Some(key);
            } else {
                return None;
            }
        }
    }
    Some((client_key?, queue_key?))
}
