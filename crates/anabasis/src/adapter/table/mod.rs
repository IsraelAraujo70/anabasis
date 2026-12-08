//! The table-driven data-access layer: [`TableAccess`] interprets calls for
//! any library a [`Table`] describes, and [`calls`] is its call layer. Nothing
//! here names a library: what each call reads, writes, locks or opens comes
//! from the table (`docs/data-access-table.md`), so supporting another library
//! is writing its table. Prisma's is `adapter/prisma/table.toml`.

mod calls;
mod dto;
mod typed_payload;

use std::collections::BTreeMap;
use std::rc::Rc;

use oxc_ast::ast::{CallExpression, Expression};
use oxc_span::Span;
use serde::Deserialize;

use crate::adapter::{CallShape, Schema};
use crate::extract::Extractor;
use crate::extract::interp::{lower_first, prop_name, strip_parens};
use crate::extract::value::{Handle, Obj, Sql, Value};
use crate::ir::Isolation;

/// The version of the table format this build reads.
pub const FORMAT: u32 = 1;

/// A data-access table: the library's names for everything the adapter
/// needs, and the effect of each of its calls.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    /// [`FORMAT`].
    pub format: u32,
    /// The library, as messages name it.
    pub name: String,
    /// The schema defaults (`@default(<f>(...))`) that draw a value nobody can
    /// know before the row exists.
    #[serde(default)]
    pub generated_defaults: Vec<String>,
    pub client: Client,
    pub transaction: Transaction,
    #[serde(default)]
    pub namespace: Namespace,
    pub args: Args,
    pub filter: FilterWords,
    pub write: WriteWords,
    pub results: Results,
    pub nested: Nested,
    /// The methods of a model accessor, by name. One not listed is
    /// [`Effect::Unmodeled`].
    pub model: BTreeMap<String, ModelMethod>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// Classes imported from a package that are the client (a class
    /// extending one is too).
    pub classes: Vec<String>,
    /// How a model's name becomes its accessor on the client.
    pub accessor: Accessor,
    /// Client members starting with it are the library's own: never a
    /// project subclass's method, and havoc when [`Client::methods`] does not
    /// list them.
    #[serde(default)]
    pub reserved_prefix: Option<String>,
    /// The client's own methods.
    #[serde(default)]
    pub methods: BTreeMap<String, ClientEffect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accessor {
    /// `OrderItem` is `client.orderItem`.
    LowerFirst,
    /// `OrderItem` is `client.OrderItem`.
    Name,
}

/// What a method of the client itself does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientEffect {
    /// `method(callback, options?)` runs `callback` with a transaction client
    /// in a new transaction.
    Transaction,
    /// Runs the raw statement of a tagged template or a statement fragment.
    RawTemplate,
    /// Runs a raw statement given as text, then its parameters.
    RawText,
    /// Returns the client extended with hooks the model does not run.
    Extension,
    /// Touches no data.
    Inert,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transaction {
    /// The key of the options object that asks for an isolation level.
    pub isolation: String,
    /// The library's name of each level it has.
    pub levels: Vec<(String, Isolation)>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    /// The name the library's namespace object is imported under.
    #[serde(default)]
    pub import: Option<String>,
    /// The name of an imported object holding the schema's enums.
    #[serde(default)]
    pub enums: Option<String>,
    /// The namespace member that is the Decimal.js class.
    #[serde(default)]
    pub decimal: Option<String>,
    /// The namespace member holding the level names of
    /// [`Transaction::levels`].
    #[serde(default)]
    pub isolation_levels: Option<String>,
    /// The namespace member that is an empty statement fragment.
    #[serde(default)]
    pub empty_fragment: Option<String>,
    /// Namespace methods that build a statement fragment.
    #[serde(default)]
    pub fragment_calls: Vec<String>,
    /// Template tags that build a statement fragment (bare or as a member).
    #[serde(default)]
    pub fragment_tags: Vec<String>,
}

