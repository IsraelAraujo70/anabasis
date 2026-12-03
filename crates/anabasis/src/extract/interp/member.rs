//! Member access, class instances, static fields, getters, inheritance, and
//! type-driven dependency resolution.

use std::rc::Rc;

use oxc_ast::ast::{
    ClassElement, Expression, Function, MemberExpression, MethodDefinitionKind, Statement, TSType,
    TSTypeAnnotation, TSTypeName,
};

use super::super::Extractor;
use super::super::ops::{self, Name};
use super::super::value::{ClassRef, Func, FuncKind, Handle, Instance, TimeLin, Unresolved, Value};
use super::call::{callee_set, one_of};
use super::{constructor, strip_parens};
use crate::project::FileId;

impl<'p, 'a> Extractor<'p, 'a> {
    pub(super) fn eval_member(&mut self, m: &'a MemberExpression<'a>) -> Value<'a> {
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                let object = self.eval(&s.object);
                if !s.optional {
                    self.missing_may_throw(&object, s.span);
                }
                self.member(&object, s.property.name.as_str())
            }
            MemberExpression::ComputedMemberExpression(c) => {
                let object = self.eval(&c.object);
                if !c.optional {
                    self.missing_may_throw(&object, c.span);
                }
                let key = self.eval(&c.expression);
                if let Some(v) = self.chosen_lookup(&object, &key) {
                    return v;
                }
                match key {
                    Value::Str(key) => self.member(&object, &key),
                    Value::Num(n) => match &object {
                        Value::Array(items) if n >= 0.0 && n.fract() == 0.0 => {
                            items.get(n as usize).cloned().unwrap_or(Value::Undefined)
                        }
                        reaching @ Value::Reaching(_) => reaching.clone(),
                        Value::OneOf(alts) => self.unsure(alts),
                        _ => Value::Unknown,
                    },
                    _ => match object {
                        Value::Db(h) | Value::DbDynamic(h, None) => {
                            Value::DbDynamic(self.here(h), None)
                        }
                        Value::Delegate(h, model) => Value::DbDynamic(h, Some(model)),
                        Value::DbDynamic(h, model) => Value::DbDynamic(h, model),
                        reaching @ Value::Reaching(_) => reaching,
                        Value::OneOf(alts) => self.unsure(&alts),
                        // Some element, unknown which.
                        Value::Array(items)
                            if self.value_reaches_db(&Value::Array(items.clone())) =>
                        {
                            Value::Reaching(items)
                        }
                        _ => Value::Unknown,
                    },
                }
            }
            MemberExpression::PrivateFieldExpression(p) => {
                let object = self.eval(&p.object);
                self.member(&object, &format!("#{}", p.field.name))
            }
        }
    }
    /// `object.key`, without running anything.
    pub(crate) fn member(&mut self, object: &Value<'a>, key: &str) -> Value<'a> {
        match object {
            Value::Object(o) => o.get(key),
            Value::Array(items) if key == "length" => Value::Num(items.len() as f64),
            Value::Rows { bind, entity, .. } if key == "length" => Value::Tally {
                list: *bind,
                states: Some(self.ents[*entity].states.clone()),
            },
            Value::Filtered { list, states } if key == "length" => Value::Tally {
                list: *list,
                states: states.clone(),
            },
            Value::Name(n) => {
                if self.writes.writes(key) || self.changed(&n.child(key)) {
                    return Value::Unknown;
                }
                Value::Name(n.child(key))
            }
            Value::Row(r) => {
                if self.writes.writes(key) || self.changed(&Name::bind(r.bind).child(key)) {
                    return Value::Unknown;
                }
                if self.ents[r.entity].status_field.as_deref() == Some(key) {
                    return if r.has_status {
                        Value::Status(r.bind)
                    } else {
                        Value::Unknown
                    };
                }
                // A tracked numeric field the read did not select is not
                // there at run time.
                if self.ents[r.entity].nums.iter().any(|f| f == key) && !r.nums.contains(key) {
                    return Value::Unknown;
                }
                // A time field a lease names: the instant the read saw.
                if self.ents[r.entity].times.iter().any(|f| f == key) {
                    if !r.nums.contains(key) {
                        return Value::Unknown;
                    }
                    // The `Date` a read returns may be changed in place.
                    if self.writes.date_setters || self.writes.writes_dynamic() {
                        return Value::Time(Rc::new(TimeLin::lost()));
                    }
                    return Value::Time(Rc::new(TimeLin::stamp(Name::bind(r.bind).child(key))));
                }
                if let ops::IRow::Unique {
                    field,
                    value: Some(value),
                } = &r.row
                    && field == key
                {
                    return Value::Name(value.clone());
                }
                Value::Name(Name::bind(r.bind).child(key))
            }
            Value::WriteResult(bind) if key == self.p.data.count_key() => Value::Count(*bind),
            Value::Unresolved(_) | Value::DbDynamic(..) | Value::Reaching(_) => object.clone(),
            Value::OneOf(alts) => {
                let alts = alts.clone();
                let values = alts.iter().map(|a| self.member(a, key)).collect();
                one_of(values)
            }
            Value::Namespace => self.p.data.namespace_member(&self.p.schema, key),
            Value::Db(h) => match self.p.data.model_accessor(&self.p.schema, key) {
                Some(model) => Value::Delegate(self.here(*h), model),
                None => self.client_subclass_member(*h, key),
            },
            Value::Instance(inst) => self.instance_member(inst, key),
            Value::AmbientCtx(tx) => self.ambient_member(*tx, key),
            Value::Class(class) => self.static_member(*class, key),
            Value::Enum(name) => {
                let known = self
                    .p
                    .schema
                    .enum_def(name)
                    .is_some_and(|e| e.values.iter().any(|(v, _)| v == key));
                if known {
                    Value::Str(key.to_owned())
                } else {
                    Value::Unknown
                }
            }
            _ => Value::Unknown,
        }
    }
    fn instance_member(&mut self, inst: &Rc<Instance<'a>>, key: &str) -> Value<'a> {
        if let Some(fields) = &inst.fields
            && let Some(v) = fields.get(key)
        {
            return self.unless_assigned(key, v.clone(), inst.class);
        }
        let mut class = Some(inst.class);
        while let Some(c) = class {
            for element in &c.class.body.body {
                match element {
                    ClassElement::MethodDefinition(m)
                        if !m.r#static
                            && m.kind == MethodDefinitionKind::Method
                            && m.value.body.is_some()
                            && m.key.is_specific_static_name(key) =>
                    {
                        return class_method(c, &m.value, Value::Instance(inst.clone()), Some(key));
                    }
                    ClassElement::MethodDefinition(m)
                        if !m.r#static
                            && m.kind == MethodDefinitionKind::Get
                            && m.key.is_specific_static_name(key) =>
                    {
                        return self.getter_value(c, &m.value, Value::Instance(inst.clone()));
                    }
                    ClassElement::PropertyDefinition(prop)
                        if !prop.r#static && prop.key.is_specific_static_name(key) =>
                    {
                        // A field the code assigns anywhere is not only what
                        // the container gave it: the declared type decides.
                        if inst.fields.is_none()
                            && let Some(ty) = &prop.type_annotation
                        {
                            let v = if self.field_written(key, inst.class) {
                                let tv = self.value_of_type(c.file, ty);
                                if matches!(tv, Value::Unknown)
                                    && self.is_function_type(c.file, &ty.type_annotation, 0)
                                {
                                    Value::Reaching(Rc::new(Vec::new()))
                                } else {
                                    tv
                                }
                            } else {
                                let iv = self.injected(
                                    c.file,
                                    &prop.decorators,
                                    Some(ty),
                                    c,
                                    inst.container.then_some(inst.class),
                                    true,
                                );
                                if matches!(iv, Value::Unknown)
                                    && self.is_function_type(c.file, &ty.type_annotation, 0)
                                {
                                    Value::Reaching(Rc::new(Vec::new()))
                                } else {
                                    iv
                                }
                            };
                            // A typed non-decorated field with an initializer
                            // (e.g. `hook: (id: string) => ... = (id) => ...` or
                            // `fn: unknown = () => this.db...`) must keep any
                            // DB-reaching value its initializer produces, while
                            // plain primitive defaults like
                            // `protected readonly exactlyOnce: boolean = true`
                            // stay `Unknown` so base-class branches stay
                            // covered.
                            if prop.decorators.is_empty()
                                && let Some(init) = &prop.value
                            {
                                let iv = self.eval_pure_this(
                                    c.file,
                                    init,
                                    Value::Instance(inst.clone()),
                                );
                                if self.value_reaches_db(&iv) {
                                    let iv = match iv {
                                        Value::Object(_) | Value::Array(_) => {
                                            self.reaching_or_unknown(iv)
                                        }
                                        other => other,
                                    };
                                    return if self.field_written(key, inst.class)
                                        || (!matches!(v, Value::Unknown | Value::Reaching(_))
                                            && !v.same(&iv))
                                    {
                                        self.reaching_or_unknown(iv)
                                    } else {
                                        iv
                                    };
                                }
                            }
                            let absent = prop.optional || self.optional(c.file, &prop.decorators);
                            return self.maybe_absent(v, absent);
                        }
                        let v = match &prop.value {
                            Some(init) => {
                                let v = self.eval_pure_this(
                                    c.file,
                                    init,
                                    Value::Instance(inst.clone()),
                                );
                                match v {
                                    Value::Object(_) | Value::Array(_) => {
                                        self.reaching_or_unknown(v)
                                    }
                                    other => other,
                                }
                            }
                            None => Value::Unknown,
                        };
                        return self.unless_assigned(key, v, inst.class);
                    }
                    _ => {}
                }
            }
            if inst.fields.is_none()
                && let Some(ctor) = constructor(c)
            {
                for param in &ctor.params.items {
                    let is_property = param.accessibility.is_some() || param.readonly;
                    let named = param
                        .pattern
                        .get_binding_identifier()
                        .is_some_and(|id| id.name == key);
                    if is_property && named {
                        let ty = param.type_annotation.as_deref();
                        let v = if self.field_written(key, inst.class) {
                            ty.map_or(Value::Unknown, |ty| self.value_of_type(c.file, ty))
                        } else {
                            self.injected(
                                c.file,
                                &param.decorators,
                                ty,
                                c,
                                inst.container.then_some(inst.class),
                                false,
                            )
                        };
                        let v = if matches!(v, Value::Unknown)
                            && ty.is_some_and(|t| {
                                self.is_function_type(c.file, &t.type_annotation, 0)
                            }) {
                            Value::Reaching(Rc::new(Vec::new()))
                        } else {
                            v
                        };
                        let absent = param.optional || self.optional(c.file, &param.decorators);
                        return self.maybe_absent(v, absent);
                    }
                }
            }
            class = self.super_class(c);
        }
        Value::Unknown
    }
    /// Whether the field `key` of an instance of `class` (or of `class`
    /// itself, for a static field) may be written somewhere: by name, or by
    /// code that may write any field of a class in its line.
    pub(crate) fn field_written(&mut self, key: &str, class: ClassRef<'a>) -> bool {
        if self.writes.writes_field(key) {
            return true;
        }
        let marked = self.writes.this_any.clone();
        marked
            .into_iter()
            .any(|m| self.descends(class, m) || self.descends(m, class))
    }
    /// Whether `class` is `ancestor` or extends it, through classes of the
    /// project. A parent the extractor cannot name (a mixin's result, a
    /// binding that holds some class) may be anything; a class of a package
    /// or a global one (`PrismaClient`, `Error`) is none of the project's.
    fn descends(&mut self, class: ClassRef<'a>, ancestor: ClassRef<'a>) -> bool {
        let mut at = class;
        for _ in 0..32 {
            if at.key() == ancestor.key() {
                return true;
            }
            let Some(heritage) = &at.class.heritage else {
                return false;
            };
            let Expression::Identifier(id) = &heritage.expression else {
                return true;
            };
            match self.super_class(at) {
                Some(parent) => at = parent,
                None => {
                    let outside = self.symbol_of(at.file, id).is_none()
                        || self.imported_name(at.file, id).is_some();
                    return !outside;
                }
            }
        }
        true
    }
    /// The value a class field starts with, unless the code assigns the
    /// field somewhere: then any value (a database handle it starts with is
    /// kept, so its statements are still followed).
    fn unless_assigned(&mut self, key: &str, v: Value<'a>, class: ClassRef<'a>) -> Value<'a> {
        if self.field_written(key, class) && !self.value_reaches_db(&v) {
            Value::Unknown
        } else {
            v
        }
    }
    fn static_member(&mut self, class: ClassRef<'a>, key: &str) -> Value<'a> {
        for element in &class.class.body.body {
            match element {
                ClassElement::MethodDefinition(m)
                    if m.r#static
                        && m.kind == MethodDefinitionKind::Method
                        && m.value.body.is_some()
                        && m.key.is_specific_static_name(key) =>
                {
                    let v = class_method(class, &m.value, Value::Class(class), Some(key));
                    return self.unless_assigned(key, v, class);
                }
                ClassElement::PropertyDefinition(p)
                    if p.r#static && p.key.is_specific_static_name(key) =>
                {
                    let v = match &p.value {
                        Some(init) => self.eval_pure_this(class.file, init, Value::Class(class)),
                        None => Value::Unknown,
                    };
                    // Anything may change a shared object or array.
                    let v = match v {
                        Value::Object(_) | Value::Array(_) => self.reaching_or_unknown(v),
                        other => other,
                    };
                    return self.unless_assigned(key, v, class);
                }
                ClassElement::MethodDefinition(m)
                    if m.r#static
                        && m.kind == MethodDefinitionKind::Get
                        && m.key.is_specific_static_name(key) =>
                {
                    return self.getter_value(class, &m.value, Value::Class(class));
                }
                _ => {}
            }
        }
        Value::Unknown
    }
    /// A getter's value: its `return` expression when that is all it does
    /// (evaluated without running calls), else unknown, or `Reaching` when
    /// it may reach the database.
    fn getter_value(
        &mut self,
        class: ClassRef<'a>,
        f: &'a Function<'a>,
        this: Value<'a>,
    ) -> Value<'a> {
        let body = f
            .body
            .as_ref()
            .map(|b| b.statements.as_slice())
            .unwrap_or_default();
        if let [Statement::ReturnStatement(r)] = body
            && let Some(e) = &r.argument
        {
            let v = self.eval_pure_this(class.file, e, this.clone());
            if !matches!(v, Value::Unknown) {
                return v;
            }
        }
        let getter = class_method(class, f, this, None);
        self.reaching_or_unknown(getter)
    }
    pub(crate) fn super_class(&mut self, class: ClassRef<'a>) -> Option<ClassRef<'a>> {
        let heritage = class.class.heritage.as_ref()?;
        let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
            return None;
        };
        match self.lookup_in(class.file, id) {
            Value::Class(parent) => Some(parent),
            _ => None,
        }
    }
    /// The value a constructor parameter or field of this type gets from the
    /// Nest container.
    pub(crate) fn value_of_type(
        &mut self,
        file: FileId,
        ty: &'a TSTypeAnnotation<'a>,
    ) -> Value<'a> {
        let TSType::TSTypeReference(r) = &ty.type_annotation else {
            return Value::Unknown;
        };
        let TSTypeName::IdentifierReference(id) = &r.type_name else {
            return Value::Unknown;
        };
        if self
            .imported_name(file, id)
            .is_some_and(|n| self.p.data.is_client_class(&n))
        {
            return Value::Db(Handle::Client);
        }
        let name = id.name.as_str();
        if self.p.config.transactions.ambient.iter().any(|a| a == name) {
            return Value::Db(Handle::Ambient);
        }
        let unresolved = |ex: &Self| {
            let (file, symbol) = ex.declaration(file, id)?;
            Some(Value::Unresolved(Rc::new(Unresolved {
                name: id.name.as_str().to_owned(),
                file,
                symbol,
            })))
        };
        match self.lookup_in(file, id) {
            Value::Class(class) => {
                if self.extends_client(class) {
                    Value::Db(Handle::Client)
                } else if class.class.r#abstract {
                    unresolved(self).unwrap_or(Value::Unknown)
                } else {
                    Value::Instance(Rc::new(Instance {
                        class,
                        fields: None,
                        container: false,
                    }))
                }
            }
            _ => {
                let is_interface = self.declaration(file, id).is_some_and(|(f, s)| {
                    matches!(
                        self.p.files[f].semantic.symbol_declaration(s).kind(),
                        oxc_ast::AstKind::TSInterfaceDeclaration(_)
                            | oxc_ast::AstKind::TSTypeAliasDeclaration(_)
                    )
                });
                if is_interface {
                    unresolved(self).unwrap_or(Value::Unknown)
                } else {
                    Value::Unknown
                }
            }
        }
    }
    /// Whether a class is the data-access client or extends it.
    pub(crate) fn extends_client(&mut self, class: ClassRef<'a>) -> bool {
        let Some(heritage) = &class.class.heritage else {
            return false;
        };
        let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
            return false;
        };
        if self
            .imported_name(class.file, id)
            .is_some_and(|n| self.p.data.is_client_class(&n))
        {
            return true;
        }
        match self.super_class(class) {
            Some(parent) => self.extends_client(parent),
            None => false,
        }
    }
    /// Whether `decorators` hold `@Optional()`, under any local name or
    /// through a namespace (`@common.Optional()`, review round 2).
    fn optional(&self, file: FileId, decorators: &[oxc_ast::ast::Decorator<'a>]) -> bool {
        decorators.iter().any(|d| {
            let Expression::CallExpression(c) = &d.expression else {
                return false;
            };
            match strip_parens(&c.callee) {
                Expression::Identifier(id) => {
                    id.name == "Optional"
                        || self.imported_name(file, id).as_deref() == Some("Optional")
                }
                Expression::StaticMemberExpression(m) => m.property.name == "Optional",
                _ => false,
            }
        })
    }
    /// `client.<key>` for a key that is not the library's own: the method
    /// `key` of the project's subclass of the client, when exactly one
    /// class that extends it, or might (a heritage that is no plain name),
    /// declares a member of that name, it is a plain method with a body,
    /// and no code assigns a property of that name (a prototype patch) or
    /// may write any field of a class in that class's line;
    /// `this` is the client it is called on. Anything else (a field, an
    /// injected dependency, a getter, an abstract or ambiguous method) is a
    /// value the extractor does not follow that may reach the database.
    pub(super) fn client_subclass_member(&mut self, h: Handle, key: &str) -> Value<'a> {
        let lost = || Value::Reaching(Rc::new(vec![Value::Db(h)]));
        if self.p.data.client_member(&self.p.schema, key) {
            return Value::Unknown;
        }
        if self.writes.writes_field(key) {
            return lost();
        }
        let mut found = Vec::new();
        for file in 0..self.p.files.len() {
            let classes: Vec<&'a oxc_ast::ast::Class<'a>> = self.p.files[file]
                .semantic
                .nodes()
                .iter()
                .filter_map(|n| match n.kind() {
                    oxc_ast::AstKind::Class(c) => Some(c),
                    _ => None,
                })
                .collect();
            for class in classes {
                let class = ClassRef { file, class };
                let maybe_client = match class
                    .class
                    .heritage
                    .as_ref()
                    .map(|h| strip_parens(&h.expression))
                {
                    None => false,
                    Some(Expression::Identifier(_)) => self.extends_client(class),
                    Some(_) => true,
                };
                if !maybe_client {
                    continue;
                }
                for element in &class.class.body.body {
                    let named = match element {
                        ClassElement::MethodDefinition(m) => {
                            m.key.is_specific_static_name(key)
                                || (m.kind == MethodDefinitionKind::Constructor
                                    && m.value.params.items.iter().any(|p| {
                                        p.has_modifier()
                                            && p.pattern
                                                .get_binding_identifier()
                                                .is_some_and(|id| id.name == key)
                                    }))
                        }
                        ClassElement::PropertyDefinition(p) => p.key.is_specific_static_name(key),
                        ClassElement::AccessorProperty(p) => p.key.is_specific_static_name(key),
                        ClassElement::TSIndexSignature(_) => true,
                        _ => false,
                    };
                    if named {
                        found.push((class, element));
                    }
                }
            }
        }
        let [(class, ClassElement::MethodDefinition(m))] = found.as_slice() else {
            return if found.is_empty() {
                Value::Unknown
            } else {
                lost()
            };
        };
        if m.r#static
            || m.kind != MethodDefinitionKind::Method
            || m.value.body.is_none()
            || self.field_written(key, *class)
        {
            return lost();
        }
        class_method(*class, &m.value, Value::Db(h), Some(key))
    }
}

/// Builds a `Value::Func` for a method or getter declared on `class`.
pub(super) fn class_method<'a>(
    class: ClassRef<'a>,
    f: &'a Function<'a>,
    this: Value<'a>,
    name: Option<&str>,
) -> Value<'a> {
    Value::Func(Rc::new(Func {
        bound: Vec::new(),
        file: class.file,
        kind: FuncKind::Function(f),
        this,
        lexical_via: None,
        name: name.map(|key| format!("{}.{key}", class.name())),
        home: Some(class),
        env: None,
        this_bound: false,
    }))
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// An injected dependency the container may leave out (`@Optional()`, or a
    /// `?` on the parameter or field): it may also be `undefined` (#66 review).
    /// When `callee_set` overflows (e.g. 8 providers + `undefined`) or rejects
    /// `OneOf`, keeps any DB-reaching alternatives as `Value::Reaching`.
    fn maybe_absent(&mut self, v: Value<'a>, optional: bool) -> Value<'a> {
        if !optional {
            return v;
        }
        match callee_set(&[v.clone(), Value::Undefined]) {
            Some(set) => set,
            None if matches!(v, Value::OneOf(_)) => self.reaching_or_unknown(v),
            None => v,
        }
    }
}
