//! The NestJS framework adapter: which methods are entry points, and what
//! starts each one.
//!
//! | NestJS | IR trigger |
//! |---|---|
//! | `@Controller(prefix)` + `@Get`/`@Post`/... `(path)` | `http`, `route`: `"POST /prefix/path"` |
//! | `@EventPattern`/`@MessagePattern(pattern)`, the app on `Transport.KAFKA` | `message`, `transport` `kafka`, `channel`: the topic |
//! | the same on another transport | `message` with no `transport`, `channel`: the pattern |
//! | `@Processor(queue)` (`@nestjs/bullmq`, `@nestjs/bull`) + its `process` method | `message`, `transport` `bullmq`, `channel`: the queue |
//! | `@Cron(expression)` | `cron`, `schedule`: the expression, or the `CronExpression` member |
//!
//! Lifecycle hooks and methods with other decorators (`@OnEvent`,
//! `@Interval`, ...) are not entry points: the extractor lists the database
//! work they reach as `uncovered`.
//!
//! Dependency injection: `@Module({ providers, imports, exports,
//! controllers })` (and `@Global()`) is the graph, `@Inject(TOKEN)` names a
//! token, and a parameter without it is injected by its type. A provider is
//! a class, or `{ provide, useClass | useExisting | useValue | useFactory
//! (+ inject) }`. A class gets, for a token, the providers of a module that
//! holds it: the module's own, else those exported by the modules it
//! imports (following re-exports), plus those of `@Global()` modules.

use std::collections::BTreeSet;

use oxc_ast::ast::{Argument, ArrayExpressionElement, Expression, ObjectPropertyKind};
use oxc_span::GetSpan;

use super::{
    Decorator, Injection, Module, ModuleDecl, ModuleGraph, Provide, ProvideDecl, ProviderDecl,
    Providers, Token,
};
use crate::config::EntryPointMode;
use crate::ir::Trigger;

#[derive(Debug, Clone, Copy)]
pub struct Framework {
    /// Some file sets up a Kafka microservice: message patterns are topics.
    kafka: bool,
    /// `[entry_points] mode = "generic"`: exported functions and methods of
    /// exported classes that reach the database are entry points too.
    generic: bool,
}

impl Framework {
    /// The framework layer for a project whose sources are `texts`, with
    /// generic entry points enabled when `mode` is [`EntryPointMode::Generic`].
    pub fn new<'t>(mut texts: impl Iterator<Item = &'t str>, mode: EntryPointMode) -> Framework {
        Framework {
            kafka: texts.any(|t| t.contains("Transport.KAFKA")),
            generic: mode == EntryPointMode::Generic,
        }
    }
}

const HTTP_METHODS: [(&str, &str); 8] = [
    ("Get", "GET"),
    ("Post", "POST"),
    ("Put", "PUT"),
    ("Patch", "PATCH"),
    ("Delete", "DELETE"),
    ("Options", "OPTIONS"),
    ("Head", "HEAD"),
    ("All", "ALL"),
];

const LIFECYCLE: [&str; 5] = [
    "onModuleInit",
    "onApplicationBootstrap",
    "onModuleDestroy",
    "beforeApplicationShutdown",
    "onApplicationShutdown",
];

/// The arguments of the decorator imported as `name` from one of `packages`.
fn find<'d, 'a>(
    decorators: &'d [Decorator<'a>],
    packages: &[&str],
    name: &str,
) -> Option<&'d Decorator<'a>> {
    decorators
        .iter()
        .find(|d| packages.contains(&d.package.as_str()) && d.name == name)
}

