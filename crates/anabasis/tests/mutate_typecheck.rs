//! Per-mutant TypeScript (`tsc --noEmit`) type checking tests:
//! - Deterministic local `node_modules/.bin/tsc` tests (always run in CI).
//! - Real `tsc` integration test (runs whenever `tsc` is found in
//!   `corpus/node_modules/.bin/tsc` or `PATH`, and enforced when
//!   `ANABASIS_REQUIRE_TSC=1`).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::ir::Loc;
use anabasis::mutate::{self, Edit, Mutant, Operator, Options, Status, TypecheckMode};
use common::{BIN, TempDir, copy_fixture};

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            let rel = path.strip_prefix(base).expect("rel").to_path_buf();
            if entry.file_type().expect("type").is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, fs::read(&path).expect("read file"));
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[cfg(unix)]
fn install_stub_tsc(bin_dir: &Path, script_body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(bin_dir).expect("mkdir .bin");
    let tsc = bin_dir.join("tsc");
    fs::write(&tsc, script_body).expect("write stub tsc");
    let mut perms = fs::metadata(&tsc).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tsc, perms).expect("chmod");
    tsc
}

fn replace_mutant(
    project: &Path,
    rel_file: &str,
    operator: Operator,
    what: &str,
    from: &str,
    to: &str,
) -> Mutant {
    let path = project.join(rel_file);
    let source = fs::read_to_string(&path).expect("read source");
    assert_eq!(source.matches(from).count(), 1, "`{from}` once");
    let start = source.find(from).expect("find");
    let end = start + from.len();
    let prefix = &source[..start];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let column = prefix
        .rsplit_once('\n')
        .map_or(prefix, |(_, tail)| tail)
        .chars()
        .count() as u32
        + 1;
    Mutant {
        operator,
        at: Loc {
            file: rel_file.into(),
            line,
            column,
        },
        what: what.into(),
        edits: vec![Edit {
            start,
            end,
            text: to.into(),
        }],
    }
}