/// The keys of a model call's options object.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    /// The filter: which rows the call reads or writes.
    pub r#where: String,
    /// The values a create or an update writes.
    pub data: String,
    /// An upsert's values when no row matches.
    pub create: String,
    /// An upsert's values when a row matches.
    pub update: String,
    /// `true` makes a bulk create skip rows whose key is taken.
    pub skip_duplicates: String,
    /// The fields a read returns (`{ field: true }`).
    pub select: String,
    /// The fields a read leaves out (`{ field: true }`).
    pub omit: String,
    /// An aggregate's sum (`{ field: true }`), and where its result holds it.
    pub sum: String,
    /// The keys a read may have and still return every row its filter
    /// matches.
    pub plain: Vec<String>,
}

/// The filter operators.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterWords {
    pub equals: String,
    pub not: String,
    pub r#in: String,
    pub not_in: String,
    pub lt: String,
    pub lte: String,
    pub gt: String,
    pub gte: String,
    /// Every filter of a list holds.
    pub and: String,
    /// Some filter of a list holds.
    pub or: String,
    /// The filter does not hold.
    pub negate: String,
    /// A relation filter: the related row matches.
    pub is: String,
    /// A relation filter: the related row does not match.
    pub is_not: String,
}

/// The update operators.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteWords {
    pub set: String,
    pub increment: String,
    pub decrement: String,
    /// A relation input that points the relation at an existing row.
    pub connect: String,
    /// A relation input that clears the relation.
    pub disconnect: String,
    /// The field a `connect` names the row by.
    pub connect_by: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Results {
    /// The key of a bulk write's result that holds how many rows it changed.
    pub count: String,
}

/// Writes through a relation input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nested {
    /// Keys of a relation input that write the related rows.
    pub writes: Vec<String>,
    /// Keys that may change a column the related rows' foreign keys
    /// reference.
    pub rekeys: Vec<String>,
    /// Keys that, on the non-FK side of a relation, update existing related
    /// rows' foreign-key column (alongside `write.connect` and
    /// `write.disconnect`) and can trigger `ON UPDATE CASCADE`.
    #[serde(default)]
    pub rekeys_from_non_fk: Vec<String>,
    /// Keys that delete related rows and can trigger `ON DELETE CASCADE` /
    /// `ON DELETE SET NULL`.
    #[serde(default)]
    pub deletes: Vec<String>,
    /// Whether a nested write payload entered through a relation omits that
    /// relation's own inverse field on the related model. Defaults to `false`
    /// (fail-closed) when omitted.
    #[serde(default)]
    pub excludes_back_relation: bool,
    /// Where each write carries data for the related model.
    pub payloads: Vec<Payload>,
}

/// The data one nested write carries: for each item under `key` (an array
/// is several), the item itself, or each of its `data` keys.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub key: String,
    #[serde(default)]
    pub data: Vec<String>,
    /// The value at a `data` key may be a list of payloads.
    #[serde(default)]
    pub list: bool,
    /// An item without the `data` key is itself the payload.
    #[serde(default)]
    pub or_whole: bool,
    /// Whether this payload's nested relation inputs can only create/connect
    /// (never update or delete), so they cannot trigger database `ON DELETE`
    /// or `ON UPDATE` cascades along foreign keys. Defaults to `false`
    /// (fail-closed) when omitted.
    #[serde(default)]
    pub create_only: bool,
}

fn default_true() -> bool {
    true
}

/// One method of a model accessor.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMethod {
    pub effect: Effect,
    /// A `read` or `update` that throws when no row matches.
    #[serde(default)]
    pub throws: bool,
    /// Its filter must name one row by a unique field: the library refuses
    /// a missing value there instead of dropping the filter.
    #[serde(default)]
    pub unique_where: bool,
    /// Whether this write method's `data` / `create` / `update` payloads may
    /// carry nested relation inputs. Defaults to `true` (fail-closed) when
    /// omitted; set `nested_writes = false` only for bulk methods whose input
    /// types accept scalar/foreign-key fields alone.
    #[serde(default = "default_true")]
    pub nested_writes: bool,
}

