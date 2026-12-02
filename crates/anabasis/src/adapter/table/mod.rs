//! The table-driven data-access adapter: [`TableAccess`] implements
//! [`DataAccess`] for any library a [`Table`] describes, and [`calls`] is its
//! call layer. Nothing here names a library: what each call reads, writes,
//! locks or opens comes from the table (`docs/data-access-table.md`), so
//! supporting another library is writing its table. Prisma's is
//! `adapter/prisma/table.toml`.

mod calls;

use std::collections::BTreeMap;
use std::rc::Rc;

use oxc_ast::ast::{CallExpression, Expression};
use oxc_span::Span;
use serde::Deserialize;

use crate::adapter::{CallShape, DataAccess, Schema};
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
        for (name, m) in &table.model {
            if m.throws && !matches!(m.effect, Effect::Read | Effect::Update) {
                return Err(format!(
                    "model method `{name}`: only a `read` or an `update` can throw on no match"
                ));
            }
        }
        Ok(table)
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
        })
    }

    fn client_effect(&self, method: &str) -> Option<ClientEffect> {
        self.client.methods.get(method).copied()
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
}

impl DataAccess for TableAccess {
    fn is_client_class(&self, name: &str) -> bool {
        self.table.client.classes.iter().any(|c| c == name)
    }

    /// The schema's enums, and the namespace and enum objects.
    fn package_import<'a>(&self, schema: &Schema, name: &str) -> Value<'a> {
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

    fn model_accessor(&self, schema: &Schema, key: &str) -> Option<usize> {
        schema
            .models
            .iter()
            .position(|m| match self.table.client.accessor {
                Accessor::LowerFirst => lower_first(&m.name) == key,
                Accessor::Name => m.name == key,
            })
    }

    fn namespace_member<'a>(&self, schema: &Schema, key: &str) -> Value<'a> {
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

    fn namespace_call<'a>(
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

    fn client_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        method: &str,
    ) -> Value<'a> {
        ex.client_call(&self.table, call, handle, method)
    }

    fn model_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        ex.model_call(&self.table, call, handle, model, method)
    }

    fn dynamic_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a> {
        ex.dynamic_model_call(&self.table, call, model)
    }

    fn lost_call<'a>(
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

    fn tagged<'a>(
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

    /// A tagged template, a fragment call or the empty fragment.
    fn is_fragment(&self, e: &Expression<'_>) -> bool {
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

    /// `<x>.<accessor>.<method>(...)` or `<x>.<client method>(...)` that runs
    /// statements, whatever `<x>` is.
    fn call_shape(&self, schema: &Schema, call: &CallExpression<'_>) -> Option<CallShape> {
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

    /// Reserved members, listed methods and model accessors.
    fn client_member(&self, schema: &Schema, key: &str) -> bool {
        self.table.reserved(key)
            || self.table.client.methods.contains_key(key)
            || self.model_accessor(schema, key).is_some()
    }

    fn opens_transaction(&self, method: &str) -> bool {
        self.table.client_effect(method) == Some(ClientEffect::Transaction)
    }

    fn is_raw_tag(&self, tag: &Expression<'_>) -> bool {
        strip_parens(tag)
            .as_member_expression()
            .and_then(prop_name)
            .is_some_and(|p| self.table.client_effect(p) == Some(ClientEffect::RawTemplate))
    }

    fn generated_default(&self, default: &str) -> bool {
        self.table
            .generated_defaults
            .iter()
            .any(|f| default.starts_with(&format!("{f}(")))
    }

    fn sum_key(&self) -> &str {
        &self.table.args.sum
    }

    fn count_key(&self) -> &str {
        &self.table.results.count
    }
}