#[cfg(unix)]
#[test]
fn stub_tsc_marks_type_broken_mutant_invalid_keeps_valid_mutant_and_leaves_disk_untouched() {
    let dir = TempDir::new("mutate-tsc-stub");
    let root = dir.0.join("workspace");
    let app = root.join("packages/app");
    copy_fixture("two-entities", &app);

    // Base tsconfig outside the package to prove `extends` rewriting works.
    fs::write(
        root.join("tsconfig.base.json"),
        "{\n  \"compilerOptions\": { \"strict\": true }\n}\n",
    )
    .expect("base tsconfig");
    fs::write(
        app.join("tsconfig.json"),
        "{\n  // JSONC comment + trailing comma\n  \"extends\": \"../../tsconfig.base.json\",\n  \"include\": [\"src\",],\n}\n",
    )
    .expect("app tsconfig");

    // Install hoisted `node_modules/.bin/tsc` in `workspace/node_modules/.bin/tsc`
    // (ancestor discovery!). The stub checks:
    //   1. `--noEmit` and `-p <overlay>/tsconfig.json` are passed,
    //   2. the overlay tsconfig is NOT inside the user's source tree,
    //   3. `extends` was rewritten to the absolute base tsconfig,
    //   4. fails with a TS2345 diagnostic whenever `src/orders.controller.ts`
    //      contains `TYPE_ERROR_MARKER`.
    let app_canon = app.canonicalize().expect("canon app");
    let base_canon = root
        .join("tsconfig.base.json")
        .canonicalize()
        .expect("canon base");
    let script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         NO_EMIT=0\n\
         LIST_ONLY=0\n\
         PROJ=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --noEmit) NO_EMIT=1 ;;\n\
             --listFilesOnly) LIST_ONLY=1 ;;\n\
             -p) shift; PROJ=\"$1\" ;;\n\
           esac\n\
           shift\n\
         done\n\
         if [ \"$NO_EMIT\" -ne 1 ] || [ -z \"$PROJ\" ]; then\n\
           echo \"missing --noEmit or -p\" >&2; exit 2\n\
         fi\n\
         case \"$PROJ\" in\n\
           \"{app_str}\"*) echo \"ERROR: ran inside user tree!\" >&2; exit 2 ;;\n\
         esac\n\
         grep -q \"{base_str}\" \"$PROJ\" || {{ echo \"extends not rewritten\" >&2; exit 2; }}\n\
         DIR=$(dirname \"$PROJ\")\n\
         if [ \"$LIST_ONLY\" -eq 1 ]; then\n\
           echo \"$DIR/src/orders.controller.ts\"\n\
           echo \"$DIR/src/invoices.controller.ts\"\n\
           exit 0\n\
         fi\n\
         if grep -q \"TYPE_ERROR_MARKER\" \"$DIR/src/orders.controller.ts\"; then\n\
           echo \"src/orders.controller.ts(16,14): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.\"\n\
           exit 2\n\
         fi\n\
         exit 0\n",
        app_str = app_canon.display(),
        base_str = base_canon.display(),
    );
    install_stub_tsc(&root.join("node_modules/.bin"), &script);

    // Snapshot every file in `root` before running `anabasis mutate`.
    let before = snapshot_tree(&root);

    // Mutant 1: drops status guard AND introduces TYPE_ERROR_MARKER -> must be
    // classified `Invalid` (never `Killed`!).
    let broken = replace_mutant(
        &app,
        "src/orders.controller.ts",
        Operator::DropStatusGuard,
        "drops status guard and breaks type",
        "where: { id, status: 'OPEN' },\n      data: { status: 'PAID' },",
        "where: { id /* TYPE_ERROR_MARKER */ },\n      data: { status: 'PAID' },",
    );
    // Mutant 2: valid `drop-status-guard` -> passes tsc and is `Killed`.
    let valid = replace_mutant(
        &app,
        "src/orders.controller.ts",
        Operator::DropStatusGuard,
        "drops status guard validly",
        "where: { id, status: 'OPEN' },\n      data: { status: 'CANCELLED' },",
        "where: { id                  },\n      data: { status: 'CANCELLED' },",
    );

    let opts = Options {
        entities: vec!["Order".into()],
        typecheck: Some(TypecheckMode::On),
        ..Options::default()
    };
    let report = mutate::check_mutants(&app, &opts, vec![broken, valid])
        .unwrap_or_else(|e| panic!("check_mutants: {e:?}"));

    // Verify user tree on disk is 100% untouched.
    let after = snapshot_tree(&root);
    assert_eq!(before, after, "user source tree on disk was modified!");

    assert_eq!(
        report.mutants[0].status,
        Status::Invalid,
        "{:#?}",
        report.mutants[0]
    );
    assert!(report.mutants[0].killed_by.is_empty());
    assert!(
        report.mutants[0]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("tsc:") && w.contains("TS2345")),
        "{:#?}",
        report.mutants[0]
    );

    assert_eq!(
        report.mutants[1].status,
        Status::Killed,
        "{:#?}",
        report.mutants[1]
    );
    assert!(!report.mutants[1].killed_by.is_empty());
    assert_eq!(report.score.invalid, 1);
    assert_eq!(report.score.killed, 1);
    assert_eq!(report.score.score, Some(1.0));
}

