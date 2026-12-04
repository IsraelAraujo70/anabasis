//! Framework precision layer and dependency-injection container resolution,
//! plus generic entry points (`[entry_points] mode = "generic"`).
//!
//! All framework-specific names live in the [`NESTJS`] table below; the code
//! that reads decorators, module declarations, provider entries and the
//! container graph takes its names from that table and names no framework
//! itself.

use std::collections::BTreeSet;
use std::sync::Arc;

use oxc_ast::ast::{Argument, ArrayExpressionElement, Expression, ObjectPropertyKind};
use oxc_span::GetSpan;

use super::{
    Decorator, Injection, Module, ModuleDecl, ModuleGraph, Provide, ProvideDecl, ProviderDecl,
    Providers, Token,
};
use crate::config::{EntryPointMode, EntryPointsConfig};
use crate::ir::Trigger;

/// Plain data describing a decorator-based framework's entry points and
/// dependency-injection container.
#[derive(Debug)]
struct FrameworkTable {
    /// Entry points this table recognizes, in words, for `uncovered` entries.
    entry_points: &'static str,
    /// Object key naming a route or queue inside decorator options (`{ name }`).
    name_key: &'static str,
    http: HttpTable,
    messages: MessageTable,
    cron: CronTable,
    queue: QueueTable,
    /// Undecorated methods the framework calls by name (lifecycle hooks).
    lifecycle_hooks: &'static [&'static str],
    di: DiTable,
}

#[derive(Debug)]
struct HttpTable {
    package: &'static str,
    controller: &'static str,
    /// Object key naming a controller's route prefix (`{ path }`).
    path_key: &'static str,
    /// `(decorator, HTTP verb)`.
    methods: &'static [(&'static str, &'static str)],
}

#[derive(Debug)]
struct MessageTable {
    package: &'static str,
    decorators: &'static [&'static str],
    /// Source marker indicating `transport` is in use.
    transport_marker: &'static str,
    transport: &'static str,
}

#[derive(Debug)]
struct CronTable {
    package: &'static str,
    decorator: &'static str,
}

#[derive(Debug)]
struct QueueTable {
    packages: &'static [&'static str],
    decorator: &'static str,
    method: &'static str,
    transport: &'static str,
}

#[derive(Debug)]
struct DiTable {
    package: &'static str,
    module_decorator: &'static str,
    global_decorator: &'static str,
    inject_decorator: &'static str,
    /// Decorators from `package` that change how, not what, is injected.
    neutral_inject_decorators: &'static [&'static str],
    /// Decorators from `package` the container reads its graph from.
    metadata_decorators: &'static [&'static str],
    /// Metadata writer function from `package`, and the separator marking
    /// container-internal metadata keys.
    metadata_writer: &'static str,
    metadata_key_separator: char,
    /// Lazy reference helper (`forwardRef(() => X)`).
    lazy_reference: &'static str,
    /// Module metadata keys: providers, imports, exports, declared classes.
    providers_key: &'static str,
    imports_key: &'static str,
    exports_key: &'static str,
    declares_key: &'static str,
    /// Provider object keys.
    provide_key: &'static str,
    use_class_key: &'static str,
    use_value_key: &'static str,
    use_factory_key: &'static str,
    use_existing_key: &'static str,
    inject_key: &'static str,
    inject_token_key: &'static str,
}

impl DiTable {
    fn module_keys(&self) -> [&'static str; 4] {
        [
            self.providers_key,
            self.imports_key,
            self.exports_key,
            self.declares_key,
        ]
    }
}

