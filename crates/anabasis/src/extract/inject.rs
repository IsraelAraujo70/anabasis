//! Dependency injection, through the framework adapter: the extractor
//! resolves the expressions of each module declaration to tokens (classes,
//! strings, constants), asks the adapter which providers the container
//! injects for a token into a class, and turns them into values. A token the
//! adapter cannot answer for keeps the rule by the declared type: a concrete
//! class is an instance of itself, an interface or abstract class is
//! `Unresolved` (anything may happen where a call through it reaches the
//! database).

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, ClassElement, Decorator, Expression, MethodDefinitionKind,
    Statement, TSType, TSTypeAnnotation, TSTypeName, VariableDeclarationKind,
};
use oxc_semantic::SymbolId;

use super::Extractor;
use super::escape::reads_this_or_arguments;
use super::interp::{MAX_CALLEES, constructor, strip_parens};
use super::value::{ClassRef, Func, FuncKind, Handle, Instance, Value};
use crate::adapter::{Injection, Module, ModuleGraph, Provide, ProvideDecl, ProviderDecl, Token};
use crate::project::FileId;

/// Maximum alias / factory-inject resolution depth before falling back to havoc.
const MAX_DI_DEPTH: u32 = 16;

/// Outcome of resolving a DI token in the module graph.
enum Provided<'a> {
    /// Resolved to 1..=MAX_CALLEES sound values.
    Resolved(Value<'a>),
    /// The graph cannot answer (incomplete, built, homeless, or token absent):
    /// fall back to declared type unless a custom `@Inject(TOKEN)` overrides it.
    Fallback,
    /// The graph bound the token, but it exceeded the budget, cycled, or
    /// yielded an opaque/external value: non-primitive types become havoc.
    Opaque(Vec<Value<'a>>),
}

enum LookupResult<'a> {
    Set(Vec<(usize, Provide<'a>)>),
    Empty,
    Unknown,
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// The value the container injects into a parameter or field of the
    /// class `into`, with these decorators and this declared type.
    /// A field (`field`) is injected only when a decorator names its
    /// token; otherwise the code fills it, and its declared type decides.
    ///
    /// `declaring` is the class that declares it, `into` the class of the
    /// instance (it or a subclass). A constructor parameter of a class above
    /// a constructor of its own is what that constructor's `super(...)`
    /// passes, not the container's: the declared type decides.
    pub(crate) fn injected(
        &mut self,
        file: FileId,
        decorators: &'a [Decorator<'a>],
        ty: Option<&'a TSTypeAnnotation<'a>>,
        declaring: ClassRef<'a>,
        into: Option<ClassRef<'a>>,
        field: bool,
    ) -> Value<'a> {
        // `None`: an instance the container was not seen building in a
        // module the graph reads; its dependencies keep their declared types.
        let Some(into) = into else {
            return match ty {
                Some(ty) => self.value_of_type(file, ty),
                None => Value::Unknown,
            };
        };
        if !field && self.constructor_below(declaring, into) {
            return match ty {
                Some(ty) => self.value_of_type(file, ty),
                None => Value::Unknown,
            };
        }
        let decs = self.decorators(file, decorators);
        // A decorator the adapter cannot see (the project's own, or one
        // imported through a project file) may name another token.
        let unread = decs.len() < decorators.len();
        let injection = self.framework.injection_token(&decs);
        let explicit_named = matches!(injection, Some(Injection::Named(_)));
        let token = match injection {
            Some(Injection::Named(e)) => self.token_of(file, e),
            Some(Injection::ByType) => ty.and_then(|ty| self.type_token(file, ty)),
            Some(Injection::Unknown) => None,
            None if field || unread => None,
            None => ty.and_then(|ty| self.type_token(file, ty)),
        };
        let same_as_type = token.is_some() && ty.and_then(|t| self.type_token(file, t)) == token;
        // A configured ambient client is the interpreter's to resolve only when
        // no decorator overrides its injection token (e.g. `@Inject('RAW_DB')`
        // or a custom/unknown decorator must still go through DI).
        let is_ambient_type = matches!(
            ty.map(|t| &t.type_annotation),
            Some(TSType::TSTypeReference(r))
                if matches!(
                    &r.type_name,
                    TSTypeName::IdentifierReference(id)
                        if self.p.config.transactions.ambient.iter().any(|a| a == id.name.as_str())
                )
        );
        if is_ambient_type
            && !unread
            && !matches!(injection, Some(Injection::Unknown))
            && (!explicit_named || same_as_type)
        {
            return match ty {
                Some(ty) => self.value_of_type(file, ty),
                None => Value::Unknown,
            };
        }
        let trusted = ty.and_then(|t| self.trusted_external_type_package(file, t));
        let effective_token = token.clone().or_else(|| match injection {
            Some(Injection::Named(e)) => self.token_of_through_barrels(file, e),
            Some(Injection::ByType) => ty.and_then(|t| self.external_type_package_token(file, t)),
            None if !field && !unread => ty.and_then(|t| self.external_type_package_token(file, t)),
            _ => None,
        });
        if let Some((pkg, ty_name)) = trusted {
            let at = self.p.loc(file, ty.expect("trusted implies ty").span.start);
            if let Some(tok) = &effective_token {
                match self.provided(tok, &class_token(into)) {
                    Provided::Resolved(v) => {
                        if let Some(reason) = self.value_contradicts_trust(&v) {
                            self.trust_errors.push(format!(
                                "{at}: `[trust]` package `{pkg}` (typed `{ty_name}`) contradicts DI graph: {reason}"
                            ));
                            return v;
                        }
                        self.record_trust_assumption(&pkg, &ty_name, at);
                        return v;
                    }
                    Provided::Opaque(alts) => {
                        if let Some(reason) = self.trust_contradiction(Some(tok), &alts) {
                            self.trust_errors.push(format!(
                                "{at}: `[trust]` package `{pkg}` (typed `{ty_name}`) contradicts DI graph: {reason}"
                            ));
                            return self.opaque_injection(file, ty, alts);
                        }
                        self.record_trust_assumption(&pkg, &ty_name, at);
                        return Value::Unknown;
                    }
                    Provided::Fallback => {
                        if let Some(reason) = self.trust_contradiction(Some(tok), &[]) {
                            self.trust_errors.push(format!(
                                "{at}: `[trust]` package `{pkg}` (typed `{ty_name}`) contradicts DI graph: {reason}"
                            ));
                            return self.opaque_injection(file, ty, Vec::new());
                        }
                        self.record_trust_assumption(&pkg, &ty_name, at);
                        return Value::Unknown;
                    }
                }
            }
            self.record_trust_assumption(&pkg, &ty_name, at);
            return Value::Unknown;
        }
        if let Some(token) = token {
            match self.provided(&token, &class_token(into)) {
                Provided::Resolved(v) => return v,
                Provided::Opaque(alts) => return self.opaque_injection(file, ty, alts),
                Provided::Fallback => {
                    if explicit_named && !same_as_type {
                        return self.opaque_injection(file, ty, Vec::new());
                    }
                }
            }
        } else if explicit_named
            || (is_ambient_type && (unread || matches!(injection, Some(Injection::Unknown))))
        {
            return self.opaque_injection(file, ty, Vec::new());
        }
        let v = match ty {
            Some(ty) => self.value_of_type(file, ty),
            None => Value::Unknown,
        };
        // Preserve `container: true` across DI hops when `provided()` falls back
        // (e.g. incomplete module graph): a constructor parameter or `@Inject`
        // property of a container-built class is itself container-built, so its
        // own `@Inject(...)` overrides are still enforced.
        if !field || injection.is_some() {
            match v {
                Value::Instance(inst) if !inst.container => Value::Instance(Rc::new(Instance {
                    class: inst.class,
                    fields: inst.fields.clone(),
                    container: true,
                })),
                other => other,
            }
        } else {
            v
        }
    }

    /// Whether `ty` names a type imported from an external package listed in
    /// `[trust].packages` in `anabasis.toml`. Returns `(package, type_name)`.
    pub(crate) fn trusted_external_type_package(
        &self,
        file: FileId,
        ty: &'a TSTypeAnnotation<'a>,
    ) -> Option<(String, String)> {
        if self.p.config.trust.packages.is_empty() {
            return None;
        }
        self.ts_type_trusted_package(file, &ty.type_annotation)
    }

    fn ts_type_trusted_package(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
    ) -> Option<(String, String)> {
        match ty {
            TSType::TSParenthesizedType(p) => {
                self.ts_type_trusted_package(file, &p.type_annotation)
            }
            TSType::TSUnionType(u) => {
                let mut found: Option<(String, String)> = None;
                for member in &u.types {
                    if matches!(
                        member,
                        TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_)
                    ) {
                        continue;
                    }
                    let cur = self.ts_type_trusted_package(file, member)?;
                    if let Some(prev) = &found {
                        if prev.0 != cur.0 {
                            return None;
                        }
                    } else {
                        found = Some(cur);
                    }
                }
                found
            }
            TSType::TSTypeReference(tr) => {
                let (id, ty_name) = match &tr.type_name {
                    TSTypeName::IdentifierReference(id) => (id, id.name.as_str().to_owned()),
                    TSTypeName::QualifiedName(qn) => {
                        let TSTypeName::IdentifierReference(ns) = &qn.left else {
                            return None;
                        };
                        (ns, format!("{}.{}", ns.name, qn.right.name))
                    }
                    _ => return None,
                };
                let sym = self.symbol_of(file, id)?;
                let imp = self.p.files[file].imports.get(&sym)?;
                if self.p.resolve(file, &imp.specifier).is_some() {
                    return None;
                }
                let matched_pkg = self
                    .p
                    .config
                    .trust
                    .packages
                    .iter()
                    .find(|pkg| crate::config::package_matches(&imp.specifier, pkg))?;
                Some((matched_pkg.clone(), ty_name))
            }
            _ => None,
        }
    }

    /// Whether `expr` constructs (`new Ctor(...)`) a class imported from an
    /// external package listed in `[trust].packages` in `anabasis.toml`.
    pub(crate) fn trusted_external_new_package(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
    ) -> Option<(String, String)> {
        if self.p.config.trust.packages.is_empty() {
            return None;
        }
        let Expression::NewExpression(new_expr) = super::interp::strip_parens(expr) else {
            return None;
        };
        let (id, name) = match super::interp::strip_parens(&new_expr.callee) {
            Expression::Identifier(id) => (id, id.name.as_str().to_owned()),
            Expression::StaticMemberExpression(m) => {
                let Expression::Identifier(ns) = super::interp::strip_parens(&m.object)
                else {
                    return None;
                };
                (ns, format!("{}.{}", ns.name, m.property.name))
            }
            _ => return None,
        };
        let sym = self.symbol_of(file, id)?;
        let imp = self.p.files[file].imports.get(&sym)?;
        if self.p.resolve(file, &imp.specifier).is_some() {
            return None;
        }
        let matched_pkg = self
            .p
            .config
            .trust
            .packages
            .iter()
            .find(|pkg| crate::config::package_matches(&imp.specifier, pkg))?;
        Some((matched_pkg.clone(), name))
    }

    /// Derives `Token::Package` for an external type annotation (e.g.
    /// `private readonly cache: Redis` without `@Inject`), matching the token
    /// recorded by `{ provide: Redis, ... }` in `@Module` providers.
    fn external_type_package_token(
        &self,
        file: FileId,
        ty: &'a TSTypeAnnotation<'a>,
    ) -> Option<Token> {
        self.ts_type_package_token(file, &ty.type_annotation)
    }

    fn ts_type_package_token(&self, file: FileId, ty: &'a TSType<'a>) -> Option<Token> {
        match ty {
            TSType::TSParenthesizedType(p) => self.ts_type_package_token(file, &p.type_annotation),
            TSType::TSUnionType(u) => {
                let mut found: Option<Token> = None;
                for member in &u.types {
                    if matches!(
                        member,
                        TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_)
                    ) {
                        continue;
                    }
                    let cur = self.ts_type_package_token(file, member)?;
                    if let Some(prev) = &found {
                        if prev != &cur {
                            return None;
                        }
                    } else {
                        found = Some(cur);
                    }
                }
                found
            }
            TSType::TSTypeReference(tr) => match &tr.type_name {
                TSTypeName::IdentifierReference(id) => {
                    let sym = self.symbol_of(file, id)?;
                    let imp = self.p.files[file].imports.get(&sym)?;
                    if self.p.resolve(file, &imp.specifier).is_some() {
                        return None;
                    }
                    let name = match &imp.name {
                        crate::project::ImportName::Named(n) => n.clone(),
                        crate::project::ImportName::Default => "default".into(),
                        crate::project::ImportName::Namespace => return None,
                    };
                    Some(Token::Package {
                        specifier: imp.specifier.clone(),
                        name,
                    })
                }
                TSTypeName::QualifiedName(qn) => {
                    let TSTypeName::IdentifierReference(ns) = &qn.left else {
                        return None;
                    };
                    let sym = self.symbol_of(file, ns)?;
                    let imp = self.p.files[file].imports.get(&sym)?;
                    if self.p.resolve(file, &imp.specifier).is_some()
                        || !matches!(imp.name, crate::project::ImportName::Namespace)
                    {
                        return None;
                    }
                    Some(Token::Package {
                        specifier: imp.specifier.clone(),
                        name: qn.right.name.as_str().to_owned(),
                    })
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn record_trust_assumption(&mut self, pkg: &str, ty_name: &str, at: crate::ir::Loc) {
        self.assumptions.insert(crate::ir::Assumption {
            origin: "anabasis.toml [trust]".to_owned(),
            package: pkg.to_owned(),
            at,
            why: format!(
                "injected `{ty_name}` from trusted package `{pkg}` is assumed not to write to tracked tables"
            ),
        });
    }

    /// Resolves `e` to a token, also following barrel `export * from` chains so
    /// `[trust]` contradiction checks do not miss barrel-re-exported tokens.
    fn token_of_through_barrels(&mut self, file: FileId, e: &'a Expression<'a>) -> Option<Token> {
        if let Some(tok) = self.token_of(file, e) {
            return Some(tok);
        }
        let Expression::Identifier(id) = strip_parens(e) else {
            return None;
        };
        let (f, symbol) = self.declaration_through_barrels(file, id)?;
        match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
            AstKind::Class(_) => Some(Token::Class { file: f, symbol }),
            _ => match self.module_value(f, symbol) {
                super::value::Value::Str(s) => Some(Token::Name(s)),
                super::value::Value::Class(c) => Some(class_token(c)),
                _ if self.declares_unique_symbol(f, symbol) => {
                    Some(Token::Constant { file: f, symbol })
                }
                _ => None,
            },
        }
    }

    fn value_contradicts_trust(&mut self, v: &Value<'a>) -> Option<String> {
        match v {
            Value::Db(_) | Value::Delegate(_, _) | Value::DbDynamic(_, _) => {
                Some("resolves to a database client".to_owned())
            }
            Value::Instance(inst) => {
                let name = inst
                    .class
                    .class
                    .id
                    .as_ref()
                    .map_or("<anonymous>", |id| id.name.as_str());
                Some(format!("resolves to project class `{name}`"))
            }
            Value::Class(c) => {
                let name = c
                    .class
                    .id
                    .as_ref()
                    .map_or("<anonymous>", |id| id.name.as_str());
                Some(format!("resolves to project class `{name}`"))
            }
            Value::Func(_) => Some("resolves to a project function".to_owned()),
            Value::OneOf(vs) => vs.iter().find_map(|x| self.value_contradicts_trust(x)),
            _ if self.value_reaches_db(v) => {
                Some("resolves to a value that reaches the database".to_owned())
            }
            _ => None,
        }
    }

    /// Checks whether any resolved alternative or visible `@Module` provider
    /// binds `token` to a project class or database-reaching value.
    fn trust_contradiction(&mut self, token: Option<&Token>, alts: &[Value<'a>]) -> Option<String> {
        for alt in alts {
            if let Some(reason) = self.value_contradicts_trust(alt) {
                return Some(reason);
            }
        }
        let tok = token?;
        let graph = self.module_graph();
        let mut seen = BTreeSet::new();
        self.trust_token_contradiction(&graph, tok, &mut seen, 0)
    }

    fn trust_token_contradiction(
        &mut self,
        graph: &ModuleGraph<'a>,
        tok: &Token,
        seen: &mut BTreeSet<Token>,
        depth: u32,
    ) -> Option<String> {
        if depth > MAX_DI_DEPTH || !seen.insert(tok.clone()) {
            return None;
        }
        for module in &graph.modules {
            for (ptok, provide) in &module.providers {
                if ptok != tok {
                    continue;
                }
                match provide {
                    Provide::Class { file, symbol } => {
                        let name = self.p.files[*file].semantic.scoping().symbol_name(*symbol);
                        return Some(format!(
                            "token is bound to project class `{name}` in module provider"
                        ));
                    }
                    Provide::Existing(target) => {
                        if let Token::Class { file, symbol } = target {
                            let name = self.p.files[*file].semantic.scoping().symbol_name(*symbol);
                            return Some(format!(
                                "token aliases project class `{name}` via `useExisting`"
                            ));
                        }
                        if let Some(reason) =
                            self.trust_token_contradiction(graph, target, seen, depth + 1)
                        {
                            return Some(reason);
                        }
                    }
                    Provide::Value { file, value } => {
                        let v = self.eval_pure(*file, value);
                        if let Some(reason) = self.value_contradicts_trust(&v) {
                            return Some(format!("`useValue` provider {reason}"));
                        }
                        if let Some(reason) = self.expr_contradicts_trust(*file, value) {
                            return Some(format!("`useValue` provider {reason}"));
                        }
                    }
                    Provide::Factory {
                        file,
                        factory,
                        inject,
                    } => {
                        for inj in inject {
                            if let Token::Class {
                                file: cf,
                                symbol: cs,
                            } = inj
                                && let Some(cls) = self.class_of(*cf, *cs)
                                && (self.extends_client(cls)
                                    || self.class_reaches_db(cls, cls, true))
                            {
                                let name = self.p.files[*cf].semantic.scoping().symbol_name(*cs);
                                return Some(format!(
                                    "`useFactory` injects database-reaching class `{name}`"
                                ));
                            }
                        }
                        if let Some(reason) = self.expr_contradicts_trust(*file, factory) {
                            return Some(format!("`useFactory` provider {reason}"));
                        }
                    }
                    Provide::Unknown => {}
                }
            }
        }
        None
    }

    fn expr_contradicts_trust(&mut self, file: FileId, expr: &'a Expression<'a>) -> Option<String> {
        let frame = super::Frame {
            file,
            locals: HashMap::new(),
            env: None,
            this: Value::Unknown,
            via: Rc::new(Vec::new()),
            exit: 0,
            returns: Vec::new(),
            func: 0,
            breakables: Vec::new(),
            home: None,
        };
        self.frames.push(frame);
        let reaches_db = self.expr_reaches_db(expr, false);
        self.frames.pop();
        if reaches_db {
            return Some("reaches the database".to_owned());
        }
        if let Some(name) = self.expr_constructs_project_class(file, expr) {
            return Some(format!("constructs project class `{name}`"));
        }
        None
    }

    fn expr_constructs_project_class(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
    ) -> Option<String> {
        struct NewFinder<'e, 'p, 'a> {
            ex: &'e Extractor<'p, 'a>,
            file: FileId,
            found: Option<String>,
        }
        impl<'a> oxc_ast_visit::Visit<'a> for NewFinder<'_, '_, 'a> {
            fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
                if self.found.is_some() {
                    return;
                }
                if let Expression::Identifier(id) = strip_parens(&it.callee)
                    && let Some((df, ds)) = self.ex.declaration_through_barrels(self.file, id)
                    && matches!(
                        self.ex.p.files[df].semantic.symbol_declaration(ds).kind(),
                        AstKind::Class(_)
                    )
                {
                    self.found = Some(
                        self.ex.p.files[df]
                            .semantic
                            .scoping()
                            .symbol_name(ds)
                            .to_owned(),
                    );
                    return;
                }
                oxc_ast_visit::walk::walk_new_expression(self, it);
            }
        }
        let mut finder = NewFinder {
            ex: self,
            file,
            found: None,
        };
        oxc_ast_visit::Visit::visit_expression(&mut finder, expr);
        finder.found
    }

    /// Sound fallback when an explicit custom token or an opaque/over-budget
    /// binding cannot be resolved precisely: primitives stay `Unknown`, and
    /// everything else (interfaces, abstract classes, concrete classes, and
    /// function types) becomes `Reaching` so calls become havoc + `uncovered`
    /// instead of a false pass (even if a no-op class implements an interface).
    fn opaque_injection(
        &mut self,
        file: FileId,
        ty: Option<&'a TSTypeAnnotation<'a>>,
        mut alts: Vec<Value<'a>>,
    ) -> Value<'a> {
        let type_val = ty.map(|t| self.value_of_type(file, t));
        if alts.iter().any(|a| self.value_reaches_db(a)) {
            if let Some(tv) = type_val
                && self.value_reaches_db(&tv)
            {
                alts.push(tv);
            }
            return Value::Reaching(Rc::new(alts));
        }
        if ty.is_some_and(|t| is_primitive_ts_type(&t.type_annotation)) {
            return Value::Unknown;
        }
        if let Some(tv) = type_val
            && self.value_reaches_db(&tv)
        {
            alts.push(tv);
        }
        Value::Reaching(Rc::new(alts))
    }

    /// Whether a class from `into` up to `declaring` (not included) has a
    /// constructor of its own.
    fn constructor_below(&mut self, declaring: ClassRef<'a>, into: ClassRef<'a>) -> bool {
        let mut class = Some(into);
        while let Some(c) = class {
            if c.key() == declaring.key() {
                return false;
            }
            if super::interp::constructor(c).is_some() {
                return true;
            }
            class = self.super_class(c);
        }
        false
    }

    /// What the container injects for `token` into `into`, following `useClass`,
    /// `useExisting` (scoped to its declaring module), pure `useValue`, and
    /// pure `useFactory` with explicit budget [`MAX_CALLEES`].
    fn provided(&mut self, token: &Token, into: &Token) -> Provided<'a> {
        let graph = self.module_graph();
        let LookupResult::Set(provides) = resolve_for_into(&graph, token, into) else {
            return Provided::Fallback;
        };
        let mut seen = BTreeSet::new();
        let mut values: Vec<Value<'a>> = Vec::new();
        for (module_idx, provide) in provides {
            match self.materialize_provide(&graph, module_idx, &provide, &mut seen, 0) {
                Ok(more) => {
                    for v in more {
                        if !values.iter().any(|x| x.same(&v)) {
                            values.push(v);
                        }
                    }
                }
                Err(partial) => {
                    values.extend(partial);
                    return Provided::Opaque(values);
                }
            }
        }
        if values.is_empty() || values.len() > MAX_CALLEES {
            return Provided::Opaque(values);
        }
        if values.len() == 1 {
            return Provided::Resolved(values.pop().unwrap_or(Value::Unknown));
        }
        // Multiple alternatives: keep `OneOf` only when every candidate is a
        // sound runtime target matching `callee_set` (excluding `Db`, which
        // `callee_set` rejects so `@Optional()` never loses it).
        let valid_alt = |v: &Value<'a>| {
            matches!(
                v,
                Value::Instance(_)
                    | Value::Class(_)
                    | Value::Func(_)
                    | Value::Undefined
                    | Value::Null
            )
        };
        if values.iter().all(valid_alt) {
            Provided::Resolved(Value::OneOf(Rc::new(values)))
        } else {
            Provided::Opaque(values)
        }
    }

    fn materialize_provide(
        &mut self,
        graph: &ModuleGraph<'a>,
        module_idx: usize,
        provide: &Provide<'a>,
        seen: &mut BTreeSet<(usize, Token)>,
        depth: u32,
    ) -> Result<Vec<Value<'a>>, Vec<Value<'a>>> {
        if depth > MAX_DI_DEPTH {
            return Err(Vec::new());
        }
        match provide {
            Provide::Class { file, symbol } => {
                let Some(class) = self.class_of(*file, *symbol) else {
                    return Err(Vec::new());
                };
                if class.class.r#abstract {
                    return Err(Vec::new());
                }
                if self.extends_client(class) {
                    Ok(vec![Value::Db(Handle::Client)])
                } else {
                    Ok(vec![Value::Instance(Rc::new(Instance {
                        class,
                        fields: None,
                        container: true,
                    }))])
                }
            }
            Provide::Existing(target) => {
                let key = (module_idx, target.clone());
                if !seen.insert(key.clone()) {
                    return Err(Vec::new());
                }
                let res =
                    self.materialize_token_in_module(graph, module_idx, target, seen, depth + 1);
                seen.remove(&key);
                res
            }
            Provide::Value { file, value } => {
                let mut vals = Vec::new();
                self.eval_factory_expr(*file, value, &HashMap::new(), &mut vals, 0)?;
                let mut distinct: Vec<Value<'a>> = Vec::new();
                for v in vals {
                    if !self.is_sound_di_value(&v, 0) {
                        return Err(vec![v]);
                    }
                    if !distinct.iter().any(|x| x.same(&v)) {
                        distinct.push(v);
                    }
                }
                if distinct.is_empty() || distinct.len() > MAX_CALLEES {
                    Err(distinct)
                } else {
                    Ok(distinct)
                }
            }
            Provide::Factory {
                file,
                factory,
                inject,
            } => self.materialize_factory(graph, module_idx, *file, factory, inject, seen, depth),
            Provide::Unknown => Err(Vec::new()),
        }
    }

    fn materialize_token_in_module(
        &mut self,
        graph: &ModuleGraph<'a>,
        module_idx: usize,
        token: &Token,
        seen: &mut BTreeSet<(usize, Token)>,
        depth: u32,
    ) -> Result<Vec<Value<'a>>, Vec<Value<'a>>> {
        if depth > MAX_DI_DEPTH {
            return Err(Vec::new());
        }
        let LookupResult::Set(provides) = lookup_in_module(graph, module_idx, token) else {
            return Err(Vec::new());
        };
        let mut out = Vec::new();
        for (decl_idx, provide) in provides {
            match self.materialize_provide(graph, decl_idx, &provide, seen, depth + 1) {
                Ok(more) => {
                    for v in more {
                        if !out.iter().any(|x: &Value<'a>| x.same(&v)) {
                            out.push(v);
                        }
                    }
                    if out.len() > MAX_CALLEES {
                        return Err(out);
                    }
                }
                Err(partial) => {
                    out.extend(partial);
                    return Err(out);
                }
            }
        }
        if out.is_empty() {
            Err(Vec::new())
        } else {
            Ok(out)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_factory(
        &mut self,
        graph: &ModuleGraph<'a>,
        module_idx: usize,
        file: FileId,
        factory: &'a Expression<'a>,
        inject: &[Token],
        seen: &mut BTreeSet<(usize, Token)>,
        depth: u32,
    ) -> Result<Vec<Value<'a>>, Vec<Value<'a>>> {
        // Resolve every injected dependency in the declaring module first.
        let mut injected_args = Vec::with_capacity(inject.len());
        for tok in inject {
            let key = (module_idx, tok.clone());
            if !seen.insert(key.clone()) {
                return Err(Vec::new());
            }
            let vals = self.materialize_token_in_module(graph, module_idx, tok, seen, depth + 1);
            seen.remove(&key);
            let mut vals = vals?;
            if vals.len() == 1 {
                injected_args.push(vals.pop().unwrap_or(Value::Unknown));
            } else {
                let valid = vals.iter().all(|v| {
                    matches!(
                        v,
                        Value::Db(_)
                            | Value::Instance(_)
                            | Value::Class(_)
                            | Value::Func(_)
                            | Value::Undefined
                            | Value::Null
                    )
                });
                if !valid || vals.len() > MAX_CALLEES {
                    return Err(vals);
                }
                injected_args.push(Value::OneOf(Rc::new(vals)));
            }
        }
        let (params, arrow_expr, body_stmts) = match strip_parens(factory) {
            Expression::ArrowFunctionExpression(a) => match &a.body {
                ArrowFunctionBody::FunctionBody(b) => {
                    (&a.params, None, Some(b.statements.as_slice()))
                }
                other => (&a.params, other.as_expression(), None),
            },
            Expression::FunctionExpression(f) => {
                let Some(b) = &f.body else {
                    return Err(Vec::new());
                };
                (&f.params, None, Some(b.statements.as_slice()))
            }
            _ => return Err(Vec::new()),
        };
        if params.rest.is_some() {
            return Err(Vec::new());
        }
        let mut locals: HashMap<SymbolId, Value<'a>> = HashMap::new();
        for (i, param) in params.items.iter().enumerate() {
            if param.initializer.is_some() {
                return Err(Vec::new());
            }
            let Some(id) = param.pattern.get_binding_identifier() else {
                return Err(Vec::new());
            };
            let Some(sym) = id.symbol_id.get() else {
                return Err(Vec::new());
            };
            if self.is_mutated(file, sym) {
                return Err(Vec::new());
            }
            let v = injected_args.get(i).cloned().unwrap_or(Value::Undefined);
            locals.insert(sym, v);
        }
        let mut results = Vec::new();
        if let Some(expr) = arrow_expr {
            self.eval_factory_expr(file, expr, &locals, &mut results, 0)?;
        } else if let Some(stmts) = body_stmts {
            let mut local_env = locals;
            let falls_through =
                self.eval_factory_stmts(file, stmts, &mut local_env, &mut results, 0)?;
            if falls_through {
                results.push(Value::Undefined);
            }
        }
        let mut distinct: Vec<Value<'a>> = Vec::new();
        for v in results {
            match v {
                Value::OneOf(alts) => {
                    for a in alts.iter() {
                        if !distinct.iter().any(|x| x.same(a)) {
                            distinct.push(a.clone());
                        }
                    }
                }
                v => {
                    if !distinct.iter().any(|x| x.same(&v)) {
                        distinct.push(v);
                    }
                }
            }
        }
        if distinct.is_empty() || distinct.len() > MAX_CALLEES {
            return Err(distinct);
        }
        for v in &distinct {
            if !self.is_sound_di_value(v, 0) {
                return Err(distinct);
            }
        }
        Ok(distinct)
    }

    /// Evaluates a pure `useFactory` statement list; returns `Ok(true)` if
    /// execution can fall off the end without returning or throwing.
    fn eval_factory_stmts(
        &mut self,
        file: FileId,
        stmts: &'a [Statement<'a>],
        locals: &mut HashMap<SymbolId, Value<'a>>,
        out: &mut Vec<Value<'a>>,
        depth: u32,
    ) -> Result<bool, Vec<Value<'a>>> {
        if depth > 16 {
            return Err(Vec::new());
        }
        for stmt in stmts {
            match stmt {
                Statement::ReturnStatement(r) => {
                    match &r.argument {
                        Some(e) => self.eval_factory_expr(file, e, locals, out, depth + 1)?,
                        None => out.push(Value::Undefined),
                    }
                    return Ok(false);
                }
                Statement::ThrowStatement(t) => {
                    if !is_pure_factory_test(&t.argument) {
                        return Err(Vec::new());
                    }
                    return Ok(false);
                }
                Statement::EmptyStatement(_) => {}
                Statement::BlockStatement(b) => {
                    let mut inner = locals.clone();
                    if !self.eval_factory_stmts(file, &b.body, &mut inner, out, depth + 1)? {
                        return Ok(false);
                    }
                }
                Statement::VariableDeclaration(v) if v.kind == VariableDeclarationKind::Const => {
                    for d in &v.declarations {
                        let Some(id) = d.id.get_binding_identifier() else {
                            return Err(Vec::new());
                        };
                        let Some(sym) = id.symbol_id.get() else {
                            return Err(Vec::new());
                        };
                        if self.is_mutated(file, sym) {
                            return Err(Vec::new());
                        }
                        let Some(init) = &d.init else {
                            return Err(Vec::new());
                        };
                        let mut vals = Vec::new();
                        self.eval_factory_expr(file, init, locals, &mut vals, depth + 1)?;
                        let v = pack_factory_values(vals)?;
                        locals.insert(sym, v);
                    }
                }
                Statement::IfStatement(s) => {
                    if !is_pure_factory_test(&s.test) {
                        return Err(Vec::new());
                    }
                    let mut then_locals = locals.clone();
                    let then_falls = self.eval_factory_stmts(
                        file,
                        std::slice::from_ref(&s.consequent),
                        &mut then_locals,
                        out,
                        depth + 1,
                    )?;
                    let else_falls = match &s.alternate {
                        Some(alt) => {
                            let mut else_locals = locals.clone();
                            self.eval_factory_stmts(
                                file,
                                std::slice::from_ref(alt),
                                &mut else_locals,
                                out,
                                depth + 1,
                            )?
                        }
                        None => true,
                    };
                    if !then_falls && !else_falls {
                        return Ok(false);
                    }
                }
                Statement::SwitchStatement(s) => {
                    if !is_pure_factory_test(&s.discriminant)
                        || s.cases
                            .iter()
                            .any(|c| c.test.as_ref().is_some_and(|t| !is_pure_factory_test(t)))
                    {
                        return Err(Vec::new());
                    }
                    let mut has_default = false;
                    let mut any_falls = false;
                    for (i, case) in s.cases.iter().enumerate() {
                        if case.test.is_none() {
                            has_default = true;
                        }
                        let mut case_locals = locals.clone();
                        let mut case_falls = true;
                        for next in &s.cases[i..] {
                            let stmts = &next.consequent;
                            if stmts
                                .iter()
                                .any(|st| matches!(st, Statement::BreakStatement(_)))
                            {
                                let before_break: Vec<&Statement<'a>> = stmts
                                    .iter()
                                    .take_while(|st| !matches!(st, Statement::BreakStatement(_)))
                                    .collect();
                                for st in before_break {
                                    if !self.eval_factory_stmts(
                                        file,
                                        std::slice::from_ref(st),
                                        &mut case_locals,
                                        out,
                                        depth + 1,
                                    )? {
                                        case_falls = false;
                                        break;
                                    }
                                }
                                break;
                            }
                            if !self.eval_factory_stmts(
                                file,
                                stmts,
                                &mut case_locals,
                                out,
                                depth + 1,
                            )? {
                                case_falls = false;
                                break;
                            }
                        }
                        any_falls |= case_falls;
                    }
                    if has_default && !any_falls {
                        return Ok(false);
                    }
                }
                _ => return Err(Vec::new()),
            }
        }
        Ok(true)
    }

    fn eval_factory_expr(
        &mut self,
        file: FileId,
        e: &'a Expression<'a>,
        locals: &HashMap<SymbolId, Value<'a>>,
        out: &mut Vec<Value<'a>>,
        depth: u32,
    ) -> Result<(), Vec<Value<'a>>> {
        if depth > 16 || out.len() > MAX_CALLEES {
            return Err(Vec::new());
        }
        match strip_parens(e) {
            Expression::StringLiteral(s) => {
                let Some(text) = s.value.as_str() else {
                    return Err(Vec::new());
                };
                out.push(Value::Str(text.to_owned()));
            }
            Expression::NumericLiteral(n) => out.push(Value::Num(n.value)),
            Expression::BooleanLiteral(b) => out.push(Value::Bool(b.value)),
            Expression::NullLiteral(_) => out.push(Value::Null),
            Expression::Identifier(id) => {
                let Some(sym) = self.symbol_of(file, id) else {
                    if id.name == "undefined" {
                        out.push(Value::Undefined);
                        return Ok(());
                    }
                    return Err(Vec::new());
                };
                if let Some(v) = locals.get(&sym) {
                    push_flattened(v, out);
                    return Ok(());
                }
                let scoping = self.p.files[file].semantic.scoping();
                if scoping.symbol_scope_id(sym) != scoping.root_scope_id() {
                    return Err(Vec::new());
                }
                let Some((df, ds)) = self.declaration(file, id) else {
                    return Err(Vec::new());
                };
                if self.is_mutated(df, ds) {
                    return Err(Vec::new());
                }
                match self.p.files[df].semantic.symbol_declaration(ds).kind() {
                    AstKind::VariableDeclarator(d) => {
                        let named =
                            d.id.get_binding_identifier()
                                .is_some_and(|bid| bid.symbol_id.get() == Some(ds));
                        let Some(init) = (named).then_some(d.init.as_ref()).flatten() else {
                            return Err(Vec::new());
                        };
                        let mut vals = Vec::new();
                        self.eval_factory_expr(df, init, &HashMap::new(), &mut vals, depth + 1)?;
                        out.extend(vals);
                    }
                    AstKind::Function(f) if f.body.is_some() => {
                        let (uses_this, uses_args) = reads_this_or_arguments(f);
                        if uses_this || uses_args {
                            return Err(Vec::new());
                        }
                        out.push(Value::Func(Rc::new(Func {
                            file: df,
                            kind: FuncKind::Function(f),
                            this: Value::Unknown,
                            lexical_via: None,
                            name: f.id.as_ref().map(|fid| fid.name.as_str().to_owned()),
                            home: None,
                            bound: Vec::new(),
                            env: None,
                            this_bound: false,
                        })));
                    }
                    _ => return Err(Vec::new()),
                }
            }
            Expression::ConditionalExpression(c) => {
                if !is_pure_factory_test(&c.test) {
                    return Err(Vec::new());
                }
                self.eval_factory_expr(file, &c.consequent, locals, out, depth + 1)?;
                self.eval_factory_expr(file, &c.alternate, locals, out, depth + 1)?;
            }
            Expression::LogicalExpression(l)
                if l.operator == oxc_ast::ast::LogicalOperator::Coalesce =>
            {
                let mut left_vals = Vec::new();
                self.eval_factory_expr(file, &l.left, locals, &mut left_vals, depth + 1)?;
                let mut right_vals = Vec::new();
                self.eval_factory_expr(file, &l.right, locals, &mut right_vals, depth + 1)?;
                for lv in left_vals {
                    match lv {
                        Value::Null | Value::Undefined => out.extend(right_vals.iter().cloned()),
                        Value::Instance(ref i) if i.fields.is_none() && !i.container => {
                            return Err(Vec::new());
                        }
                        Value::Bool(_)
                        | Value::Num(_)
                        | Value::Str(_)
                        | Value::Db(_)
                        | Value::Instance(_)
                        | Value::Class(_)
                        | Value::Func(_)
                        | Value::Object(_) => out.push(lv),
                        _ => return Err(Vec::new()),
                    }
                }
            }
            Expression::LogicalExpression(l) if l.operator == oxc_ast::ast::LogicalOperator::Or => {
                let mut left_vals = Vec::new();
                self.eval_factory_expr(file, &l.left, locals, &mut left_vals, depth + 1)?;
                let mut right_vals = Vec::new();
                self.eval_factory_expr(file, &l.right, locals, &mut right_vals, depth + 1)?;
                for lv in left_vals {
                    match lv {
                        Value::Null | Value::Undefined | Value::Bool(false) => {
                            out.extend(right_vals.iter().cloned());
                        }
                        Value::Num(n) if n == 0.0 || n.is_nan() => {
                            out.extend(right_vals.iter().cloned());
                        }
                        Value::Str(ref s) if s.is_empty() => {
                            out.extend(right_vals.iter().cloned());
                        }
                        Value::Instance(ref i) if i.fields.is_none() && !i.container => {
                            return Err(Vec::new());
                        }
                        Value::Bool(true)
                        | Value::Num(_)
                        | Value::Str(_)
                        | Value::Db(_)
                        | Value::Instance(_)
                        | Value::Class(_)
                        | Value::Func(_)
                        | Value::Object(_) => out.push(lv),
                        _ => return Err(Vec::new()),
                    }
                }
            }
            Expression::NewExpression(n) => {
                if n.arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                {
                    return Err(Vec::new());
                }
                let Expression::Identifier(id) = strip_parens(&n.callee) else {
                    return Err(Vec::new());
                };
                if self
                    .imported_name(file, id)
                    .is_some_and(|name| self.p.data.is_client_class(&name))
                {
                    out.push(Value::Db(Handle::Client));
                    return Ok(());
                }
                let Some((cf, cs)) = self.declaration(file, id) else {
                    return Err(Vec::new());
                };
                let Some(class) = self.class_of(cf, cs) else {
                    return Err(Vec::new());
                };
                if class.class.r#abstract {
                    return Err(Vec::new());
                }
                if self.extends_client(class) {
                    out.push(Value::Db(Handle::Client));
                    return Ok(());
                }
                let mut arg_vals = Vec::with_capacity(n.arguments.len());
                for arg in &n.arguments {
                    let Some(ae) = arg.as_expression() else {
                        return Err(Vec::new());
                    };
                    let mut vals = Vec::new();
                    self.eval_factory_expr(file, ae, locals, &mut vals, depth + 1)?;
                    arg_vals.push(pack_factory_values(vals)?);
                }
                let inst = self.build_safe_new_instance(class, &arg_vals)?;
                out.push(Value::Instance(Rc::new(inst)));
            }
            Expression::ArrowFunctionExpression(a) => {
                if arrow_reads_this_or_eval(a)
                    || !self.all_free_locals_bound(file, FuncKind::Arrow(a), locals)
                {
                    return Err(Vec::new());
                }
                let env = (!locals.is_empty()).then(|| Rc::new(locals.clone()));
                out.push(Value::Func(Rc::new(Func {
                    file,
                    kind: FuncKind::Arrow(a),
                    this: Value::Unknown,
                    lexical_via: None,
                    name: None,
                    home: None,
                    bound: Vec::new(),
                    env,
                    this_bound: false,
                })));
            }
            Expression::FunctionExpression(f) if f.body.is_some() => {
                let (uses_this, uses_args) = reads_this_or_arguments(f);
                if uses_this
                    || uses_args
                    || !self.all_free_locals_bound(file, FuncKind::Function(f), locals)
                {
                    return Err(Vec::new());
                }
                let env = (!locals.is_empty()).then(|| Rc::new(locals.clone()));
                out.push(Value::Func(Rc::new(Func {
                    file,
                    kind: FuncKind::Function(f),
                    this: Value::Unknown,
                    lexical_via: None,
                    name: f.id.as_ref().map(|id| id.name.as_str().to_owned()),
                    home: None,
                    bound: Vec::new(),
                    env,
                    this_bound: false,
                })));
            }
            _ => return Err(Vec::new()),
        }
        Ok(())
    }

    /// Checks whether a value materialized from `useValue` or `useFactory`
    /// (always produced by `eval_factory_expr` / `materialize_provide`, never
    /// raw `eval_pure`) is sound to inject into a NestJS class. DI object
    /// literal singletons are collapsed to `Provided::Opaque` (havoc +
    /// `uncovered`, #66 review round 2).
    fn is_sound_di_value(&mut self, v: &Value<'a>, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match v {
            Value::Db(Handle::Client)
            | Value::Str(_)
            | Value::Num(_)
            | Value::Bool(_)
            | Value::Null
            | Value::Undefined => true,
            Value::Instance(inst) => match &inst.fields {
                // Built by container via `useClass` / `inject`: already validated.
                None if inst.container => true,
                // Built by `new` inside `eval_factory_expr` (validated by `build_safe_new_instance`).
                Some(_) => true,
                _ => false,
            },
            Value::Func(f) => match f.kind {
                FuncKind::Arrow(a) => !arrow_reads_this_or_eval(a),
                FuncKind::Function(func) => {
                    let (uses_this, uses_args) = reads_this_or_arguments(func);
                    !uses_this && !uses_args
                }
            },
            Value::OneOf(alts) => {
                alts.len() <= MAX_CALLEES
                    && alts.iter().all(|a| self.is_sound_di_value(a, depth + 1))
            }
            _ => false,
        }
    }

    /// Whether every outer non-root local variable referenced inside `kind` is
    /// already present in `locals` (rejects late-bound `const`/`let` closures
    /// in `useFactory`, #66 review round 2).
    fn all_free_locals_bound(
        &self,
        file: FileId,
        kind: FuncKind<'a>,
        locals: &HashMap<SymbolId, Value<'a>>,
    ) -> bool {
        let mut refs = Ids(Vec::new());
        let fn_span = match kind {
            FuncKind::Arrow(a) => {
                oxc_ast_visit::Visit::visit_arrow_function_expression(&mut refs, a);
                a.span
            }
            FuncKind::Function(f) => {
                oxc_ast_visit::Visit::visit_function(
                    &mut refs,
                    f,
                    oxc_semantic::ScopeFlags::empty(),
                );
                f.span
            }
        };
        let scoping = self.p.files[file].semantic.scoping();
        let nodes = self.p.files[file].semantic.nodes();
        for r in refs.0 {
            let reference = scoping.get_reference(r);
            if !reference.is_value() {
                continue;
            }
            let Some(sym) = reference.symbol_id() else {
                continue;
            };
            if scoping.symbol_scope_id(sym) == scoping.root_scope_id() || locals.contains_key(&sym)
            {
                continue;
            }
            let decl_span = oxc_span::GetSpan::span(&nodes.kind(scoping.symbol_declaration(sym)));
            let inside = decl_span.start >= fn_span.start && decl_span.end <= fn_span.end;
            if !inside {
                return false;
            }
        }
        true
    }

    /// Constructs a `new class(args...)` instance only when `class` (and its
    /// ancestors) have no non-trivial constructor body, no extra property
    /// initializers, and every argument maps cleanly to a parameter property.
    fn build_safe_new_instance(
        &mut self,
        class: ClassRef<'a>,
        args: &[Value<'a>],
    ) -> Result<Instance<'a>, Vec<Value<'a>>> {
        if class.class.r#abstract || !self.class_has_trivial_ancestors_and_fields(class) {
            return Err(Vec::new());
        }
        let ctor_count = class
            .class
            .body
            .body
            .iter()
            .filter(|el| {
                matches!(
                    el,
                    ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor
                )
            })
            .count();
        if ctor_count > 1 {
            return Err(Vec::new());
        }
        let mut fields = HashMap::new();
        if let Some(ctor) = constructor(class) {
            if ctor.params.rest.is_some() || ctor.params.items.len() != args.len() {
                return Err(Vec::new());
            }
            let Some(body) = &ctor.body else {
                return Err(Vec::new());
            };
            let ok_body = match body.statements.as_slice() {
                [] => true,
                [Statement::ExpressionStatement(s)] => matches!(
                    strip_parens(&s.expression),
                    Expression::CallExpression(c)
                        if matches!(strip_parens(&c.callee), Expression::Super(_))
                            && c.arguments.is_empty()
                ),
                _ => false,
            };
            if !ok_body {
                return Err(Vec::new());
            }
            for (i, param) in ctor.params.items.iter().enumerate() {
                if !(param.accessibility.is_some() || param.readonly) || param.initializer.is_some()
                {
                    return Err(Vec::new());
                }
                let Some(id) = param.pattern.get_binding_identifier() else {
                    return Err(Vec::new());
                };
                let key = id.name.as_str();
                if self.field_written(key, class) {
                    return Err(Vec::new());
                }
                let v = args[i].clone();
                let arg_ok = self.is_sound_di_value(&v, 0)
                    || (matches!(v, Value::Unknown)
                        && param
                            .type_annotation
                            .as_deref()
                            .is_some_and(|t| is_primitive_ts_type(&t.type_annotation)));
                if !arg_ok {
                    return Err(vec![v]);
                }
                fields.insert(key.to_owned(), v);
            }
        } else if !args.is_empty() {
            return Err(Vec::new());
        }
        Ok(Instance {
            class,
            fields: Some(fields),
            container: false,
        })
    }

    /// Whether `class` has no instance property definitions, setters, or
    /// non-metadata decorators of its own and every ancestor in its `extends`
    /// chain is a project class with no constructor, instance properties,
    /// setters, or non-metadata decorators.
    fn class_has_trivial_ancestors_and_fields(&mut self, class: ClassRef<'a>) -> bool {
        let has_unsafe_members = |c: ClassRef<'a>| {
            c.class.body.body.iter().any(|el| {
                matches!(
                    el,
                    ClassElement::PropertyDefinition(p) if !p.r#static
                ) || matches!(
                    el,
                    ClassElement::AccessorProperty(p) if !p.r#static
                ) || matches!(
                    el,
                    ClassElement::MethodDefinition(m)
                        if !m.r#static && m.kind == MethodDefinitionKind::Set
                )
            })
        };
        let has_unknown_decorator = |ex: &Self, c: ClassRef<'a>| {
            c.class.decorators.iter().any(|dec| {
                let read = ex.decorators(c.file, std::slice::from_ref(dec));
                !matches!(
                    read.as_slice(),
                    [d] if d.package == "@nestjs/common" && d.name == "Injectable"
                )
            })
        };
        if has_unsafe_members(class) || has_unknown_decorator(self, class) {
            return false;
        }
        let mut cur = class;
        for _ in 0..32 {
            let Some(heritage) = &cur.class.heritage else {
                return true;
            };
            let Expression::Identifier(_) = strip_parens(&heritage.expression) else {
                return false;
            };
            let Some(parent) = self.super_class(cur) else {
                return false;
            };
            if constructor(parent).is_some()
                || has_unsafe_members(parent)
                || has_unknown_decorator(self, parent)
            {
                return false;
            }
            cur = parent;
        }
        false
    }

    /// Whether `new Class(args...)` executes no database or side-effecting code
    /// at module load: `Class` is a concrete project class with a trivial
    /// parameter-property constructor (empty body or bare `super()`), no field
    /// initializers or non-trivial ancestors, and every argument is inert (or
    /// recursively another inert `new`).
    pub(crate) fn is_inert_new(
        &mut self,
        file: FileId,
        n: &oxc_ast::ast::NewExpression<'a>,
        depth: u32,
    ) -> bool {
        if depth > 8 {
            return false;
        }
        let Expression::Identifier(id) = strip_parens(&n.callee) else {
            return false;
        };
        let Some((cf, cs)) = self.declaration(file, id) else {
            return false;
        };
        let Some(class) = self.class_of(cf, cs) else {
            return false;
        };
        if class.class.r#abstract || !self.class_has_trivial_ancestors_and_fields(class) {
            return false;
        }
        if n.arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return false;
        }
        let ctor_count = class
            .class
            .body
            .body
            .iter()
            .filter(|el| {
                matches!(
                    el,
                    ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor
                )
            })
            .count();
        if ctor_count > 1 {
            return false;
        }
        if let Some(ctor) = constructor(class) {
            if ctor.params.rest.is_some() || ctor.params.items.len() != n.arguments.len() {
                return false;
            }
            let Some(body) = &ctor.body else {
                return false;
            };
            let ok_body = match body.statements.as_slice() {
                [] => true,
                [Statement::ExpressionStatement(s)] => matches!(
                    strip_parens(&s.expression),
                    Expression::CallExpression(c)
                        if matches!(strip_parens(&c.callee), Expression::Super(_))
                            && c.arguments.is_empty()
                ),
                _ => false,
            };
            if !ok_body {
                return false;
            }
            if ctor
                .params
                .items
                .iter()
                .any(|p| p.pattern.get_binding_identifier().is_none() || p.initializer.is_some())
            {
                return false;
            }
        } else if !n.arguments.is_empty() {
            return false;
        }
        n.arguments.iter().all(|a| {
            a.as_expression().is_some_and(|e| {
                super::taint::is_inert_expr(e)
                    || matches!(strip_parens(e), Expression::NewExpression(inner) if self.is_inert_new(file, inner, depth + 1))
            })
        })
    }

    /// The project's modules, read once.
    fn module_graph(&mut self) -> Rc<ModuleGraph<'a>> {
        if let Some(graph) = &self.modules {
            return graph.clone();
        }
        let mut graph = ModuleGraph::default();
        for file in 0..self.p.files.len() {
            for class in super::top_level_classes(self.p, file) {
                let decs = self.decorators(file, &class.decorators);
                let Some(decl) = self.framework.module(&decs) else {
                    // A decorator the adapter did not read as the module one
                    // (through a re-export, an alias, a namespace) may be it.
                    for dec in &class.decorators {
                        if let Expression::CallExpression(call) = &dec.expression
                            && self.framework.may_declare_module(&call.arguments)
                        {
                            graph.incomplete.push((
                                file,
                                dec.span,
                                "a decorator that may declare a module the extractor cannot read"
                                    .into(),
                            ));
                        }
                    }
                    continue;
                };
                let Some(id) = class.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                    continue;
                };
                let mut module = Module {
                    class: Token::Class { file, symbol: id },
                    providers: Vec::new(),
                    imports: Vec::new(),
                    exports: Vec::new(),
                    declares: Vec::new(),
                    global: decl.global,
                };
                for (span, why) in decl.unreadable {
                    graph.incomplete.push((file, span, why));
                }
                for p in decl.providers {
                    let entry = match p {
                        ProviderDecl::Class(e) => match self.token_of(file, e) {
                            Some(Token::Class { file: f, symbol }) => Some((
                                Token::Class { file: f, symbol },
                                Provide::Class { file: f, symbol },
                            )),
                            _ => None,
                        },
                        ProviderDecl::Bound { token, how } => {
                            if let ProvideDecl::Value(code)
                            | ProvideDecl::Factory { factory: code, .. } = &how
                            {
                                let is_value = matches!(how, ProvideDecl::Value(_));
                                match self.classes_named(file, code, is_value) {
                                    Some(classes) => graph.built.extend(classes),
                                    None => graph.incomplete.push((
                                        file,
                                        oxc_span::GetSpan::span(*code),
                                        "a provider whose code calls the project's own functions"
                                            .into(),
                                    )),
                                }
                            }
                            // A class expression the extractor cannot resolve
                            // (`cond ? A : B`) may be the home of any class.
                            if let ProvideDecl::Class(e) = &how
                                && self.token_of(file, e).is_none()
                            {
                                graph.incomplete.push((
                                    file,
                                    oxc_span::GetSpan::span(*e),
                                    "a `useClass` the extractor cannot resolve".into(),
                                ));
                            }
                            let token = self.token_of(file, token);
                            token.map(|t| (t, self.provide(file, how)))
                        }
                    };
                    match entry {
                        Some(entry) => module.providers.push(entry),
                        None => graph.incomplete.push((
                            file,
                            class.body.span,
                            "a provider whose token the extractor cannot resolve".into(),
                        )),
                    }
                }
                for e in decl.imports {
                    match self.token_of(file, e) {
                        Some(t) => module.imports.push(t),
                        // A module made by a call: from the project's own
                        // code it may provide anything; a package's dynamic
                        // module provides the package's tokens only.
                        None if self.made_by_project(file, e) => graph.incomplete.push((
                            file,
                            oxc_span::GetSpan::span(e),
                            "a module the project builds at run time".into(),
                        )),
                        // A package's module may build a project class it is
                        // handed (`registerAsync({ useClass: X })`) in its
                        // own scope.
                        None => {
                            let classes = self.classes_referenced(file, e);
                            graph.built.extend(classes);
                            // Kept as an import, so a lookup knows a package's
                            // module is there.
                            module.imports.push(Token::Package {
                                specifier: String::new(),
                                name: "<dynamic module>".into(),
                            });
                        }
                    }
                }
                for e in decl.exports {
                    match self.token_of(file, e) {
                        Some(t) => module.exports.push(t),
                        None => graph.incomplete.push((
                            file,
                            oxc_span::GetSpan::span(e),
                            "an export the extractor cannot resolve".into(),
                        )),
                    }
                }
                for e in decl.declares {
                    match self.token_of(file, e) {
                        Some(t) => module.declares.push(t),
                        None => graph.incomplete.push((
                            file,
                            oxc_span::GetSpan::span(e),
                            "a controller the extractor cannot resolve".into(),
                        )),
                    }
                }
                // A module class with a static method may build dynamic
                // modules (`register`, `forRoot`) whose providers the graph
                // does not show.
                // A module class that extends another may inherit them.
                let builds = class.heritage.is_some()
                    || class.body.body.iter().any(|e| {
                        matches!(e, oxc_ast::ast::ClassElement::MethodDefinition(m) if m.r#static)
                    });
                if builds {
                    graph.incomplete.push((
                        file,
                        class.body.span,
                        "a module class that can build dynamic modules".into(),
                    ));
                }
                graph.modules.push(module);
            }
        }
        // An import that is not a module the graph holds (a constant holding
        // a dynamic module, a class without `@Module` the adapter reads)
        // may provide anything; a package's module only its own tokens.
        let unknown: Vec<(FileId, oxc_span::Span, String)> = graph
            .modules
            .iter()
            .flat_map(|m| m.imports.iter().map(move |i| (m, i)))
            .filter(|(_, i)| {
                !matches!(i, Token::Package { .. }) && !graph.modules.iter().any(|m| &m.class == *i)
            })
            .map(|(m, _)| {
                let file = match &m.class {
                    Token::Class { file, .. } => *file,
                    _ => 0,
                };
                (
                    file,
                    oxc_span::Span::default(),
                    "an import that is not a module the extractor reads".to_owned(),
                )
            })
            .collect();
        graph.incomplete.extend(unknown);
        self.allow_list(&mut graph);
        let graph = Rc::new(graph);
        self.modules = Some(graph.clone());
        graph
    }

    /// The project classes code names, when everything else of the project
    /// it names is a constant: `None` when it may call a function of the
    /// project at boot, which can build anything.
    fn classes_named(
        &mut self,
        file: FileId,
        code: &'a Expression<'a>,
        is_value: bool,
    ) -> Option<Vec<Token>> {
        struct Refs(Vec<oxc_semantic::ReferenceId>);
        impl<'b> oxc_ast_visit::Visit<'b> for Refs {
            fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'b>) {
                if let Some(r) = it.reference_id.get() {
                    self.0.push(r);
                }
            }
        }
        // A call executed at boot may build anything (`Factory.make(db)`,
        // `f.make()`, a constant's method). Functions returned as values (not
        // called at boot) do not run at module registration; `allow_list`
        // still marks every class referenced inside them as `built`.
        struct Calls {
            found: bool,
            /// How many enclosing function layers are allowed to be walked
            /// (0 for `useValue`, 1 for `useFactory`'s own function body).
            walk_fn_depth: u32,
        }
        impl<'b> oxc_ast_visit::Visit<'b> for Calls {
            fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'b>) {
                self.found = true;
            }
            fn visit_function(
                &mut self,
                it: &oxc_ast::ast::Function<'b>,
                flags: oxc_semantic::ScopeFlags,
            ) {
                if self.walk_fn_depth > 0 {
                    self.walk_fn_depth -= 1;
                    oxc_ast_visit::walk::walk_function(self, it, flags);
                    self.walk_fn_depth += 1;
                }
            }
            fn visit_arrow_function_expression(
                &mut self,
                it: &oxc_ast::ast::ArrowFunctionExpression<'b>,
            ) {
                if self.walk_fn_depth > 0 {
                    self.walk_fn_depth -= 1;
                    oxc_ast_visit::walk::walk_arrow_function_expression(self, it);
                    self.walk_fn_depth += 1;
                }
            }
        }
        let mut calls = Calls {
            found: false,
            walk_fn_depth: u32::from(!is_value),
        };
        oxc_ast_visit::Visit::visit_expression(&mut calls, code);
        if calls.found {
            return None;
        }
        let mut refs = Refs(Vec::new());
        oxc_ast_visit::Visit::visit_expression(&mut refs, code);
        let mut out = Vec::new();
        for r in refs.0 {
            let scoping = self.p.files[file].semantic.scoping();
            let reference = scoping.get_reference(r);
            if !reference.is_value() {
                continue;
            }
            let Some(symbol) = reference.symbol_id() else {
                continue;
            };
            // Parameters and locals of the factory itself.
            if scoping.symbol_scope_id(symbol) != scoping.root_scope_id() {
                continue;
            }
            let Some((f, s)) = self.declaration_of(file, symbol, 0) else {
                continue;
            };
            match self.p.files[f].semantic.symbol_declaration(s).kind() {
                // `new X(...)` builds X; any other use (`X.make`, a static
                // member) may run code that builds anything.
                AstKind::Class(_) => {
                    let node = scoping.get_reference(r).node_id();
                    let nodes = self.p.files[file].semantic.nodes();
                    let span = oxc_span::GetSpan::span(&nodes.kind(node));
                    let built_by_new = matches!(nodes.kind(nodes.parent_id(node)),
                        AstKind::NewExpression(n) if oxc_span::GetSpan::span(&n.callee) == span);
                    if !built_by_new {
                        return None;
                    }
                    out.push(Token::Class { file: f, symbol: s });
                }
                AstKind::Function(_) => {
                    if !is_value {
                        return None;
                    }
                }
                // A constant may hold instances built ahead (`new Marker(new
                // Repo())`): the code may hand any of them out.
                _ => {
                    let v = self.module_value(f, s);
                    if !instances_in(&v, &mut out, is_value, 0) {
                        return None;
                    }
                }
            }
        }
        Some(out)
    }

    /// Where a project class may be named and stay out of `built`, and what
    /// leaves the graph incomplete, checked over every reference in the
    /// project (an allow-list: what it does not know is never trusted).
    ///
    /// A class named as a value keeps the graph's answer only where the
    /// graph reads it (the metadata of a module decorator or an injection
    /// decorator, through arrays, objects and the framework's lazy
    /// references), as the target of `new` (code builds it, injecting
    /// nothing), as a parent class, or as the object of a static member.
    /// Anywhere else (a constant, a spread, another decorator, a function
    /// argument, the bootstrap) code or the framework may build it with other
    /// dependencies: it is `built`. A module or provider declaration outside
    /// a module decorator (a dynamic module written inline, a module
    /// decorator wrapped in a function) leaves the graph incomplete.
    fn allow_list(&self, graph: &mut ModuleGraph<'a>) {
        for file in 0..self.p.files.len() {
            let sem = &self.p.files[file].semantic;
            let nodes = sem.nodes();
            for node in nodes.iter() {
                match node.kind() {
                    AstKind::IdentifierReference(id) => {
                        let Some(r) = id.reference_id.get() else {
                            continue;
                        };
                        let reference = sem.scoping().get_reference(r);
                        if !reference.is_value() {
                            continue;
                        }
                        // Reflection and the decorator helpers a compiler
                        // emits write metadata the graph does not read; only
                        // reading it is harmless.
                        if self.writes_by_reflection(file, node.id(), id) {
                            graph.incomplete.push((
                                file,
                                id.span,
                                "metadata written by reflection".into(),
                            ));
                            continue;
                        }
                        let Some(symbol) = reference.symbol_id() else {
                            continue;
                        };
                        // A metadata writer (`SetMetadata`) handed on instead
                        // of called: its key cannot be read.
                        if self.is_metadata_writer(file, symbol)
                            && !self.called_directly(file, node.id())
                        {
                            graph.incomplete.push((
                                file,
                                id.span,
                                "a metadata writer used other than by a call".into(),
                            ));
                            continue;
                        }
                        // A container decorator (`Module`, `Inject`) used
                        // other than directly as one writes metadata the
                        // graph does not read.
                        if self.is_metadata_decorator(file, symbol)
                            && !self.decorates_directly(file, node.id())
                        {
                            graph.incomplete.push((
                                file,
                                id.span,
                                "a container decorator used other than directly".into(),
                            ));
                            continue;
                        }
                        let Some((f, s)) = self.declaration_through_barrels(file, id) else {
                            // An import of a project file the declaration
                            // lookup does not follow (a namespace, a barrel's
                            // `export *`) may name any class of the project.
                            let project_import = self.p.files[file]
                                .imports
                                .get(&symbol)
                                .filter(|import| {
                                    self.p.resolve(file, &import.specifier).is_some()
                                });
                            if let Some(import) = project_import {
                                let is_namespace =
                                    matches!(import.name, crate::project::ImportName::Namespace);
                                let in_dec = is_namespace
                                    && std::iter::successors(Some(node.id()), |&id| {
                                        let p = nodes.parent_id(id);
                                        (p != id).then_some(p)
                                    })
                                    .any(|id| matches!(nodes.kind(id), AstKind::Decorator(_)));
                                let why = if in_dec
                                    || (is_namespace && self.in_metadata(file, node.id()))
                                {
                                    "a project import in module metadata"
                                } else {
                                    "a project import the extractor cannot follow to its class"
                                };
                                graph.incomplete.push((file, id.span, why.into()));
                            }
                            continue;
                        };
                        if !matches!(
                            self.p.files[f].semantic.symbol_declaration(s).kind(),
                            AstKind::Class(_)
                        ) {
                            continue;
                        }
                        if !self.class_reference_read(file, node.id())
                            && !self.is_swagger_include(file, node.id())
                        {
                            graph.built.push(Token::Class { file: f, symbol: s });
                            // A module class handed on anywhere but straight to
                            // a package's call (`NestFactory.create(AppModule)`)
                            // may become a dynamic module with other providers
                            // (`{ module: AppModule, providers }`, built by any
                            // code).
                            let token = Token::Class { file: f, symbol: s };
                            if graph.modules.iter().any(|m| m.class == token)
                                && !self.handed_to_package(file, node.id())
                            {
                                graph.incomplete.push((
                                    file,
                                    id.span,
                                    "a module class handed on outside the module graph".into(),
                                ));
                            }
                        }
                    }
                    AstKind::ObjectProperty(prop)
                        if prop.key.is_specific_static_name("provide")
                            && !self.in_metadata(file, node.id()) =>
                    {
                        graph.incomplete.push((
                            file,
                            prop.span,
                            "a provider declared outside a module decorator".into(),
                        ));
                    }
                    // Reflection writing what the container reads.
                    // `globalThis.Reflect`, `window.Reflect`.
                    AstKind::StaticMemberExpression(m) if m.property.name == "Reflect" => {
                        graph.incomplete.push((
                            file,
                            m.span,
                            "metadata written by reflection".into(),
                        ));
                    }
                    // A class decorator the project defines may rewrite the
                    // class's metadata or replace the class: it is built.
                    AstKind::Class(class) => {
                        let unread = class.decorators.iter().any(|dec| {
                            let read = self.decorators(file, std::slice::from_ref(dec));
                            match read.first() {
                                None => true,
                                Some(d) => self.p.resolve(file, &d.package).is_some(),
                            }
                        });
                        // Injections an ancestor declares are inherited: the
                        // container reads them for this class too.
                        let inherits = self.ancestor_injects(file, class);
                        if (unread || inherits)
                            && let Some(id) = class.id.as_ref().and_then(|i| i.symbol_id.get())
                        {
                            graph.built.push(Token::Class { file, symbol: id });
                        }
                    }
                    AstKind::CallExpression(call) if self.writes_metadata(file, call) => {
                        graph.incomplete.push((
                            file,
                            call.span,
                            "metadata the container reads written by a call".into(),
                        ));
                    }
                    // `require(...)` and `import(...)`: modules the
                    // declaration lookup never sees.
                    AstKind::ImportExpression(e) => {
                        graph
                            .incomplete
                            .push((file, e.span, "a dynamic import".into()))
                    }
                    AstKind::CallExpression(call)
                        if call.callee.is_specific_id("require")
                            && self.symbol_free(file, &call.callee) =>
                    {
                        graph
                            .incomplete
                            .push((file, call.span, "a `require`".into()));
                    }
                    // A module decorator on a class the graph does not read
                    // (anonymous, `export default class`, inside a function).
                    AstKind::Decorator(dec) => {
                        let read = self.decorators(file, std::slice::from_ref(dec));
                        if self.framework.module(&read).is_some() {
                            let class = nodes.parent_id(node.id());
                            let read_by_graph = match nodes.kind(class) {
                                AstKind::Class(c) => {
                                    c.id.is_some()
                                        && super::top_level_classes(self.p, file)
                                            .iter()
                                            .any(|t| std::ptr::eq(*t, c))
                                }
                                _ => false,
                            };
                            if !read_by_graph {
                                graph.incomplete.push((
                                    file,
                                    dec.span,
                                    "a module on a class the extractor does not read".into(),
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Whether `node` is a module class listed in
    /// `SwaggerModule.createDocument(..., { include: [ModA, ModB] })` from
    /// `@nestjs/swagger` — OpenAPI doc generation reads route metadata only and
    /// does not construct or override NestJS providers.
    fn is_swagger_include(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        let nodes = self.p.files[file].semantic.nodes();
        let arr = nodes.parent_id(node);
        if !matches!(nodes.kind(arr), AstKind::ArrayExpression(_)) {
            return false;
        }
        let prop = nodes.parent_id(arr);
        let AstKind::ObjectProperty(p) = nodes.kind(prop) else {
            return false;
        };
        if !p.key.is_specific_static_name("include") {
            return false;
        }
        let obj = nodes.parent_id(prop);
        if !matches!(nodes.kind(obj), AstKind::ObjectExpression(_)) {
            return false;
        }
        let call_id = nodes.parent_id(obj);
        let AstKind::CallExpression(call) = nodes.kind(call_id) else {
            return false;
        };
        let Some(m) = strip_parens(&call.callee).as_member_expression() else {
            return false;
        };
        let Expression::Identifier(id) = strip_parens(m.object()) else {
            return false;
        };
        let Some(sym) = self.symbol_of(file, id) else {
            return false;
        };
        self.p.files[file]
            .imports
            .get(&sym)
            .is_some_and(|imp| crate::config::package_matches(&imp.specifier, "@nestjs/swagger"))
    }

    /// Whether the reference at `node` is an argument of a call to a
    /// package's function.
    fn handed_to_package(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        let nodes = self.p.files[file].semantic.nodes();
        let parent = nodes.parent_id(node);
        let AstKind::CallExpression(call) = nodes.kind(parent) else {
            return false;
        };
        let mut root = strip_parens(&call.callee);
        while let Some(m) = root.as_member_expression() {
            root = strip_parens(m.object());
        }
        let Expression::Identifier(id) = root else {
            return false;
        };
        let scoping = self.p.files[file].semantic.scoping();
        let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return false;
        };
        self.p.files[file]
            .imports
            .get(&symbol)
            .is_some_and(|import| self.p.resolve(file, &import.specifier).is_none())
    }

    /// Whether a constant is declared as `Symbol(...)`: a value no other
    /// declaration can equal.
    fn declares_unique_symbol(&self, file: FileId, symbol: oxc_semantic::SymbolId) -> bool {
        match self.p.files[file]
            .semantic
            .symbol_declaration(symbol)
            .kind()
        {
            AstKind::VariableDeclarator(d) => matches!(
                d.init.as_ref().map(strip_parens),
                Some(Expression::CallExpression(call)) if call.callee.is_specific_id("Symbol")
            ),
            _ => false,
        }
    }

    /// Whether `Reflect`, `__metadata` or `__decorate` is used at `node` other
    /// than to read metadata (`Reflect.getMetadata(...)`).
    fn writes_by_reflection(
        &self,
        file: FileId,
        node: oxc_semantic::NodeId,
        id: &oxc_ast::ast::IdentifierReference<'a>,
    ) -> bool {
        match id.name.as_str() {
            "__metadata" | "__decorate" | "__param" => true,
            "Reflect" => {
                let nodes = self.p.files[file].semantic.nodes();
                !matches!(nodes.kind(nodes.parent_id(node)),
                AstKind::StaticMemberExpression(m) if matches!(
                    m.property.name.as_str(),
                    "getMetadata" | "getOwnMetadata" | "hasMetadata" | "hasOwnMetadata"
                        | "getMetadataKeys" | "getOwnMetadataKeys"
                ))
            }
            _ => false,
        }
    }

    /// Whether the symbol is a function the framework writes container
    /// metadata with (`SetMetadata`), imported.
    fn is_metadata_writer(&self, file: FileId, symbol: oxc_semantic::SymbolId) -> bool {
        self.p.files[file]
            .imports
            .get(&symbol)
            .is_some_and(|import| {
                self.p.resolve(file, &import.specifier).is_none()
                    && matches!(&import.name, crate::project::ImportName::Named(n)
                    if self.framework.writes_container_metadata(&import.specifier, n, None))
            })
    }

    /// Whether the reference at `node` is the callee of a call.
    fn called_directly(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        use oxc_span::GetSpan;
        let nodes = self.p.files[file].semantic.nodes();
        let span = nodes.kind(node).span();
        matches!(nodes.kind(nodes.parent_id(node)),
            AstKind::CallExpression(c) if c.callee.span() == span)
    }

    /// Whether a class up the chain of `class` (not itself) declares an
    /// injection on a constructor parameter or a property; a parent the
    /// extractor cannot follow counts as one.
    fn ancestor_injects(&self, file: FileId, class: &'a oxc_ast::ast::Class<'a>) -> bool {
        let mut current = (file, class);
        for _ in 0..32 {
            let (f, c) = current;
            let Some(heritage) = c.heritage.as_ref() else {
                return false;
            };
            let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
                return true;
            };
            let Some((pf, ps)) = self.declaration(f, id) else {
                // A package's class (a framework base) declares nothing of
                // the project's.
                return false;
            };
            let AstKind::Class(parent) = self.p.files[pf].semantic.symbol_declaration(ps).kind()
            else {
                return true;
            };
            let injects = |decs: &'a [Decorator<'a>]| {
                let read = self.decorators(pf, decs);
                self.framework.injection_token(&read).is_some()
            };
            for element in &parent.body.body {
                match element {
                    oxc_ast::ast::ClassElement::PropertyDefinition(p) if injects(&p.decorators) => {
                        return true;
                    }
                    oxc_ast::ast::ClassElement::MethodDefinition(m)
                        if m.kind == oxc_ast::ast::MethodDefinitionKind::Constructor
                            && m.value.params.items.iter().any(|p| injects(&p.decorators)) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            current = (pf, parent);
        }
        true
    }

    /// Whether a call writes metadata the container reads, per the framework
    /// adapter (`SetMetadata('exports', ...)`).
    fn writes_metadata(&self, file: FileId, call: &oxc_ast::ast::CallExpression<'a>) -> bool {
        let Expression::Identifier(id) = strip_parens(&call.callee) else {
            return false;
        };
        let scoping = self.p.files[file].semantic.scoping();
        let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return false;
        };
        let Some(import) = self.p.files[file].imports.get(&symbol) else {
            return false;
        };
        let crate::project::ImportName::Named(name) = &import.name else {
            return false;
        };
        let key = match call.arguments.first() {
            Some(oxc_ast::ast::Argument::StringLiteral(s)) => s.value.as_str(),
            _ => None,
        };
        self.framework
            .writes_container_metadata(&import.specifier, name, key)
    }

    /// Whether an identifier expression names a global (no binding).
    fn symbol_free(&self, file: FileId, e: &Expression<'a>) -> bool {
        let Expression::Identifier(id) = e else {
            return false;
        };
        id.reference_id.get().is_none_or(|r| {
            self.p.files[file]
                .semantic
                .scoping()
                .get_reference(r)
                .symbol_id()
                .is_none()
        })
    }

    /// Whether the symbol is the framework's module decorator, imported.
    fn is_metadata_decorator(&self, file: FileId, symbol: oxc_semantic::SymbolId) -> bool {
        self.p.files[file]
            .imports
            .get(&symbol)
            .is_some_and(|import| {
                self.p.resolve(file, &import.specifier).is_none()
                    && matches!(&import.name, crate::project::ImportName::Named(n)
                        if self.framework.is_metadata_decorator(&import.specifier, n))
            })
    }

    /// Whether the reference at `node` is the callee of a decorator.
    fn decorates_directly(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        let nodes = self.p.files[file].semantic.nodes();
        let call = nodes.parent_id(node);
        matches!(nodes.kind(call), AstKind::CallExpression(_))
            && matches!(nodes.kind(nodes.parent_id(call)), AstKind::Decorator(_))
    }

    /// Whether a class named at `node` is in a place the graph reads or where
    /// it is not built by the framework.
    fn class_reference_read(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        use oxc_span::GetSpan;
        let nodes = self.p.files[file].semantic.nodes();
        let span = nodes.kind(node).span();
        let parent = nodes.parent_id(node);
        match nodes.kind(parent) {
            AstKind::StaticMemberExpression(m) if m.object.span() == span => true,
            _ => {
                // A parent class: `extends X`, whatever node holds it.
                let extends = [parent, nodes.parent_id(parent)].into_iter().any(|n| {
                    matches!(nodes.kind(n), AstKind::Class(c)
                        if c.heritage.as_ref().is_some_and(|h| h.expression.span() == span))
                });
                extends || self.in_metadata(file, node)
            }
        }
    }

    /// Whether `node` sits in the metadata of a decorator the framework reads
    /// (a module's, an injection token's), through arrays, objects and the
    /// framework's lazy references only.
    fn in_metadata(&self, file: FileId, node: oxc_semantic::NodeId) -> bool {
        let nodes = self.p.files[file].semantic.nodes();
        let mut current = node;
        for _ in 0..64 {
            let parent = nodes.parent_id(current);
            if parent == current {
                return false;
            }
            match nodes.kind(parent) {
                AstKind::ArrayExpression(_)
                | AstKind::ObjectProperty(_)
                | AstKind::ObjectExpression(_)
                | AstKind::ParenthesizedExpression(_)
                | AstKind::ArrowFunctionExpression(_)
                | AstKind::FunctionBody(_)
                | AstKind::ExpressionStatement(_) => {}
                AstKind::CallExpression(call) => {
                    let decorator =
                        matches!(nodes.kind(nodes.parent_id(parent)), AstKind::Decorator(_));
                    let lazy = matches!(&call.callee, Expression::Identifier(id)
                        if self.framework.is_lazy_reference(id.name.as_str()));
                    if !decorator && !lazy {
                        return false;
                    }
                }
                AstKind::Decorator(dec) => {
                    let read = self.decorators(file, std::slice::from_ref(dec));
                    return self.framework.module(&read).is_some()
                        || self
                            .framework
                            .injection_token(&read)
                            .is_some_and(|i| !matches!(i, Injection::Unknown));
                }
                _ => return false,
            }
            current = parent;
        }
        false
    }

    /// The project classes an expression names anywhere inside it.
    fn classes_referenced(&self, file: FileId, e: &'a Expression<'a>) -> Vec<Token> {
        let mut ids = Ids(Vec::new());
        oxc_ast_visit::Visit::visit_expression(&mut ids, e);
        self.classes_of(file, ids.0)
    }

    fn classes_of(&self, file: FileId, refs: Vec<oxc_semantic::ReferenceId>) -> Vec<Token> {
        let mut out = Vec::new();
        for r in refs {
            let scoping = self.p.files[file].semantic.scoping();
            let Some(symbol) = scoping.get_reference(r).symbol_id() else {
                continue;
            };
            if let Some((f, s)) = self.declaration_of(file, symbol, 0)
                && matches!(
                    self.p.files[f].semantic.symbol_declaration(s).kind(),
                    AstKind::Class(_)
                )
            {
                out.push(Token::Class { file: f, symbol: s });
            }
        }
        out
    }

    fn provide(&mut self, file: FileId, how: ProvideDecl<'a>) -> Provide<'a> {
        match how {
            ProvideDecl::Class(e) => match self.token_of(file, e) {
                Some(Token::Class { file, symbol }) => Provide::Class { file, symbol },
                _ => Provide::Unknown,
            },
            ProvideDecl::Existing(e) => match self.token_of(file, e) {
                Some(t) => Provide::Existing(t),
                None => Provide::Unknown,
            },
            ProvideDecl::Value(value) => Provide::Value { file, value },
            ProvideDecl::Factory { factory, inject } => {
                let inject: Option<Vec<Token>> = inject
                    .and_then(|list| list.into_iter().map(|e| self.token_of(file, e)).collect());
                match inject {
                    Some(inject) => Provide::Factory {
                        file,
                        factory,
                        inject,
                    },
                    None => Provide::Unknown,
                }
            }
        }
    }

    /// The token an expression names: a class or constant of the project, or
    /// a string. `None` for anything else (a package's export, a call).
    pub(crate) fn token_of(&mut self, file: FileId, e: &'a Expression<'a>) -> Option<Token> {
        match strip_parens(e) {
            Expression::StringLiteral(s) => s.value.as_str().map(|s| Token::Name(s.to_owned())),
            Expression::Identifier(id) => {
                let Some((f, symbol)) = self.declaration_through_barrels(file, id) else {
                    return self.package_token(file, id);
                };
                match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
                    AstKind::Class(_) => Some(Token::Class { file: f, symbol }),
                    _ => match self.module_value(f, symbol) {
                        super::value::Value::Str(s) => Some(Token::Name(s)),
                        // `const REPO = Repo`: the class itself is the token.
                        super::value::Value::Class(c) => Some(class_token(c)),
                        // A unique `Symbol(...)` is its own declaration; any
                        // other value the extractor cannot reduce may equal
                        // another token (`Symbol.for`, a template).
                        _ if self.declares_unique_symbol(f, symbol) => {
                            Some(Token::Constant { file: f, symbol })
                        }
                        _ => None,
                    },
                }
            }
            other @ Expression::StaticMemberExpression(_) => match self.eval_pure(file, other) {
                super::value::Value::Str(s) => Some(Token::Name(s)),
                _ => None,
            },
            _ => None,
        }
    }

    /// A name imported from a package (`APP_GUARD`, a package's module): an
    /// opaque token.
    fn package_token(
        &self,
        file: FileId,
        id: &oxc_ast::ast::IdentifierReference<'a>,
    ) -> Option<Token> {
        let scoping = self.p.files[file].semantic.scoping();
        let symbol = scoping.get_reference(id.reference_id.get()?).symbol_id()?;
        let import = self.p.files[file].imports.get(&symbol)?;
        // A project file the declaration lookup did not follow (a barrel's
        // `export *`) is not a package.
        if self.p.resolve(file, &import.specifier).is_some() {
            return None;
        }
        let name = match &import.name {
            crate::project::ImportName::Named(n) => n.clone(),
            crate::project::ImportName::Default => "default".into(),
            crate::project::ImportName::Namespace => return None,
        };
        Some(Token::Package {
            specifier: import.specifier.clone(),
            name,
        })
    }

    /// The token of a declared type: the class it names.
    fn type_token(&mut self, file: FileId, ty: &'a TSTypeAnnotation<'a>) -> Option<Token> {
        let TSType::TSTypeReference(r) = &ty.type_annotation else {
            return None;
        };
        let TSTypeName::IdentifierReference(id) = &r.type_name else {
            return None;
        };
        let (f, symbol) = self.declaration_through_barrels(file, id)?;
        match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
            AstKind::Class(_) => Some(Token::Class { file: f, symbol }),
            _ => None,
        }
    }

    fn class_of(&self, file: FileId, symbol: oxc_semantic::SymbolId) -> Option<ClassRef<'a>> {
        match self.p.files[file]
            .semantic
            .symbol_declaration(symbol)
            .kind()
        {
            AstKind::Class(class) => Some(ClassRef { file, class }),
            _ => None,
        }
    }

    /// Whether a module expression is a call into the project's own code
    /// (`OrdersModule.register(...)`).
    fn made_by_project(&self, file: FileId, e: &'a Expression<'a>) -> bool {
        let Expression::CallExpression(call) = strip_parens(e) else {
            return true;
        };
        let root = match strip_parens(&call.callee) {
            Expression::StaticMemberExpression(m) => &m.object,
            other => other,
        };
        let from_project = match strip_parens(root) {
            Expression::Identifier(id) => self.declaration(file, id).is_some(),
            _ => true,
        };
        // A package's call handed a project module (`ConditionalModule.
        // registerWhen(OrdersModule, ...)`) may import it.
        from_project
            || call.arguments.iter().any(|a| {
                let mut ids = Ids(Vec::new());
                if let Some(e) = a.as_expression() {
                    oxc_ast_visit::Visit::visit_expression(&mut ids, e);
                }
                ids.0.into_iter().any(|r| {
                    let scoping = self.p.files[file].semantic.scoping();
                    scoping
                        .get_reference(r)
                        .symbol_id()
                        .and_then(|s| self.declaration_of(file, s, 0))
                        .is_some_and(|(f, s)| self.is_module_class(f, s))
                })
            })
    }

    /// Whether the declaration is a class the framework reads as a module.
    fn is_module_class(&self, file: FileId, symbol: oxc_semantic::SymbolId) -> bool {
        match self.p.files[file]
            .semantic
            .symbol_declaration(symbol)
            .kind()
        {
            AstKind::Class(c) => {
                let decs = self.decorators(file, &c.decorators);
                self.framework.module(&decs).is_some()
            }
            _ => false,
        }
    }
}

/// Collects the classes of the instances inside `v` into `out`; `false`
/// when `v` may hold something the extractor cannot see (a function called at
/// boot, an unknown value), which may build anything.
fn instances_in(v: &Value<'_>, out: &mut Vec<Token>, allow_func: bool, depth: u32) -> bool {
    if depth > 16 {
        return false;
    }
    match v {
        Value::Instance(i) => {
            out.push(class_token(i.class));
            match &i.fields {
                Some(fields) => fields
                    .values()
                    .all(|f| instances_in(f, out, allow_func, depth + 1)),
                None => true,
            }
        }
        Value::Object(o) => {
            !o.opaque
                && o.props
                    .iter()
                    .all(|(_, v)| instances_in(v, out, allow_func, depth + 1))
        }
        Value::Array(items) | Value::OneOf(items) => items
            .iter()
            .all(|v| instances_in(v, out, allow_func, depth + 1)),
        // A class held in a constant (`const Impl = PgRepo`) may be built too.
        Value::Class(c) => {
            out.push(class_token(*c));
            true
        }
        Value::Func(_) => allow_func,
        Value::Unknown | Value::Reaching(_) | Value::Unresolved(_) => false,
        _ => true,
    }
}

/// Whether `module` builds instances of `class` in its scope.
fn holds(module: &Module<'_>, class: &Token) -> bool {
    module.declares.contains(class)
        || module.providers.iter().any(|(_, how)| {
            matches!(how, Provide::Class { file, symbol }
                if Token::Class { file: *file, symbol: *symbol } == *class)
        })
}

/// Whether `module` imports a package's module directly or through re-exports.
fn imports_package(
    graph: &ModuleGraph<'_>,
    module: &Module<'_>,
    seen: &mut BTreeSet<Token>,
) -> bool {
    if !seen.insert(module.class.clone()) {
        return false;
    }
    module.imports.iter().any(|i| match i {
        Token::Package { .. } => true,
        other => graph.modules.iter().filter(|m| &m.class == other).any(|m| {
            m.exports.iter().any(|e| matches!(e, Token::Package { .. }))
                || m.exports.iter().any(|e| {
                    graph.modules.iter().filter(|x| &x.class == e).any(|x| {
                        imports_package(graph, x, seen)
                            || x.exports.iter().any(|y| matches!(y, Token::Package { .. }))
                    })
                })
        }),
    })
}

/// What `module` (at index `module_idx`) binds `token` to in its own providers.
fn own_in<'a>(module_idx: usize, module: &Module<'a>, token: &Token) -> Vec<(usize, Provide<'a>)> {
    module
        .providers
        .iter()
        .filter(|(t, _)| t == token)
        .map(|(_, how)| (module_idx, how.clone()))
        .collect()
}

/// What `module_token` exports for `token`, carrying the declaring module index
/// of each provider (following both re-exported modules and single-token
/// re-exports `imports: [BaseModule], exports: ['REPO']`).
fn exported_from<'a>(
    graph: &ModuleGraph<'a>,
    module_token: &Token,
    token: &Token,
    seen: &mut BTreeSet<Token>,
) -> LookupResult<'a> {
    if !seen.insert(module_token.clone()) {
        return LookupResult::Empty;
    }
    let mut out = Vec::new();
    for (idx, m) in graph.modules.iter().enumerate() {
        if &m.class != module_token {
            continue;
        }
        if m.exports.contains(token) {
            let own = own_in(idx, m, token);
            if !own.is_empty() {
                out.extend(own);
            } else {
                // Single-token re-export from an imported module.
                let mut pkg_seen = BTreeSet::new();
                if !matches!(token, Token::Class { .. }) && imports_package(graph, m, &mut pkg_seen)
                {
                    return LookupResult::Unknown;
                }
                for imp in &m.imports {
                    match exported_from(graph, imp, token, seen) {
                        LookupResult::Set(more) => out.extend(more),
                        LookupResult::Empty => {}
                        LookupResult::Unknown => return LookupResult::Unknown,
                    }
                }
            }
        }
        for export in &m.exports {
            if graph.modules.iter().any(|x| &x.class == export) {
                match exported_from(graph, export, token, seen) {
                    LookupResult::Set(more) => out.extend(more),
                    LookupResult::Empty => {}
                    LookupResult::Unknown => return LookupResult::Unknown,
                }
            }
        }
    }
    if out.is_empty() {
        LookupResult::Empty
    } else {
        LookupResult::Set(out)
    }
}

/// Looks up `token` within the scope of module `module_idx` (its own providers,
/// else what its imports and `@Global()` modules export), returning each
/// provider together with its declaring module index.
fn lookup_in_module<'a>(
    graph: &ModuleGraph<'a>,
    module_idx: usize,
    token: &Token,
) -> LookupResult<'a> {
    let home = &graph.modules[module_idx];
    let mine = own_in(module_idx, home, token);
    if !mine.is_empty() {
        return LookupResult::Set(mine);
    }
    let mut seen = BTreeSet::new();
    if !matches!(token, Token::Class { .. }) && imports_package(graph, home, &mut seen) {
        return LookupResult::Unknown;
    }
    let mut found = Vec::new();
    for import in &home.imports {
        let mut seen = BTreeSet::new();
        match exported_from(graph, import, token, &mut seen) {
            LookupResult::Set(more) => found.extend(more),
            LookupResult::Empty => {}
            LookupResult::Unknown => return LookupResult::Unknown,
        }
    }
    for global in graph.modules.iter().filter(|m| m.global) {
        let mut seen = BTreeSet::new();
        match exported_from(graph, &global.class, token, &mut seen) {
            LookupResult::Set(more) => found.extend(more),
            LookupResult::Empty => {}
            LookupResult::Unknown => return LookupResult::Unknown,
        }
    }
    if found.is_empty() {
        LookupResult::Empty
    } else {
        LookupResult::Set(found)
    }
}

