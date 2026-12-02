//! Transaction wrappers, ambient `AsyncLocalStorage` stores, after-commit
//! hooks, and the AST shape checks that validate them.

use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrowFunctionBody, BindingPattern, CallExpression, ClassElement, Expression,
    IdentifierReference, MethodDefinitionKind, ObjectPropertyKind, Statement, UnaryOperator,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use super::super::ops::{self, ICond, IOp};
use super::super::value::{Func, FuncKind, Handle, Value};
use super::super::{BindKind, Extractor};
use super::{key_name, prop_name, strip_parens};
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
        if let Some((at, work)) = self.ambient_callback(&args) {
            let Some(store) = self.ambient_shape_ok(&func, func.bound.len() + at) else {
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.mark_sites(e);
                    }
                }
                self.mark_value_sites(&Value::Func(func.clone()));
                let params = match func.kind {
                    FuncKind::Function(f) => &f.params,
                    FuncKind::Arrow(a) => &a.params,
                };
                for init in params.items.iter().filter_map(|p| p.initializer.as_deref()) {
                    self.mark_sites(init);
                }
                self.havoc_all(
                    call.span,
                    format!("the ambient wrapper `{wrapper}` is not `if (store.getStore()) return work(); return client.<open a transaction>((tx) => store.run(tx, work), options);`, nor that with a context `{{ client: tx, queue }}` and the queue's hooks run after the commit: anything may happen to tracked rows here"),
                );
                return Value::Unknown;
            };
            return self.ambient_wrapper_call(call, &func, args, &work, wrapper, store);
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
    /// The callback of a call to a configured wrapper that is ambient: the
    /// project names ambient clients, and the callback takes no client.
    fn ambient_callback(&self, args: &[Value<'a>]) -> Option<(usize, Rc<Func<'a>>)> {
        if self.p.config.transactions.ambient.is_empty() {
            return None;
        }
        args.iter().enumerate().find_map(|(i, a)| match a {
            Value::Func(f) => {
                let params = match f.kind {
                    FuncKind::Function(func) => &func.params,
                    FuncKind::Arrow(arrow) => &arrow.params,
                };
                (params.items.is_empty() && params.rest.is_none()).then(|| (i, f.clone()))
            }
            _ => None,
        })
    }
    /// Whether `func` is an ambient wrapper in a shape modeled
    /// (`ambient_shape`), with its `work` parameter never reassigned and every
    /// `<store>` receiver one `new AsyncLocalStorage()` kept as a constant
    /// (the store the ambient clients read, which `anabasis.toml` vouches
    /// for): a module constant, or the static field of a helper class
    /// (`StoreRef`). The store gives what `getStore()` returns inside the
    /// transaction.
    fn ambient_shape_ok(&mut self, func: &Rc<Func<'a>>, work_at: usize) -> Option<AmbientStore> {
        let shape = ambient_shape(func, work_at, self.p.data)?;
        let file = func.file;
        let semantic = &self.p.files[file].semantic;
        let scoping = semantic.scoping();
        // `work` appears only where the shape put it: the join's `work()`
        // and `run`'s argument, nowhere else (an option, the receiver, an
        // assignment, a default parameter). The queue appears only in the
        // context and the loop, the result only where it is returned, and
        // the hook only where the loop calls it.
        let work = shape.work?;
        let uses = |symbol: SymbolId| scoping.get_resolved_reference_ids(symbol).len();
        if uses(work) != shape.stores.len()
            || shape
                .queue
                .as_ref()
                .is_some_and(|q| uses(q.symbol) != 2 || uses(q.hook) != 1)
            || shape.result.is_some_and(|r| uses(r) != 1)
        {
            return None;
        }
        // One store, declared once (here or in a module this file imports,
        // maybe through a barrel) and never reassigned, read only by
        // `getStore()` and entered only by this shape's `run`, wherever it
        // is imported: no other code (an interceptor, another wrapper) can
        // put a transaction in it, or anything else.
        let decls: Vec<Option<StoreRef>> = shape
            .stores
            .iter()
            .map(|s| self.store_ref(file, *s))
            .collect();
        let Some(Some(store)) = decls.first().cloned() else {
            return None;
        };
        if decls.iter().any(|d| d.as_ref() != Some(&store))
            || self.is_mutated(store.owner.0, store.owner.1)
            || !self.store_decl_ok(&store)
        {
            return None;
        }
        let context_ok =
            |sem: &oxc_semantic::Semantic<'_>, call| match (&shape.client_key, &shape.queue) {
                (Some(client), Some(queue)) => context_use_ok(sem, call, client, &queue.key, 0),
                _ => true,
            };
        let run_at = shape.stores.last()?.id().span;
        let owner = store.owner;
        let class_span = class_decl(&self.p.files[owner.0].semantic, owner.1).map(|c| c.span);
        let references = self.module_references(owner.0, owner.1)?;
        for (at, node) in references {
            let semantic = &self.p.files[at].semantic;
            let nodes = semantic.nodes();
            let id_span = nodes.kind(node).span();
            let member = nodes.parent_id(node);
            let oxc_ast::AstKind::StaticMemberExpression(m) = nodes.kind(member) else {
                return None;
            };
            if m.object.span() != id_span {
                return None;
            }
            // The `<store>.<method>` member: the constant's, or the class
            // field's (`<class>.<field>.<method>`); else a helper call.
            let store_member = match &store.field {
                None => member,
                Some(field) if m.property.name == field.as_str() => {
                    let outer = nodes.parent_id(member);
                    match nodes.kind(outer) {
                        oxc_ast::AstKind::StaticMemberExpression(o)
                            if o.object.span() == m.span =>
                        {
                            outer
                        }
                        _ => return None,
                    }
                }
                Some(field) => {
                    // `<class>.<helper>()`: the store's `getStore()`.
                    let call = nodes.parent_id(member);
                    let oxc_ast::AstKind::CallExpression(c) = nodes.kind(call) else {
                        return None;
                    };
                    if c.callee.span() != m.span
                        || !c.arguments.is_empty()
                        || self.store_helper(owner, &m.property.name).as_ref() != Some(field)
                        || !context_ok(semantic, call)
                    {
                        return None;
                    }
                    continue;
                }
            };
            let oxc_ast::AstKind::StaticMemberExpression(sm) = nodes.kind(store_member) else {
                return None;
            };
            let call = nodes.parent_id(store_member);
            let oxc_ast::AstKind::CallExpression(c) = nodes.kind(call) else {
                return None;
            };
            if c.callee.span() != sm.span {
                return None;
            }
            let allowed = match sm.property.name.as_str() {
                // Inside the class, a helper's own `return
                // <class>.<field>.getStore()` (`store_decl_ok` leaves no other
                // code there): its value is checked where the helper is called.
                "getStore" => {
                    c.arguments.is_empty()
                        && ((at == owner.0
                            && class_span.is_some_and(|s| s.contains_inclusive(c.span)))
                            || context_ok(semantic, call))
                }
                "run" => at == file && id_span == run_at,
                _ => false,
            };
            if !allowed {
                return None;
            }
        }
        Some(AmbientStore {
            store,
            joins: shape.joins,
            client_key: shape.client_key,
            queue_key: shape.queue.map(|q| q.key),
        })
    }
    /// The store a receiver of the wrapper's body names.
    fn store_ref(&self, file: FileId, receiver: StoreExpr<'_, 'a>) -> Option<StoreRef> {
        let owner = self.declaration_through_barrels(file, receiver.id())?;
        let field = match receiver {
            StoreExpr::Const(_) => None,
            StoreExpr::Field(_, field) => Some(field.to_owned()),
            StoreExpr::Helper(_, helper) => Some(self.store_helper(owner, helper)?),
        };
        Some(StoreRef { owner, field })
    }
    /// The field whose `getStore()` the static method `name` of the class
    /// `owner` returns, when that is all it does.
    fn store_helper(&self, owner: (FileId, SymbolId), name: &str) -> Option<String> {
        let semantic = &self.p.files[owner.0].semantic;
        class_decl(semantic, owner.1)?
            .body
            .body
            .iter()
            .find_map(|e| match e {
                ClassElement::MethodDefinition(m) if m.key.is_specific_static_name(name) => {
                    helper_field(m, semantic, owner.1)
                }
                _ => None,
            })
    }
    /// Whether a store is declared as `new AsyncLocalStorage()` (from
    /// `node:async_hooks`) and nothing else can reach it: a module binding,
    /// or the static field of a helper class with no decorator and no
    /// parent, whose other members are only helpers returning the field's
    /// `getStore()` (and an empty constructor).
    fn store_decl_ok(&self, store: &StoreRef) -> bool {
        let (file, symbol) = store.owner;
        let semantic = &self.p.files[file].semantic;
        // A second declaration of the name (a merged `namespace`) may add
        // or replace members the first one does not show.
        if semantic.scoping().symbol_redeclarations(symbol).len() > 1 {
            return false;
        }
        let Some(field) = &store.field else {
            return matches!(semantic.symbol_declaration(symbol).kind(),
                oxc_ast::AstKind::VariableDeclarator(d) if self.is_new_store(file, d.init.as_ref()));
        };
        let Some(class) = class_decl(semantic, symbol) else {
            return false;
        };
        if !class.decorators.is_empty() || class.heritage.is_some() {
            return false;
        }
        let mut fields = 0;
        for element in &class.body.body {
            let ok = match element {
                ClassElement::PropertyDefinition(p) => {
                    fields += 1;
                    p.r#static
                        && !p.declare
                        && p.decorators.is_empty()
                        && p.key.is_specific_static_name(field)
                        && self.is_new_store(file, p.value.as_ref())
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    m.value.params.items.is_empty()
                        && m.value.params.rest.is_none()
                        && m.decorators.is_empty()
                        && m.value
                            .body
                            .as_ref()
                            .is_some_and(|b| b.statements.is_empty())
                }
                ClassElement::MethodDefinition(m) => {
                    helper_field(m, semantic, symbol).as_ref() == Some(field)
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        fields == 1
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
    fn module_references(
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
    /// What `<store>.getStore()` returns here: inside the ambient
    /// transaction whose wrapper keeps its context in `<store>`, that
    /// context; `None` elsewhere (an unknown call, as before). `<store>` is
    /// the module constant, or `<class>.<field>` (`this.<field>` in the
    /// class's static helper).
    pub(super) fn ambient_context(&self, receiver: &Expression<'a>) -> Option<Value<'a>> {
        let (store, tx) = self.ambient_ctx.as_ref()?;
        let here = match strip_parens(receiver) {
            Expression::Identifier(id) => StoreRef {
                owner: self.declaration_through_barrels(self.file(), id)?,
                field: None,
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
                StoreRef {
                    owner,
                    field: Some(m.property.name.as_str().to_owned()),
                }
            }
            _ => return None,
        };
        if here != store.store {
            return None;
        }
        // With a queue, every use of the context in the project is one the
        // shape check allowed (`context_uses_ok`): no alias, no write.
        Some(match &store.client_key {
            None => Value::Db(Handle::Tx(*tx)),
            Some(_) => Value::AmbientCtx(*tx),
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
            _ => Value::Unknown,
        }
    }
    /// An ambient wrapper: inside an open ambient transaction it joins it;
    /// otherwise its body opens one through the client, and `work` runs in
    /// it with ambient clients sent there. The body's other paths (the
    /// branch that joins a transaction already open, which cannot be taken
    /// here) and its throws and returns leave the IR when they reach no
    /// database statement: dropping them only adds behaviours.
    fn ambient_wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        work: &Rc<Func<'a>>,
        wrapper: String,
        store: AmbientStore,
    ) -> Value<'a> {
        if self.ambient.is_some() {
            // Joining is only the store's own transaction: another store
            // is empty here, and the wrapper would open a second
            // transaction on its own connection.
            if store.joins
                && self
                    .ambient_ctx
                    .as_ref()
                    .is_some_and(|(s, _)| s.store == store.store)
            {
                return self.call_func(work, Vec::new(), call.span);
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
        let mut body = self.capture(|x| value = x.call_func(func, args, call.span));
        let opened = self.ambient_pending.as_ref().is_some_and(|(_, o)| *o);
        let tx = std::mem::replace(&mut self.ambient_opened, saved_opened);
        self.ambient_pending = saved;
        self.ambient_body_depth = saved_depth;
        self.ambient_store = saved_store;
        if !opened {
            self.block.append(&mut body);
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression() {
                    self.mark_sites(e);
                }
            }
            self.havoc_all(
                call.span,
                format!("the ambient wrapper `{wrapper}` opens no transaction the extractor can follow: anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let site = self.site(call.span);
        let mut havocs = false;
        match ops::only_transaction(body) {
            Ok(IOp::Tx {
                isolation, body, ..
            }) => {
                havocs = ops::has_havoc(&body);
                self.emit(IOp::Tx {
                    isolation,
                    wrapper: Some(wrapper.clone()),
                    site,
                    body,
                });
            }
            Ok(other) => self.emit(other),
            Err(mut body) => self.block.append(&mut body),
        }
        if has_queue && let Some(tx) = tx {
            self.after_commit_hooks(call, tx, havocs, &wrapper);
        }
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
        let mut hooks: Vec<Vec<IOp>> = hooks.into_iter().filter(|h| !h.is_empty()).collect();
        let Some(mut body) = hooks.pop() else {
            return;
        };
        let site = self.site(call.span);
        while let Some(then) = hooks.pop() {
            body = vec![IOp::If {
                cond: ICond::Opaque,
                site: site.clone(),
                then,
                otherwise: body,
            }];
        }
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
        let ops = self.capture(|x| {
            x.call_func(hook, Vec::new(), span);
        });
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
    /// and ambient clients send their calls to it.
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
        let saved_ctx = match self.ambient_store.clone() {
            Some(store) => self.ambient_ctx.replace((store, id)),
            None => self.ambient_ctx.take(),
        };
        let mut value = Value::Unknown;
        let body = self.capture(|x| value = x.call_func(work, Vec::new(), span));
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

/// An ambient wrapper in a shape the extractor models: an optional
/// `if (<store>.getStore()) return work();` (joining a transaction already
/// open), then either `return <client>.<open a transaction>((tx) =>
/// <store>.run(tx, work), options?)`, or, with an after-commit queue,
/// `const <queue> = []; const <result> = await <client>.<open a
/// transaction>((tx) => <store>.run({ <client key>: tx, <queue key>:
/// <queue> }, work), options?); for (const <hook> of <queue>) await
/// <hook>(); return <result>;`, with `work` the parameter at `work_at`.
/// Gives the `work` parameter, the `<store>` receivers and the context's
/// parts, which the caller checks: one `AsyncLocalStorage`, and `work`,
/// `<queue>`, `<result>` and `<hook>` used nowhere else.
struct Shape<'b, 'a> {
    work: Option<SymbolId>,
    joins: bool,
    stores: Vec<StoreExpr<'b, 'a>>,
    client_key: Option<String>,
    queue: Option<Queue>,
    result: Option<SymbolId>,
}

struct Queue {
    symbol: SymbolId,
    hook: SymbolId,
    key: String,
}

/// Where an ambient wrapper's async-local store is declared: a module
/// binding (`const store = new AsyncLocalStorage()`), or the static `field`
/// of a helper class (`class TxContext { static readonly storage = new
/// AsyncLocalStorage(); }`), which is a module constant under a longer name
/// once nothing else in the class can reach it (#121).
#[derive(Clone, PartialEq, Eq)]
struct StoreRef {
    /// The binding: the store's, or the class's.
    owner: (FileId, SymbolId),
    field: Option<String>,
}

/// A receiver an ambient wrapper's body reaches its store through: the
/// store's binding (`store.run`), a static field of a helper class
/// (`TxContext.storage.run`), or, as a join's test, a static helper of that
/// class returning the field's `getStore()` (`TxContext.current()`).
#[derive(Clone, Copy)]
enum StoreExpr<'b, 'a> {
    Const(&'b IdentifierReference<'a>),
    Field(&'b IdentifierReference<'a>, &'b str),
    Helper(&'b IdentifierReference<'a>, &'b str),
}

impl<'b, 'a> StoreExpr<'b, 'a> {
    /// The binding it starts from.
    fn id(self) -> &'b IdentifierReference<'a> {
        match self {
            StoreExpr::Const(id) | StoreExpr::Field(id, _) | StoreExpr::Helper(id, _) => id,
        }
    }
}

/// The class a module binding declares.
fn class_decl<'a>(
    semantic: &oxc_semantic::Semantic<'a>,
    symbol: SymbolId,
) -> Option<&'a oxc_ast::ast::Class<'a>> {
    match semantic.symbol_declaration(symbol).kind() {
        oxc_ast::AstKind::Class(c) => Some(c),
        _ => None,
    }
}

/// The field of a static helper `static <name>() { return
/// <this or the class>.<field>.getStore(); }` of the class `class`.
fn helper_field(
    m: &oxc_ast::ast::MethodDefinition<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    class: SymbolId,
) -> Option<String> {
    // A decorator may replace the method with anything.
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
    let own = match strip_parens(&field.object) {
        Expression::ThisExpression(_) => true,
        Expression::Identifier(id) => {
            id.reference_id
                .get()
                .and_then(|r| semantic.scoping().get_reference(r).symbol_id())
                == Some(class)
        }
        _ => false,
    };
    (own && c.arguments.is_empty() && !c.optional && get.property.name == "getStore")
        .then(|| field.property.name.as_str().to_owned())
}

/// The async-local store an ambient wrapper keeps its context in, and the
/// context's shape: the transaction client itself (`client_key` none), or
/// an object with it under `client_key` and the after-commit queue under
/// `queue_key`.
#[derive(Clone)]
pub(crate) struct AmbientStore {
    store: StoreRef,
    /// The body joins an open transaction (`if (<store>.getStore()) return work();`).
    joins: bool,
    client_key: Option<String>,
    queue_key: Option<String>,
}

fn ambient_shape<'b, 'a>(
    func: &'b Func<'a>,
    work_at: usize,
    data: &dyn crate::adapter::DataAccess,
) -> Option<Shape<'b, 'a>> {
    let (params, body) = match func.kind {
        FuncKind::Function(f) => (&f.params, Body::Stmts(&f.body.as_ref()?.statements)),
        FuncKind::Arrow(a) => (&a.params, Body::of_arrow(&a.body)),
    };
    let id = params
        .items
        .get(work_at)?
        .pattern
        .get_binding_identifier()?;
    let work = id.name.as_str();
    let mut stores = Vec::new();
    let mut shape = Shape {
        work: id.symbol_id.get(),
        joins: false,
        stores: Vec::new(),
        client_key: None,
        queue: None,
        result: None,
    };
    let stmts = match body {
        Body::Expr(e) => {
            let (store, _) = store_transaction(e, work, None, data)?;
            stores.push(store);
            shape.stores = stores;
            return Some(shape);
        }
        Body::Stmts(stmts) => stmts,
    };
    let rest = match stmts.split_first() {
        Some((join @ Statement::IfStatement(_), rest)) if !rest.is_empty() => {
            stores.push(join_store(join, work)?);
            shape.joins = true;
            rest
        }
        _ => stmts,
    };
    match rest {
        [Statement::ReturnStatement(r)] => {
            let (store, _) = store_transaction(r.argument.as_ref()?, work, None, data)?;
            stores.push(store);
        }
        [queue, result, hooks, Statement::ReturnStatement(r)] => {
            let (queue_id, queue_init) = const_binding(queue)?;
            if !matches!(strip_parens(queue_init?), Expression::ArrayExpression(a) if a.elements.is_empty())
            {
                return None;
            }
            let (result_id, result_init) = const_binding(result)?;
            let queue_name = queue_id.name.as_str();
            let (store, context) = store_transaction(result_init?, work, Some(queue_name), data)?;
            stores.push(store);
            let (client_key, queue_key) = context?;
            let hook = hooks_loop(hooks, queue_name)?;
            if !matches!(r.argument.as_ref().map(strip_parens), Some(Expression::Identifier(i)) if i.name == result_id.name)
            {
                return None;
            }
            shape.client_key = Some(client_key);
            shape.queue = Some(Queue {
                symbol: queue_id.symbol_id.get()?,
                hook: hook.symbol_id.get()?,
                key: queue_key,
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
    let Statement::VariableDeclaration(d) = stmt else {
        return None;
    };
    let [decl] = d.declarations.as_slice() else {
        return None;
    };
    if d.kind != oxc_ast::ast::VariableDeclarationKind::Const {
        return None;
    }
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    Some((id, decl.init.as_ref()))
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
    let body = match &f.body {
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [only] => only,
            _ => return None,
        },
        other => other,
    };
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

/// `<store>.<method>(...)` with `<store>` a plain identifier or a static
/// field of one (`TxContext.storage`): the call and the receiver.
fn store_call<'b, 'a>(
    e: &'b Expression<'a>,
    method: &str,
) -> Option<(&'b CallExpression<'a>, StoreExpr<'b, 'a>)> {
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

/// Whether the context `<store>.getStore()` gives at `node` (the call, or a
/// reference to a `const` holding it) is only tested (`if (ctx)`, `!ctx`),
/// read for its transaction client (never written), or used to queue a hook
/// (`ctx.<queue>.push(...)`): then the extractor sees every hook queued and
/// nothing replaces the client or the queue (#98).
fn context_use_ok(
    sem: &oxc_semantic::Semantic<'_>,
    node: oxc_semantic::NodeId,
    client: &str,
    queue: &str,
    depth: u32,
) -> bool {
    use oxc_ast::AstKind;
    let nodes = sem.nodes();
    // Parentheses, `!` assertions and `?.` chains wrap the value as is.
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
            let written = matches!(
                nodes.parent_kind(parent),
                AstKind::AssignmentExpression(_)
                    | AstKind::UpdateExpression(_)
                    | AstKind::ArrayAssignmentTarget(_)
                    | AstKind::ObjectAssignmentTarget(_)
                    | AstKind::AssignmentTargetRest(_)
                    | AstKind::AssignmentTargetWithDefault(_)
                    | AstKind::AssignmentTargetPropertyProperty(_)
                    | AstKind::ForInStatement(_)
                    | AstKind::ForOfStatement(_)
            ) || matches!(nodes.parent_kind(parent), AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Delete);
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

/// `if (<store>.getStore()) return work();`, or `if (<class>.<helper>())`
/// with a static helper of the store's class: the store.
fn join_store<'b, 'a>(stmt: &'b Statement<'a>, work: &str) -> Option<StoreExpr<'b, 'a>> {
    let Statement::IfStatement(s) = stmt else {
        return None;
    };
    let (call, store) = store_call(&s.test, "getStore").or_else(|| {
        let Expression::CallExpression(c) = strip_parens(&s.test) else {
            return None;
        };
        let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
            return None;
        };
        match strip_parens(&m.object) {
            Expression::Identifier(id) => {
                Some((&**c, StoreExpr::Helper(id, m.property.name.as_str())))
            }
            _ => None,
        }
    })?;
    let body = match &s.consequent {
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [only] => only,
            _ => return None,
        },
        other => other,
    };
    let returns_work = matches!(body, Statement::ReturnStatement(r)
        if r.argument.as_ref().is_some_and(|e| is_call_of(e, work)));
    (call.arguments.is_empty() && s.alternate.is_none() && returns_work).then_some(store)
}

/// `<client>.<open a transaction>((tx) => <store>.run(<context>, work),
/// options?)`, the opening method being the data-access adapter's: the
/// store, and the context's keys. The context is `tx` itself when there is
/// no `queue` (keys `None`), else `{ <client key>: tx, <queue key>: queue }`.
fn store_transaction<'b, 'a>(
    e: &'b Expression<'a>,
    work: &str,
    queue: Option<&str>,
    data: &dyn crate::adapter::DataAccess,
) -> Option<(StoreExpr<'b, 'a>, Option<(String, String)>)> {
    let Expression::CallExpression(call) = unwrap_await(e) else {
        return None;
    };
    let member = strip_parens(&call.callee).as_member_expression()?;
    if !prop_name(member).is_some_and(|m| data.opens_transaction(m))
        || call.arguments.is_empty()
        || call.arguments.len() > 2
    {
        return None;
    }
    let (params, body) = match &call.arguments[0] {
        Argument::ArrowFunctionExpression(a) => (&a.params, Body::of_arrow(&a.body)),
        Argument::FunctionExpression(f) => (&f.params, Body::Stmts(&f.body.as_ref()?.statements)),
        _ => return None,
    };
    let [param] = params.items.as_slice() else {
        return None;
    };
    let tx = param.pattern.get_binding_identifier()?.name.as_str();
    let (run, store) = store_call(body.only_return()?, "run")?;
    let [context, Argument::Identifier(w)] = run.arguments.as_slice() else {
        return None;
    };
    if w.name != work {
        return None;
    }
    let ident = |e: &Expression<'_>, name: &str| matches!(strip_parens(e), Expression::Identifier(i) if i.name == name);
    let Some(queue) = queue else {
        return matches!(context, Argument::Identifier(a) if a.name == tx).then_some((store, None));
    };
    let Argument::ObjectExpression(o) = context else {
        return None;
    };
    let mut client_key = None;
    let mut queue_key = None;
    for prop in &o.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = key_name(&p.key)?;
        if ident(&p.value, tx) && client_key.is_none() {
            client_key = Some(key);
        } else if ident(&p.value, queue) && queue_key.is_none() {
            queue_key = Some(key);
        } else {
            return None;
        }
    }
    Some((store, Some((client_key?, queue_key?))))
}