/// NestJS: which methods are entry points, what starts each one, and how its
/// `@Module` container binds providers.
///
/// | NestJS | IR trigger |
/// |---|---|
/// | `@Controller(prefix)` + `@Get`/`@Post`/... `(path)` | `http`, `route`: `"POST /prefix/path"` |
/// | `@EventPattern`/`@MessagePattern(pattern)`, the app on `Transport.KAFKA` | `message`, `transport` `kafka`, `channel`: the topic |
/// | the same on another transport | `message` with no `transport`, `channel`: the pattern |
/// | `@Processor(queue)` (`@nestjs/bullmq`, `@nestjs/bull`) + its `process` method | `message`, `transport` `bullmq`, `channel`: the queue |
/// | `@Cron(expression)` | `cron`, `schedule`: the expression, or the `CronExpression` member |
///
/// Lifecycle hooks and methods with other decorators (`@OnEvent`,
/// `@Interval`, ...) are not entry points unless their decorator name is listed
/// under `[entry_points] decorators` in `anabasis.toml`; otherwise the
/// extractor lists the database work they reach as `uncovered`.
///
/// Dependency injection: `@Module({ providers, imports, exports,
/// controllers })` (and `@Global()`) is the graph, `@Inject(TOKEN)` names a
/// token, and a parameter without it is injected by its type. A provider is
/// a class, or `{ provide, useClass | useExisting | useValue | useFactory
/// (+ inject) }`. A class gets, for a token, the providers of a module that
/// holds it: the module's own, else those exported by the modules it
/// imports (following re-exports), plus those of `@Global()` modules.
static NESTJS: FrameworkTable = FrameworkTable {
    entry_points: "controller route, Kafka or BullMQ handler, cron",
    name_key: "name",
    http: HttpTable {
        package: "@nestjs/common",
        controller: "Controller",
        path_key: "path",
        methods: &[
            ("Get", "GET"),
            ("Post", "POST"),
            ("Put", "PUT"),
            ("Patch", "PATCH"),
            ("Delete", "DELETE"),
            ("Options", "OPTIONS"),
            ("Head", "HEAD"),
            ("All", "ALL"),
        ],
    },
    messages: MessageTable {
        package: "@nestjs/microservices",
        decorators: &["EventPattern", "MessagePattern"],
        transport_marker: "Transport.KAFKA",
        transport: "kafka",
    },
    cron: CronTable {
        package: "@nestjs/schedule",
        decorator: "Cron",
    },
    queue: QueueTable {
        packages: &["@nestjs/bullmq", "@nestjs/bull"],
        decorator: "Processor",
        method: "process",
        transport: "bullmq",
    },
    lifecycle_hooks: &[
        "onModuleInit",
        "onApplicationBootstrap",
        "onModuleDestroy",
        "beforeApplicationShutdown",
        "onApplicationShutdown",
    ],
    di: DiTable {
        package: "@nestjs/common",
        module_decorator: "Module",
        global_decorator: "Global",
        inject_decorator: "Inject",
        neutral_inject_decorators: &["Optional", "Self", "SkipSelf", "Host"],
        metadata_decorators: &["Module", "Inject", "Global"],
        metadata_writer: "SetMetadata",
        metadata_key_separator: ':',
        lazy_reference: "forwardRef",
        providers_key: "providers",
        imports_key: "imports",
        exports_key: "exports",
        declares_key: "controllers",
        provide_key: "provide",
        use_class_key: "useClass",
        use_value_key: "useValue",
        use_factory_key: "useFactory",
        use_existing_key: "useExisting",
        inject_key: "inject",
        inject_token_key: "token",
    },
};

#[derive(Debug, Clone)]
pub struct Framework {
    table: &'static FrameworkTable,
    /// Some file contains `table.messages.transport_marker`.
    detected_transport: bool,
    /// `[entry_points] mode = "generic"`: exported functions and methods of
    /// exported classes that reach the database are entry points too.
    generic: bool,
    /// Extra named-imported method decorator names configured under
    /// `[entry_points] decorators` (#59).
    extra_decorators: Arc<[String]>,
}