impl Framework {
    /// The trigger of `method` (named `name`) in a class with the decorators
    /// `class`, or `None` when it is not an entry point.
    pub fn trigger(
        &self,
        class: &[Decorator],
        name: &str,
        method: &[Decorator],
    ) -> Option<Trigger> {
        let controller =
            find(class, &["@nestjs/common"], "Controller").map(|d| route_prefix(d.args));
        for dec in method {
            match (dec.package.as_str(), dec.name.as_str()) {
                ("@nestjs/common", http) if controller.is_some() => {
                    if let Some((_, verb)) = HTTP_METHODS.iter().find(|(d, _)| *d == http) {
                        let path = first_string(dec.args).unwrap_or_default();
                        let route = join_route(controller.as_deref().unwrap_or_default(), &path);
                        return Some(Trigger::Http {
                            route: format!("{verb} {route}"),
                        });
                    }
                }
                ("@nestjs/microservices", "EventPattern" | "MessagePattern") => {
                    let pattern = first_string(dec.args).unwrap_or_else(|| {
                        dec.args
                            .first()
                            .map(|a| span_text(dec.source, a.span()).to_owned())
                            .unwrap_or_default()
                    });
                    return Some(Trigger::Message {
                        transport: self.kafka.then(|| "kafka".to_owned()),
                        channel: pattern,
                    });
                }
                ("@nestjs/schedule", "Cron") => {
                    let schedule = match dec.args.first() {
                        Some(Argument::StringLiteral(s)) => {
                            s.value.as_str().unwrap_or_default().to_owned()
                        }
                        Some(Argument::StaticMemberExpression(m)) => {
                            m.property.name.as_str().to_owned()
                        }
                        Some(other) => span_text(dec.source, other.span()).to_owned(),
                        None => String::new(),
                    };
                    return Some(Trigger::Cron { schedule });
                }
                _ => {}
            }
        }
        // A queue named by something other than a literal (a constant) is
        // reported by its text, as a pattern is.
        let processor = find(class, &["@nestjs/bullmq", "@nestjs/bull"], "Processor").map(|d| {
            first_string(d.args).unwrap_or_else(|| {
                d.args
                    .first()
                    .map(|a| span_text(d.source, a.span()).to_owned())
                    .unwrap_or_default()
            })
        });
        match processor {
            Some(queue) if name == "process" => Some(Trigger::Message {
                transport: Some("bullmq".to_owned()),
                channel: queue,
            }),
            _ => None,
        }
    }

    /// The trigger of an exported function, or of a method of an exported
    /// class, that reaches the database and that [`Framework::trigger`]
    /// does not recognize; `None` when such code is no entry point of its
    /// own (it runs only inside the entry points that call it).
    pub fn exported_trigger(&self) -> Option<Trigger> {
        self.generic.then_some(Trigger::Exported)
    }

