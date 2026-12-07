//! `anabasis.promises.ts` (M4): what the reader accepts, the errors it gives
//! at file:line for anything else, manual cuts, and `anabasis init`.

mod common;

use std::fs;
use std::path::Path;

use anabasis::ir::{Ir, Op};
use common::{TempDir, copy_fixture};

const FILE: &str = "anabasis.promises.ts";

/// A copy of `fixtures/stock` whose promises file is `promises`.
fn project(name: &str, promises: &str) -> TempDir {
    let dir = TempDir::new(&format!("promises-{name}"));
    copy_fixture("stock", &dir.0);
    fs::write(dir.0.join(FILE), promises).expect("write the promises file");
    dir
}

const HEADER: &str = "import type { Order, Stock } from './src/generated/prisma/client.js';\n\
                      import { cut, ever, promise, step } from './anabasis.js';\n\
                      import { StockService } from './src/stock.service.js';\n";

/// Every way out of the subset, the message it gives and where: line 4 is
/// the first after the header.
#[test]
fn anything_outside_the_subset_is_an_error_at_its_place() {
    let cases = [
        (
            "promise<Stock>('a', (s) => s.units + 1 >= 0);",
            "4:28",
            "not supported in a promise: a field of the row",
        ),
        (
            "promise<Stock>('a', (s) => s.unitz >= 0);",
            "4:28",
            "Stock has no field `unitz`",
        ),
        (
            "promise<Stock>('a', (s) => s.label === 'x');",
            "4:28",
            "`label` is a String",
        ),
        (
            "promise<Stok>('a', (s) => s.units >= 0);",
            "4:1",
            "`Stok` is not a model",
        ),
        (
            "promise<Stock>('a', (s) => s.units >= 0);\npromise<Stock>('a', (s) => s.units >= 1);",
            "5:1",
            "a promise named `a` is declared above",
        ),
        (
            "promise<Stock>('terminal-is-final', (s) => s.units >= 0);",
            "4:1",
            "a promise anabasis checks on its own",
        ),
        ("const floor = 0;", "4:1", "declare a provider as"),
        (
            "promise<Stock>('a', (s) => s.units ?? 0);",
            "4:28",
            "`??` is not supported",
        ),
        (
            "promise<Stock>('a', (s) => s.units in [1]);",
            "4:28",
            "`in` is not supported",
        ),
        (
            "promise<Order>('a', (o) => o.status >= 1);",
            "4:28",
            "compares a status with a number",
        ),
        (
            "promise<Order>('a', (o) => o.status === 'GONE');",
            "4:28",
            "`GONE` is not a status of Order",
        ),
        (
            "promise<Order>('a', (o) => o.status < 'PAID');",
            "4:28",
            "a status or enum is compared with === or !== only",
        ),
        (
            "promise<Stock>('a', (s) => { return s.units >= 0; });",
            "4:21",
            "must be one expression",
        ),
        (
            "promise<Stock>('a', (s) => s.units >= 0.5);",
            "4:28",
            "not a whole number of the field's units",
        ),
        (
            "promise<Stock>('a', (s) => s.price >= 0);",
            "4:28",
            "`price` is a Decimal: compare it with its methods",
        ),
        (
            "promise<Stock>('a', (s) => s.price.gte('0.001'));",
            "4:28",
            "it counts in 10^-2",
        ),
        (
            "promise<Stock>('a', (s) => s.price.gte('ten'));",
            "4:40",
            "not a decimal number",
        ),
        (
            "promise<Stock>('a', (s) => s.units.gte(0));",
            "4:28",
            "Decimal.js methods compare a `Decimal` field",
        ),
        (
            "promise<Stock>('a', (s) => s.price.isNegative());",
            "4:28",
            "a Decimal compares with .gt, .gte, .lt, .lte or .eq",
        ),
        (
            "promise<Stock>('a', (s) => s.raw.gte(0));",
            "4:28",
            "`raw` is a `numeric` with no scale",
        ),
        (
            "promise<Stock>('a', (s) => s.plain.gte('0.0000001'));",
            "4:28",
            "it counts in 10^-6",
        ),
        (
            "promise<Stock>('a', (s) => s.price.gte(0) && s.units >= 0);",
            "4:28",
            "different decimal places",
        ),
        (
            "promise('a', (s: Stock) => s.units >= 0);",
            "4:1",
            "write the model as the type argument",
        ),
        (
            "step<Order>('a', (o) => o.status === 'OPEN');",
            "4:18",
            "the function takes the row before and the row after",
        ),
        (
            "step<Order>('a', (b, a, x) => b.status === 'OPEN');",
            "4:18",
            "the function takes the row before and the row after",
        ),
        (
            "promise<Order>('a', (o) => ever((p) => p.status === 'PAID'));",
            "4:28",
            "`ever` takes the row and one function of it",
        ),
        (
            "promise<Order>('a', (o) => ever(o, (p) => o.status === 'PAID'));",
            "4:43",
            "`o` is not a row parameter here",
        ),
        (
            "promise<Order>('a', (o) => ever(o, o.status === 'PAID'));",
            "4:36",
            "`ever` takes the row and one function of it",
        ),
        (
            "promise<Order>('a', (o) => ever(q, (p) => p.status === 'PAID'));",
            "4:33",
            "`ever` asks about the row: `ever(o, ...)`",
        ),
        // In a step, the history is the one up to the row before.
        (
            "step<Order>('a', (b, a) => b.status === a.status || ever(a, (p) => p.status === 'PAID'));",
            "4:58",
            "in a step, `ever` asks about the row before",
        ),
        // The model of two rows keeps no history.
        (
            "promise<Order>('a', (x, y) => x.status !== 'PAID' || !ever(x, (p) => p.status === 'PAID'));",
            "4:55",
            "a promise over two rows cannot ask `ever`",
        ),
        (
            "step<Order>('a', (b, a) => b.status === b.status);",
            "4:28",
            "compare the status or enum field with one of its values",
        ),
        // A step that changes nothing these name (a write of another field)
        // is not in the model, and either one could be broken by it.
        (
            "step<Order>('a', (b, a) => b.status !== 'PAID');",
            "4:18",
            "a step promise must hold when the row is the same before and after",
        ),
        (
            "step<Stock>('a', (b, a) => a.units > b.units);",
            "4:18",
            "a step promise must hold when the row is the same before and after",
        ),
        ("cut(nothing);", "4:5", "import `nothing`"),
        (
            "cut(StockService.prototype.missing);",
            "4:1",
            "names no function or method",
        ),
    ];
    for (i, (line, at, message)) in cases.iter().enumerate() {
        let dir = project(&format!("bad-{i}"), &format!("{HEADER}{line}\n"));
        let err = match anabasis::extract(&dir.0) {
            Ok(_) => panic!("`{line}` was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(&format!("{FILE}:{at}:")) && err.contains(message),
            "`{line}`: expected `{FILE}:{at}: ...{message}...`, got `{err}`"
        );
    }
}

/// Every way out of the subset for providers and their links, the message
/// it gives and where: line 4 is the first after the header.
#[test]
fn a_provider_outside_the_subset_is_an_error_at_its_place() {
    let cases = [
        (
            "const g = provider<Stock, 'A'>('g', []);",
            "4:37",
            "a provider needs at least one outcome",
        ),
        (
            "const g = provider<Stock, 'A'>('g', ['(other)']);",
            "4:38",
            "cannot be an outcome",
        ),
        (
            "const g = provider<Stock, 'A'>('g', ['A', 'A']);",
            "4:43",
            "is listed twice",
        ),
        (
            "let g = provider<Stock, 'A'>('g', ['A']);",
            "4:1",
            "declare a provider as",
        ),
        (
            "const g = provider<Stok, 'A'>('g', ['A']);",
            "4:11",
            "`Stok` is not a model",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\nconst h = provider<Stock, 'A'>('g', ['A']);",
            "5:11",
            "a provider named `g` is declared above",
        ),
        (
            "assume(h, 'honest');",
            "4:8",
            "`h` is not a provider declared above",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\nassume(g, 'lazy');",
            "5:11",
            "the only assumption is `'honest'`",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\npromise<Stock>('a', (s) => g(s) === 'C');",
            "5:37",
            "`C` is not an outcome of `g`",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\npromise<Stock>('a', (s) => g(s) > 'A');",
            "5:28",
            "compare what a provider did with === or !==",
        ),
        (
            "const g = provider<Order, 'A'>('g', ['A']);\npromise<Stock>('a', (s) => g(s) === 'A');",
            "5:28",
            "`g` acts on Order, not on Stock",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\nanswers(g, StockService.prototype.enough, (id) => ({ units: id }));",
            "5:54",
            "`units` is not a unique field of Stock",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\nanswers(g, StockService.prototype.enough, (id) => ({ id: other }));",
            "5:58",
            "name an argument or a property of one",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\ncallback(g, StockService.prototype.enough, (id) => ({ row: { id } }));",
            "5:53",
            "give both `row` and `outcome`",
        ),
        (
            "const g = provider<Stock, 'A' | 'B'>('g', ['A', 'B']);\nanswers(g, StockService.prototype.missing, (id) => ({ id }));",
            "5:1",
            "`answers` names no function or method",
        ),
    ];
    for (i, (line, at, message)) in cases.iter().enumerate() {
        let dir = project(&format!("bad-provider-{i}"), &format!("{HEADER}{line}\n"));
        let err = match anabasis::extract(&dir.0) {
            Ok(_) => panic!("`{line}` was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(&format!("{FILE}:{at}:")) && err.contains(message),
            "`{line}`: expected `{FILE}:{at}: ...{message}...`, got `{err}`"
        );
    }
}

/// A type imported under another name is the model it names, as `tsc`
/// sees it.
#[test]
fn an_aliased_model_type_is_the_model_it_names() {
    let dir = project(
        "alias",
        "import type { Order as Stock } from './src/generated/prisma/client.js';\n\
         import { promise } from './anabasis.js';\n\
         promise<Stock>('order-is-open', (o) => o.status === 'OPEN');\n",
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(ir.promises[0].entity, "Order");
}

/// The subset itself: comparisons of fields and literals (an enum member or a
/// negative number included) joined by `&&`, `||`, `!` and parentheses.
#[test]
fn the_subset_is_accepted() {
    let dir = project(
        "good",
        &format!(
            "{HEADER}promise<Stock>('a', (s) => !(s.units < -1) && (s.units <= 100 || 3 > s.units));\n\
             promise<Order>('b', (o) => o.status !== 'PAID' || o.status === 'OPEN');\n\
             step<Order>('c', (b, a) => b.status === a.status || !ever(b, (p) => p.status === 'PAID'));\n\
             promise<Order>('d', (o) => !ever(o, (p) => p.status !== 'OPEN' && ever(p, (q) => q.status === 'OPEN')));\n\
             step<Order>('e', (b, a) => b.status === 'PAID' || a.status !== 'PAID');\n"
        ),
    );
    let step = serde_json::to_value(ir_promise_of(&dir, "c")).expect("JSON");
    assert_eq!(
        step,
        serde_json::json!({"name": "c", "entity": "Order", "kind": "step", "at": "anabasis.promises.ts:6:1",
        "holds": {"or": [
            {"cmp": [{"field": "status", "row": "before"}, "=", {"field": "status", "row": "after"}]},
            {"not": {"ever": {"cmp": [{"field": "status"}, "=", "PAID"]}}}
        ]}})
    );
    let nested = serde_json::to_value(ir_promise_of(&dir, "d")).expect("JSON")["holds"].clone();
    assert_eq!(
        nested,
        serde_json::json!({"not": {"ever": {"and": [
            {"cmp": [{"field": "status"}, "!=", "OPEN"]},
            {"ever": {"cmp": [{"field": "status"}, "=", "OPEN"]}}
        ]}}})
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let names: Vec<&str> = ir.promises.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d", "e"]);
    assert_eq!(
        serde_json::to_value(&ir.promises[0]).expect("JSON")["holds"],
        serde_json::json!({"and": [
            {"not": {"cmp": [{"field": "units"}, "<", -1]}},
            {"or": [
                {"cmp": [{"field": "units"}, "<=", 100]},
                {"cmp": [3, ">", {"field": "units"}]}
            ]}
        ]})
    );
}

fn ir_promise_of(dir: &TempDir, name: &str) -> anabasis::ir::UserPromise {
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    ir.promises
        .into_iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("no promise {name}"))
}

/// The promises file is read, not run: it is no process and leaves nothing
/// uncovered, and a model a promise names is an entity even with no status.
#[test]
fn the_promises_file_is_not_application_code() {
    let dir = TempDir::new("promises-fixture");
    copy_fixture("stock", &dir.0);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        ir.processes
            .iter()
            .all(|p| !p.at.file.starts_with("anabasis")),
        "{:?}",
        ir.processes
    );
    assert!(ir.uncovered.is_empty(), "{:?}", ir.uncovered);
    let stock = ir
        .entities
        .iter()
        .find(|e| e.name == "Stock")
        .expect("Stock is an entity");
    assert!(stock.status.is_none());
    assert_eq!(stock.fields[0].name, "units");
}

fn reads(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match op {
            Op::Read { .. } => 1,
            Op::If {
                then, otherwise, ..
            } => reads(then) + reads(otherwise),
            Op::Transaction { body, .. } | Op::ForEach { body, .. } => reads(body),
            _ => 0,
        })
        .sum()
}

fn take(ir: &Ir) -> &[Op] {
    &ir.processes
        .iter()
        .find(|p| p.id == "StockController.take")
        .expect("take is a process")
        .body
}

/// A cut makes what a function returns any value: the read that only fed it
/// leaves the IR and the promise's slice; the write is still there.
#[test]
fn a_cut_drops_the_reads_that_only_fed_the_function() {
    let promise = "promise<Stock>('units-never-negative', (s) => s.units >= 0);\n";
    let whole = project("uncut", &format!("{HEADER}{promise}"));
    let cut = project(
        "cut",
        &format!("{HEADER}{promise}cut(StockService.prototype.enough);\n"),
    );
    let whole = anabasis::extract(&whole.0).unwrap_or_else(|e| panic!("{e:?}"));
    let cut = anabasis::extract(&cut.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(reads(take(&whole)), 1);
    assert_eq!(reads(take(&cut)), 0, "{:#?}", take(&cut));
    assert!(take(&cut).iter().any(|op| matches!(op, Op::Write { .. })));
    let slice = |ir: &Ir| {
        anabasis::check::slices(
            ir,
            anabasis::check::DEFAULT_INSTANCES,
            anabasis::check::DEFAULT_VALUES,
        )
        .into_iter()
        .find(|s| s.key() == "Stock: units-never-negative")
        .expect("the promise's slice")
    };
    assert_ne!(slice(&whole), slice(&cut));
}

/// `anabasis init` writes the declarations every corpus project type-checks
/// against and the instrumentation the corpus records its traces with, and
/// leaves a promises file that is there alone.
#[test]
fn init_writes_the_declarations_and_keeps_the_promises() {
    let dir = TempDir::new("init");
    copy_fixture("stock", &dir.0);
    fs::remove_file(dir.0.join("anabasis.d.ts")).expect("remove the declarations");
    let before = fs::read_to_string(dir.0.join(FILE)).expect("the promises file");
    let written = anabasis::init(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(written.len(), 2, "{written:?}");
    // The corpus harness imports the file `init` writes from where the
    // binary embeds it, so both are the same file.
    assert_eq!(
        fs::read_to_string(dir.0.join("anabasis.trace.ts")).expect("the instrumentation"),
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/anabasis.trace.ts"))
            .expect("the asset")
    );
    assert!(
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/harness/src/trace.ts")
        )
        .expect("the harness")
        .contains("'../../../crates/anabasis/assets/anabasis.trace.js'"),
        "the corpus must record with the file `init` writes"
    );
    assert_eq!(
        fs::read_to_string(dir.0.join(FILE)).expect("the promises file"),
        before
    );
    let declarations = fs::read_to_string(dir.0.join("anabasis.d.ts")).expect("declarations");
    assert_eq!(declarations, anabasis::promises::DECLARATIONS);
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases");
    for case in fs::read_dir(&corpus).expect("the corpus") {
        for variant in ["buggy", "fixed"] {
            let path = case.as_ref().expect("a case").path().join(variant);
            if path.join(FILE).exists() {
                assert_eq!(
                    fs::read_to_string(path.join("anabasis.d.ts")).unwrap_or_default(),
                    declarations,
                    "{}: run `anabasis init` there",
                    path.display()
                );
            }
        }
    }

    // In a project with no promises file, a starter that reads as no promise.
    let fresh = TempDir::new("init-fresh");
    copy_fixture("two-entities", &fresh.0);
    let written = anabasis::init(&fresh.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(written.len(), 3, "{written:?}");
    // The instrumentation is not application code: the IR is the same as
    // without it.
    let ir = anabasis::extract(&fresh.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ir.promises.is_empty());
    fs::remove_file(fresh.0.join("anabasis.trace.ts")).expect("remove the instrumentation");
    assert_eq!(
        anabasis::extract(&fresh.0).unwrap_or_else(|e| panic!("{e:?}")),
        ir
    );
}

/// `anabasis init` refuses a directory without `prisma/schema.prisma`, exits 1
/// with a message naming the project root, and writes nothing (#49).
#[test]
fn init_refuses_a_directory_without_a_prisma_schema() {
    let empty = TempDir::new("init-no-schema");
    let out = std::process::Command::new(common::BIN)
        .arg("init")
        .arg(&empty.0)
        .output()
        .expect("the binary runs");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" │ ", " ");
    assert!(
        stderr.contains("prisma/schema.prisma")
            && stderr.contains("the project root is the directory holding prisma/schema.prisma"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_dir(&empty.0).expect("read dir").count(),
        0,
        "init must write nothing when prisma/schema.prisma is missing"
    );

    // Passing a regular file (such as `prisma/schema.prisma` itself) gives the
    // project-root message, exits 1, and writes nothing.
    let file_case = TempDir::new("init-file-arg");
    copy_fixture("two-entities", &file_case.0);
    let schema_file = file_case.0.join("prisma/schema.prisma");
    let out = std::process::Command::new(common::BIN)
        .arg("init")
        .arg(&schema_file)
        .output()
        .expect("the binary runs");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" │ ", " ");
    assert!(
        stderr.contains("is not a directory")
            && stderr.contains("the project root is the directory holding prisma/schema.prisma"),
        "{stderr}"
    );
    assert!(!file_case.0.join("anabasis.d.ts").exists());

    // An unreadable/invalid schema when no anabasis.toml exists also fails
    // before writing any file.
    let broken = TempDir::new("init-broken-schema");
    fs::create_dir_all(broken.0.join("prisma")).expect("prisma dir");
    fs::write(broken.0.join("prisma/schema.prisma"), "model Broken {\n").expect("schema");
    let err = anabasis::init(&broken.0).expect_err("broken schema must fail");
    assert!(format!("{err:?}").contains("never closed"), "{err:?}");
    assert!(!broken.0.join("anabasis.d.ts").exists());
    assert!(!broken.0.join("anabasis.trace.ts").exists());
    assert!(!broken.0.join("anabasis.promises.ts").exists());
    assert!(!broken.0.join("anabasis.toml").exists());
}

/// `anabasis init` writes a starter `anabasis.toml` with every model's status
/// enum commented out when absent, prints it with the `wrote` lines, leaves an
/// existing one untouched, and `anabasis check` runs on it unchanged (#52).
#[test]
fn init_writes_a_starter_config_and_keeps_an_existing_one() {
    let dir = TempDir::new("init-starter-toml");
    copy_fixture("two-entities", &dir.0);
    fs::remove_file(dir.0.join("anabasis.toml")).expect("remove existing config");

    let out = std::process::Command::new(common::BIN)
        .arg("init")
        .arg(&dir.0)
        .output()
        .expect("the binary runs");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let config_path = dir
        .0
        .canonicalize()
        .expect("canonical")
        .join("anabasis.toml");
    assert!(
        stdout.contains(&format!("wrote {}", config_path.display())),
        "{stdout}"
    );

    let starter = fs::read_to_string(&config_path).expect("starter anabasis.toml");
    assert_eq!(
        starter,
        "# Which statuses are final: once there, a row never leaves them.\n\
         # Uncomment and keep the terminal ones.\n\
         # [entities.Order]\n\
         # terminal = [\"OPEN\", \"PAID\", \"CANCELLED\"]\n\
         \n\
         # [entities.Invoice]\n\
         # terminal = [\"DRAFT\", \"SENT\", \"VOID\"]\n"
    );

    // Uncommenting the generated sections produces valid TOML that passes config
    // validation and loads those terminal statuses.
    let uncommented: String = starter
        .lines()
        .map(|l| {
            if l.starts_with("# [entities.") || l.starts_with("# terminal =") {
                &l[2..]
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let uncomment_dir = TempDir::new("init-uncommented-toml");
    copy_fixture("two-entities", &uncomment_dir.0);
    fs::write(uncomment_dir.0.join("anabasis.toml"), &uncommented).expect("write uncommented");
    let ir = anabasis::extract(&uncomment_dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let order = ir
        .entities
        .iter()
        .find(|e| e.name == "Order")
        .expect("Order");
    assert_eq!(order.terminal, ["OPEN", "PAID", "CANCELLED"]);
    let invoice = ir
        .entities
        .iter()
        .find(|e| e.name == "Invoice")
        .expect("Invoice");
    assert_eq!(invoice.terminal, ["DRAFT", "SENT", "VOID"]);

    // On a mixed schema (`Order` with `status` enum, `Stock` without), only
    // models with a `status` enum appear in the starter config.
    let mixed = TempDir::new("init-mixed-schema");
    copy_fixture("stock", &mixed.0);
    fs::remove_file(mixed.0.join("anabasis.toml")).expect("remove stock config");
    anabasis::init(&mixed.0).unwrap_or_else(|e| panic!("{e:?}"));
    let mixed_toml = fs::read_to_string(mixed.0.join("anabasis.toml")).expect("mixed config");
    assert!(mixed_toml.contains("# [entities.Order]"), "{mixed_toml}");
    assert!(!mixed_toml.contains("Stock"), "{mixed_toml}");

    // `anabasis check` runs unchanged on the generated file; nothing is
    // guessed as terminal, so `terminal-is-final` is n/a on every entity
    // (exit 1 because undeclared final states trip `no-dead-state`, not 2).
    let check = std::process::Command::new(common::BIN)
        .args(["check", "--format", "json"])
        .arg(&dir.0)
        .output()
        .expect("check runs");
    assert_eq!(
        check.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&check.stdout).expect("JSON report");
    assert_eq!(
        common::verdict(&report, "Order", "terminal-is-final"),
        "n/a"
    );
    assert_eq!(
        common::verdict(&report, "Invoice", "terminal-is-final"),
        "n/a"
    );

    // An existing `anabasis.toml` is left untouched and not listed as written.
    let custom = "[entities.Order]\nterminal = [\"PAID\"]\n";
    fs::write(&config_path, custom).expect("custom config");
    let written = anabasis::init(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        !written.iter().any(|p| p.ends_with("anabasis.toml")),
        "{written:?}"
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("config after re-init"),
        custom
    );

    // A schema with no `status` enum still gets a valid commented file.
    let no_status = TempDir::new("init-no-status-enum");
    fs::create_dir_all(no_status.0.join("prisma")).expect("prisma dir");
    fs::write(
        no_status.0.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\nmodel Stock {\n  id String @id\n  units Int\n}\n",
    )
    .expect("schema");
    let written = anabasis::init(&no_status.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        written.iter().any(|p| p.ends_with("anabasis.toml")),
        "{written:?}"
    );
    let text = fs::read_to_string(no_status.0.join("anabasis.toml")).expect("config");
    assert!(text.contains("No model in prisma/schema.prisma"), "{text}");
    anabasis::extract(&no_status.0).unwrap_or_else(|e| panic!("{e:?}"));

    // A dangling `anabasis.toml` symlink is treated as existing: `init` leaves
    // it untouched and never writes through it.
    #[cfg(unix)]
    {
        let sym = TempDir::new("init-dangling-symlink");
        copy_fixture("two-entities", &sym.0);
        let link = sym.0.join("anabasis.toml");
        fs::remove_file(&link).expect("remove config");
        let missing_target = sym.0.join("nowhere/shared.toml");
        std::os::unix::fs::symlink(&missing_target, &link).expect("symlink");
        let written = anabasis::init(&sym.0).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            !written.iter().any(|p| p.ends_with("anabasis.toml")),
            "{written:?}"
        );
        assert!(!missing_target.exists());
        assert_eq!(fs::read_link(&link).expect("link"), missing_target);
    }
}

/// A type re-exported under another name is followed to the model it names.
#[test]
fn a_re_exported_model_type_is_the_model_it_names() {
    let dir = project(
        "re-export",
        "import type { Shelf } from './src/types.js';\n\
         import { promise } from './anabasis.js';\n\
         promise<Shelf>('open', (o) => o.status === 'OPEN');\n",
    );
    fs::write(
        dir.0.join("src/types.ts"),
        "export type { Order as Shelf } from './generated/prisma/client.js';\n",
    )
    .expect("write types.ts");
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(ir.promises[0].entity, "Order");
}

/// A class field written by code the extractor cannot name as a writer (an
/// aliased `Object.assign`, or `this` handed to a library) is any value.
#[test]
fn a_field_written_through_an_alias_or_a_library_is_any_value() {
    let bumps = [
        "const assign = Object.assign;\n    assign(this, { step: 1 });",
        "set(this, 'step', 1);",
        "const assign = Object.assign;\n    const self = this;\n    assign(self, { step: 1 });",
    ];
    for (i, bump) in bumps.iter().enumerate() {
        let dir = project(
            &format!("field-{i}"),
            "import type { Stock } from './src/generated/prisma/client.js';\n\
             import { promise } from './anabasis.js';\n\
             promise<Stock>('units-never-negative', (s) => s.units >= 0);\n",
        );
        fs::write(
            dir.0.join("src/step.controller.ts"),
            format!(
                "import {{ Controller, Injectable, Param, Post }} from '@nestjs/common';\n\
                 import {{ set }} from 'lodash-es';\n\
                 import {{ PrismaService }} from './prisma.service.js';\n\n\
                 @Injectable()\n\
                 export class Step {{\n  step = 0;\n  bump() {{\n    {bump}\n  }}\n}}\n\n\
                 @Controller('step')\n\
                 export class StepController {{\n\
                 \x20 constructor(private readonly prisma: PrismaService, private readonly s: Step) {{}}\n\
                 \x20 @Post(':id')\n\
                 \x20 take(@Param('id') id: string) {{\n\
                 \x20   return this.prisma.stock.update({{ where: {{ id }}, data: {{ units: {{ decrement: this.s.step }} }} }});\n\
                 \x20 }}\n}}\n"
            ),
        )
        .expect("write the controller");
        let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
        let body = &ir
            .processes
            .iter()
            .find(|p| p.id == "StepController.take")
            .expect("take")
            .body;
        let json = serde_json::to_value(body).expect("JSON");
        assert_eq!(
            json[0]["set"]["units"],
            serde_json::json!("?"),
            "`{bump}`: {json}"
        );
    }
}

/// A `Decimal` field compares through its Decimal.js methods, against a
/// number, a decimal string or another field, and the IR keeps the
/// literal exact with the field's scale.
#[test]
fn a_decimal_field_compares_through_its_methods() {
    let dir = project(
        "decimal",
        &format!(
            "{HEADER}promise<Stock>('priced', (s) => s.price.greaterThanOrEqualTo('0.50') && !s.price.eq(99.9));\n"
        ),
    );
    let ir: Ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let value = serde_json::to_value(&ir).expect("json");
    assert_eq!(
        value["promises"][0]["holds"],
        serde_json::json!({"and": [
            {"cmp": [{"field": "price"}, ">=", {"dec": "0.5"}]},
            {"not": {"cmp": [{"field": "price"}, "=", {"dec": "99.9"}]}}
        ]})
    );
    let stock = value["entities"]
        .as_array()
        .and_then(|es| es.iter().find(|e| e["name"] == "Stock"))
        .expect("Stock");
    assert_eq!(stock["fields"][0]["scale"], 2, "{stock}");
    // Prisma's default `Decimal` keeps 30 places; the model counts
    // millionths of it, and `0` and `'0.01'` are whole numbers of those.
    let dir = project(
        "decimal-default",
        &format!("{HEADER}promise<Stock>('plain', (s) => s.plain.gte(0) && s.plain.lt('0.01'));\n"),
    );
    let ir: Ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let value = serde_json::to_value(&ir).expect("json");
    let stock = value["entities"]
        .as_array()
        .and_then(|es| es.iter().find(|e| e["name"] == "Stock"))
        .expect("Stock");
    assert_eq!(stock["fields"][0]["scale"], 30, "{stock}");
}

/// A callback on a method no entry point is made from hears nothing: the
/// report says so instead of dropping the link.
#[test]
fn a_callback_that_is_not_an_entry_point_is_not_covered() {
    let dir = project(
        "callback-unused",
        &format!(
            "{HEADER}import {{ callback }} from './anabasis.js';\n\
             const g = provider<Stock, 'A'>('g', ['A']);\n\
             callback(g, StockService.prototype.enough, (id, units) => ({{ row: {{ id }}, outcome: units }}));\n"
        ),
    );
    let ir: Ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        ir.uncovered.iter().any(|u| u.at.line == 6
            && u.why
                .contains("`callback` names a method that is not an entry point")),
        "{:?}",
        ir.uncovered
    );
    assert_eq!(ir.providers.len(), 1);
    assert!(ir.processes.iter().all(|p| p.callback.is_none()));
}

/// In a step, two fields compare only as one field before and after: the
/// status against another enum field (a string against an index in the
/// model) is an error at its place, and so is a field against itself on the
/// same row.
#[test]
fn a_step_compares_two_fields_only_as_one_field_before_and_after() {
    let with_kind = |name: &str, line: &str| {
        let dir = project(name, &format!("{HEADER}{line}\n"));
        let schema = dir.0.join("prisma/schema.prisma");
        let text = fs::read_to_string(&schema)
            .expect("the schema")
            .replace(
                "enum OrderStatus {",
                "enum OrderKind {\n  RETAIL\n  BULK\n}\n\nenum OrderStatus {",
            )
            .replace(
                "  status OrderStatus @default(OPEN)\n",
                "  status OrderStatus @default(OPEN)\n  kind   OrderKind   @default(RETAIL)\n",
            );
        fs::write(&schema, text).expect("write the schema");
        dir
    };

    let dir = with_kind(
        "step-same-field",
        "step<Order>('a', (b, a) => b.kind === a.kind || a.kind !== 'BULK');",
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        serde_json::to_value(&ir.promises[0]).expect("JSON")["holds"],
        serde_json::json!({"or": [
            {"cmp": [{"field": "kind", "row": "before"}, "=", {"field": "kind", "row": "after"}]},
            {"cmp": [{"field": "kind", "row": "after"}, "!=", "BULK"]}
        ]})
    );

    for (i, line) in [
        "step<Order>('a', (b, a) => b.status === a.kind || a.status === 'OPEN');",
        "step<Order>('a', (b, a) => b.kind === b.kind || a.kind === 'BULK');",
    ]
    .iter()
    .enumerate()
    {
        let dir = with_kind(&format!("step-two-fields-{i}"), line);
        let err = match anabasis::extract(&dir.0) {
            Ok(_) => panic!("`{line}` was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(&format!("{FILE}:4:28:"))
                && err.contains("compare the status or enum field with one of its values"),
            "`{line}`: got `{err}`"
        );
    }
}

/// Only the model of two rows holds foreign keys: a promise over one row, a
/// step or an `ever` that names one is an error at the field (it would read
/// as nothing the model tracks), and a promise over two rows may compare
/// them, and the statuses of its two rows.
#[test]
fn a_foreign_key_is_named_only_by_a_promise_over_two_rows() {
    let with_key = |name: &str, line: &str| {
        let dir = project(name, &format!("{HEADER}{line}\n"));
        let schema = dir.0.join("prisma/schema.prisma");
        let text = fs::read_to_string(&schema)
            .expect("the schema")
            .replace(
                "  status OrderStatus @default(OPEN)\n}",
                "  status  OrderStatus @default(OPEN)\n  stockId String\n  stock   Stock       @relation(fields: [stockId], references: [id])\n}",
            )
            .replace(
                "  units Int    @default(0)\n}",
                "  units  Int     @default(0)\n  orders Order[]\n}",
            );
        assert!(text.contains("stockId String"), "{text}");
        fs::write(&schema, text).expect("write the schema");
        dir
    };

    for (i, (line, at)) in [
        (
            "promise<Order>('a', (o) => o.stockId !== o.stockId || o.status === 'OPEN');",
            "4:28",
        ),
        ("step<Order>('a', (b, a) => b.stockId === a.stockId);", "4:28"),
        (
            "promise<Order>('a', (o) => o.status !== 'PAID' || !ever(o, (p) => p.stockId === p.stockId));",
            "4:67",
        ),
    ]
    .iter()
    .enumerate()
    {
        let dir = with_key(&format!("fk-refused-{i}"), line);
        let err = match anabasis::extract(&dir.0) {
            Ok(_) => panic!("`{line}` was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(&format!("{FILE}:{at}:"))
                && err.contains("is a foreign key: only a promise over two rows may name one"),
            "`{line}`: got `{err}`"
        );
    }

    let dir = with_key(
        "fk-two-rows",
        "promise<Order>('a', (x, y) => x.stockId !== y.stockId || x.status !== 'PAID' || y.status !== 'PAID');\n\
         promise<Order>('b', (x, y) => x.status === y.status || x.status !== 'PAID');",
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let names: Vec<&str> = ir.promises.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(
        serde_json::to_value(&ir.promises[1]).expect("JSON")["holds"]["or"][0],
        serde_json::json!({"cmp": [{"field": "status", "row": "x"}, "=", {"field": "status", "row": "y"}]})
    );
}

/// With no decimal field tracked, the models have no NaN, so a Decimal.js
/// test (which NaN fails both ways) is opaque; once a promise tracks a
/// decimal field, it is a comparison and NaN is in every model.
#[test]
fn decimal_tests_are_opaque_until_a_decimal_field_is_tracked() {
    let code = "import { Body, Controller, Param, Post } from '@nestjs/common';\n\
                import { Prisma } from './generated/prisma/client.js';\n\
                import { PrismaService } from './prisma.service.js';\n\
                @Controller('lots')\n\
                export class LotsController {\n\
                  constructor(private readonly prisma: PrismaService) {}\n\
                  @Post(':id/fill')\n\
                  async fill(@Param('id') id: string, @Body() body: { qty: string }) {\n\
                    const qty = new Prisma.Decimal(body.qty);\n\
                    if (!qty.isFinite()) {\n\
                      await this.prisma.stock.update({ where: { id }, data: { units: { decrement: 1 } } });\n\
                    }\n\
                  }\n\
                }\n";
    let conds = |promises: &str| {
        let dir = project(
            &format!("nan-{}", promises.len()),
            &format!("{HEADER}{promises}\n"),
        );
        fs::write(dir.0.join("src/lots.controller.ts"), code).expect("write");
        let ir: Ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
        let fill = ir
            .processes
            .iter()
            .find(|p| p.id == "LotsController.fill")
            .expect("fill");
        serde_json::to_value(&fill.body[0]).expect("json")["cond"].clone()
    };
    assert_eq!(conds("promise<Stock>('u', (s) => s.units >= 0);"), "opaque");
    assert_eq!(
        conds(
            "promise<Stock>('u', (s) => s.units >= 0);\npromise<Stock>('p', (s) => s.price.gte(0));"
        ),
        serde_json::json!({"not": {"cmp": ["body.qty", "=", "body.qty"]}})
    );
}

/// A copy of corpus case 29 (Payment, and LedgerEntry rows tied to it by
/// `paymentId`) whose promises file is `promises`.
fn ledger(name: &str, promises: &str) -> TempDir {
    let dir = TempDir::new(&format!("promises-{name}"));
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases/29-ledger-double-post/buggy");
    common::copy_project(&from, &dir.0);
    fs::write(dir.0.join(FILE), promises).expect("write the promises file");
    dir
}

const LEDGER: &str = "import type { LedgerEntry, Payment } from './src/generated/prisma/client.js';\n\
                      import { EntryKind } from './src/generated/prisma/enums.js';\n\
                      import { promise, rows } from './anabasis.js';\n";

/// Every way out of the subset of promises over related rows (#40), the
/// message it gives and where: line 4 is the first after the header.
#[test]
fn related_rows_outside_the_subset_are_an_error_at_their_place() {
    let cases = [
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.kind === EntryKind.DEBIT).count() <= 1);",
            "4:55",
            "the filter must tie the rows to the promise's row",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id && p.id === e.paymentId).count() <= 1);",
            "4:79",
            "ties the rows to the promise's row twice",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.id === p.id).count() <= 1);",
            "4:55",
            "`LedgerEntry.id` is not a foreign key",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId !== p.id).count() <= 1);",
            "4:55",
            "tied to the promise's row with ===",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.amount).count() <= 1);",
            "4:55",
            "names a Payment by its `id`, not a Payment by its `amount`",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id && e.amount > 0).count() <= 1);",
            "4:79",
            "`amount` is not an enum or String field",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === p.status).count() <= 1);",
            "4:90",
            "`p` is not a row parameter here or a Prisma enum",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).sum((e) => e.kind) <= p.amount);",
            "4:88",
            "`kind` is a EntryKind: `sum` totals a required `Int` or `Decimal` field",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).filter((e) => e.kind === EntryKind.DEBIT));",
            "4:30",
            "`filter` is not supported on `rows(...)`",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).every((e) => e.kind === EntryKind.DEBIT) === true);",
            "4:30",
            "is true or false: use it on its own",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).count());",
            "4:30",
            "is a number: compare it",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id && rows<LedgerEntry>((x) => x.paymentId === p.id).count() > 0).count() <= 1);",
            "4:79",
            "cannot be inside another `rows(...)`",
        ),
        (
            "promise<Payment>('a', (p, q) => rows<LedgerEntry>((e) => e.paymentId === p.id).count() <= 1);",
            "4:33",
            "a promise over two rows cannot use `rows(...)`",
        ),
        (
            "promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).count() <= p.status);",
            "4:88",
            "compare a count or an `Int` sum with an integer or an `Int` field",
        ),
        (
            "promise<Payment>('a', (p) => rows<Payment>((e) => e.id === p.id).count() <= 1);",
            "4:30",
            "rows of the promise's own model are not supported",
        ),
        (
            "promise<Payment>('a', (p) => rows<Paymnt>((e) => e.id === p.id).count() <= 1);",
            "4:30",
            "`Paymnt` is not a model",
        ),
    ];
    for (i, (line, at, message)) in cases.iter().enumerate() {
        let dir = ledger(&format!("rows-bad-{i}"), &format!("{LEDGER}{line}\n"));
        let err = match anabasis::extract(&dir.0) {
            Ok(_) => panic!("`{line}` was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(&format!("{FILE}:{at}:")) && err.contains(message),
            "`{line}`: expected `{FILE}:{at}: ...{message}...`, got `{err}`"
        );
    }
}

