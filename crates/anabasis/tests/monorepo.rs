//! The loader on a project laid out as a real monorepo (corpus case 97): a
//! schema with `/** */` doc comments (#96), and libraries reached through
//! `paths` aliases of a base tsconfig under a solution-style root (#97).

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit, edits};

fn case() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases/97-payment-monorepo-capture/buggy")
}

fn ir_json(dir: &Path) -> serde_json::Value {
    let ir = anabasis::extract(dir).unwrap_or_else(|e| panic!("{}: {e:?}", dir.display()));
    serde_json::to_value(ir).expect("the IR serializes")
}

/// `text` with every `/* ... */` taken out, its line breaks kept.
fn without_block_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let end = rest[start..].find("*/").expect("a closed comment") + start + 2;
        out.extend(rest[start..end].chars().filter(|&c| c == '\n'));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn doc_comments_in_the_schema_change_nothing_in_the_ir() {
    let tmp = TempDir::new("monorepo-doc-comments");
    copy_project(&case(), &tmp.0);
    let schema = tmp.0.join("prisma/schema.prisma");
    let with = fs::read_to_string(&schema).expect("the schema");
    // On models, fields and enums, on their own lines and after code.
    for commented in [
        "/** One card payment of an order. */",
        "/** The funds are held on the card. */",
        "/** See `PaymentStatus`. */",
    ] {
        assert!(with.contains(commented), "the case has `{commented}`");
    }
    let expected = ir_json(&tmp.0);

    fs::write(&schema, without_block_comments(&with)).expect("write the schema");
    assert!(
        !fs::read_to_string(&schema)
            .expect("the schema")
            .contains("/*")
    );
    assert_eq!(ir_json(&tmp.0), expected);
}

#[test]
fn every_alias_of_the_base_tsconfig_resolves() {
    let ir = ir_json(&case());
    assert_eq!(ir["uncovered"], serde_json::json!([]));
    // Each route reaches the library's service, and the service's client
    // came through `@shop/db`.
    let processes = ir["processes"].as_array().expect("processes");
    assert_eq!(processes.len(), 5);
    for p in processes {
        assert!(
            !p["body"].as_array().expect("a body").is_empty(),
            "{} reaches the database",
            p["id"]
        );
    }
}

#[test]
fn an_alias_that_does_not_resolve_is_still_not_covered() {
    let tmp = TempDir::new("monorepo-broken-alias");
    copy_project(&case(), &tmp.0);
    edit(
        &tmp.0.join("tsconfig.base.json"),
        r#"      "@shop/db": ["./libs/db/src/index.ts"],
      "@shop/payments": ["./libs/payments/src/index.ts"]"#,
        r#"      "@shop/db": ["./libs/db/src/index.ts"]"#,
    );
    let ir = anabasis::extract(&tmp.0).unwrap_or_else(|e| panic!("{e:?}"));
    // `@shop/payments` resolves to nothing: no route reaches a write, and
    // every write of the library is listed with its file and line. They are
    // still seen as writes of Payment: `@shop/db` resolves.
    assert!(
        ir.processes.iter().all(|p| p.body.is_empty()),
        "{:?}",
        ir.processes
    );
    let uncovered: BTreeSet<(String, u32)> = ir
        .uncovered
        .iter()
        .inspect(|u| assert!(u.why.starts_with("writes Payment"), "{}", u.why))
        .map(|u| (u.at.file.clone(), u.at.line))
        .collect();
    let service = "libs/payments/src/lib/payments.service.ts";
    let want: BTreeSet<(String, u32)> = [9, 13, 26, 31, 39]
        .into_iter()
        .map(|line| (service.to_owned(), line))
        .collect();
    assert_eq!(uncovered, want);
}

#[test]
fn a_tsconfig_that_does_not_load_costs_its_aliases_not_its_relative_imports() {
    // A preset that is not installed, and one whose package does not export
    // the path asked for: both fail before any specifier is looked at.
    for (name, extends) in [
        ("missing", "@tsconfig/not-installed/tsconfig.json"),
        ("unexported", "@org/tsconfig/base.json"),
    ] {
        let tmp = TempDir::new(&format!("monorepo-broken-extends-{name}"));
        copy_project(&case(), &tmp.0);
        let preset = tmp.0.join("node_modules/@org/tsconfig");
        fs::create_dir_all(&preset).expect("mkdir");
        fs::write(
            preset.join("package.json"),
            r#"{ "name": "@org/tsconfig", "exports": { ".": "./index.js" } }"#,
        )
        .expect("write package.json");
        edit(
            &tmp.0.join("libs/payments/tsconfig.json"),
            r#""extends": "../../tsconfig.base.json","#,
            &format!(r#""extends": "{extends}","#),
        );
        let ir = anabasis::extract(&tmp.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        // The library's barrel still reaches its service by a relative
        // path, so every route reaches its calls; only `@shop/db`, an
        // alias, is lost there, and each call is "anything may happen" at
        // its line.
        assert!(
            ir.processes.iter().all(|p| !p.body.is_empty()),
            "{name}: {:?}",
            ir.processes
        );
        let lines: BTreeSet<u32> = ir
            .uncovered
            .iter()
            .inspect(|u| assert!(u.why.contains("cannot tell which client"), "{}", u.why))
            .map(|u| u.at.line)
            .collect();
        assert_eq!(lines, BTreeSet::from([9, 13, 22, 26, 31, 39]), "{name}");
    }
}

/// References that name each package's `tsconfig.json`, and a promises
/// file at the root whose imports are resolved first: the root config then
/// loads the package configs as its references before any package file
/// asks for them.
#[test]
fn aliases_resolve_whichever_config_is_loaded_first() {
    let tmp = TempDir::new("monorepo-reference-files");
    copy_project(&case(), &tmp.0);
    edits(
        &tmp.0.join("tsconfig.json"),
        &[
            (r#""./apps/api""#, r#""./apps/api/tsconfig.json""#),
            (r#""./libs/payments""#, r#""./libs/payments/tsconfig.json""#),
            (r#""./libs/db""#, r#""./libs/db/tsconfig.json""#),
        ],
    );
    fs::write(
        tmp.0.join("anabasis.promises.ts"),
        "import type { Payment } from './libs/db/src/generated/prisma/client.js';\n\
         import { promise } from './anabasis.js';\n\n\
         promise<Payment>('amount-not-negative', (p) => p.amountCents >= 0);\n",
    )
    .expect("write the promises");
    let ir = anabasis::extract(&tmp.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
    assert!(
        ir.processes.iter().all(|p| !p.body.is_empty()),
        "{:?}",
        ir.processes
    );
}