    /// Undecorated methods the framework calls by name (lifecycle hooks):
    /// code that runs without being an entry point.
    pub fn lifecycle_hooks(&self) -> &'static [&'static str] {
        &LIFECYCLE
    }

    /// The entry points it recognizes, in words, for `uncovered` entries.
    pub fn entry_points(&self) -> &'static str {
        if self.generic {
            "every exported function or method of an exported class that reaches the database, and what the framework adapter recognizes"
        } else {
            "controller route, Kafka or BullMQ handler, cron"
        }
    }

    /// The module a class with these decorators declares, if it is one.
    pub fn module<'a>(&self, class: &[Decorator<'a>]) -> Option<ModuleDecl<'a>> {
        let dec = find(class, &["@nestjs/common"], "Module")?;
        let mut decl = ModuleDecl {
            providers: Vec::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            declares: Vec::new(),
            global: find(class, &["@nestjs/common"], "Global").is_some(),
            unreadable: Vec::new(),
        };
        let Some(Argument::ObjectExpression(meta)) = dec.args.first() else {
            if let Some(arg) = dec.args.first() {
                decl.unreadable.push((
                    arg.span(),
                    "module metadata the extractor cannot read".into(),
                ));
            }
            return Some(decl);
        };
        for prop in &meta.properties {
            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                decl.unreadable.push((
                    prop.span(),
                    "module metadata the extractor cannot read".into(),
                ));
                continue;
            };
            let Some(key) = crate::extract::interp::key_name(&prop.key) else {
                decl.unreadable.push((
                    prop.span,
                    "module metadata the extractor cannot read".into(),
                ));
                continue;
            };
            let Some(items) = elements(&prop.value) else {
                if matches!(
                    key.as_str(),
                    "providers" | "imports" | "exports" | "controllers"
                ) {
                    decl.unreadable.push((
                        prop.value.span(),
                        format!("`{key}` is not a list the extractor can read"),
                    ));
                }
                continue;
            };
            match key.as_str() {
                "providers" => {
                    for item in items {
                        match item {
                            Ok(e) => match provider(e) {
                                Some(p) => decl.providers.push(p),
                                None => decl.unreadable.push((
                                    e.span(),
                                    "a provider the extractor cannot read".into(),
                                )),
                            },
                            Err(span) => {
                                decl.unreadable.push((span, "a spread of providers".into()))
                            }
                        }
                    }
                }
                "imports" | "exports" | "controllers" => {
                    for item in items {
                        match item {
                            Ok(e) => {
                                let e = forward_ref(e);
                                match key.as_str() {
                                    "imports" => decl.imports.push(e),
                                    // `{ provide: TOKEN, ... }` exports TOKEN.
                                    "exports" => decl.exports.push(provided_token(e)),
                                    _ => decl.declares.push(e),
                                }
                            }
                            Err(span) => {
                                decl.unreadable.push((span, format!("a spread in `{key}`")))
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Some(decl)
    }

    /// How a constructor parameter or field with these decorators is
    /// injected, when a decorator says (`@Inject(TOKEN)`, `@Inject()`);
    /// `None` when none does (a constructor parameter is then injected by
    /// its type, a field not at all).
    pub fn injection_token<'a>(&self, decorators: &[Decorator<'a>]) -> Option<Injection<'a>> {
        let Some(inject) = find(decorators, &["@nestjs/common"], "Inject") else {
            // Decorators that change how, not what, is injected; any other
            // (`@InjectRepository`, a project's own) may name a token.
            let neutral = |d: &Decorator| {
                d.package == "@nestjs/common"
                    && matches!(d.name.as_str(), "Optional" | "Self" | "SkipSelf" | "Host")
            };
            return (!decorators.iter().all(neutral)).then_some(Injection::Unknown);
        };
        Some(match inject.args.first().and_then(|a| a.as_expression()) {
            Some(e) => Injection::Named(forward_ref(e)),
            None => Injection::ByType,
        })
    }

    /// Whether `name`, imported from `package`, is a decorator the container
    /// reads its graph from (NestJS: `Module`, `Inject`): used other than
    /// directly as a decorator, it writes metadata the graph does not see.
    pub fn is_metadata_decorator(&self, package: &str, name: &str) -> bool {
        package == "@nestjs/common" && matches!(name, "Module" | "Inject" | "Global")
    }

    /// Whether a call of `name` imported from `package`, with metadata key
    /// `key` (`None` when not a literal), may write what the container reads
    /// (NestJS: `SetMetadata('exports', ...)`).
    pub fn writes_container_metadata(&self, package: &str, name: &str, key: Option<&str>) -> bool {
        if package != "@nestjs/common" || name != "SetMetadata" {
            return false;
        }
        match key {
            None => true,
            Some(k) => {
                k.contains(':') || matches!(k, "imports" | "exports" | "providers" | "controllers")
            }
        }
    }

    /// Whether a call of `name` is the framework's lazy reference to a class
    /// (NestJS: `forwardRef(() => X)`), which its metadata reads through.
    pub fn is_lazy_reference(&self, name: &str) -> bool {
        name == "forwardRef"
    }

    /// Whether a class decorator with these arguments, which the adapter did
    /// not read as a module, may still declare one (an alias or re-export of
    /// the module decorator): then the graph may miss its bindings.
    pub fn may_declare_module(&self, args: &[Argument<'_>]) -> bool {
        let Some(Argument::ObjectExpression(meta)) = args.first() else {
            return false;
        };
        meta.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => {
                ["providers", "imports", "exports", "controllers"]
                    .iter()
                    .any(|k| p.key.is_specific_static_name(k))
            }
            ObjectPropertyKind::SpreadProperty(_) => true,
            ObjectPropertyKind::MethodProperty(_) => false,
        })
    }

    /// What the container injects for `token` into an instance of the class
    /// `into` (its declaration), given the project's modules.
    pub fn providers<'a>(
        &self,
        graph: &ModuleGraph<'a>,
        token: &Token,
        into: Option<&Token>,
    ) -> Providers<'a> {
        if !graph.incomplete.is_empty() || into.is_some_and(|c| graph.built.contains(c)) {
            return Providers::Unknown;
        }
        let homes: Vec<&Module<'a>> = match into {
            Some(into) => graph.modules.iter().filter(|m| holds(m, into)).collect(),
            None => Vec::new(),
        };
        // A class no module visibly holds is made some other way (a
        // factory, a module the graph does not show): the graph cannot say.
        if homes.is_empty() {
            return Providers::Unknown;
        }
        let mut found = Vec::new();
        {
            for home in homes {
                let mine = own(home, token);
                if !mine.is_empty() {
                    found.extend(mine);
                    continue;
                }
                // A package's module may bind a string or constant token too
                // (`ClientsModule.register([{ name: 'ORDERS' }])`), and the
                // container takes the first import that provides it.
                let mut seen = BTreeSet::new();
                if !matches!(token, Token::Class { .. }) && imports_package(graph, home, &mut seen)
                {
                    return Providers::Unknown;
                }
                for import in &home.imports {
                    let mut seen = BTreeSet::new();
                    found.extend(exported(graph, import, token, &mut seen));
                }
                for global in graph.modules.iter().filter(|m| m.global) {
                    let mut seen = BTreeSet::new();
                    found.extend(exported(graph, &global.class, token, &mut seen));
                }
            }
        }
        if found.is_empty() {
            Providers::Empty
        } else {
            Providers::Set(found)
        }
    }
}