/// Looks up `token` for instances of class `into` across every module that
/// holds `into`.
fn resolve_for_into<'a>(graph: &ModuleGraph<'a>, token: &Token, into: &Token) -> LookupResult<'a> {
    if graph.built.contains(into) {
        return LookupResult::Unknown;
    }
    let homes: Vec<usize> = graph
        .modules
        .iter()
        .enumerate()
        .filter(|(_, m)| holds(m, into))
        .map(|(i, _)| i)
        .collect();
    if homes.is_empty() {
        return LookupResult::Unknown;
    }
    if !graph.incomplete.is_empty() {
        // An anonymous `@Module` or unreadable project import inside `@Module`
        // metadata could register `into` with different providers anywhere.
        let has_global_module_hazard = graph.incomplete.iter().any(|(_, _, why)| {
            matches!(
                why.as_str(),
                "a module on a class the extractor does not read"
                    | "a project import in module metadata"
            )
        });
        if has_global_module_hazard {
            return LookupResult::Unknown;
        }
        // Even when unrelated modules in a large app use dynamic `.forRoot()`,
        // Swagger spread decorators, or complex factories, a complete home
        // module's own explicit `providers` binding for `token` is authoritative
        // in NestJS DI (under H2), unless that home module itself escapes to
        // dynamic bootstrap code (`graph.built`).
        let mut found = Vec::new();
        for home_idx in homes {
            let home = &graph.modules[home_idx];
            if graph.built.contains(&home.class) {
                return LookupResult::Unknown;
            }
            let home_incomplete = matches!(
                home.class,
                Token::Class { file, .. }
                    if graph.incomplete.iter().any(|(f, _, _)| *f == file)
            );
            if home_incomplete {
                return LookupResult::Unknown;
            }
            let mine = own_in(home_idx, home, token);
            if mine.is_empty() {
                return LookupResult::Unknown;
            }
            found.extend(mine);
        }
        return LookupResult::Set(found);
    }
    let mut found = Vec::new();
    for home_idx in homes {
        match lookup_in_module(graph, home_idx, token) {
            LookupResult::Set(more) => found.extend(more),
            LookupResult::Empty => {}
            LookupResult::Unknown => return LookupResult::Unknown,
        }
    }
    if found.is_empty() {
        LookupResult::Empty
    } else {
        LookupResult::Set(found)
    }
}

