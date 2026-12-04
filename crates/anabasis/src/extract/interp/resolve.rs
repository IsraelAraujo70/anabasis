//! Name resolution across files: imports, exports, module bindings and pure
//! initializer evaluation.

use std::collections::HashMap;
use std::rc::Rc;

use oxc_ast::ast::{Expression, IdentifierReference};
use oxc_semantic::SymbolId;

use super::super::value::{ClassRef, Func, FuncKind, Obj, Value};
use super::super::{Extractor, Frame};
use super::{prop_name, strip_parens};
use crate::project::{Export, FileId, ImportName};

impl<'p, 'a> Extractor<'p, 'a> {
    /// The project file and symbol that declare what `id` names, following
    /// imports; `None` for anything from a package.
    pub(crate) fn declaration(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<(FileId, SymbolId)> {
        let symbol = self.symbol_of(file, id)?;
        self.declaration_of(file, symbol, 0)
    }
    pub(crate) fn declaration_of(
        &self,
        file: FileId,
        symbol: SymbolId,
        depth: u32,
    ) -> Option<(FileId, SymbolId)> {
        self.declaration_in(file, symbol, depth, false)
    }
    /// `declaration`, following `export * from` re-exports too (a barrel
    /// file): the name is the one binding exactly one of them provides.
    pub(crate) fn declaration_through_barrels(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<(FileId, SymbolId)> {
        let symbol = self.symbol_of(file, id)?;
        self.declaration_in(file, symbol, 0, true)
    }
    fn declaration_in(
        &self,
        file: FileId,
        symbol: SymbolId,
        depth: u32,
        stars: bool,
    ) -> Option<(FileId, SymbolId)> {
        if depth > 16 {
            return None;
        }
        let Some(import) = self.p.files[file].imports.get(&symbol) else {
            return Some((file, symbol));
        };
        let target = self.p.resolve(file, &import.specifier)?;
        let name = import_key(&import.name)?;
        self.exported_declaration(target, name, depth + 1, stars)
    }
    pub(super) fn exported_declaration(
        &self,
        file: FileId,
        name: &str,
        depth: u32,
        stars: bool,
    ) -> Option<(FileId, SymbolId)> {
        if depth > 16 {
            return None;
        }
        match self.p.files[file].exports.get(name) {
            Some(Export::Local(symbol)) => self.declaration_in(file, *symbol, depth + 1, stars),
            Some(Export::From { specifier, name }) => {
                let target = self.p.resolve(file, specifier)?;
                let name = import_key(name)?;
                self.exported_declaration(target, name, depth + 1, stars)
            }
            // Through `export *`: every star the file has must resolve, and
            // each either surely lacks the name or gives one binding for
            // it; one that cannot be followed (a package, a namespace, an
            // `export ... from` a package) may be what the name is, so
            // nothing is (review round 2).
            None if stars && name != "default" => {
                let mut found: Vec<(FileId, SymbolId)> = Vec::new();
                for specifier in &self.p.files[file].star_exports {
                    let target = self.p.resolve(file, specifier)?;
                    if self.surely_lacks(target, name, depth + 1) {
                        continue;
                    }
                    let d = self.exported_declaration(target, name, depth + 1, stars)?;
                    if !found.contains(&d) {
                        found.push(d);
                    }
                }
                match found.as_slice() {
                    [one] => Some(*one),
                    _ => None,
                }
            }
            None => None,
        }
    }
    /// Whether module `file` exports no `name`: not itself, and through
    /// none of its `export *` (each resolving to a project file).
    fn surely_lacks(&self, file: FileId, name: &str, depth: u32) -> bool {
        let source = &self.p.files[file];
        depth <= 16
            && !source.exports.contains_key(name)
            && source.star_exports.iter().all(|s| {
                self.p
                    .resolve(file, s)
                    .is_some_and(|t| self.surely_lacks(t, name, depth + 1))
            })
    }
    /// The name an identifier was imported under, if it is an import that
    /// does not resolve to a project file.
    pub(crate) fn imported_name(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<String> {
        let symbol = self.symbol_of(file, id)?;
        let import = self.p.files[file].imports.get(&symbol)?;
        if self.p.resolve(file, &import.specifier).is_some() {
            return None;
        }
        match &import.name {
            ImportName::Named(n) => Some(n.clone()),
            _ => None,
        }
    }
    // ----- names ------------------------------------------------------------

    pub(crate) fn symbol_of(&self, file: FileId, id: &IdentifierReference<'a>) -> Option<SymbolId> {
        let scoping = self.p.files[file].semantic.scoping();
        scoping.get_reference(id.reference_id.get()?).symbol_id()
    }
    pub(crate) fn lookup(&mut self, id: &IdentifierReference<'a>) -> Value<'a> {
        self.lookup_in(self.file(), id)
    }
    pub(crate) fn lookup_in(&mut self, file: FileId, id: &IdentifierReference<'a>) -> Value<'a> {
        let Some(symbol) = self.symbol_of(file, id) else {
            return match id.name.as_str() {
                "undefined" => Value::Undefined,
                "eval" | "Function" if !self.summarizing.is_empty() => Value::SummaryArg,
                _ => Value::Unknown,
            };
        };
        let found = self
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, frame)| {
                if frame.file != file {
                    return None;
                }
                frame
                    .locals
                    .get(&symbol)
                    .or_else(|| frame.env.as_ref().and_then(|env| env.get(&symbol)))
                    .map(|v| (idx, v.clone()))
            });
        if let Some((idx, v)) = found {
            if self.taint_query_depth > 0 {
                self.taint_min_frame = self.taint_min_frame.min(idx + 1);
            }
            if let Some(mut vals) = self
                .process_db
                .assigned_locals
                .get(&(file, symbol))
                .cloned()
                && !matches!(v, Value::Reaching(_))
            {
                if self.value_reaches_db(&v) {
                    vals.push(v);
                }
                return Value::Reaching(Rc::new(vals));
            }
            return v;
        }
        if self.taint_query_depth > 0 {
            let scoping = self.p.files[file].semantic.scoping();
            if scoping.symbol_scope_id(symbol) != scoping.root_scope_id() {
                self.taint_min_frame = 0;
            }
        }
        if let Some(vals) = self
            .process_db
            .assigned_locals
            .get(&(file, symbol))
            .cloned()
        {
            return Value::Reaching(Rc::new(vals));
        }
        if self.shared_db.globals.contains(&(file, symbol)) {
            return Value::Reaching(Rc::new(Vec::new()));
        }
        if !self.summarizing.is_empty() && self.summary_arg_globals.contains(&(file, symbol)) {
            return Value::SummaryArg;
        }
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(symbol) == scoping.root_scope_id() {
            return self.module_value(file, symbol);
        }
        // A named class expression binds its own name in its inner scope
        // (`const S = class Inner { static run() {} m() { Inner.run(); } }`).
        if let oxc_ast::AstKind::Class(class) = self.p.files[file]
            .semantic
            .symbol_declaration(symbol)
            .kind()
        {
            return Value::Class(ClassRef { file, class });
        }
        Value::Unknown
    }
    pub(crate) fn module_value(&mut self, file: FileId, symbol: SymbolId) -> Value<'a> {
        let key = (file, symbol);
        if self.shared_db.globals.contains(&key) {
            return Value::Reaching(Rc::new(Vec::new()));
        }
        let summarizing = !self.summarizing.is_empty();
        if summarizing && self.summary_arg_globals.contains(&key) {
            return Value::SummaryArg;
        }
        let class_ctx = self.include_classes_in_ctx();
        let is_import = self.p.files[file].imports.contains_key(&symbol);
        if self.summary_shared_probe {
            // Recompute without class taint so non-class DB module initializers
            // are seen without reading or poisoning either cache (#205).
        } else if class_ctx {
            if !is_import && let Some(v) = self.summary_module_values.get(&key) {
                return v.clone();
            }
        } else if let Some(v) = self.module_values.get(&key) {
            return v.clone();
        }
        if !self.module_pending.insert(key) {
            return Value::Unknown;
        }
        let value = self.compute_module_value(file, symbol);
        self.module_pending.remove(&key);
        if !self.summary_shared_probe {
            if class_ctx {
                if !is_import {
                    self.summary_module_values.insert(key, value.clone());
                }
            } else {
                self.module_values.insert(key, value.clone());
            }
        }
        value
    }
    fn module_exports_reach_db_in_ctx(
        &mut self,
        file: FileId,
        visited: &mut std::collections::HashSet<FileId>,
    ) -> bool {
        if !visited.insert(file) {
            return false;
        }
        let export_names: Vec<String> = self.p.files[file].exports.keys().cloned().collect();
        for name in export_names {
            let v = self.export_value(file, &name, 0);
            if self.value_reaches_db_in_ctx(&v) {
                return true;
            }
        }
        let stars: Vec<String> = self.p.files[file].star_exports.clone();
        for spec in stars {
            match self.p.resolve(file, &spec) {
                Some(target) => {
                    if self.module_exports_reach_db_in_ctx(target, visited) {
                        return true;
                    }
                }
                None => return true,
            }
        }
        false
    }
    fn compute_module_value(&mut self, file: FileId, symbol: SymbolId) -> Value<'a> {
        if self.shared_db.globals.contains(&(file, symbol)) {
            return Value::Reaching(Rc::new(Vec::new()));
        }
        if let Some(import) = self.p.files[file].imports.get(&symbol).cloned() {
            return match self.p.resolve(file, &import.specifier) {
                Some(target) => match import_key(&import.name) {
                    Some(name) => self.export_value(target, name, 0),
                    None => {
                        if !self.summarizing.is_empty()
                            && self.module_exports_reach_db_in_ctx(
                                target,
                                &mut std::collections::HashSet::new(),
                            )
                        {
                            Value::Reaching(Rc::new(Vec::new()))
                        } else {
                            Value::Unknown
                        }
                    }
                },
                None => self.external_import(&import.specifier, &import.name),
            };
        }
        let semantic = &self.p.files[file].semantic;
        let node = semantic.symbol_declaration(symbol);
        match node.kind() {
            oxc_ast::AstKind::Function(f) => {
                let f = if f.body.is_some() {
                    Some(f)
                } else {
                    super::super::generic::function_impl(self.p, file, symbol)
                };
                match f {
                    Some(f) => Value::Func(Rc::new(Func {
                        home: None,
                        bound: Vec::new(),
                        file,
                        kind: FuncKind::Function(f),
                        this: Value::Unknown,
                        lexical_via: None,
                        name: f.id.as_ref().map(|id| id.name.as_str().to_owned()),
                        env: None,
                        this_bound: false,
                    })),
                    None => Value::Unknown,
                }
            }
            oxc_ast::AstKind::Class(class) => Value::Class(ClassRef { file, class }),
            oxc_ast::AstKind::VariableDeclarator(d) => {
                let named =
                    d.id.get_binding_identifier()
                        .is_some_and(|id| id.symbol_id.get() == Some(symbol));
                match (&d.init, named) {
                    (Some(init), true) => {
                        let v = self.eval_pure(file, init);
                        let v = self.binding_value(file, symbol, v);
                        match v {
                            Value::Func(f) if f.name.is_none() => Value::Func(Rc::new(Func {
                                home: None,
                                bound: f.bound.clone(),
                                file: f.file,
                                kind: f.kind,
                                this: f.this.clone(),
                                lexical_via: None,
                                name: d
                                    .id
                                    .get_binding_identifier()
                                    .map(|id| id.name.as_str().to_owned()),
                                env: f.env.clone(),
                                this_bound: f.this_bound,
                            })),
                            other => other,
                        }
                    }
                    (Some(init), false) if !self.summarizing.is_empty() => {
                        self.frames.push(Frame {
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
                        });
                        let reaches = self.expr_reaches_db_in_ctx(init, false);
                        self.frames.pop();
                        if reaches {
                            Value::Reaching(Rc::new(Vec::new()))
                        } else {
                            Value::Unknown
                        }
                    }
                    _ => Value::Unknown,
                }
            }
            oxc_ast::AstKind::TSEnumDeclaration(e) => {
                let mut obj = Obj::default();
                for member in &e.body.members {
                    let name = member
                        .id
                        .static_name()
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let value = match &member.initializer {
                        Some(Expression::StringLiteral(s)) => s
                            .value
                            .as_str()
                            .map_or(Value::Unknown, |v| Value::Str(v.to_owned())),
                        Some(Expression::NumericLiteral(n)) => Value::Num(n.value),
                        _ => Value::Unknown,
                    };
                    obj.props.push((name, value));
                }
                Value::Object(Rc::new(obj))
            }
            _ => Value::Unknown,
        }
    }
    /// What module `file` exports as `name`.
    pub(crate) fn export_value_of(&mut self, file: FileId, name: &str) -> Value<'a> {
        self.export_value(file, name, 0)
    }
    fn export_value(&mut self, file: FileId, name: &str, depth: u32) -> Value<'a> {
        if depth > 16 {
            return Value::Unknown;
        }
        match self.p.files[file].exports.get(name).cloned() {
            Some(Export::Local(symbol)) => self.module_value(file, symbol),
            Some(Export::From { specifier, name }) => match self.p.resolve(file, &specifier) {
                Some(target) => match import_key(&name) {
                    Some(n) => self.export_value(target, n, depth + 1),
                    None => Value::Unknown,
                },
                None => self.external_import(&specifier, &name),
            },
            None => {
                for specifier in self.p.files[file].star_exports.clone() {
                    if let Some(target) = self.p.resolve(file, &specifier) {
                        let v = self.export_value(target, name, depth + 1);
                        if !matches!(v, Value::Unknown) {
                            return v;
                        }
                    }
                }
                Value::Unknown
            }
        }
    }
    /// What a package import means to the extractor: an id generator of a
    /// known package, else whatever the data-access adapter says (its enums,
    /// its namespace), else nothing.
    fn external_import(&self, specifier: &str, name: &ImportName) -> Value<'a> {
        let ImportName::Named(name) = name else {
            return Value::Unknown;
        };
        if is_id_generator(specifier, name) {
            return Value::IdGenerator;
        }
        self.p.data.package_import(&self.p.schema, name)
    }
    /// Evaluates a module-level initializer: literals, objects, arrays,
    /// references and functions, but no calls.
    pub(crate) fn eval_pure(&mut self, file: FileId, e: &'a Expression<'a>) -> Value<'a> {
        self.eval_pure_this(file, e, Value::Unknown)
    }
    /// `eval_pure` for a class field initializer, where `this` is the instance.
    pub(crate) fn eval_pure_this(
        &mut self,
        file: FileId,
        e: &'a Expression<'a>,
        this: Value<'a>,
    ) -> Value<'a> {
        if let Expression::CallExpression(call) = e
            && let Some(m) = call.callee.as_member_expression()
            && m.object().is_specific_id("Object")
            && prop_name(m) == Some("freeze")
            && let Some(arg) = call.arguments.first().and_then(|a| a.as_expression())
        {
            return self.eval_pure_this(file, arg, this);
        }
        self.pure += 1;
        self.frames.push(Frame {
            file,
            locals: HashMap::new(),
            env: None,
            this,
            via: Rc::new(Vec::new()),
            exit: 0,
            returns: Vec::new(),
            func: 0,
            breakables: Vec::new(),
            home: None,
        });
        let saved = std::mem::take(&mut self.block);
        let v = self.eval(e);
        self.block = saved;
        self.frames.pop();
        self.pure -= 1;
        v
    }
    /// Whether `e` is the global `name` (not shadowed by a binding), also
    /// recognizing `globalThis.<name>` / `global.<name>` / `window.<name>` /
    /// `self.<name>` (#131 R2 #9a).
    pub(crate) fn is_global(&self, e: &Expression<'a>, name: &str) -> bool {
        match strip_parens(e) {
            Expression::Identifier(id) => {
                id.name == name && self.symbol_of(self.file(), id).is_none()
            }
            other => {
                let Some(m) = other.as_member_expression() else {
                    return false;
                };
                super::prop_name(m) == Some(name)
                    && ["globalThis", "global", "window", "self"]
                        .iter()
                        .any(|g| self.is_global(m.object(), g))
            }
        }
    }
}

/// The export name an import asks for (`"default"` for a default import,
/// `None` for a namespace import).
fn import_key(name: &ImportName) -> Option<&str> {
    match name {
        ImportName::Named(n) => Some(n.as_str()),
        ImportName::Default => Some("default"),
        ImportName::Namespace => None,
    }
}

/// Functions of known packages that return a random id (time-ordered ones
/// included: their random part is what no other run can guess). Name-based
/// UUIDs (`v3`, `v5`) and time-only ones (`v1`, `v6`) are not.
fn is_id_generator(specifier: &str, name: &str) -> bool {
    matches!(
        (specifier, name),
        ("uuid", "v4" | "v7")
            | ("node:crypto" | "crypto", "randomUUID")
            | ("nanoid", "nanoid")
            | ("ulid", "ulid")
            | ("@paralleldrive/cuid2", "createId")
    )
}