/// Whether the container builds instances of a class in a module, injecting
/// their dependencies there: as a class provider (its own token or
/// `useClass`), or as a controller. A token a factory or a value provides
/// does not count: the code builds that instance, not the container.
fn holds(module: &Module<'_>, class: &Token) -> bool {
    module.declares.contains(class)
        || module.providers.iter().any(|(_, how)| {
            matches!(how, Provide::Class { file, symbol }
                if Token::Class { file: *file, symbol: *symbol } == *class)
        })
}

/// Whether a module imports a package's module, directly or through a
/// module of the project that re-exports one.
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

/// What a module's own providers bind `token` to.
fn own<'a>(module: &Module<'a>, token: &Token) -> Vec<Provide<'a>> {
    module
        .providers
        .iter()
        .filter(|(t, _)| t == token)
        .map(|(_, how)| how.clone())
        .collect()
}

/// What the module `module` exports for `token`: its own providers when it
/// exports the token, and what the modules it re-exports export.
fn exported<'a>(
    graph: &ModuleGraph<'a>,
    module: &Token,
    token: &Token,
    seen: &mut BTreeSet<Token>,
) -> Vec<Provide<'a>> {
    if !seen.insert(module.clone()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for m in graph.modules.iter().filter(|m| &m.class == module) {
        if m.exports.contains(token) {
            out.extend(own(m, token));
        }
        for export in &m.exports {
            if graph.modules.iter().any(|x| &x.class == export) {
                out.extend(exported(graph, export, token, seen));
            }
        }
    }
    out
}

/// The items of an array literal: an expression, or the span of a spread.
fn elements<'a>(e: &'a Expression<'a>) -> Option<Vec<Result<&'a Expression<'a>, oxc_span::Span>>> {
    let Expression::ArrayExpression(a) = e else {
        return None;
    };
    Some(
        a.elements
            .iter()
            .filter_map(|item| match item {
                ArrayExpressionElement::SpreadElement(s) => Some(Err(s.span)),
                ArrayExpressionElement::Elision(_) => None,
                other => other.as_expression().map(Ok),
            })
            .collect(),
    )
}

/// The token a provider object names (`{ provide: TOKEN, ... }`), else the
/// expression itself.
fn provided_token<'a>(e: &'a Expression<'a>) -> &'a Expression<'a> {
    if let Expression::ObjectExpression(obj) = e {
        for p in &obj.properties {
            if let ObjectPropertyKind::ObjectProperty(p) = p
                && p.key.is_specific_static_name("provide")
            {
                return &p.value;
            }
        }
    }
    e
}

/// `forwardRef(() => X)` is `X`.
fn forward_ref<'a>(e: &'a Expression<'a>) -> &'a Expression<'a> {
    if let Expression::CallExpression(call) = e
        && call.callee.is_specific_id("forwardRef")
        && let Some(Argument::ArrowFunctionExpression(f)) = call.arguments.first()
        && let Some(body) = f.body.as_expression()
    {
        return body;
    }
    e
}