fn push_flattened<'a>(v: &Value<'a>, out: &mut Vec<Value<'a>>) {
    match v {
        Value::OneOf(alts) => out.extend(alts.iter().cloned()),
        other => out.push(other.clone()),
    }
}

fn pack_factory_values<'a>(vals: Vec<Value<'a>>) -> Result<Value<'a>, Vec<Value<'a>>> {
    let mut distinct: Vec<Value<'a>> = Vec::new();
    for v in vals {
        if !distinct.iter().any(|x| x.same(&v)) {
            distinct.push(v);
        }
    }
    if distinct.is_empty() || distinct.len() > MAX_CALLEES {
        return Err(distinct);
    }
    if distinct.len() == 1 {
        Ok(distinct.pop().unwrap_or(Value::Unknown))
    } else {
        Ok(Value::OneOf(Rc::new(distinct)))
    }
}

/// Whether an arrow function reads `this`, `arguments` or `eval`.
fn arrow_reads_this_or_eval(a: &oxc_ast::ast::ArrowFunctionExpression<'_>) -> bool {
    struct Reads(bool);
    impl<'b> oxc_ast_visit::Visit<'b> for Reads {
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.0 = true;
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'b>) {
            if id.name == "arguments" || id.name == "eval" {
                self.0 = true;
            }
        }
    }
    let mut r = Reads(false);
    oxc_ast_visit::walk::walk_arrow_function_expression(&mut r, a);
    r.0
}