/// What a model method does to the rows of its model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Reads the first row its filter matches.
    Read,
    /// Reads every row its filter matches.
    ReadMany,
    /// Counts the rows its filter matches.
    Count,
    /// Sums a field over the rows its filter matches.
    Aggregate,
    /// Reads, into a value the model does not follow.
    OpaqueRead,
    /// Creates one row from its data.
    Create,
    /// Creates a row from each element of its data.
    CreateMany,
    /// Sets the fields of its data on the rows its filter matches.
    Update,
    /// Updates the row its filter matches, or creates one.
    Upsert,
    /// Deletes rows: not modeled, havoc.
    Delete,
    /// Not modeled: havoc.
    Unmodeled,
}

impl Effect {
    /// Whether it only reads.
    pub fn reads(self) -> bool {
        matches!(
            self,
            Effect::Read
                | Effect::ReadMany
                | Effect::Count
                | Effect::Aggregate
                | Effect::OpaqueRead
        )
    }
}

/// `names`, each non-empty and none twice.
fn distinct(section: &str, names: &[(&str, &String)]) -> Result<(), String> {
    for (i, (key, name)) in names.iter().enumerate() {
        if name.is_empty() {
            return Err(format!("{section}: `{key}` is empty"));
        }
        if let Some((other, _)) = names[..i].iter().find(|(_, n)| n == name) {
            return Err(format!(
                "{section}: `{other}` and `{key}` are both `{name}`"
            ));
        }
    }
    Ok(())
}

impl Table {
    /// The table in `text`, checked.
    pub fn parse(text: &str) -> Result<Table, String> {
        let table: Table = toml::from_str(text).map_err(|e| e.to_string())?;
        if table.format != FORMAT {
            return Err(format!(
                "data-access table format {}: this build reads format {FORMAT}",
                table.format
            ));
        }
        table.check()?;
        Ok(table)
    }