/// One entry of `providers`.
fn provider<'a>(e: &'a Expression<'a>) -> Option<ProviderDecl<'a>> {
    let Expression::ObjectExpression(obj) = e else {
        return match e {
            Expression::Identifier(_) | Expression::StaticMemberExpression(_) => {
                Some(ProviderDecl::Class(e))
            }
            _ => None,
        };
    };
    let get = |name: &str| {
        obj.properties.iter().find_map(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) if p.key.is_specific_static_name(name) => {
                Some(&p.value)
            }
            _ => None,
        })
    };
    if obj
        .properties
        .iter()
        .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)))
    {
        return None;
    }
    let token = get("provide")?;
    // Several `use...` keys: the container picks one by an order of its
    // own (`useValue` only when defined): not read.
    let uses = ["useClass", "useValue", "useFactory", "useExisting"]
        .iter()
        .filter(|k| get(k).is_some())
        .count();
    if uses > 1 {
        return None;
    }
    let how = if let Some(c) = get("useClass") {
        ProvideDecl::Class(c)
    } else if let Some(t) = get("useExisting") {
        ProvideDecl::Existing(forward_ref(t))
    } else if let Some(v) = get("useValue") {
        ProvideDecl::Value(v)
    } else {
        let f = get("useFactory")?;
        let inject = match get("inject") {
            None => Some(Vec::new()),
            Some(list) => elements(list).and_then(|items| {
                items
                    .into_iter()
                    .map(|i| {
                        let e = i.ok()?;
                        // `{ token, optional }` names its token.
                        match e {
                            Expression::ObjectExpression(o) => {
                                o.properties.iter().find_map(|p| match p {
                                    ObjectPropertyKind::ObjectProperty(p)
                                        if p.key.is_specific_static_name("token") =>
                                    {
                                        Some(&p.value)
                                    }
                                    _ => None,
                                })
                            }
                            other => Some(forward_ref(other)),
                        }
                    })
                    .collect()
            }),
        };
        ProvideDecl::Factory { factory: f, inject }
    };
    Some(ProviderDecl::Bound { token, how })
}

fn span_text(source: &str, span: oxc_span::Span) -> &str {
    &source[span.start as usize..(span.end as usize).min(source.len())]
}

