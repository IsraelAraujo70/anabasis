//! `anabasis.toml` validation diagnostics (#51): an unknown entity lists the
//! models that have a `status` enum and suggests a close match when one exists.

mod common;

use std::fs;
use std::process::Command;

use common::{BIN, TempDir, copy_fixture};

fn config_error(dir: &TempDir, toml: &str) -> String {
    fs::write(dir.0.join("anabasis.toml"), toml).expect("write anabasis.toml");
    let err = anabasis::extract(&dir.0).expect_err("invalid config must fail");
    err.to_string()
}

#[test]
fn misspelt_entity_suggests_the_close_model_and_lists_status_models() {
    let dir = TempDir::new("config-typo");
    copy_fixture("two-entities", &dir.0);

    for typo in ["Invoce", "Inovice", "invoice", "INVOICE"] {
        let err = config_error(&dir, &format!("[entities.{typo}]\nterminal = [\"VOID\"]\n"));
        assert!(
            err.contains("did you mean Invoice?")
                && err.contains("models with a `status` enum: Order, Invoice"),
            "`{typo}`: {err}"
        );
    }

    // End-to-end through `anabasis check`: exits 2 and prints the suggestion.
    fs::write(
        dir.0.join("anabasis.toml"),
        "[entities.Invoce]\nterminal = [\"VOID\"]\n",
    )
    .expect("write anabasis.toml");
    let out = Command::new(BIN)
        .args(["check"])
        .arg(&dir.0)
        .output()
        .expect("check runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" │ ", " ");
    assert!(
        stderr.contains("did you mean Invoice?")
            && stderr.contains("models with a `status` enum: Order, Invoice"),
        "{stderr}"
    );
}

#[test]
fn unmatched_entity_lists_status_models_without_a_suggestion() {
    let dir = TempDir::new("config-unmatched");
    copy_fixture("two-entities", &dir.0);

    let err = config_error(&dir, "[entities.Refund]\nterminal = [\"VOID\"]\n");
    assert!(
        err.contains("models with a `status` enum: Order, Invoice"),
        "{err}"
    );
    assert!(
        !err.contains("did you mean"),
        "must not make a bogus suggestion: {err}"
    );

    // A model in the schema that lacks a `status` enum is not in the list.
    let stock = TempDir::new("config-model-without-status");
    copy_fixture("stock", &stock.0);
    let err = config_error(&stock, "[entities.Stock]\nterminal = [\"OPEN\"]\n");
    assert!(err.contains("models with a `status` enum: Order"), "{err}");
    assert!(!err.contains("Stock,") && !err.contains(", Stock"), "{err}");
    assert!(!err.contains("did you mean"), "{err}");
}

#[test]
fn tied_close_models_do_not_guess() {
    let dir = TempDir::new("config-tie");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\n\
         enum S {\n  OPEN\n  DONE\n}\n\n\
         model OrderA {\n  id String @id\n  status S\n}\n\n\
         model OrderB {\n  id String @id\n  status S\n}\n",
    )
    .expect("schema");

    let err = config_error(&dir, "[entities.OrderC]\nterminal = [\"DONE\"]\n");
    assert!(
        err.contains("models with a `status` enum: OrderA, OrderB"),
        "{err}"
    );
    assert!(!err.contains("did you mean"), "{err}");
}

#[test]
fn schema_without_status_models_reports_cleanly() {
    let dir = TempDir::new("config-no-status-models");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\n\
         model Stock {\n  id String @id\n  units Int\n}\n",
    )
    .expect("schema");

    let err = config_error(&dir, "[entities.Invoice]\nterminal = [\"PAID\"]\n");
    assert!(
        err.contains("no model in prisma/schema.prisma has a `status` enum"),
        "{err}"
    );
    assert!(!err.contains("did you mean"), "{err}");
    assert!(!err.contains("models with a `status` enum:"), "{err}");
}
