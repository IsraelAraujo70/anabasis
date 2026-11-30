//! The database adapter comes from the schema's datasource. A database with
//! no adapter is refused: checking it with Postgres' isolation and locks
//! could pass code that races on it.

mod common;

use common::{TempDir, copy_fixture, edit};

#[test]
fn a_datasource_with_no_database_adapter_is_an_error_naming_it() {
    let dir = TempDir::new("database-mysql");
    copy_fixture("stock", &dir.0);
    anabasis::extract(&dir.0).expect("the fixture is on Postgres");

    let schema = dir.0.join("prisma/schema.prisma");
    edit(&schema, "provider = \"postgresql\"", "provider = \"mysql\"");
    let err = anabasis::extract(&dir.0).expect_err("MySQL has no adapter");
    let text = format!("{err:?}");
    assert!(text.contains("`mysql`"), "{text}");
    assert!(text.contains("only Postgres"), "{text}");
}

#[test]
fn a_schema_with_no_datasource_is_an_error() {
    let dir = TempDir::new("database-none");
    copy_fixture("stock", &dir.0);
    let schema = dir.0.join("prisma/schema.prisma");
    let text = std::fs::read_to_string(&schema).expect("the schema");
    let start = text.find("datasource").expect("a datasource block");
    let end = start + text[start..].find('}').expect("its end") + 1;
    edit(&schema, &text[start..end], "");
    let err = anabasis::extract(&dir.0).expect_err("no database to model");
    assert!(format!("{err:?}").contains("no datasource"), "{err:?}");
}