    /// Refuses a table that would let the extractor miss a call's effect: an
    /// empty name never matches, two operators with one name make the first
    /// one win, and a nested write that is not in `writes` is never havoc.
    fn check(&self) -> Result<(), String> {
        let a = &self.args;
        distinct(
            "args",
            &[
                ("where", &a.r#where),
                ("data", &a.data),
                ("create", &a.create),
                ("update", &a.update),
                ("skip_duplicates", &a.skip_duplicates),
                ("select", &a.select),
                ("omit", &a.omit),
                ("sum", &a.sum),
            ],
        )?;
        let f = &self.filter;
        distinct(
            "filter",
            &[
                ("equals", &f.equals),
                ("not", &f.not),
                ("in", &f.r#in),
                ("not_in", &f.not_in),
                ("lt", &f.lt),
                ("lte", &f.lte),
                ("gt", &f.gt),
                ("gte", &f.gte),
                ("and", &f.and),
                ("or", &f.or),
                ("negate", &f.negate),
                ("is", &f.is),
                ("is_not", &f.is_not),
            ],
        )?;
        let w = &self.write;
        distinct(
            "write",
            &[
                ("set", &w.set),
                ("increment", &w.increment),
                ("decrement", &w.decrement),
                ("connect", &w.connect),
                ("disconnect", &w.disconnect),
            ],
        )?;
        let named = |what: &str, names: &mut dyn Iterator<Item = &String>| {
            let pairs: Vec<(&str, &String)> = names.map(|n| (what, n)).collect();
            distinct(what, &pairs)
        };
        named("write.connect_by", &mut std::iter::once(&w.connect_by))?;
        named("results.count", &mut std::iter::once(&self.results.count))?;
        named(
            "transaction.isolation",
            &mut std::iter::once(&self.transaction.isolation),
        )?;
        named(
            "transaction.levels",
            &mut self.transaction.levels.iter().map(|(n, _)| n),
        )?;
        named("args.plain", &mut a.plain.iter())?;
        named("client.classes", &mut self.client.classes.iter())?;
        named("client.methods", &mut self.client.methods.keys())?;
        named(
            "client.reserved_prefix",
            &mut self.client.reserved_prefix.iter(),
        )?;
        named("model", &mut self.model.keys())?;
        named("generated_defaults", &mut self.generated_defaults.iter())?;
        let ns = &self.namespace;
        named(
            "namespace",
            &mut [
                &ns.import,
                &ns.enums,
                &ns.decimal,
                &ns.isolation_levels,
                &ns.empty_fragment,
            ]
            .into_iter()
            .flatten(),
        )?;
        named("namespace.fragment_calls", &mut ns.fragment_calls.iter())?;
        named("namespace.fragment_tags", &mut ns.fragment_tags.iter())?;
        let nested = &self.nested;
        named("nested.writes", &mut nested.writes.iter())?;
        named("nested.rekeys", &mut nested.rekeys.iter())?;
        named(
            "nested.rekeys_from_non_fk",
            &mut nested.rekeys_from_non_fk.iter(),
        )?;
        named("nested.deletes", &mut nested.deletes.iter())?;
        for key in nested
            .rekeys
            .iter()
            .chain(nested.rekeys_from_non_fk.iter())
            .chain(nested.deletes.iter())
            .chain(nested.payloads.iter().map(|p| &p.key))
        {
            if !nested.writes.contains(key) {
                return Err(format!(
                    "nested: `{key}` carries a write but is not in `nested.writes`, so it would never make the related rows havoc"
                ));
            }
        }
        let mut payload_slots: Vec<(&str, Option<&str>)> = Vec::new();
        for p in &nested.payloads {
            if (p.list || p.or_whole) && p.data.is_empty() {
                return Err(format!(
                    "nested.payloads `{}`: `list` and `or_whole` need the `data` keys they apply to",
                    p.key
                ));
            }
            named("nested.payloads.data", &mut p.data.iter())?;
            if p.data.is_empty() {
                if payload_slots
                    .iter()
                    .any(|(k, d)| *k == p.key && d.is_none())
                {
                    return Err(format!(
                        "nested.payloads: duplicate whole payload `{}`",
                        p.key
                    ));
                }
                payload_slots.push((p.key.as_str(), None));
            } else {
                for d in &p.data {
                    if payload_slots
                        .iter()
                        .any(|(k, existing)| *k == p.key && *existing == Some(d.as_str()))
                    {
                        return Err(format!(
                            "nested.payloads: duplicate payload `{}.{}`",
                            p.key, d
                        ));
                    }
                    payload_slots.push((p.key.as_str(), Some(d.as_str())));
                }
            }
        }
        for (name, m) in &self.model {
            if m.throws && !matches!(m.effect, Effect::Read | Effect::Update) {
                return Err(format!(
                    "model method `{name}`: only a `read` or an `update` can throw on no match"
                ));
            }
            if m.unique_where
                && !matches!(
                    m.effect,
                    Effect::Read | Effect::Update | Effect::Upsert | Effect::Delete
                )
            {
                return Err(format!(
                    "model method `{name}`: only a `read`, `update`, `upsert` or `delete` can take a unique filter"
                ));
            }
            if !m.nested_writes && m.effect.reads() {
                return Err(format!(
                    "model method `{name}`: `nested_writes = false` applies only to write methods"
                ));
            }
        }
        Ok(())
    }

    /// The level the library's `name` asks for; `Unknown` for a name it
    /// does not have.
    pub fn isolation(&self, name: &str) -> Isolation {
        self.transaction
            .levels
            .iter()
            .find(|(n, _)| n == name)
            .map_or(Isolation::Unknown, |(_, level)| *level)
    }

    /// The effect of a model method.
    pub fn model_method(&self, name: &str) -> ModelMethod {
        self.model.get(name).copied().unwrap_or(ModelMethod {
            effect: Effect::Unmodeled,
            throws: false,
            unique_where: false,
            nested_writes: true,
        })
    }

    pub(crate) fn client_effect(&self, method: &str) -> Option<ClientEffect> {
        self.client.methods.get(method).copied()
    }

    /// Whether `key` is a logical filter combinator (`and`, `or`, `negate`).
    pub(crate) fn is_logical_filter_key(&self, key: &str) -> bool {
        key == self.filter.and || key == self.filter.or || key == self.filter.negate
    }

    /// Whether `method` is a bulk model write whose result carries the
    /// changed-row count (`[results] count`): a `create_many`, or a
    /// non-throwing, non-unique-where `update`.
    pub(crate) fn is_count_returning_method(&self, method: &str) -> bool {
        self.model.get(method).is_some_and(|m| {
            m.effect == Effect::CreateMany
                || (m.effect == Effect::Update && !m.throws && !m.unique_where)
        })
    }

    fn reserved(&self, member: &str) -> bool {
        self.client
            .reserved_prefix
            .as_deref()
            .is_some_and(|p| member.starts_with(p))
    }

    fn empty_fragment<'a>() -> Value<'a> {
        Value::Sql(Rc::new(Sql {
            text: String::new(),
            params: Vec::new(),
            dynamic: true,
        }))
    }
}

/// A data-access library as its [`Table`] describes it.
#[derive(Debug)]
pub struct TableAccess {
    pub table: Table,
}

impl TableAccess {
    pub fn parse(text: &str) -> Result<TableAccess, String> {
        Table::parse(text).map(|table| TableAccess { table })
    }

    /// Whether a class imported from a package under `name` is the client
    /// (a class extending it is one too).
    pub(crate) fn is_client_class(&self, name: &str) -> bool {
        self.table.client.classes.iter().any(|c| c == name)
    }

    /// What a name imported from a package means: an enum of the schema,
    /// the library's namespace object, or nothing the extractor follows.
    pub(crate) fn package_import<'a>(&self, schema: &Schema, name: &str) -> Value<'a> {
        if schema.enum_def(name).is_some() {
            return Value::Enum(name.to_owned());
        }
        let ns = &self.table.namespace;
        if ns.enums.as_deref() == Some(name) {
            return Value::Object(Rc::new(Obj {
                props: schema
                    .enums
                    .iter()
                    .map(|e| (e.name.clone(), Value::Enum(e.name.clone())))
                    .collect(),
                opaque: true,
                absent: Vec::new(),
            }));
        }
        if ns.import.as_deref() == Some(name) {
            return Value::Namespace;
        }
        Value::Unknown
    }

    /// The model `client.<key>` gives access to.
    pub(crate) fn model_accessor(&self, schema: &Schema, key: &str) -> Option<usize> {
        schema
            .models
            .iter()
            .position(|m| match self.table.client.accessor {
                Accessor::LowerFirst => lower_first(&m.name) == key,
                Accessor::Name => m.name == key,
            })
    }

    /// `<namespace>.<key>`.
    pub(crate) fn namespace_member<'a>(&self, schema: &Schema, key: &str) -> Value<'a> {
        let ns = &self.table.namespace;
        if ns.decimal.as_deref() == Some(key) {
            return Value::DecimalCtor;
        }
        if ns.isolation_levels.as_deref() == Some(key) {
            return Value::Object(Rc::new(Obj {
                props: self
                    .table
                    .transaction
                    .levels
                    .iter()
                    .map(|(l, _)| (l.clone(), Value::Str(l.clone())))
                    .collect(),
                opaque: false,
                absent: Vec::new(),
            }));
        }
        if ns.empty_fragment.as_deref() == Some(key) {
            return Table::empty_fragment();
        }
        if schema.enum_def(key).is_some() {
            return Value::Enum(key.to_owned());
        }
        Value::Unknown
    }

    /// `<namespace>.<method>(...)`; `None` when it is not one the table
    /// knows (the interpreter then treats it as an unknown call).
    pub(crate) fn namespace_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        method: &str,
    ) -> Option<Value<'a>> {
        let ns = &self.table.namespace;
        if ns.decimal.as_deref() == Some(method) {
            return Some(ex.decimal_of(&call.arguments));
        }
        if !ns.fragment_calls.iter().any(|f| f == method) {
            return None;
        }
        ex.eval_args(&call.arguments);
        Some(Table::empty_fragment())
    }

