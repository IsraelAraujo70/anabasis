//! Dependency injection, through the framework adapter: the extractor
//! resolves the expressions of each module declaration to tokens (classes,
//! strings, constants), asks the adapter which providers the container
//! injects for a token into a class, and turns them into values. A token the
//! adapter cannot answer for keeps the rule by the declared type: a concrete
//! class is an instance of itself, an interface or abstract class is
//! `Unresolved` (anything may happen where a call through it reaches the
//! database).

use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{Decorator, Expression, TSType, TSTypeAnnotation, TSTypeName};

use super::Extractor;
use super::interp::strip_parens;
use super::value::{ClassRef, Handle, Instance, Value};
use crate::adapter::{
    Injection, Module, ModuleGraph, Provide, ProvideDecl, ProviderDecl, Providers, Token,
};
use crate::project::FileId;

/// How many `useExisting` hops a token may take.
const MAX_ALIASES: u32 = 8;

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
        // A configured ambient client is the interpreter's to resolve,
        // whatever the container binds to its class.
        if let Some(TSType::TSTypeReference(r)) = ty.map(|t| &t.type_annotation)
            && let TSTypeName::IdentifierReference(id) = &r.type_name
            && self
                .p
                .config
                .transactions
                .ambient
                .iter()
                .any(|a| a == id.name.as_str())
        {
            return match ty {
                Some(ty) => self.value_of_type(file, ty),
                None => Value::Unknown,
            };
        }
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
        let token = match self.framework.injection_token(&decs) {
            Some(Injection::Named(e)) => self.token_of(file, e),
            Some(Injection::ByType) => ty.and_then(|ty| self.type_token(file, ty)),
            Some(Injection::Unknown) => None,
            None if field || unread => None,
            None => ty.and_then(|ty| self.type_token(file, ty)),
        };
        if let Some(token) = token
            && let Some(v) = self.provided(&token, &class_token(into), 0)
        {
            return v;
        }
        match ty {
            Some(ty) => self.value_of_type(file, ty),
            None => Value::Unknown,
        }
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

    /// What the container injects for `token` into `into`, when the adapter
    /// says and every provider is one the extractor can build.
    fn provided(&mut self, token: &Token, into: &Token, depth: u32) -> Option<Value<'a>> {
        if depth > MAX_ALIASES {
            return None;
        }
        let graph = self.module_graph();
        let Providers::Set(provides) = self.framework.providers(&graph, token, Some(into)) else {
            return None;
        };
        let mut values: Vec<Value<'a>> = Vec::new();
        for provide in provides {
            let v = match provide {
                Provide::Class { file, symbol } => {
                    let class = self.class_of(file, symbol)?;
                    if class.class.r#abstract {
                        return None;
                    }
                    if self.extends_client(class) {
                        Value::Db(Handle::Client)
                    } else {
                        Value::Instance(Rc::new(Instance {
                            class,
                            fields: None,
                            container: true,
                        }))
                    }
                }
                // An alias resolves in the module that declares it, which
                // the lookup into `into` does not know; values and
                // factories are code the container runs at boot.
                Provide::Existing(_)
                | Provide::Value { .. }
                | Provide::Factory { .. }
                | Provide::Unknown => return None,
            };
            if !values.iter().any(|x| x.same(&v)) {
                values.push(v);
            }
        }
        match values.len() {
            0 => None,
            1 => values.pop(),
            _ => Some(Value::OneOf(Rc::new(values))),
        }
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
                                match self.classes_named(file, code) {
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
    /// project, which can build anything.
    fn classes_named(&mut self, file: FileId, code: &'a Expression<'a>) -> Option<Vec<Token>> {
        struct Refs(Vec<oxc_semantic::ReferenceId>);
        impl<'b> oxc_ast_visit::Visit<'b> for Refs {
            fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'b>) {
                if let Some(r) = it.reference_id.get() {
                    self.0.push(r);
                }
            }
        }
        // A call may build anything (`Factory.make(db)`, `f.make()`, a
        // constant's method): only `new` of a class and plain values are read.
        struct Calls(bool);
        impl<'b> oxc_ast_visit::Visit<'b> for Calls {
            fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'b>) {
                self.0 = true;
            }
        }
        let mut calls = Calls(false);
        oxc_ast_visit::Visit::visit_expression(&mut calls, code);
        if calls.0 {
            return None;
        }
        let mut refs = Refs(Vec::new());
        oxc_ast_visit::Visit::visit_expression(&mut refs, code);
        let mut out = Vec::new();
        for r in refs.0 {
            let scoping = self.p.files[file].semantic.scoping();
            let Some(symbol) = scoping.get_reference(r).symbol_id() else {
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
                AstKind::Function(_) => return None,
                // A constant may hold instances built ahead (`new Marker(new
                // Repo())`): the code may hand any of them out.
                _ => {
                    let v = self.module_value(f, s);
                    if !instances_in(&v, &mut out, 0) {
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
                        let Some((f, s)) = self.declaration_of(file, symbol, 0) else {
                            // An import of a project file the declaration
                            // lookup does not follow (a namespace, a barrel's
                            // `export *`) may name any class of the project.
                            let project_import = self.p.files[file]
                                .imports
                                .get(&symbol)
                                .is_some_and(|import| {
                                    self.p.resolve(file, &import.specifier).is_some()
                                });
                            if project_import {
                                graph.incomplete.push((
                                    file,
                                    id.span,
                                    "a project import the extractor cannot follow to its class"
                                        .into(),
                                ));
                            }
                            continue;
                        };
                        if !matches!(
                            self.p.files[f].semantic.symbol_declaration(s).kind(),
                            AstKind::Class(_)
                        ) {
                            continue;
                        }
                        if !self.class_reference_read(file, node.id()) {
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
                let Some((f, symbol)) = self.declaration(file, id) else {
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
        let (f, symbol) = self.declaration(file, id)?;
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
/// when `v` may hold something the extractor cannot see (a function, an
/// unknown value), which may build anything.
fn instances_in(v: &Value<'_>, out: &mut Vec<Token>, depth: u32) -> bool {
    if depth > 16 {
        return false;
    }
    match v {
        Value::Instance(i) => {
            out.push(class_token(i.class));
            match &i.fields {
                Some(fields) => fields.values().all(|f| instances_in(f, out, depth + 1)),
                None => true,
            }
        }
        Value::Object(o) => {
            !o.opaque && o.props.iter().all(|(_, v)| instances_in(v, out, depth + 1))
        }
        Value::Array(items) | Value::OneOf(items) => {
            items.iter().all(|v| instances_in(v, out, depth + 1))
        }
        // A class held in a constant (`const Impl = PgRepo`) may be built too.
        Value::Class(c) => {
            out.push(class_token(*c));
            true
        }
        Value::Func(_) | Value::Unknown | Value::Reaching(_) | Value::Unresolved(_) => false,
        _ => true,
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