#[cfg(unix)]
#[test]
fn typecheck_modes_handle_missing_tsconfig_missing_tsc_failing_original_and_config_override() {
    let dir = TempDir::new("mutate-tsc-modes");

    // 1. Missing `tsconfig.json`: `--typecheck` (on) exits 2; `--typecheck=auto` skips with note.
    let no_cfg = dir.0.join("no-tsconfig");
    copy_fixture("two-entities", &no_cfg);
    let out_on = Command::new(BIN)
        .args(["mutate", "--typecheck", "--entity", "Order"])
        .arg(&no_cfg)
        .output()
        .expect("run");
    assert_eq!(out_on.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out_on.stderr).contains("tsconfig.json"),
        "{}",
        String::from_utf8_lossy(&out_on.stderr)
    );

    let out_auto = Command::new(BIN)
        .args([
            "mutate",
            "--typecheck=auto",
            "--entity",
            "Order",
            "--format",
            "json",
        ])
        .arg(&no_cfg)
        .output()
        .expect("run");
    // On two-entities with --entity Order, Order mutants are killed and Invoice mutants are unknown -> exit 3.
    assert_eq!(out_auto.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&out_auto.stdout).expect("json");
    assert!(
        json["notes"].as_array().is_some_and(|ns| ns
            .iter()
            .any(|n| n.as_str().is_some_and(|s| s.contains("tsconfig.json")))),
        "{json}"
    );

    // 2. Missing `tsc` (empty PATH, no node_modules/.bin/tsc): `on` exits 2, `auto` notes and continues.
    let no_tsc = dir.0.join("no-tsc");
    copy_fixture("two-entities", &no_tsc);
    fs::write(no_tsc.join("tsconfig.json"), "{}\n").expect("tsconfig");
    let out_on = Command::new(BIN)
        .env("PATH", "")
        .args(["mutate", "--typecheck", "--entity", "Order"])
        .arg(&no_tsc)
        .output()
        .expect("run");
    assert_eq!(out_on.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out_on.stderr).contains("tsc"),
        "{}",
        String::from_utf8_lossy(&out_on.stderr)
    );

    let out_auto = Command::new(BIN)
        .env("PATH", "")
        .args([
            "mutate",
            "--typecheck=auto",
            "--entity",
            "Order",
            "--format",
            "json",
        ])
        .arg(&no_tsc)
        .output()
        .expect("run");
    assert_eq!(out_auto.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&out_auto.stdout).expect("json");
    assert!(
        json["notes"].as_array().is_some_and(|ns| ns
            .iter()
            .any(|n| n.as_str().is_some_and(|s| s.contains("tsc")))),
        "{json}"
    );

    // 3. Unmutated original fails `tsc`: `on` exits 2; `auto` skips with note;
    //    `[mutate] typecheck = "on"` in `anabasis.toml` is overridden by `--typecheck=off`.
    let fail_orig = dir.0.join("fail-orig");
    copy_fixture("two-entities", &fail_orig);
    fs::write(fail_orig.join("tsconfig.json"), "{}\n").expect("tsconfig");
    install_stub_tsc(
        &fail_orig.join("node_modules/.bin"),
        "#!/bin/sh\n\
         for a in \"$@\"; do\n\
           if [ \"$a\" = \"--listFilesOnly\" ]; then\n\
             echo \"src/orders.controller.ts\"\n\
             exit 0\n\
           fi\n\
         done\n\
         echo 'src/orders.controller.ts(1,1): error TS2304: Cannot find name Foo.'\n\
         exit 2\n",
    );
    let mut toml = fs::read_to_string(fail_orig.join("anabasis.toml")).expect("toml");
    toml.push_str("\n[mutate]\ntypecheck = \"on\"\n");
    fs::write(fail_orig.join("anabasis.toml"), toml).expect("write toml");

    // Config `typecheck = "on"` fails fast with exit 2 on broken original.
    let out_cfg_on = Command::new(BIN)
        .args(["mutate", "--entity", "Order"])
        .arg(&fail_orig)
        .output()
        .expect("run");
    assert_eq!(out_cfg_on.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out_cfg_on.stderr).contains("unmutated project fails tsc"),
        "{}",
        String::from_utf8_lossy(&out_cfg_on.stderr)
    );

    // `--typecheck=auto` degrades gracefully with a note.
    let out_auto = Command::new(BIN)
        .args([
            "mutate",
            "--typecheck=auto",
            "--entity",
            "Order",
            "--format",
            "json",
        ])
        .arg(&fail_orig)
        .output()
        .expect("run");
    assert_eq!(out_auto.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&out_auto.stdout).expect("json");
    assert!(
        json["notes"]
            .as_array()
            .is_some_and(|ns| ns.iter().any(|n| n
                .as_str()
                .is_some_and(|s| s.contains("unmutated project fails tsc")))),
        "{json}"
    );

    // `--typecheck=off` overrides `anabasis.toml` and runs without touching tsc.
    let out_off = Command::new(BIN)
        .args(["mutate", "--typecheck=off", "--entity", "Order"])
        .arg(&fail_orig)
        .output()
        .expect("run");
    assert_eq!(out_off.status.code(), Some(3));
}