/// Whether a TypeScript type can only hold plain primitive data (never a
/// database client, service, object or callback).
pub(crate) fn is_primitive_ts_type(ty: &TSType<'_>) -> bool {
    match ty {
        TSType::TSStringKeyword(_)
        | TSType::TSNumberKeyword(_)
        | TSType::TSBooleanKeyword(_)
        | TSType::TSBigIntKeyword(_)
        | TSType::TSSymbolKeyword(_)
        | TSType::TSVoidKeyword(_)
        | TSType::TSUndefinedKeyword(_)
        | TSType::TSNullKeyword(_)
        | TSType::TSNeverKeyword(_)
        | TSType::TSLiteralType(_) => true,
        TSType::TSParenthesizedType(p) => is_primitive_ts_type(&p.type_annotation),
        TSType::TSUnionType(u) => !u.types.is_empty() && u.types.iter().all(is_primitive_ts_type),
        _ => false,
    }
}

/// Whether a condition/discriminant expression inside `useFactory` executes no
/// side effects (no calls, `new`, assignments, updates, `await`/`yield`, or
/// dynamic `import`).
fn is_pure_factory_test(e: &Expression<'_>) -> bool {
    struct SideEffect(bool);
    impl<'b> oxc_ast_visit::Visit<'b> for SideEffect {
        fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'b>) {
            self.0 = true;
        }
        fn visit_new_expression(&mut self, _: &oxc_ast::ast::NewExpression<'b>) {
            self.0 = true;
        }
        fn visit_tagged_template_expression(
            &mut self,
            _: &oxc_ast::ast::TaggedTemplateExpression<'b>,
        ) {
            self.0 = true;
        }
        fn visit_assignment_expression(&mut self, _: &oxc_ast::ast::AssignmentExpression<'b>) {
            self.0 = true;
        }
        fn visit_update_expression(&mut self, _: &oxc_ast::ast::UpdateExpression<'b>) {
            self.0 = true;
        }
        fn visit_await_expression(&mut self, _: &oxc_ast::ast::AwaitExpression<'b>) {
            self.0 = true;
        }
        fn visit_yield_expression(&mut self, _: &oxc_ast::ast::YieldExpression<'b>) {
            self.0 = true;
        }
        fn visit_import_expression(&mut self, _: &oxc_ast::ast::ImportExpression<'b>) {
            self.0 = true;
        }
        fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'b>) {
            if it.operator == oxc_ast::ast::UnaryOperator::Delete {
                self.0 = true;
            }
            oxc_ast_visit::walk::walk_unary_expression(self, it);
        }
    }
    let mut s = SideEffect(false);
    oxc_ast_visit::Visit::visit_expression(&mut s, e);
    !s.0
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Whether `ty` is (or contains, through arrays/tuples/object-type members/
    /// type arguments/type parameters/project type aliases/interfaces) a
    /// function type, `Function`, call/construct/method signature, or
    /// non-primitive type parameter (#66 review round 2).
    pub(crate) fn is_function_type(&self, file: FileId, ty: &TSType<'a>, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match ty {
            TSType::TSFunctionType(_) | TSType::TSConstructorType(_) => true,
            TSType::TSParenthesizedType(p) => {
                self.is_function_type(file, &p.type_annotation, depth + 1)
            }
            TSType::TSArrayType(a) => self.is_function_type(file, &a.element_type, depth + 1),
            TSType::TSTupleType(t) => t.element_types.iter().any(|el| {
                el.as_ts_type()
                    .is_some_and(|inner| self.is_function_type(file, inner, depth + 1))
            }),
            TSType::TSTypeOperatorType(o) => {
                self.is_function_type(file, &o.type_annotation, depth + 1)
            }
            TSType::TSUnionType(u) => u
                .types
                .iter()
                .any(|t| self.is_function_type(file, t, depth + 1)),
            TSType::TSIntersectionType(i) => i
                .types
                .iter()
                .any(|t| self.is_function_type(file, t, depth + 1)),
            TSType::TSTypeLiteral(l) => l.members.iter().any(|m| match m {
                oxc_ast::ast::TSSignature::TSCallSignatureDeclaration(_)
                | oxc_ast::ast::TSSignature::TSConstructSignatureDeclaration(_)
                | oxc_ast::ast::TSSignature::TSMethodSignature(_) => true,
                oxc_ast::ast::TSSignature::TSPropertySignature(p) => p
                    .type_annotation
                    .as_deref()
                    .is_some_and(|t| self.is_function_type(file, &t.type_annotation, depth + 1)),
                _ => false,
            }),
            TSType::TSTypeReference(r) => {
                if let Some(args) = &r.type_arguments
                    && args
                        .params
                        .iter()
                        .any(|t| self.is_function_type(file, t, depth + 1))
                {
                    return true;
                }
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return false;
                };
                if id.name == "Function" {
                    return true;
                }
                if let Some(sym) = self.symbol_of(file, id)
                    && let AstKind::TSTypeParameter(tp) =
                        self.p.files[file].semantic.symbol_declaration(sym).kind()
                {
                    return tp
                        .constraint
                        .as_ref()
                        .is_none_or(|c| !is_primitive_ts_type(c));
                }
                let Some((df, ds)) = self.declaration_through_barrels(file, id) else {
                    return false;
                };
                match self.p.files[df].semantic.symbol_declaration(ds).kind() {
                    AstKind::TSTypeAliasDeclaration(a) => {
                        self.is_function_type(df, &a.type_annotation, depth + 1)
                    }
                    AstKind::TSInterfaceDeclaration(i) => i.body.body.iter().any(|m| match m {
                        oxc_ast::ast::TSSignature::TSCallSignatureDeclaration(_)
                        | oxc_ast::ast::TSSignature::TSConstructSignatureDeclaration(_)
                        | oxc_ast::ast::TSSignature::TSMethodSignature(_) => true,
                        oxc_ast::ast::TSSignature::TSPropertySignature(p) => {
                            p.type_annotation.as_deref().is_some_and(|t| {
                                self.is_function_type(df, &t.type_annotation, depth + 1)
                            })
                        }
                        _ => false,
                    }),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

/// The references inside an expression.
struct Ids(Vec<oxc_semantic::ReferenceId>);

impl<'b> oxc_ast_visit::Visit<'b> for Ids {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'b>) {
        if let Some(r) = it.reference_id.get() {
            self.0.push(r);
        }
    }
}

/// A class as a token.
pub(crate) fn class_token(class: ClassRef<'_>) -> Token {
    match class.class.id.as_ref().and_then(|id| id.symbol_id.get()) {
        Some(symbol) => Token::Class {
            file: class.file,
            symbol,
        },
        None => Token::Name(format!("<anonymous class {}>", class.key())),
    }
}
