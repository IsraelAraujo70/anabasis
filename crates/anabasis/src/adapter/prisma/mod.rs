//! Prisma: the schema ([`schema`]), the data-access table that says what
//! each Prisma call does ([`PRISMA`], read from `table.toml` by the generic
//! [`table`](super::table) adapter), which database a project uses, and how
//! the trace instrumentation (`anabasis.trace.ts`, a client extension) writes
//! a query.
//!
//! What it maps onto the generic IR:
//!
//! | Prisma | IR |
//! |---|---|
//! | a `model` with a field `status` typed by an `enum` | an entity, its state field and its states; `@default` gives `default` |
//! | a `model` a user promise names | an entity (with no state field if it has no status enum) |
//! | `Int` fields a user promise names | `fields` |
//! | `@id` / `@unique` fields with `@default(uuid() \| cuid() \| nanoid() \| ulid())` that no create sets | `generated` |
//! | the calls in `table.toml`, by their effect | `create`, `read`, `read_many`, `write`, `transaction`, raw statements, `havoc` (`docs/data-access-table.md`) |
//! | the `datasource` `provider` | which database adapter applies |

pub mod schema;

use std::sync::LazyLock;

use serde_json::Value;

use super::Database;
use super::postgres::POSTGRES;
use super::table::TableAccess;
use schema::Schema;

/// The Prisma client (`prisma-client` and `prisma-client-js` generators), as
/// its table describes it.
pub static PRISMA: LazyLock<TableAccess> = LazyLock::new(|| {
    TableAccess::parse(include_str!("table.toml"))
        .unwrap_or_else(|e| panic!("adapter/prisma/table.toml: {e}"))
});

/// The database adapter for the schema's `datasource`. A database with no
/// adapter is an error: analysing it with another database's rules could
/// pass code that races on it.
pub fn database(schema: &Schema) -> Result<&'static dyn Database, (String, Option<u32>)> {
    match schema.datasource_providers.as_slice() {
        [(provider, _)] if provider == "postgresql" || provider == "postgres" => Ok(&POSTGRES),
        [(provider, line)] => Err((
            format!(
                "the datasource provider is `{provider}`, and anabasis models only Postgres (`postgresql`): another database's isolation and locks would be checked with Postgres' rules"
            ),
            Some(*line),
        )),
        [] => Err((
            "the schema has no datasource `provider`, so anabasis cannot tell which database's rules to model".to_owned(),
            None,
        )),
        [_, (_, line), ..] => Err((
            "the schema has more than one datasource `provider`".to_owned(),
            Some(*line),
        )),
    }
}

/// Query operations that only read.
const READS: [&str; 9] = [
    "findUnique",
    "findUniqueOrThrow",
    "findFirst",
    "findFirstOrThrow",
    "findMany",
    "count",
    "aggregate",
    "groupBy",
    "findRaw",
];

/// Whether a model query operation only reads.
pub fn is_read(op: &str) -> bool {
    READS.contains(&op)
}

/// Whether a model query operation changes only the fields its `data` sets,
/// on rows that exist.
pub fn is_update(op: &str) -> bool {
    matches!(op, "update" | "updateMany" | "updateManyAndReturn")
}

/// The operations of a write through a relation (scalar updates such as
/// `{ set }`, `{ push }` or `{ increment }` are not among them).
const NESTED: [&str; 10] = [
    "create",
    "createMany",
    "connectOrCreate",
    "update",
    "updateMany",
    "upsert",
    "delete",
    "deleteMany",
    "connect",
    "disconnect",
];

/// Whether a `data` object holds a write through a relation.
pub fn nested(data: &Value) -> bool {
    data.as_object().is_some_and(|d| {
        d.values().any(|v| {
            v.as_object()
                .is_some_and(|o| o.keys().any(|k| NESTED.contains(&k.as_str())))
        })
    })
}

/// The text of a raw query, as far as the trace holds it.
pub fn raw_text(args: &Value) -> String {
    match args {
        Value::String(s) => s.clone(),
        Value::Array(items) => items.first().map(raw_text).unwrap_or_default(),
        Value::Object(o) => match (o.get("strings"), o.get("query"), o.get("sql")) {
            (Some(Value::Array(parts)), _, _) => parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("?"),
            (_, Some(q), _) | (_, _, Some(q)) => raw_text(q),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// Whether a failure the trace recorded is one the model shows: a statement
/// that found no row it must find (`update`, `findUniqueOrThrow`: Prisma's
/// `P2025`), or the code throwing (an error that is not Prisma's). Other
/// Prisma errors (a serialization failure, a deadlock, a unique violation)
/// are not modeled.
pub fn failure_is_modeled(name: &str, code: Option<&str>) -> bool {
    match code {
        Some("P2025") => true,
        Some(_) => false,
        None => !name.starts_with("Prisma"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(datasource: &str) -> Schema {
        schema::parse(&format!("{datasource}\nmodel A {{\n  id String @id\n}}\n")).unwrap()
    }

    #[test]
    fn only_a_postgres_datasource_has_a_database_adapter() {
        let pg = database(&schema("datasource db {\n  provider = \"postgresql\"\n}"));
        assert_eq!(pg.map(|d| d.name()).ok(), Some("postgresql"));
        let (why, line) =
            database(&schema("datasource db {\n  provider = \"mysql\"\n}")).unwrap_err();
        assert!(why.contains("`mysql`"), "{why}");
        assert_eq!(line, Some(2));
        let (why, line) = database(&schema("")).unwrap_err();
        assert!(why.contains("no datasource"), "{why}");
        assert_eq!(line, None);
    }
}