/// `every` is a count of the rows failing its test that is 0, `some` one of
/// the rows passing it above 0, each joined to the filter; the related
/// model's foreign key and the fields a term reads are in the IR.
#[test]
fn every_and_some_are_counts() {
    let dir = ledger(
        "rows-good",
        &format!(
            "{LEDGER}promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind !== EntryKind.DEBIT).every((e) => e.kind === EntryKind.REVERSAL));\n\
             promise<Payment>('b', (p) => rows<LedgerEntry>((e) => p.id === e.paymentId).some((e) => e.kind === EntryKind.DEBIT));\n"
        ),
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let holds = |i: usize| serde_json::to_value(&ir.promises[i]).expect("JSON")["holds"].clone();
    let kind = |op: &str, v: &str| serde_json::json!({"cmp": [{"field": "kind"}, op, v]});
    assert_eq!(
        holds(0),
        serde_json::json!({"cmp": [
            {"count": {"entity": "LedgerEntry", "field": "paymentId", "where": {"and": [
                kind("!=", "DEBIT"),
                {"not": kind("=", "REVERSAL")}
            ]}}},
            "=", 0
        ]})
    );
    assert_eq!(
        holds(1),
        serde_json::json!({"cmp": [
            {"count": {"entity": "LedgerEntry", "field": "paymentId", "where": kind("=", "DEBIT")}},
            ">", 0
        ]})
    );
    let entry = ir
        .entities
        .iter()
        .find(|e| e.name == "LedgerEntry")
        .expect("an entity");
    assert_eq!(
        entry
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["kind"]
    );
    assert_eq!(
        entry
            .relations
            .iter()
            .map(|r| r.field.as_str())
            .collect::<Vec<_>>(),
        ["paymentId"]
    );
}

/// The terms of one promise over rows of one model tie them by one foreign
/// key: the model counts them on the row that key names (review of #40: a
/// second key would have been counted on the first key's row).
#[test]
fn one_promise_ties_the_rows_of_a_model_by_one_key() {
    let dir = ledger(
        "rows-two-keys",
        &format!(
            "{LEDGER}promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).count() <= 1 && rows<LedgerEntry>((e) => e.otherId === p.id).count() <= 1);\n"
        ),
    );
    common::edit(
        &dir.0.join("prisma/schema.prisma"),
        "  kind      EntryKind\n",
        "  kind      EntryKind\n  otherId   String\n  other     Payment   @relation(\"other\", fields: [otherId], references: [id])\n",
    );
    let err = match anabasis::extract(&dir.0) {
        Ok(_) => panic!("two keys were accepted"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.starts_with(&format!("{FILE}:4:1:")) && err.contains("by `paymentId` and by `otherId`"),
        "{err}"
    );
}

/// `_sum` is null over no rows: the IR names the total only through
/// `?? 0`; tested as it is, it is a value nobody knows (review of #40).
#[test]
fn a_sum_is_a_number_only_through_a_zero_fallback() {
    let dir = ledger(
        "rows-sum-null",
        &format!(
            "{LEDGER}promise<Payment>('a', (p) => rows<LedgerEntry>((e) => e.paymentId === p.id).sum((e) => e.amount) <= p.amount);\n"
        ),
    );
    common::edit(
        &dir.0.join("src/payments/payments.service.ts"),
        "  settle(id: string) {\n    return this.prisma.payment.updateMany({",
        "  async settle(id: string) {\n    const s = await this.prisma.ledgerEntry.aggregate({ where: { paymentId: id }, _sum: { amount: true } });\n    if (s._sum.amount === 0) return;\n    const t = await this.prisma.ledgerEntry.aggregate({ where: { paymentId: id }, _sum: { amount: true } });\n    if ((t._sum.amount ?? 0) > 5) return;\n    return this.prisma.payment.updateMany({",
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let text = serde_json::to_string(&ir).expect("JSON");
    // The first test is opaque, the second compares the named total.
    assert!(text.contains(r#""cond":"opaque""#), "{text}");
    assert!(text.contains(r#"{"cmp":["t",">",5]}"#), "{text}");
    assert!(!text.contains(r#"["s","=",0]"#), "{text}");
}