    /// `<client>.<method>(...)`, on the client or a transaction's client.
    pub(crate) fn client_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        method: &str,
    ) -> Value<'a> {
        ex.client_call(&self.table, call, handle, method)
    }

    /// `<client>.<model accessor>.<method>(...)`.
    pub(crate) fn model_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        ex.model_call(&self.table, call, handle, model, method)
    }

    /// A call on a model, or on a method, chosen at run time
    /// (`client[name]...`); `model` when the model is known.
    pub(crate) fn dynamic_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a> {
        ex.dynamic_model_call(&self.table, call, model)
    }

    /// A call that looks like one of the library's on a receiver the
    /// interpreter lost track of (`something.order.update(...)`): `Some`
    /// when taken (made `havoc`), `None` when it is not one.
    pub(crate) fn lost_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        object: &'a Expression<'a>,
        method: &str,
    ) -> Option<Value<'a>> {
        let model = object
            .as_member_expression()
            .and_then(prop_name)
            .and_then(|accessor| self.model_accessor(&ex.p.schema, accessor));
        ex.lost_call(&self.table, call, model, method)
    }

    /// A tagged template: raw statements on the client, or a statement
    /// fragment. `text` has the template's parts joined by `$1`, `$2`, ...
    /// standing for `params`; `dynamic` when some part is itself a fragment.
    /// `None` when the tag is not one of the library's.
    pub(crate) fn tagged<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        tag: &'a Expression<'a>,
        span: Span,
        text: String,
        params: Vec<Value<'a>>,
        dynamic: bool,
    ) -> Option<Value<'a>> {
        ex.tagged(&self.table, tag, span, text, params, dynamic)
    }

    /// Whether an expression builds a statement fragment rather than a value
    /// (a tagged template, a fragment call or the empty fragment).
    pub(crate) fn is_fragment(&self, e: &Expression<'_>) -> bool {
        let ns = &self.table.namespace;
        match strip_parens(e) {
            Expression::TaggedTemplateExpression(_) => true,
            Expression::CallExpression(c) => strip_parens(&c.callee)
                .as_member_expression()
                .and_then(prop_name)
                .is_some_and(|p| ns.fragment_calls.iter().any(|f| f == p)),
            other => {
                let member = other.as_member_expression().and_then(prop_name);
                member.is_some() && member == ns.empty_fragment.as_deref()
            }
        }
    }

    /// What a call is, read from its shape alone, whatever its receiver is
    /// (`<x>.<accessor>.<method>(...)` or `<x>.<client method>(...)`): the
    /// safety nets use it for code the interpreter does not run.
    pub(crate) fn call_shape(
        &self,
        schema: &Schema,
        call: &CallExpression<'_>,
    ) -> Option<CallShape> {
        let member = strip_parens(&call.callee).as_member_expression()?;
        let method = prop_name(member)?;
        match self.table.client_effect(method) {
            Some(ClientEffect::Transaction) => return Some(CallShape::Transaction),
            Some(ClientEffect::RawTemplate | ClientEffect::RawText) => return Some(CallShape::Raw),
            _ => {}
        }
        let effect = self.table.model.get(method)?.effect;
        let accessor = prop_name(member.object().as_member_expression()?)?;
        let model = self.model_accessor(schema, accessor)?;
        Some(CallShape::Model {
            model,
            method: method.to_owned(),
            writes: !effect.reads(),
        })
    }

    /// Whether `client.<key>` is the library's own member (reserved members,
    /// listed methods and model accessors): a method of a project subclass of
    /// the client with that name is never taken for it.
    pub(crate) fn client_member(&self, schema: &Schema, key: &str) -> bool {
        self.table.reserved(key)
            || self.table.client.methods.contains_key(key)
            || self.model_accessor(schema, key).is_some()
    }

    /// Whether `client.<method>(callback, options?)` runs `callback` with a
    /// transaction client inside a new transaction (an ambient wrapper's
    /// body opens one this way).
    pub(crate) fn opens_transaction(&self, method: &str) -> bool {
        self.table.client_effect(method) == Some(ClientEffect::Transaction)
    }

    /// Whether a tag of a tagged template runs a raw statement.
    pub(crate) fn is_raw_tag(&self, tag: &Expression<'_>) -> bool {
        strip_parens(tag)
            .as_member_expression()
            .and_then(prop_name)
            .is_some_and(|p| self.is_raw_template_method(p))
    }

    /// Whether `client.<method>` executes a raw SQL tagged template.
    pub(crate) fn is_raw_template_method(&self, method: &str) -> bool {
        self.table.client_effect(method) == Some(ClientEffect::RawTemplate)
    }

    /// Whether `client.<method>` executes a raw SQL statement passed as text.
    pub(crate) fn is_raw_text_method(&self, method: &str) -> bool {
        self.table.client_effect(method) == Some(ClientEffect::RawText)
    }

    /// If `call` has the shape `<x>.<model_accessor>.<method>(...)` for a
    /// model in `schema` and a method listed in `[model]`, returns its effect.
    pub(crate) fn model_call_effect(
        &self,
        schema: &Schema,
        call: &CallExpression<'_>,
    ) -> Option<Effect> {
        let member = strip_parens(&call.callee).as_member_expression()?;
        let method = prop_name(member)?;
        let effect = self.table.model.get(method)?.effect;
        let accessor = prop_name(strip_parens(member.object()).as_member_expression()?)?;
        self.model_accessor(schema, accessor)?;
        Some(effect)
    }

    /// Whether the schema's default `default` (a field's `@default(...)`)
    /// draws a value nobody can know before the row exists.
    pub(crate) fn generated_default(&self, default: &str) -> bool {
        self.table
            .generated_defaults
            .iter()
            .any(|f| default.starts_with(&format!("{f}(")))
    }

    /// The key under which an aggregate's result holds its sum
    /// (`paid.<key>.amount`).
    pub(crate) fn sum_key(&self) -> &str {
        &self.table.args.sum
    }

    /// The key of a bulk write's result holding how many rows it changed.
    pub(crate) fn count_key(&self) -> &str {
        &self.table.results.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRISMA: &str = include_str!("../prisma/table.toml");

    #[test]
    fn prisma_names_every_level_by_its_generic_name_and_nothing_else() {
        let table = Table::parse(PRISMA).expect("Prisma's table");
        let names = [
            "ReadUncommitted",
            "ReadCommitted",
            "RepeatableRead",
            "Snapshot",
            "Serializable",
        ];
        let mapped: Vec<Isolation> = names.iter().map(|n| table.isolation(n)).collect();
        assert_eq!(
            mapped,
            [
                Isolation::ReadUncommitted,
                Isolation::ReadCommitted,
                Isolation::RepeatableRead,
                Isolation::Snapshot,
                Isolation::Serializable,
            ]
        );
        assert_eq!(table.isolation("serializable"), Isolation::Unknown);
        assert_eq!(table.isolation("ReadCommited"), Isolation::Unknown);
    }

    /// Prisma's table with `from` replaced by `to` (once) must be refused
    /// with a message containing `why`.
    fn refused(from: &str, to: &str, why: &str) {
        assert_eq!(PRISMA.matches(from).count(), 1, "`{from}` must occur once");
        let err = Table::parse(&PRISMA.replace(from, to)).expect_err(to);
        assert!(err.contains(why), "{to}: {err}");
    }

    #[test]
    fn a_table_that_would_miss_an_effect_is_refused() {
        refused("format = 1", "format = 2", "format 2");
        refused(
            "reserved_prefix = \"$\"",
            "reserved_prefix = \"\"",
            "is empty",
        );
        refused("data = \"data\"\n", "data = \"\"\n", "`data` is empty");
        refused("not_in = \"notIn\"", "not_in = \"in\"", "`in` and `not_in`");
        refused(
            "decrement = \"decrement\"",
            "decrement = \"increment\"",
            "`increment` and `decrement`",
        );
        refused(
            "[\"Snapshot\", \"snapshot\"]",
            "[\"Serializable\", \"snapshot\"]",
            "both `Serializable`",
        );
        refused(
            "\"deleteMany\", \"set\"]",
            "\"deleteMany\"]\nX = 1",
            "unknown field",
        );
        refused(
            "writes = [\"create\", \"createMany\", \"update\",",
            "writes = [\"create\", \"createMany\",",
            "`update` carries a write",
        );
        refused(
            "{ key = \"update\", data = [\"data\"], or_whole = true }",
            "{ key = \"update\", or_whole = true }",
            "need the `data` keys",
        );
        refused(
            "{ key = \"connectOrCreate\", data = [\"create\"], create_only = true }",
            "{ key = \"connectOrCreate\", list = true }",
            "need the `data` keys",
        );
        refused(
            "{ key = \"upsert\", data = [\"update\"] }",
            "{ key = \"upsert\", data = [\"create\"] }",
            "duplicate payload `upsert.create`",
        );
        refused(
            "findMany = { effect = \"read_many\" }",
            "findMany = { effect = \"read_many\", unique_where = true }",
            "unique filter",
        );
        refused(
            "findFirst = { effect = \"read\" }",
            "findFirst = { effect = \"read\", nested_writes = false }",
            "only to write methods",
        );
        refused(
            "rekeys_from_non_fk = [\"set\", \"connectOrCreate\"]",
            "rekeys_from_non_fk = [\"set\", \"bogus\"]",
            "`bogus` carries a write",
        );
        refused(
            "deletes = [\"delete\", \"deleteMany\"]",
            "deletes = [\"delete\", \"purge\"]",
            "`purge` carries a write",
        );
        refused(
            "count = { effect = \"count\" }",
            "count = { effect = \"count\", throws = true }",
            "can throw",
        );
    }

    #[test]
    fn table_accessors_reflect_each_librarys_own_spellings() {
        let prisma = TableAccess::parse(PRISMA).expect("Prisma's table");
        let datastore_toml = include_str!("../../../tests/fixtures/data-access/datastore.toml");
        let datastore = TableAccess::parse(datastore_toml).expect("datastore table");

        for key in ["AND", "OR", "NOT"] {
            assert!(prisma.table.is_logical_filter_key(key));
            assert!(!datastore.table.is_logical_filter_key(key));
        }
        for key in ["all", "any", "none"] {
            assert!(datastore.table.is_logical_filter_key(key));
            assert!(!prisma.table.is_logical_filter_key(key));
        }

        assert!(prisma.table.is_count_returning_method("updateMany"));
        assert!(
            prisma
                .table
                .is_count_returning_method("updateManyAndReturn")
        );
        assert!(prisma.table.is_count_returning_method("createMany"));
        assert!(!prisma.table.is_count_returning_method("update"));
        assert!(!prisma.table.is_count_returning_method("create"));
        assert!(!prisma.table.is_count_returning_method("changeAll"));

        assert!(datastore.table.is_count_returning_method("changeAll"));
        assert!(!datastore.table.is_count_returning_method("change"));
        assert!(!datastore.table.is_count_returning_method("updateMany"));

        assert!(prisma.is_raw_template_method("$queryRaw"));
        assert!(prisma.is_raw_template_method("$executeRaw"));
        assert!(prisma.is_raw_text_method("$queryRawUnsafe"));
        assert!(prisma.is_raw_text_method("$executeRawUnsafe"));
        assert!(!prisma.is_raw_template_method("exec"));

        assert!(datastore.is_raw_template_method("exec"));
        assert!(!datastore.is_raw_template_method("$queryRaw"));
        assert!(!datastore.is_raw_template_method("$executeRaw"));
        assert!(datastore.opens_transaction("atomically"));
        assert!(!datastore.opens_transaction("$transaction"));
    }
}