impl Framework {
    /// The framework layer for a project whose sources are `texts`, with the
    /// `[entry_points]` configuration (`mode` and extra `decorators`).
    pub fn new<'t>(
        mut texts: impl Iterator<Item = &'t str>,
        entry_points: &EntryPointsConfig,
    ) -> Framework {
        let table = &NESTJS;
        Framework {
            table,
            detected_transport: texts.any(|t| t.contains(table.messages.transport_marker)),
            generic: entry_points.mode == EntryPointMode::Generic,
            extra_decorators: Arc::from(entry_points.decorators.as_slice()),
        }
    }
}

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
        self.trigger_with_source(class, name, method)
            .map(|(t, _)| t)
    }

    /// Like [`Framework::trigger`], and also reports whether the trigger came
    /// from a configured `[entry_points] decorators` entry (`true`) rather than
    /// a built-in framework decorator (`false`).
    pub(crate) fn trigger_with_source(
        &self,
        class: &[Decorator],
        name: &str,
        method: &[Decorator],
    ) -> Option<(Trigger, bool)> {
        let t = self.table;
        let controller = find(class, &[t.http.package], t.http.controller)
            .map(|d| route_prefix(d.args, t.http.path_key, t.name_key));
        for dec in method {
            if controller.is_some()
                && dec.package == t.http.package
                && let Some((_, verb)) = t.http.methods.iter().find(|(d, _)| *d == dec.name)
            {
                let path = first_string(dec.args, t.name_key).unwrap_or_default();
                let route = join_route(controller.as_deref().unwrap_or_default(), &path);
                return Some((
                    Trigger::Http {
                        route: format!("{verb} {route}"),
                    },
                    false,
                ));
            }
            if dec.package == t.messages.package
                && t.messages.decorators.contains(&dec.name.as_str())
            {
                let pattern = first_string(dec.args, t.name_key).unwrap_or_else(|| {
                    dec.args
                        .first()
                        .map(|a| span_text(dec.source, a.span()).to_owned())
                        .unwrap_or_default()
                });
                return Some((
                    Trigger::Message {
                        transport: self
                            .detected_transport
                            .then(|| t.messages.transport.to_owned()),
                        channel: pattern,
                    },
                    false,
                ));
            }
            if dec.package == t.cron.package && dec.name == t.cron.decorator {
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
                return Some((Trigger::Cron { schedule }, false));
            }
        }
        // A queue named by something other than a literal (a constant) is
        // reported by its text, as a pattern is.
        let processor = find(class, t.queue.packages, t.queue.decorator).map(|d| {
            first_string(d.args, t.name_key).unwrap_or_else(|| {
                d.args
                    .first()
                    .map(|a| span_text(d.source, a.span()).to_owned())
                    .unwrap_or_default()
            })
        });
        if let Some(queue) = processor
            && name == t.queue.method
        {
            return Some((
                Trigger::Message {
                    transport: Some(t.queue.transport.to_owned()),
                    channel: queue,
                },
                false,
            ));
        }
        // Configured extra entry-point decorators (`[entry_points] decorators`).
        // Checked after built-in NestJS decorators so built-in HTTP/Kafka/Cron/
        // BullMQ triggers keep their exact semantics even on a name collision.
        if !self.extra_decorators.is_empty() {
            for dec in method {
                if self.extra_decorators.iter().any(|d| d == &dec.name) {
                    let channel = custom_channel(dec.args, dec.source, t.name_key, name, &dec.name);
                    return Some((
                        Trigger::Message {
                            transport: Some(dec.name.clone()),
                            channel,
                        },
                        true,
                    ));
                }
            }
        }
        None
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
        self.table.lifecycle_hooks
    }

    /// The entry points it recognizes, in words, for `uncovered` entries.
    pub fn entry_points(&self) -> &'static str {
        if self.generic {
            "every exported function or method of an exported class that reaches the database, and what the framework adapter recognizes"
        } else if !self.extra_decorators.is_empty() {
            "controller route, Kafka or BullMQ handler, cron, or configured entry decorator"
        } else {
            self.table.entry_points
        }
    }

    /// The module a class with these decorators declares, if it is one.
    pub fn module<'a>(&self, class: &[Decorator<'a>]) -> Option<ModuleDecl<'a>> {
        let di = &self.table.di;
        let dec = find(class, &[di.package], di.module_decorator)?;
        let mut decl = ModuleDecl {
            providers: Vec::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            declares: Vec::new(),
            global: find(class, &[di.package], di.global_decorator).is_some(),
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
            let key_str = key.as_str();
            let Some(items) = elements(&prop.value) else {
                if di.module_keys().contains(&key_str) {
                    decl.unreadable.push((
                        prop.value.span(),
                        format!("`{key}` is not a list the extractor can read"),
                    ));
                }
                continue;
            };
            if key_str == di.providers_key {
                for item in items {
                    match item {
                        Ok(e) => match provider(di, e) {
                            Some(p) => decl.providers.push(p),
                            None => decl
                                .unreadable
                                .push((e.span(), "a provider the extractor cannot read".into())),
                        },
                        Err(span) => decl.unreadable.push((span, "a spread of providers".into())),
                    }
                }
            } else if key_str == di.imports_key
                || key_str == di.exports_key
                || key_str == di.declares_key
            {
                for item in items {
                    match item {
                        Ok(e) => {
                            let e = lazy_ref(di, e);
                            if key_str == di.imports_key {
                                decl.imports.push(e);
                            } else if key_str == di.exports_key {
                                // `{ provide: TOKEN, ... }` exports TOKEN.
                                decl.exports.push(provided_token(di, e));
                            } else {
                                decl.declares.push(e);
                            }
                        }
                        Err(span) => decl.unreadable.push((span, format!("a spread in `{key}`"))),
                    }
                }
            }
        }
        Some(decl)
    }

    /// How a constructor parameter or field with these decorators is
    /// injected, when a decorator says (a token decorator with or without an
    /// argument); `None` when none does (a constructor parameter is then
    /// injected by its type, a field not at all).
    pub fn injection_token<'a>(&self, decorators: &[Decorator<'a>]) -> Option<Injection<'a>> {
        let di = &self.table.di;
        let Some(inject) = find(decorators, &[di.package], di.inject_decorator) else {
            // Decorators that change how, not what, is injected; any other
            // may name a token.
            let neutral = |d: &Decorator| {
                d.package == di.package && di.neutral_inject_decorators.contains(&d.name.as_str())
            };
            return (!decorators.iter().all(neutral)).then_some(Injection::Unknown);
        };
        Some(match inject.args.first().and_then(|a| a.as_expression()) {
            Some(e) => Injection::Named(lazy_ref(di, e)),
            None => Injection::ByType,
        })
    }

    /// Whether `name`, imported from `package`, is a decorator the container
    /// reads its graph from: used other than directly as a decorator, it
    /// writes metadata the graph does not see.
    pub fn is_metadata_decorator(&self, package: &str, name: &str) -> bool {
        let di = &self.table.di;
        package == di.package && di.metadata_decorators.contains(&name)
    }

    /// Whether a call of `name` imported from `package`, with metadata key
    /// `key` (`None` when not a literal), may write what the container reads.
    pub fn writes_container_metadata(&self, package: &str, name: &str, key: Option<&str>) -> bool {
        let di = &self.table.di;
        if package != di.package || name != di.metadata_writer {
            return false;
        }
        match key {
            None => true,
            Some(k) => k.contains(di.metadata_key_separator) || di.module_keys().contains(&k),
        }
    }

    /// Whether a call of `name` is the framework's lazy reference to a class,
    /// which its metadata reads through.
    pub fn is_lazy_reference(&self, name: &str) -> bool {
        name == self.table.di.lazy_reference
    }

    /// Whether a class decorator with these arguments, which the layer did not
    /// read as a module, may still declare one (an alias or re-export of the
    /// module decorator): then the graph may miss its bindings.
    pub fn may_declare_module(&self, args: &[Argument<'_>]) -> bool {
        let Some(Argument::ObjectExpression(meta)) = args.first() else {
            return false;
        };
        let keys = self.table.di.module_keys();
        meta.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => {
                keys.iter().any(|k| p.key.is_specific_static_name(k))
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
                // A package's module may bind a string or constant token too,
                // and the container takes the first import that provides it.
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
/// their dependencies there: as a class provider (its own token or a class
/// binding), or as a declared class. A token a factory or a value provides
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

/// The token a provider object names, else the expression itself.
fn provided_token<'a>(di: &DiTable, e: &'a Expression<'a>) -> &'a Expression<'a> {
    if let Expression::ObjectExpression(obj) = e {
        for p in &obj.properties {
            if let ObjectPropertyKind::ObjectProperty(p) = p
                && p.key.is_specific_static_name(di.provide_key)
            {
                return &p.value;
            }
        }
    }
    e
}

/// Unwraps a lazy reference (`lazy(() => X)` is `X`).
fn lazy_ref<'a>(di: &DiTable, e: &'a Expression<'a>) -> &'a Expression<'a> {
    if let Expression::CallExpression(call) = e
        && call.callee.is_specific_id(di.lazy_reference)
        && let Some(Argument::ArrowFunctionExpression(f)) = call.arguments.first()
        && let Some(body) = f.body.as_expression()
    {
        return body;
    }
    e
}

/// One entry of a module's providers list.
fn provider<'a>(di: &DiTable, e: &'a Expression<'a>) -> Option<ProviderDecl<'a>> {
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
    let token = get(di.provide_key)?;
    // Several binding keys: the container picks one by an order of its own
    // (a value binding only when defined): not read.
    let uses = [
        di.use_class_key,
        di.use_value_key,
        di.use_factory_key,
        di.use_existing_key,
    ]
    .iter()
    .filter(|k| get(k).is_some())
    .count();
    if uses > 1 {
        return None;
    }
    let how = if let Some(c) = get(di.use_class_key) {
        ProvideDecl::Class(c)
    } else if let Some(t) = get(di.use_existing_key) {
        ProvideDecl::Existing(lazy_ref(di, t))
    } else if let Some(v) = get(di.use_value_key) {
        ProvideDecl::Value(v)
    } else {
        let f = get(di.use_factory_key)?;
        let inject = match get(di.inject_key) {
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
                                        if p.key.is_specific_static_name(di.inject_token_key) =>
                                    {
                                        Some(&p.value)
                                    }
                                    _ => None,
                                })
                            }
                            other => Some(lazy_ref(di, other)),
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

fn route_prefix(args: &[Argument<'_>], path_key: &str, name_key: &str) -> String {
    if let Some(path) = first_string(args, name_key) {
        return path;
    }
    if let Some(Argument::ObjectExpression(obj)) = args.first() {
        for prop in &obj.properties {
            if let ObjectPropertyKind::ObjectProperty(prop) = prop
                && prop.key.is_specific_static_name(path_key)
                && let Expression::StringLiteral(s) = &prop.value
            {
                return s.value.as_str().unwrap_or_default().to_owned();
            }
        }
    }
    String::new()
}

fn first_string(args: &[Argument<'_>], name_key: &str) -> Option<String> {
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
            if !prop.key.is_specific_static_name(name_key) {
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

fn custom_channel(
    args: &[Argument<'_>],
    source: &str,
    name_key: &str,
    method_name: &str,
    dec_name: &str,
) -> String {
    let fallback = || {
        if method_name.is_empty() {
            dec_name.to_owned()
        } else {
            method_name.to_owned()
        }
    };
    if let Some(s) = first_string(args, name_key) {
        return if s.trim().is_empty() { fallback() } else { s };
    }
    args.first()
        .map(|a| {
            span_text(source, a.span())
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(fallback)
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
            table: &NESTJS,
            detected_transport: false,
            generic: false,
            extra_decorators: Arc::from([]),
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