fn route_prefix(args: &[Argument<'_>]) -> String {
    if let Some(path) = first_string(args) {
        return path;
    }
    if let Some(Argument::ObjectExpression(obj)) = args.first() {
        for prop in &obj.properties {
            if let ObjectPropertyKind::ObjectProperty(prop) = prop
                && prop.key.is_specific_static_name("path")
                && let Expression::StringLiteral(s) = &prop.value
            {
                return s.value.as_str().unwrap_or_default().to_owned();
            }
        }
    }
    String::new()
}

fn first_string(args: &[Argument<'_>]) -> Option<String> {
    match args.first()? {
        Argument::StringLiteral(s) => s.value.as_str().map(str::to_owned),
        Argument::ArrayExpression(a) => match a.elements.first()? {
            ArrayExpressionElement::StringLiteral(s) => s.value.as_str().map(str::to_owned),
            _ => None,
        },
        Argument::ObjectExpression(obj) => obj.properties.iter().find_map(|prop| {
            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                return None;
            };
            if !prop.key.is_specific_static_name("name") {
                return None;
            }
            match &prop.value {
                Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                _ => None,
            }
        }),
        _ => None,
    }
}

fn join_route(prefix: &str, path: &str) -> String {
    let parts: Vec<&str> = [prefix, path]
        .iter()
        .flat_map(|p| p.split('/'))
        .filter(|s| !s.is_empty())
        .collect();
    format!("/{}", parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str) -> Token {
        Token::Name(n.into())
    }

    fn class(n: &str) -> Provide<'static> {
        Provide::Existing(name(&format!("impl:{n}")))
    }

    fn module(
        class_name: &str,
        providers: &[(&str, &str)],
        imports: &[&str],
        exports: &[&str],
    ) -> Module<'static> {
        Module {
            class: name(class_name),
            // `("Svc", "Svc")` is a class the module holds (a controller here).
            providers: providers
                .iter()
                .filter(|(t, p)| t != p)
                .map(|(t, p)| (name(t), class(p)))
                .collect(),
            imports: imports.iter().map(|m| name(m)).collect(),
            exports: exports.iter().map(|m| name(m)).collect(),
            declares: providers
                .iter()
                .filter(|(t, p)| t == p)
                .map(|(t, _)| name(t))
                .collect(),
            global: false,
        }
    }

    /// The names of the implementations a set holds.
    fn set(p: Providers<'_>) -> Option<Vec<String>> {
        match p {
            Providers::Set(v) => {
                let mut names: Vec<String> = v
                    .into_iter()
                    .map(|p| match p {
                        Provide::Existing(Token::Name(n)) => n,
                        other => format!("{other:?}"),
                    })
                    .collect();
                names.sort();
                names.dedup();
                Some(names)
            }
            Providers::Empty => Some(Vec::new()),
            Providers::Unknown => None,
        }
    }

    fn nest() -> Framework {
        Framework {
            kafka: false,
            generic: false,
        }
    }

    #[test]
    fn own_providers_shadow_imported_ones() {
        let graph = ModuleGraph {
            modules: vec![
                module("A", &[("Svc", "Svc"), ("Repo", "Local")], &["B"], &[]),
                module("B", &[("Repo", "Remote")], &[], &["Repo"]),
            ],
            incomplete: Vec::new(),
            built: Vec::new(),
        };
        let got = nest().providers(&graph, &name("Repo"), Some(&name("Svc")));
        assert_eq!(set(got), Some(vec!["impl:Local".to_owned()]));
    }

    #[test]
    fn imported_providers_count_only_when_exported_and_through_reexports() {
        let graph = ModuleGraph {
            modules: vec![
                module("A", &[("Svc", "Svc")], &["B"], &[]),
                // B re-exports C, which exports Repo.
                module("B", &[("Hidden", "Hidden")], &[], &["C"]),
                module("C", &[("Repo", "Remote")], &[], &["Repo"]),
            ],
            incomplete: Vec::new(),
            built: Vec::new(),
        };
        let nest = nest();
        assert_eq!(
            set(nest.providers(&graph, &name("Repo"), Some(&name("Svc")))),
            Some(vec!["impl:Remote".to_owned()])
        );
        // B does not export Hidden.
        assert_eq!(
            set(nest.providers(&graph, &name("Hidden"), Some(&name("Svc")))),
            Some(Vec::new())
        );
    }

    #[test]
    fn global_modules_provide_everywhere_and_a_class_in_two_modules_gets_both() {
        let mut global = module("G", &[("Clock", "SystemClock")], &[], &["Clock"]);
        global.global = true;
        let graph = ModuleGraph {
            modules: vec![
                module("A", &[("Svc", "Svc"), ("Repo", "One")], &[], &[]),
                module("B", &[("Svc", "Svc"), ("Repo", "Two")], &[], &[]),
                global,
            ],
            incomplete: Vec::new(),
            built: Vec::new(),
        };
        let nest = nest();
        assert_eq!(
            set(nest.providers(&graph, &name("Clock"), Some(&name("Svc")))),
            Some(vec!["impl:SystemClock".to_owned()])
        );
        assert_eq!(
            set(nest.providers(&graph, &name("Repo"), Some(&name("Svc")))),
            Some(vec!["impl:One".to_owned(), "impl:Two".to_owned()])
        );
    }

    #[test]
    fn a_class_no_module_holds_gets_nothing() {
        let graph = ModuleGraph {
            modules: vec![module("A", &[("Repo", "One")], &[], &[])],
            incomplete: Vec::new(),
            built: Vec::new(),
        };
        assert!(set(nest().providers(&graph, &name("Repo"), Some(&name("Svc")))).is_none());
    }

    #[test]
    fn a_graph_with_parts_nobody_can_read_says_nothing() {
        let graph = ModuleGraph {
            modules: vec![module("A", &[("Svc", "Svc"), ("Repo", "One")], &[], &[])],
            incomplete: vec![(0, oxc_span::Span::default(), "a spread".into())],
            built: Vec::new(),
        };
        assert!(set(nest().providers(&graph, &name("Repo"), Some(&name("Svc")))).is_none());
    }
}
