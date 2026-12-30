//! Flow files and files of tests that import files of their project, `covers(...)`, and tests in
//! folders, through the real binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

/// A project with these files, given as (path, text).
fn project(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), files);
    dir
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn anabasis(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .args(args)
        .current_dir(dir)
        // Nothing here may depend on what this machine checked before.
        .env("CI", "true")
        .output()
        .expect("run anabasis")
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const MODEL: &str = "import { one } from 'anabasis'
export const COVERED = ['src/orders', 'libs/billing']
covers(...COVERED, 'src/orders')
export const w = one('W', { n: 0 })
";

const RULES: &str = "import { never } from 'anabasis'
import { w } from './model'
never('below zero', () => w.n < 0)
";

const INDEX: &str = "import { flow, POST, regression, covers } from 'anabasis'
import { w } from './model'
import './rules'
covers('src/extra/')
const add = flow('add', { times: 3 }, async () => {
  await POST('/add')
  w.n += 1
})
regression('one add', async () => {
  await add()
})
";

const FLAT: &str = "import { flow, never, one, POST } from 'anabasis'
const w = one('W', { n: 0 })
flow('add', { times: 3 }, async () => {
  await POST('/add')
  w.n += 1
})
never('below zero', () => w.n < 0)
";

fn order() -> Vec<(&'static str, &'static str)> {
    vec![
        ("anabasis/flows/order/model.ts", MODEL),
        ("anabasis/flows/order/rules.ts", RULES),
        ("anabasis/flows/order/index.ts", INDEX),
    ]
}

fn paths(value: &Value) -> Vec<&str> {
    let all = value.as_array().unwrap();
    all.iter().map(|v| v.as_str().unwrap()).collect()
}

#[test]
fn a_flow_in_a_folder_imports_its_modules_and_is_checked_as_one() {
    let mut files = order();
    files.push(("anabasis/flows/flat.ts", FLAT));
    let dir = project(&files);

    // The folder: the flat file and the one of the folder; `model.ts` and `rules.ts` are modules.
    let out = anabasis(dir.path(), &["check", "anabasis/flows"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    let names: Vec<_> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["flat", "order", "order.one_add"], "{report}");

    // The model of `flows/order/index.ts` is in `.dist/order`, not in `.dist/index`.
    let dist = dir.path().join("anabasis/.dist");
    assert!(dist.join("order/checks.yaml").is_file());
    assert!(dist.join("flat/checks.yaml").is_file());
    assert!(!dist.join("index").exists());

    // The file alone gives the same.
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // `covers` of each, from the files and from what they import.
    let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    let files = report["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{report}");
    assert_eq!(files[0]["file"], "anabasis/flows/flat.ts");
    assert_eq!(files[0]["kind"], "flow");
    assert_eq!(files[0]["covers"], serde_json::json!([]));
    assert_eq!(files[1]["file"], "anabasis/flows/order/index.ts");
    assert_eq!(
        paths(&files[1]["covers"]),
        ["libs/billing", "src/extra", "src/orders"]
    );
    assert_eq!(
        paths(&files[1]["imports"]),
        [
            "anabasis/flows/order/model.ts",
            "anabasis/flows/order/rules.ts"
        ]
    );
    assert_eq!(
        paths(&report["covers"]),
        ["libs/billing", "src/extra", "src/orders"]
    );

    // One file, with no anabasis.yaml anywhere.
    let out = anabasis(
        dir.path(),
        &["validate", "--covers", "anabasis/flows/flat.ts"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["covers"], serde_json::json!([]));
}

#[test]
fn what_is_wrong_in_an_imported_file_says_that_file_and_its_line() {
    let mut files = order();
    files[1] = (
        "anabasis/flows/order/rules.ts",
        "import { never } from 'anabasis'\nimport { w } from './model'\n\nnever('below zero', () => w.n < 0)\nlet nope = 1\n",
    );
    let dir = project(&files);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    let report = json(&out);
    let message = report["checks"][0]["message"].as_str().unwrap();
    assert!(
        message.starts_with("anabasis/flows/order/rules.ts:5:1  "),
        "{message}"
    );

    // A rule of an imported file that a flow breaks is told with the lines of that file.
    let broken = INDEX.replace("w.n += 1", "w.n -= 1");
    write(
        dir.path(),
        &[
            ("anabasis/flows/order/rules.ts", RULES),
            ("anabasis/flows/order/index.ts", &broken),
        ],
    );
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    let told = stderr(&out);
    assert!(
        told.contains("anabasis/flows/order/rules.ts:3  never('below zero') happens in 1 step"),
        "{told}"
    );
    assert!(
        told.contains("1. anabasis/flows/order/index.ts:6  'add'"),
        "{told}"
    );
    let story = &json(&out)["checks"][0]["flow"]["story"];
    assert_eq!(story["file"], "anabasis/flows/order/rules.ts", "{story}");
    assert_eq!(story["steps"][0]["file"], "anabasis/flows/order/index.ts");
}

#[test]
fn a_module_is_found_as_a_file_or_a_folder_with_or_without_its_extension() {
    let dir = project(&[
        ("anabasis/flows/order/model.ts", MODEL),
        (
            "anabasis/flows/order/more/index.ts",
            "export * from '../model.ts'\nexport { w } from '../model'\n",
        ),
        (
            "anabasis/flows/order/rules.ts",
            &RULES.replace("./model", "./more"),
        ),
        ("anabasis/flows/order/index.ts", INDEX),
    ]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}

#[test]
fn an_import_of_a_name_that_is_not_exported_is_refused() {
    let wrong = INDEX.replace("import { w } from", "import { w, nothing } from");
    let mut files = order();
    files[2] = ("anabasis/flows/order/index.ts", &wrong);
    let dir = project(&files);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3);
    assert!(
        json(&out)["checks"][0]["message"]
            .as_str()
            .unwrap()
            .contains("does not export 'nothing'")
    );
}

#[test]
fn a_cycle_of_imports_is_refused_with_the_cycle() {
    let dir = project(&[
        ("anabasis/flows/order/a.ts", "import './b'\n"),
        ("anabasis/flows/order/b.ts", "import './c'\n"),
        ("anabasis/flows/order/c.ts", "import './a'\n"),
        (
            "anabasis/flows/order/index.ts",
            &format!("import './a'\n{FLAT}"),
        ),
    ]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    let message = json(&out)["checks"][0]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        message.contains(
            "anabasis/flows/order/a.ts -> anabasis/flows/order/b.ts -> anabasis/flows/order/c.ts -> anabasis/flows/order/a.ts"
        ),
        "{message}"
    );
    assert!(
        message.starts_with("anabasis/flows/order/c.ts:1:1"),
        "{message}"
    );
    let out = anabasis(
        dir.path(),
        &["validate", "--covers", "anabasis/flows/order"],
    );
    assert_eq!(code(&out), 3, "{}", stderr(&out));
}

#[test]
fn an_import_cannot_leave_the_project() {
    let dir = project(&[
        ("outside.ts", "export const x = 1\n"),
        (
            "anabasis/flows/order/index.ts",
            &format!("import {{ x }} from '../../../outside'\n{FLAT}"),
        ),
    ]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(
        json(&out)["checks"][0]["message"]
            .as_str()
            .unwrap()
            .contains("is outside of the project folder")
    );
    // Nor from another package.
    write(
        dir.path(),
        &[(
            "anabasis/flows/order/index.ts",
            &format!("import {{ x }} from 'lodash'\n{FLAT}"),
        )],
    );
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3);
}

#[cfg(unix)]
#[test]
fn a_link_to_a_file_outside_the_project_is_not_followed() {
    let dir = project(&[
        ("outside/x.ts", "export const x = 1\n"),
        (
            "anabasis/flows/order/index.ts",
            &format!("import {{ x }} from './link'\n{FLAT}"),
        ),
    ]);
    std::os::unix::fs::symlink(
        dir.path().join("outside/x.ts"),
        dir.path().join("anabasis/flows/order/link.ts"),
    )
    .unwrap();
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(
        json(&out)["checks"][0]["message"]
            .as_str()
            .unwrap()
            .contains("is outside of the project folder")
    );
}

#[test]
fn a_path_that_is_not_in_the_repository_is_not_covered() {
    for (text, says) in [
        ("covers('../x')", "'../x' is not a path to cover"),
        ("covers('src/../x')", "is not a path to cover"),
        ("covers('/abs')", "is not a path to cover"),
        ("covers('')", "it is empty"),
        ("covers('a\\u0007b')", "control character"),
        ("covers(rows)", "`covers` takes texts"),
        (
            "const bad = ['ok', '/abs']\ncovers(bad)",
            "'/abs' is not a path to cover",
        ),
        ("covers(42)", "`covers` takes texts"),
    ] {
        let flow = format!("{FLAT}{text}\n");
        let dir = project(&[("anabasis/flows/f.ts", &flow)]);
        let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows/f.ts"]);
        assert_eq!(code(&out), 3, "{text}\n{}", stderr(&out));
        let told = stderr(&out);
        assert!(told.contains(says), "{text}\n{told}");
        assert!(told.contains("anabasis/flows/f.ts:"), "{text}\n{told}");
        // `check` reads the file the same way.
        let out = anabasis(dir.path(), &["check", "anabasis/flows/f.ts"]);
        assert_eq!(code(&out), 3, "{text}");
    }
}

#[test]
fn a_file_that_is_neither_a_flow_nor_a_test_has_nothing_to_cover() {
    let dir = project(&[("anabasis/flows/order/model.ts", MODEL)]);
    let out = anabasis(
        dir.path(),
        &["validate", "--covers", "anabasis/flows/order/model.ts"],
    );
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    let out = anabasis(dir.path(), &["validate", "--covers", "nowhere"]);
    assert_eq!(code(&out), 3);
}

const SLOW_MODEL: &str = "import { one } from 'anabasis'
export const LIMIT = 1800
export const w = one('W', { a: 0, b: 0 })
";

const SLOW_RULES: &str = "import { never } from 'anabasis'
import { LIMIT, w } from './model'
never('a is large', () => w.a > LIMIT)
";

const SLOW_INDEX: &str = "import { flow, POST, scenario } from 'anabasis'
import { LIMIT, w } from './model'
import './rules'
const addA = flow('add a', { times: LIMIT }, async () => {
  await POST('/a')
  w.a += 1
})
flow('add b', { times: LIMIT }, async () => {
  await POST('/b')
  w.b += 1
})
scenario('one', async () => {
  await addA()
})
";

/// What is cached is the model that the files give, so an edit of an imported file that changes it
/// is another question, and one that changes nothing of it is not.
#[test]
fn an_edit_of_an_imported_file_is_another_question_for_the_cache() {
    let dir = project(&[
        ("anabasis/flows/slow/model.ts", SLOW_MODEL),
        ("anabasis/flows/slow/rules.ts", SLOW_RULES),
        ("anabasis/flows/slow/index.ts", SLOW_INDEX),
    ]);
    let kept = dir.path().join("kept");
    let run = || {
        let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
            .args(["check", "anabasis/flows/slow/index.ts", "--workers", "1"])
            .current_dir(dir.path())
            .env("ANABASIS_CACHE_DIR", &kept)
            .env("CI", "")
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        json(&out)
    };
    let searches = |report: &Value| report["checks"][0]["searches"].clone();

    let first = run();
    assert!(first["reused"].is_null());
    // What it searched is kept.
    assert!(
        std::fs::read_dir(kept.join("searches"))
            .unwrap()
            .next()
            .is_some()
    );

    // A note in a module moves its lines and changes no model.
    write(
        dir.path(),
        &[(
            "anabasis/flows/slow/rules.ts",
            &format!("// a note\n{SLOW_RULES}"),
        )],
    );
    let again = run();
    assert_eq!(searches(&again)["made"], 0, "{again}");
    assert!(searches(&again)["reused"].as_u64() > Some(0));

    // The rule of a module that is another one is searched again.
    write(
        dir.path(),
        &[(
            "anabasis/flows/slow/rules.ts",
            &SLOW_RULES.replace("w.a > LIMIT", "w.a > LIMIT + 1"),
        )],
    );
    let other = run();
    assert!(searches(&other).is_null(), "{other}");
}

/// The wallet of the examples, in a folder of its own with a port of its own.
fn wallet() -> (TempDir, PathBuf) {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/python-wallet");
    let out = tempfile::tempdir().unwrap();
    let status = Command::new("cp")
        .arg("-r")
        .arg(&example)
        .arg(out.path())
        .status();
    assert!(status.unwrap().success());
    let dir = out.path().join("python-wallet");
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port().to_string();
    drop(free);
    let config = dir.join("anabasis.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    let text = (text.replace("18090", &port))
        .replace(
            "server.py --reset",
            &format!("server.py --reset --port {port}"),
        )
        .replace("server.py\"", &format!("server.py --port {port}\""));
    std::fs::write(&config, text).unwrap();
    (out, dir)
}

const HELPERS: &str = "import { POST } from 'anabasis'
export const open = (tx: string) => POST('/tx/open', { tx })
export function approve(tx: string) {
  return POST('/tx/approve', { tx })
}
export type Tx = 't1' | 't2'
export interface Opened { tx: string }
";

const CREATE: &str = "import { expect, test, service, covers } from 'anabasis'
import { open } from '../shared/helpers.ts'
service('wallet')
covers('server.py')
test('opens', async () => {
  expect(await open('t1')).toAnswer(200)
})
";

const REFUND: &str = "import { expect, test, service, covers } from 'anabasis'
import { open, approve } from '../shared/helpers'
service('wallet')
covers('server.py', 'src/billing')
test('opens and approves', async () => {
  expect(await open('t1')).toAnswer(200)
  expect(await approve('t1')).toAnswer(200)
})
test('opens another', async () => {
  expect(await open('t2')).toAnswer(200)
})
";

#[test]
fn tests_in_folders_import_helpers_and_run_with_ids_that_say_where_they_are() {
    let (_keep, dir) = wallet();
    write(
        &dir,
        &[
            ("anabasis/tests/shared/helpers.ts", HELPERS),
            ("anabasis/tests/orders/create.ts", CREATE),
            ("anabasis/tests/billing/refund.ts", REFUND),
            // The same name in two folders is not the same test.
            ("anabasis/tests/billing/create.ts", CREATE),
            // A folder of YAML is still left out, and said so.
            ("anabasis/tests/legacy/old.yaml", "id: old\n"),
        ],
    );
    let ids = |report: &Value, key: &str| -> Vec<String> {
        let all = report[key].as_array().unwrap();
        all.iter()
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect()
    };
    let wanted = [
        "billing.create",
        "billing.refund.opens-and-approves",
        "billing.refund.opens-another",
        "open.a-transaction-opens-once-and-debits-once",
        "open.of-two-that-open-at-the-same-time-one-is-refused",
        "open.what-was-not-opened-is-not-approved",
        "orders.create",
    ];
    let sorted = |mut all: Vec<String>| {
        all.sort();
        all
    };

    let out = anabasis(&dir, &["validate", "anabasis/tests", "--requests"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    assert_eq!(sorted(ids(&report, "specs")), wanted, "{report}");
    let skipped = paths(&report["skipped_subdirs"]);
    assert_eq!(skipped, ["anabasis/tests/legacy"], "{report}");
    let create = report["specs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "orders.create")
        .unwrap();
    assert_eq!(create["requests"][0]["path"], "/tx/open", "{create}");

    let out = anabasis(&dir, &["run", "anabasis/tests", "--list"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let listed = json(&out);
    assert_eq!(sorted(ids(&listed, "specs")), wanted, "{listed}");
    assert_eq!(
        paths(&listed["skipped_subdirs"]),
        ["anabasis/tests/legacy"],
        "{listed}"
    );

    let out = anabasis(&dir, &["validate", "--covers", "anabasis/tests"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    let files: Vec<_> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["file"].as_str().unwrap())
        .collect();
    // The helpers are no entry.
    assert_eq!(
        files,
        [
            "anabasis/tests/billing/create.ts",
            "anabasis/tests/billing/refund.ts",
            "anabasis/tests/open.ts",
            "anabasis/tests/orders/create.ts"
        ]
    );
    assert_eq!(paths(&report["covers"]), ["server.py", "src/billing"]);
    assert_eq!(report["files"][0]["kind"], "test");

    // All of them run from a clean state, those of the folders too.
    let out = anabasis(&dir, &["run", "anabasis/tests"]);
    let told = stderr(&out);
    assert_eq!(code(&out), 0, "{told}");
    assert_eq!(json(&out)["passed"], 7, "{told}");

    // A file alone gives its tests the ids that `--list` of the file says.
    let out = anabasis(
        &dir,
        &[
            "run",
            "anabasis/tests/billing/refund.ts",
            "--name",
            "refund.opens-and-approves",
        ],
    );
    let told = stderr(&out);
    assert_eq!(code(&out), 0, "{told}");
    assert_eq!(json(&out)["passed"], 1, "{told}");
}

#[test]
fn a_test_that_is_not_in_a_hidden_folder_nor_a_module_is_the_only_one_that_runs() {
    let (_keep, dir) = wallet();
    write(
        &dir,
        &[
            ("anabasis/tests/shared/helpers.ts", HELPERS),
            ("anabasis/tests/orders/create.ts", CREATE),
            // Not a suite: what a build leaves, and what a package has.
            ("anabasis/tests/.dist/x.ts", "this is not typescript {"),
            (
                "anabasis/tests/node_modules/p/x.ts",
                "this is not typescript {",
            ),
        ],
    );
    let out = anabasis(&dir, &["run", "anabasis/tests", "--list"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["total"], 4);
}

const WALLET_MODEL: &str = "import { type Each, many, one } from 'anabasis'
export const wallet = one('Wallet', { available: 10 })
export const txs = many('Tx', ['t1', 't2'], { status: ['NONE', 'PROCESSING'], debits: 0 })
export const isNew = (tx: Each<typeof txs>) => tx.status === 'NONE'
";

const WALLET_RULES: &str = "import { mutant, never, swap } from 'anabasis'
import { isNew, txs } from './model'
never('debited twice', () => txs.some((tx) => tx.debits > 1))
mutant('does not look at whether it is new', 'debited twice', swap(isNew, () => true))
";

const WALLET_INDEX: &str =
    "import { expect, flow, GET, readFrom, refused, regression, service, together } from 'anabasis'
import { isNew, txs, wallet } from './model'
import './rules'
const open = flow('open', txs, async (tx) => {
  await POST('/tx/open', { tx })
  if (!isNew(tx) || wallet.available < 4) return refused()
  wallet.available -= 4
  tx.status = 'PROCESSING'
  tx.debits += 1
})
regression('a double click debits once', async () => {
  await together(open('t1'), open('t1'))
  expect(wallet.available).toBe(6)
})
service('wallet')
readFrom(wallet, GET('/state'))
readFrom(txs, GET('/state'), '{field}.{id}')
";

#[test]
fn a_flow_in_a_folder_runs_against_the_service_and_its_errors_name_the_module() {
    let (_keep, dir) = wallet();
    let index = WALLET_INDEX.replace("GET, readFrom", "GET, POST, readFrom");
    write(
        &dir,
        &[
            ("anabasis/flows/wallet/model.ts", WALLET_MODEL),
            ("anabasis/flows/wallet/rules.ts", WALLET_RULES),
            ("anabasis/flows/wallet/index.ts", &index),
        ],
    );
    let out = anabasis(&dir, &["run", "anabasis/flows/wallet/index.ts"]);
    let told = stderr(&out);
    assert_eq!(code(&out), 0, "{told}");
    let report = json(&out);
    assert_eq!(
        report["scenarios"][0]["name"], "wallet.a_double_click_debits_once",
        "{report}"
    );

    // An error of a module, at run time too, is told with the module and its line.
    write(
        &dir,
        &[(
            "anabasis/flows/wallet/model.ts",
            &WALLET_MODEL.replace("export const isNew", "var oops = 1\nexport const isNew"),
        )],
    );
    let out = anabasis(&dir, &["run", "anabasis/flows/wallet/index.ts"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("anabasis/flows/wallet/model.ts:4:1"),
        "{}",
        stderr(&out)
    );
}

const BANK: &str = "import { on, reply, standsFor } from 'anabasis'
standsFor('BANK_URL')
on('POST /charges/{order}', {
  paid: reply(201, { order: '{order}' }),
  unknown: reply(503),
})
";

/// `providers/`, `setup(...)` and the model of a flow in a folder are found from the project.
#[test]
fn a_flow_in_a_folder_finds_its_providers_its_setup_and_has_its_own_model() {
    let shop = include_str!("fixtures/flow/scenarios/shop.ts");
    let index = format!(
        "import {{ answers, setup }} from 'anabasis'\nimport {{ order }} from './model'\nanswers(charge, 'bank')\nsetup('shop.setup.yaml')\n{}",
        shop.replace(
            "const order = one('Order', { status: ['NEW', 'PAYING', 'PAID', 'REVIEW'] })\n",
            ""
        )
    );
    let model = "import { one } from 'anabasis'\nexport const order = one('Order', { status: ['NEW', 'PAYING', 'PAID', 'REVIEW'] })\n";
    let files = [
        ("anabasis/flows/shop/index.ts", index.as_str()),
        ("anabasis/flows/shop/model.ts", model),
        ("anabasis/flows/shop/shop.setup.yaml", "requires: {}"),
        ("anabasis/providers/bank.ts", BANK),
    ];
    let dir = project(&files);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/shop/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(dir.path().join("anabasis/.dist/shop/checks.yaml").is_file());
    assert!(!dir.path().join("anabasis/flows/.dist").exists());

    // Neither is found where the file is not.
    for (gone, says) in [
        (
            "anabasis/providers/bank.ts",
            "there is no 'anabasis/providers/bank.ts'",
        ),
        (
            "anabasis/flows/shop/shop.setup.yaml",
            "there is no file 'anabasis/flows/shop/shop.setup.yaml'",
        ),
    ] {
        std::fs::remove_file(dir.path().join(gone)).unwrap();
        let out = anabasis(dir.path(), &["check", "anabasis/flows/shop/index.ts"]);
        assert_eq!(code(&out), 3, "{gone}");
        assert!(
            json(&out)["checks"][0]["message"]
                .as_str()
                .unwrap()
                .contains(says),
            "{gone}\n{}",
            json(&out)
        );
        write(dir.path(), &files);
    }
}

/// What was told as the line of the entry file when it was a line of a module.
#[test]
fn a_scenario_a_rule_and_a_warning_of_a_module_say_their_own_file() {
    let dir = project(&[
        ("anabasis/flows/order/model.ts", MODEL),
        (
            "anabasis/flows/order/add.ts",
            "import { flow, POST } from 'anabasis'\nimport { w } from './model'\nexport const add = flow('add', { times: 3 }, async () => {\n  await POST('/add')\n  w.n += 1\n})\n",
        ),
        ("anabasis/flows/order/rules.ts", RULES),
        (
            "anabasis/flows/order/scen.ts",
            "import { regression } from 'anabasis'\nimport { add } from './add'\n\n\nregression('one add', async () => {\n  await add()\n})\n",
        ),
        (
            "anabasis/flows/order/index.ts",
            "import './add'\nimport './rules'\nimport './scen'\n",
        ),
    ]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    let untested = &report["checks"][0]["flow"]["untested"][0];
    assert_eq!(
        untested["file"], "anabasis/flows/order/rules.ts",
        "{untested}"
    );
    assert_eq!(untested["line"], 3);
    let scenario = &report["checks"][1]["flow"]["scenario"];
    assert_eq!(
        scenario["file"], "anabasis/flows/order/scen.ts",
        "{scenario}"
    );
    assert_eq!(scenario["line"], 5);
}

#[test]
fn a_flow_is_named_the_same_from_its_file_its_folder_and_its_parent() {
    let dir = project(&order());
    for target in [
        "anabasis/flows/order/index.ts",
        "anabasis/flows/order",
        "anabasis/flows",
    ] {
        let out = anabasis(dir.path(), &["check", target]);
        assert_eq!(code(&out), 0, "{target}\n{}", stderr(&out));
        let report = json(&out);
        let names: Vec<_> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["order", "order.one_add"], "{target}");
        let out = anabasis(dir.path(), &["check", target, "--name", "order.one_add"]);
        assert_eq!(code(&out), 0, "{target}\n{}", stderr(&out));
    }
}

/// These passed before files could import: a `tests` or a `flows` folder above must not change them.
#[test]
fn a_flow_that_found_its_providers_beside_it_still_does() {
    let shop = include_str!("fixtures/flow/scenarios/shop.ts");
    let flow = format!("import {{ answers }} from 'anabasis'\nanswers(charge, 'bank')\n{shop}");
    for folder in ["tests/e2e", "flows/pay/models", "anabasis/flows/pay/models"] {
        let shop_ts = format!("{folder}/shop.ts");
        let bank_ts = format!("{folder}/providers/bank.ts");
        let dir = project(&[(&shop_ts, &flow), (&bank_ts, BANK)]);
        let out = anabasis(dir.path(), &["check", &shop_ts]);
        assert_eq!(code(&out), 0, "{folder}\n{}", stderr(&out));
    }
}

#[test]
fn a_file_is_read_from_a_folder_above_with_dots_in_the_path() {
    let dir = project(&[
        ("q/anabasis/flows/a.ts", &format!("import './m'\n{FLAT}")),
        ("q/anabasis/flows/m.ts", "export const x = 1\n"),
        ("x/y/keep", ""),
    ]);
    let out = anabasis(
        &dir.path().join("x/y"),
        &["validate", "--covers", "../../q/anabasis/flows/a.ts"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = anabasis(
        &dir.path().join("x/y"),
        &["check", "../../q/anabasis/flows/a.ts"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}

#[test]
fn a_constant_of_two_files_a_covers_that_is_not_alone_and_bad_bytes_are_refused() {
    let dir = project(&[
        (
            "anabasis/flows/m.ts",
            "export const DIR = 'src/billing'\ncovers(DIR)\n",
        ),
        (
            "anabasis/flows/a.ts",
            &format!("import './m'\nconst DIR = 'src/orders'\ncovers(DIR)\n{FLAT}"),
        ),
    ]);
    let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows/a.ts"]);
    assert_eq!(code(&out), 3);
    assert!(
        stderr(&out).contains("'DIR' is declared twice"),
        "{}",
        stderr(&out)
    );

    for (text, says) in [
        ("(covers('x'))", "a line of its own"),
        ("if (true) { covers('x') }", "a line of its own"),
        ("covers(' ')", "it is empty"),
        ("covers('src/x?token=abcdefgh1234')", ""),
    ] {
        let flow = format!("import {{ covers }} from 'anabasis'\n{FLAT}{text}\n");
        let dir = project(&[("anabasis/flows/f.ts", &flow)]);
        let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows/f.ts"]);
        if says.is_empty() {
            // A path with a secret in it is not printed.
            assert_eq!(code(&out), 0, "{}", stderr(&out));
            let told = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(!told.contains("abcdefgh1234"), "{told}");
        } else {
            assert_eq!(code(&out), 3, "{text}");
            assert!(stderr(&out).contains(says), "{text}\n{}", stderr(&out));
            let out = anabasis(dir.path(), &["check", "anabasis/flows/f.ts"]);
            assert_eq!(code(&out), 3, "{text}");
        }
    }

    let dir = project(&[("anabasis/flows/f.ts", FLAT)]);
    std::fs::write(dir.path().join("anabasis/flows/f.ts"), b"// \xff\n").unwrap();
    let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows/f.ts"]);
    assert_eq!(code(&out), 3);
    assert!(stderr(&out).contains("not valid UTF-8"), "{}", stderr(&out));
}

#[cfg(unix)]
#[test]
fn a_link_in_a_folder_to_a_file_outside_is_not_an_entry() {
    let dir = project(&[("outside/f.ts", FLAT), ("anabasis/flows/ok.ts", FLAT)]);
    std::os::unix::fs::symlink(
        dir.path().join("outside/f.ts"),
        dir.path().join("anabasis/flows/link.ts"),
    )
    .unwrap();
    for args in [
        &["check", "anabasis/flows"][..],
        &["validate", "--covers", "anabasis/flows"][..],
    ] {
        let out = anabasis(dir.path(), args);
        assert_eq!(code(&out), 3, "{args:?}\n{}", stderr(&out));
        assert!(
            stderr(&out).contains("link points outside"),
            "{}",
            stderr(&out)
        );
    }
}

#[test]
fn a_constant_of_covers_that_the_file_reads_says_so() {
    let flow = format!("{FLAT}const DIRS = ['src/a']\ncovers(DIRS)\nconst n = DIRS\n");
    let dir = project(&[("anabasis/flows/f.ts", &flow)]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/f.ts"]);
    assert_eq!(code(&out), 3);
    assert!(
        json(&out)["checks"][0]["message"]
            .as_str()
            .unwrap()
            .contains("is a list that `covers` reads"),
        "{}",
        json(&out)
    );
}

/// What is not in the entry file says so in the Markdown too, which `check` prints to stderr.
#[test]
fn the_markdown_says_the_file_of_a_rule_of_a_module() {
    let dir = project(&order());
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let told = stderr(&out);
    assert!(
        told.contains("- anabasis/flows/order/rules.ts:3 'below zero'"),
        "{told}"
    );
    assert!(!told.contains("index.ts:3 'below zero'"), "{told}");
}

/// The project is told from the real path and the repository, and not from where `check` is run.
#[test]
fn the_project_of_a_flow_does_not_depend_on_where_it_is_run_from() {
    let mut files = order();
    files.push(("anabasis/flows/flat.ts", FLAT));
    let dir = project(&files);
    let flows = dir.path().join("anabasis/flows");
    for (args, names) in [
        (&["check", "order"][..], &["order", "order.one_add"][..]),
        (&["check", "."][..], &["flat", "order", "order.one_add"][..]),
        (
            &["check", "order/index.ts"][..],
            &["order", "order.one_add"][..],
        ),
    ] {
        let out = anabasis(&flows, args);
        assert_eq!(code(&out), 0, "{args:?}\n{}", stderr(&out));
        let report = json(&out);
        let found: Vec<_> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(found, names, "{args:?}");
    }
    assert!(
        dir.path()
            .join("anabasis/.dist/order/checks.yaml")
            .is_file()
    );
    assert!(!flows.join(".dist").exists());
    assert!(!dir.path().join("anabasis/flows/order/.dist").exists());

    // The providers of the project are found from inside the folder of the flow.
    let shop = include_str!("fixtures/flow/scenarios/shop.ts");
    let flow = format!("import {{ answers }} from 'anabasis'\nanswers(charge, 'bank')\n{shop}");
    let dir = project(&[
        ("anabasis/flows/shop/index.ts", &flow),
        ("anabasis/providers/bank.ts", BANK),
    ]);
    let out = anabasis(
        &dir.path().join("anabasis/flows/shop"),
        &["check", "index.ts"],
    );
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(dir.path().join("anabasis/.dist/shop/checks.yaml").is_file());
}

/// A `flows` folder above the repository is not the flows of the project.
#[test]
fn a_flows_folder_above_the_repository_is_not_the_flows_of_the_project() {
    let dir = project(&[
        ("flows/repo/.git/HEAD", ""),
        ("flows/repo/anabasis.yaml", "version: 2\n"),
        ("flows/repo/design/pay.ts", FLAT),
    ]);
    let absolute = dir.path().join("flows/repo/design/pay.ts");
    let out = anabasis(dir.path(), &["check", absolute.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["checks"][0]["name"], "pay");
    assert!(
        dir.path()
            .join("flows/repo/design/.dist/pay/checks.yaml")
            .is_file()
    );
    assert!(!dir.path().join(".dist").exists());
    assert!(!dir.path().join("flows/.dist").exists());
}

#[test]
fn setup_is_next_to_the_file_that_says_it_also_in_a_module() {
    let files = [
        (
            "anabasis/flows/order/sub/wiring.ts",
            "import { setup } from 'anabasis'\nsetup('w.setup.yaml')\n",
        ),
        ("anabasis/flows/order/sub/w.setup.yaml", "requires: {}"),
        (
            "anabasis/flows/order/index.ts",
            &format!("import './sub/wiring'\n{FLAT}"),
        ),
    ];
    let dir = project(&files);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    std::fs::remove_file(dir.path().join("anabasis/flows/order/sub/w.setup.yaml")).unwrap();
    let out = anabasis(dir.path(), &["check", "anabasis/flows/order/index.ts"]);
    assert_eq!(code(&out), 3);
    let message = json(&out)["checks"][0]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        message.contains("there is no file 'anabasis/flows/order/sub/w.setup.yaml'"),
        "{message}"
    );
}

#[test]
fn any_other_use_of_covers_is_refused_and_not_left_empty() {
    for text in [
        "const X = [covers('x')]",
        "const c = covers",
        "new covers('x')",
        "covers`x`",
        "covers.call(null, 'x')",
        "export { covers }",
    ] {
        let flow = format!("import {{ covers }} from 'anabasis'\n{FLAT}{text}\n");
        let dir = project(&[("anabasis/flows/f.ts", &flow)]);
        let out = anabasis(dir.path(), &["validate", "--covers", "anabasis/flows/f.ts"]);
        assert_eq!(code(&out), 3, "{text}\n{}", stderr(&out));
        assert!(
            stderr(&out).contains("a line of its own"),
            "{text}\n{}",
            stderr(&out)
        );
    }
}

#[test]
fn a_suite_reads_links_inside_it_and_leaves_alone_what_is_not_a_test() {
    let (_keep, dir) = wallet();
    write(
        &dir,
        &[
            ("anabasis/tests/shared/h.ts", CREATE),
            ("anabasis/tests/shared/helpers.ts", HELPERS),
            ("anabasis/tests/auth/keep", ""),
            // What a package has, even if it looks like a test.
            ("anabasis/tests/node_modules/pkg/t.ts", CREATE),
            ("anabasis/tests/.hidden/t.ts", CREATE),
            // Not a test, and outside the suite.
            ("anabasis/src/k.ts", "export const k = 1\n"),
            ("anabasis/tests/fixtures/keep", ""),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let tests = dir.join("anabasis/tests");
        // A link to a test of another folder of the same suite.
        symlink(tests.join("shared/h.ts"), tests.join("auth/h.ts")).unwrap();
        // A link to a file of the project that is no test.
        symlink(dir.join("anabasis/src/k.ts"), tests.join("fixtures/k.ts")).unwrap();
    }
    let out = anabasis(&dir, &["run", "anabasis/tests", "--list"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let listed = json(&out);
    let ids: Vec<_> = listed["specs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&"auth.h".to_string()), "{ids:?}");
    assert!(ids.contains(&"shared.h".to_string()), "{ids:?}");
    assert!(
        !ids.iter()
            .any(|i| i.contains("pkg") || i.contains("hidden")),
        "{ids:?}"
    );

    // A test that is a link to a file outside the suite is refused.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("o.ts"), CREATE).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("o.ts"),
            dir.join("anabasis/tests/auth/o.ts"),
        )
        .unwrap();
        let out = anabasis(&dir, &["run", "anabasis/tests", "--list"]);
        assert_eq!(code(&out), 3);
        assert!(
            stderr(&out).contains("link points outside"),
            "{}",
            stderr(&out)
        );
    }
}

#[test]
fn setup_of_a_module_is_the_same_for_check_and_run() {
    let (_keep, dir) = wallet();
    let index = WALLET_INDEX.replace("GET, readFrom", "GET, POST, readFrom");
    write(
        &dir,
        &[
            ("anabasis/flows/wallet/model.ts", WALLET_MODEL),
            ("anabasis/flows/wallet/rules.ts", WALLET_RULES),
            (
                "anabasis/flows/wallet/sub/wiring.ts",
                "import { setup } from 'anabasis'\nsetup('wallet.setup.yaml')\n",
            ),
            (
                "anabasis/flows/wallet/sub/wallet.setup.yaml",
                "requires: {}",
            ),
            (
                "anabasis/flows/wallet/index.ts",
                &format!("import './sub/wiring'\n{index}"),
            ),
        ],
    );
    let out = anabasis(&dir, &["check", "anabasis/flows/wallet/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = anabasis(&dir, &["run", "anabasis/flows/wallet/index.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}

#[cfg(unix)]
#[test]
fn a_flow_that_is_a_link_is_in_the_project_of_the_link() {
    let shop = include_str!("fixtures/flow/scenarios/shop.ts");
    let flow = format!("import {{ answers }} from 'anabasis'\nanswers(charge, 'bank')\n{shop}");
    let dir = project(&[
        ("shared/shop.ts", &flow),
        ("anabasis/providers/bank.ts", BANK),
        ("anabasis/flows/keep", ""),
        ("lib/flows/x/y/deep.ts", FLAT),
        ("k/z/keep", ""),
    ]);
    std::os::unix::fs::symlink(
        dir.path().join("shared/shop.ts"),
        dir.path().join("anabasis/flows/shop.ts"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("lib/flows/x/y/deep.ts"),
        dir.path().join("k/z/deep.ts"),
    )
    .unwrap();
    let out = anabasis(dir.path(), &["check", "anabasis/flows/shop.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(dir.path().join("anabasis/.dist/shop/checks.yaml").is_file());
    let out = anabasis(dir.path(), &["check", "k/z/deep.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["checks"][0]["name"], "deep");
    assert!(dir.path().join("k/z/.dist/deep/checks.yaml").is_file());
    assert!(!dir.path().join("lib/.dist").exists());
}

/// A file that does not import `covers` may have a name of its own for it, as in 6.1.0.
#[test]
fn a_name_of_its_own_called_covers_is_not_the_word_of_anabasis() {
    let flow = FLAT
        .replace("const w = one(", "const covers = one(")
        .replace("w.n", "covers.n");
    let dir = project(&[("anabasis/flows/f.ts", &flow)]);
    let out = anabasis(dir.path(), &["check", "anabasis/flows/f.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}

/// With `--manifest`, the file is named as the manifest says, and a `setup` is where the file really is.
#[test]
fn setup_is_next_to_the_real_file_when_the_manifest_names_it_another_way() {
    let flow = format!(
        "import {{ setup }} from 'anabasis'\nimport './mods/w'\nsetup('f.setup.yaml')\n{FLAT}"
    );
    let dir = project(&[
        (
            "sub/checks.yaml",
            "version: 1\nchecks:\n  - { name: f, spec: flows/f.ts }\n",
        ),
        ("sub/flows/f.ts", &flow),
        ("sub/flows/f.setup.yaml", "requires: {}"),
        (
            "sub/flows/mods/w.ts",
            "import { setup } from 'anabasis'\nsetup('m.setup.yaml')\n",
        ),
        ("sub/flows/mods/m.setup.yaml", "requires: {}"),
    ]);
    let out = anabasis(dir.path(), &["check", "--manifest", "sub/checks.yaml"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    // And a file that is not there is told with the path that the file really has.
    std::fs::remove_file(dir.path().join("sub/flows/mods/m.setup.yaml")).unwrap();
    let out = anabasis(dir.path(), &["check", "--manifest", "sub/checks.yaml"]);
    assert_eq!(code(&out), 3);
    assert!(stderr(&out).contains("m.setup.yaml"), "{}", stderr(&out));
}