fn find_real_tsc() -> Option<PathBuf> {
    let repo_tsc = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/node_modules/.bin/tsc");
    if repo_tsc.is_file() {
        return Some(repo_tsc.canonicalize().unwrap_or(repo_tsc));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("tsc");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Real TypeScript (`tsc --noEmit`) end-to-end test:
/// - A mutant introducing a genuine TypeScript type error becomes `Invalid`
///   (never `Killed` or `Survived`).
/// - A valid concurrency mutant still passes `tsc` and is `Killed`.
/// - Every file in the user's fixture directory on disk is untouched.
#[test]
fn real_tsc_classifies_type_error_as_invalid_and_leaves_disk_untouched() {
    let Some(real_tsc) = find_real_tsc() else {
        if std::env::var_os("ANABASIS_REQUIRE_TSC").is_some() {
            panic!("ANABASIS_REQUIRE_TSC is set but no real `tsc` binary was found");
        }
        return;
    };

    let dir = TempDir::new("mutate-real-tsc");
    let app = dir.0.join("app");
    fs::create_dir_all(app.join("prisma")).expect("prisma dir");
    fs::create_dir_all(app.join("src/generated/prisma")).expect("generated prisma dir");
    fs::create_dir_all(app.join("node_modules/.bin")).expect(".bin dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_tsc, app.join("node_modules/.bin/tsc"))
        .expect("symlink real tsc");

    fs::write(
        app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         generator client {\n  provider = \"prisma-client\"\n  output = \"../src/generated/prisma\"\n}\n\
         enum OrderStatus {\n  OPEN\n  PAID\n  CANCELLED\n}\n\
         model Order {\n  id String @id\n  status OrderStatus @default(OPEN)\n}\n",
    )
    .expect("schema");
    fs::write(
        app.join("anabasis.toml"),
        "[entities.Order]\nterminal = [\"PAID\", \"CANCELLED\"]\n\
         [entry_points]\nmode = \"generic\"\n",
    )
    .expect("toml");
    // Minimal real tsconfig with JSONC comment + trailing comma.
    fs::write(
        app.join("tsconfig.json"),
        "{\n  // real tsconfig with JSONC comment + trailing comma\n  \
         \"compilerOptions\": {\n    \
           \"target\": \"ES2022\",\n    \
           \"module\": \"NodeNext\",\n    \
           \"moduleResolution\": \"NodeNext\",\n    \
           \"strict\": true,\n    \
           \"skipLibCheck\": true,\n  \
         },\n  \
         \"include\": [\"src\",],\n\
         }\n",
    )
    .expect("tsconfig");
    fs::write(
        app.join("src/generated/prisma/client.ts"),
        "export type OrderStatus = 'OPEN' | 'PAID' | 'CANCELLED';\n\
         export interface UpdateManyArgs {\n\
           where: { id: string; status?: OrderStatus };\n\
           data: { status: OrderStatus };\n\
         }\n\
         export class PrismaClient {\n\
           order = {\n\
             create: async (_args: { data: { status?: OrderStatus } }) => ({ id: '1', status: 'OPEN' as OrderStatus }),\n\
             updateMany: async (_args: UpdateManyArgs) => ({ count: 1 }),\n\
           };\n\
         }\n",
    )
    .expect("generated prisma client");
    fs::write(
        app.join("src/prisma.service.ts"),
        "import { PrismaClient } from './generated/prisma/client.js';\n\
         export class PrismaService extends PrismaClient {}\n",
    )
    .expect("prisma service");
    fs::write(
        app.join("src/orders.service.ts"),
        "import { PrismaService } from './prisma.service.js';\n\
         export class OrdersService {\n\
           constructor(private readonly prisma: PrismaService) {}\n\
           async create() {\n\
             return this.prisma.order.create({ data: {} });\n\
           }\n\
           async pay(id: string) {\n\
             return this.prisma.order.updateMany({\n\
               where: { id, status: 'OPEN' },\n\
               data: { status: 'PAID' },\n\
             });\n\
           }\n\
           async cancel(id: string) {\n\
             return this.prisma.order.updateMany({\n\
               where: { id, status: 'OPEN' },\n\
               data: { status: 'CANCELLED' },\n\
             });\n\
           }\n\
         }\n",
    )
    .expect("orders service");

    let before = snapshot_tree(&app);

    // Mutant 1: introduces a real TS2322 type error (`status: 'NOT_A_STATUS'`)
    // while also dropping the status guard (which would be `Killed` without tsc!).
    let type_broken = replace_mutant(
        &app,
        "src/orders.service.ts",
        Operator::DropStatusGuard,
        "drops status guard and assigns invalid enum literal",
        "where: { id, status: 'OPEN' },\ndata: { status: 'PAID' },",
        "where: { id                  },\ndata: { status: 'NOT_A_STATUS' },",
    );
    // Mutant 2: valid `drop-status-guard` mutant -> passes real tsc, `Killed`.
    let valid = replace_mutant(
        &app,
        "src/orders.service.ts",
        Operator::DropStatusGuard,
        "drops status guard from cancel",
        "where: { id, status: 'OPEN' },\ndata: { status: 'CANCELLED' },",
        "where: { id                  },\ndata: { status: 'CANCELLED' },",
    );

    let opts = Options {
        typecheck: Some(TypecheckMode::On),
        ..Options::default()
    };
    let report = mutate::check_mutants(&app, &opts, vec![type_broken, valid])
        .unwrap_or_else(|e| panic!("real tsc check_mutants failed: {e:?}"));

    let after = snapshot_tree(&app);
    assert_eq!(before, after, "real tsc run modified user files on disk!");

    assert_eq!(
        report.mutants[0].status,
        Status::Invalid,
        "type-broken mutant must be Invalid: {:#?}",
        report.mutants[0]
    );
    assert!(report.mutants[0].killed_by.is_empty());
    assert!(
        report.mutants[0]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("tsc:") && w.contains("error TS")),
        "expected real TS diagnostic in why: {:#?}",
        report.mutants[0]
    );

    assert_eq!(
        report.mutants[1].status,
        Status::Killed,
        "valid mutant must still be Killed: {:#?}",
        report.mutants[1]
    );
}

#[cfg(unix)]
#[test]
fn tsc_crash_without_diagnostics_and_excluded_file_become_unknown_never_invalid_or_pass() {
    let dir = TempDir::new("mutate-tsc-crash-and-excluded");
    let app = dir.0.join("app");
    copy_fixture("two-entities", &app);
    fs::write(
        app.join("tsconfig.json"),
        "{\n  \"include\": [\"src\"]\n}\n",
    )
    .expect("tsconfig");

    // 1. Stub tsc lists ONLY `src/orders.controller.ts` (excluding
    //    `src/invoices.controller.ts`) and crashes with exit 137 (OOM) with no
    //    `error TS` output when `CRASH_MARKER` is present.
    install_stub_tsc(
        &app.join("node_modules/.bin"),
        "#!/bin/sh\n\
         LIST_ONLY=0\n\
         PROJ=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --listFilesOnly) LIST_ONLY=1 ;;\n\
             -p) shift; PROJ=\"$1\" ;;\n\
           esac\n\
           shift\n\
         done\n\
         DIR=$(dirname \"$PROJ\")\n\
         if [ \"$LIST_ONLY\" -eq 1 ]; then\n\
           echo \"$DIR/src/orders.controller.ts\"\n\
           exit 0\n\
         fi\n\
         if grep -q \"CRASH_MARKER\" \"$DIR/src/orders.controller.ts\"; then\n\
           echo \"FATAL ERROR: JavaScript heap out of memory\" >&2\n\
           exit 137\n\
         fi\n\
         exit 0\n",
    );

    let crash_mutant = replace_mutant(
        &app,
        "src/orders.controller.ts",
        Operator::DropStatusGuard,
        "triggers tsc OOM crash",
        "where: { id, status: 'OPEN' },\n      data: { status: 'PAID' },",
        "where: { id /* CRASH_MARKER */ },\n      data: { status: 'PAID' },",
    );
    let excluded_file_mutant = replace_mutant(
        &app,
        "src/invoices.controller.ts",
        Operator::DropStatusGuard,
        "mutates file excluded from tsconfig",
        "where: { id, status: 'DRAFT' },",
        "where: { id                   },",
    );

    let opts = Options {
        typecheck: Some(TypecheckMode::On),
        ..Options::default()
    };
    let report = mutate::check_mutants(&app, &opts, vec![crash_mutant, excluded_file_mutant])
        .unwrap_or_else(|e| panic!("check_mutants: {e:?}"));

    // OOM crash without TS diagnostics -> `Unknown`, NEVER `Invalid`!
    assert_eq!(
        report.mutants[0].status,
        Status::Unknown,
        "{:#?}",
        report.mutants[0]
    );
    assert!(
        report.mutants[0]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("without type diagnostics")),
        "{:#?}",
        report.mutants[0]
    );

    // File not included in checked tsconfig -> `Unknown`, NEVER silent `Pass`/`Killed`!
    assert_eq!(
        report.mutants[1].status,
        Status::Unknown,
        "{:#?}",
        report.mutants[1]
    );
    assert!(
        report.mutants[1]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("not included in any checked tsconfig")),
        "{:#?}",
        report.mutants[1]
    );
}

#[cfg(unix)]
#[test]
fn directory_symlink_and_external_file_symlink_never_write_through_to_disk() {
    let dir = TempDir::new("mutate-tsc-symlinks");
    let app = dir.0.join("app");
    copy_fixture("two-entities", &app);

    // Move `orders.controller.ts` into a real directory `src/real/` and point
    // `src/linked` -> `./real` (in-project directory symlink!).
    fs::create_dir_all(app.join("src/real")).expect("mkdir real");
    let orig_orders = fs::read_to_string(app.join("src/orders.controller.ts")).expect("read");
    fs::write(
        app.join("src/real/orders.controller.ts"),
        orig_orders.replace("'./prisma.service.js'", "'../prisma.service.js'"),
    )
    .expect("write real orders");
    fs::remove_file(app.join("src/orders.controller.ts")).expect("rm old");
    std::os::unix::fs::symlink(app.join("src/real"), app.join("src/linked")).expect("symlink dir");
    fs::write(
        app.join("tsconfig.json"),
        "{\n  \"include\": [\"src\"]\n}\n",
    )
    .expect("tsconfig");

    // Stub tsc aborts if it ever sees the real file modified on disk.
    let real_file = app
        .join("src/real/orders.controller.ts")
        .canonicalize()
        .expect("canon real");
    let script = format!(
        "#!/bin/sh\n\
         LIST_ONLY=0\n\
         PROJ=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --listFilesOnly) LIST_ONLY=1 ;;\n\
             -p) shift; PROJ=\"$1\" ;;\n\
           esac\n\
           shift\n\
         done\n\
         DIR=$(dirname \"$PROJ\")\n\
         if [ \"$LIST_ONLY\" -eq 1 ]; then\n\
           echo \"$DIR/src/linked/orders.controller.ts\"\n\
           echo \"$DIR/src/real/orders.controller.ts\"\n\
           exit 0\n\
         fi\n\
         if grep -q \"MUTATION_SENTINEL\" \"{real}\"; then\n\
           echo \"BUG: real user file on disk was mutated!\" >&2\n\
           exit 99\n\
         fi\n\
         if grep -q \"MUTATION_SENTINEL\" \"$DIR/src/linked/orders.controller.ts\"; then\n\
           echo \"src/linked/orders.controller.ts(16,1): error TS2322: sentinel error\"\n\
           exit 2\n\
         fi\n\
         exit 0\n",
        real = real_file.display()
    );
    install_stub_tsc(&app.join("node_modules/.bin"), &script);

    let real_before = fs::read_to_string(&real_file).expect("read before");
    let m = replace_mutant(
        &app,
        "src/linked/orders.controller.ts",
        Operator::DropStatusGuard,
        "mutates through directory symlink path",
        "where: { id, status: 'OPEN' },\n      data: { status: 'PAID' },",
        "where: { id /* MUTATION_SENTINEL */ },\n      data: { status: 'PAID' },",
    );
    let opts = Options {
        entities: vec!["Order".into()],
        typecheck: Some(TypecheckMode::On),
        ..Options::default()
    };
    let report = mutate::check_mutants(&app, &opts, vec![m]).expect("check_mutants");
    let real_after = fs::read_to_string(&real_file).expect("read after");
    assert_eq!(real_before, real_after, "real user file was modified!");
    assert_eq!(
        report.mutants[0].status,
        Status::Invalid,
        "{:#?}",
        report.mutants[0]
    );
}

/// Real `tsc` solution-style `tsconfig.json` (`"files": []` + `"references"`)
/// test: verifies type-broken mutants inside a referenced sub-project are
/// caught as `Invalid` (never silently passing with 0 checked files).
#[test]
fn real_tsc_solution_style_tsconfig_catches_type_error_and_rejects_empty_program() {
    let Some(real_tsc) = find_real_tsc() else {
        if std::env::var_os("ANABASIS_REQUIRE_TSC").is_some() {
            panic!("ANABASIS_REQUIRE_TSC is set but no real `tsc` binary was found");
        }
        return;
    };

    let dir = TempDir::new("mutate-real-tsc-solution");
    let app = dir.0.join("app");
    fs::create_dir_all(app.join("prisma")).expect("prisma dir");
    fs::create_dir_all(app.join("apps/api/src/generated/prisma")).expect("api src");
    fs::create_dir_all(app.join("node_modules/.bin")).expect(".bin dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_tsc, app.join("node_modules/.bin/tsc"))
        .expect("symlink real tsc");

    fs::write(
        app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         generator client {\n  provider = \"prisma-client\"\n  output = \"../apps/api/src/generated/prisma\"\n}\n\
         enum OrderStatus {\n  OPEN\n  PAID\n  CANCELLED\n}\n\
         model Order {\n  id String @id\n  status OrderStatus @default(OPEN)\n}\n",
    )
    .expect("schema");
    fs::write(
        app.join("anabasis.toml"),
        "[entities.Order]\nterminal = [\"PAID\", \"CANCELLED\"]\n\
         [entry_points]\nmode = \"generic\"\n",
    )
    .expect("toml");

    // Root solution-style tsconfig with UTF-8 BOM, `"files": []`, and `"references"`.
    fs::write(
        app.join("tsconfig.json"),
        "\u{FEFF}{\n  \"files\": [],\n  \"references\": [{ \"path\": \"./apps/api\" }]\n}\n",
    )
    .expect("root tsconfig");
    fs::write(
        app.join("apps/api/tsconfig.json"),
        "{\n  \"compilerOptions\": {\n    \"composite\": true,\n    \"target\": \"ES2022\",\n    \"module\": \"NodeNext\",\n    \"moduleResolution\": \"NodeNext\",\n    \"strict\": true,\n    \"skipLibCheck\": true\n  },\n  \"include\": [\"src\"]\n}\n",
    )
    .expect("api tsconfig");
    fs::write(
        app.join("apps/api/src/generated/prisma/client.ts"),
        "export type OrderStatus = 'OPEN' | 'PAID' | 'CANCELLED';\n\
         export class PrismaClient {\n\
           order = {\n\
             create: async (_a: { data: { status?: OrderStatus } }) => ({ id: '1', status: 'OPEN' as OrderStatus }),\n\
             updateMany: async (_a: { where: { id: string; status?: OrderStatus }; data: { status: OrderStatus } }) => ({ count: 1 }),\n\
           };\n\
         }\n",
    )
    .expect("client");
    fs::write(
        app.join("apps/api/src/orders.service.ts"),
        "import { PrismaClient } from './generated/prisma/client.js';\n\
         export class OrdersService {\n\
           constructor(private readonly prisma: PrismaClient) {}\n\
           async create() { return this.prisma.order.create({ data: {} }); }\n\
           async pay(id: string) {\n\
             return this.prisma.order.updateMany({\n\
               where: { id, status: 'OPEN' },\n\
               data: { status: 'PAID' },\n\
             });\n\
           }\n\
           async cancel(id: string) {\n\
             return this.prisma.order.updateMany({\n\
               where: { id, status: 'OPEN' },\n\
               data: { status: 'CANCELLED' },\n\
             });\n\
           }\n\
         }\n",
    )
    .expect("orders");

    let type_broken = replace_mutant(
        &app,
        "apps/api/src/orders.service.ts",
        Operator::DropStatusGuard,
        "breaks type inside referenced subproject",
        "where: { id, status: 'OPEN' },\ndata: { status: 'PAID' },",
        "where: { id                  },\ndata: { status: 'BOGUS' },",
    );
    let opts = Options {
        typecheck: Some(TypecheckMode::On),
        ..Options::default()
    };
    let report = mutate::check_mutants(&app, &opts, vec![type_broken])
        .unwrap_or_else(|e| panic!("solution-style real tsc failed: {e:?}"));
    assert_eq!(
        report.mutants[0].status,
        Status::Invalid,
        "solution-style tsconfig must catch type error as Invalid, not silently Pass: {:#?}",
        report.mutants[0]
    );

    // Empty `"files": []` WITHOUT references must fail setup in `--typecheck=on`
    // rather than silently passing every mutant.
    fs::write(app.join("tsconfig.json"), "{ \"files\": [] }\n").expect("empty tsconfig");
    let err = mutate::check_mutants(&app, &opts, Vec::new())
        .expect_err("empty tsconfig must fail --typecheck=on");
    let msg = err.to_string();
    assert!(
        msg.contains("no project TypeScript files") || msg.contains("TS18002"),
        "{err:?}"
    );
}
