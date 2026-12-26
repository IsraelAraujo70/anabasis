//! `pair`, `mutant` and `run --name` with a file of `test(...)`: the wallet of the examples with a
//! planted defect, in TypeScript and in YAML, has to end the same way in both.

#[path = "support/cli.rs"]
mod cli;
#[path = "support/ports.rs"]
mod ports;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cli::{ANABASIS_BIN, git_commit_all, git_ok, repo_root, run_cli};
use serde_json::Value;

const ONCE: &str = "    if self.status[tx] != \"NONE\":\n                return 409, {\"error\": \"transaction already opened\"";

const TESTS: &str = "import { expect, file, form, POST, service, setup, test } from 'anabasis'

service('wallet')
setup('balance.yaml')

const open = (tx: string) => POST('/tx/open', { tx })

test('a transaction opens once', async () => {
  expect(await open('t1')).toAnswer(200, { available: 5 })
  expect(await open('t1')).toAnswer(409)
})

test('what was not opened is not approved', async () => {
  expect(await POST('/tx/approve', { tx: 't1' })).toAnswer(409)
})

test('a photo is not a transaction', async () => {
  expect(await POST('/nothing', form({ photo: file('tests/photo.txt') }))).toAnswer(400)
})
";

/// The same three, one file each.
const YAML: [(&str, &str); 3] = [
    (
        "opens",
        "  - { type: http, name: asks, role: proof, service: wallet, method: POST, path: /tx/open, body: { tx: t1 },
      expect: { status: 200, body: [{ path: available, equals: 5 }] } }
  - { type: http, name: asks, role: proof, service: wallet, method: POST, path: /tx/open, body: { tx: t1 },
      expect: { status: 409 } }
",
    ),
    (
        "approves",
        "  - { type: http, name: asks, role: proof, service: wallet, method: POST, path: /tx/approve, body: { tx: t1 },
      expect: { status: 409 } }
",
    ),
    (
        "photo",
        "  - { type: http, name: asks, role: proof, service: wallet, method: POST, path: /nothing,
      multipart: [{ field: photo, file: tests/photo.txt }], expect: { status: 400 } }
",
    ),
];

struct Wallet {
    root: tempfile::TempDir,
    config: PathBuf,
    before: String,
    after: String,
}

impl Wallet {
    /// A repository whose first commit has the defect and no test at all, and whose second has the
    /// fix, the tests and what they read.
    fn new() -> Wallet {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("wallet");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        git_ok(&repo, &["config", "core.autocrlf", "false"]);
        let good = std::fs::read_to_string(repo_root().join("examples/python-wallet/server.py"));
        let good = good.unwrap().replace("\r\n", "\n");
        std::fs::write(repo.join("server.py"), defect(&good)).unwrap();
        let before = git_commit_all(&repo, "a transaction opens twice");

        std::fs::write(repo.join("server.py"), &good).unwrap();
        let tests = repo.join("tests");
        std::fs::create_dir_all(tests.join("yaml")).unwrap();
        std::fs::write(tests.join("wallet.ts"), TESTS).unwrap();
        std::fs::write(tests.join("photo.txt"), "photo").unwrap();
        let balance = "requires:\n  env: { WALLET_BALANCE: '9' }\n";
        std::fs::write(tests.join("balance.yaml"), balance).unwrap();
        for (id, steps) in YAML {
            let text = format!("id: {id}\ntitle: {id}\nsource: test\n{balance}steps:\n{steps}");
            std::fs::write(tests.join(format!("yaml/{id}.yaml")), text).unwrap();
        }
        let after = git_commit_all(&repo, "a transaction opens once");

        let (port, providers) = ports::slot_ports();
        let config = root.path().join("anabasis.yaml");
        let text = format!(
            "version: 2\nrepo: ./wallet\nworkdir: .anabasis\nservices:\n  wallet:\n    \
             start: 'python3 server.py --port {{{{services.wallet.port}}}}'\n    port: {port}\n    \
             healthcheck: {{ path: /health, status: 200, timeout_s: 6 }}\n\
             providers: {{ port_base: {providers}, max_per_run: 1 }}\n\
             slots: {{ default: 1, max: 1, port_offset: {{ base: 20, step: 10 }} }}\n"
        );
        std::fs::write(&config, text).unwrap();
        Wallet {
            root,
            config,
            before,
            after,
        }
    }

    fn path(&self, name: &str) -> String {
        let path = self.root.path().join("wallet/tests").join(name);
        path.to_string_lossy().into_owned()
    }

    fn run(&self, args: &[&str]) -> (i32, Value, String) {
        let (code, _, json, says) = run_cli(&self.config, args);
        (code, json, says)
    }

    fn pair(&self, spec: &str, more: &[&str]) -> (i32, Value, String) {
        let spec = self.path(spec);
        let mut args = vec!["pair", &spec, "--before", &self.before];
        args.extend(["--after", &self.after]);
        args.extend(more);
        self.run(&args)
    }

    /// A patch over the fixed commit, as `git diff` writes it.
    fn patch(&self, name: &str, file: &str, change: impl Fn(&str) -> String) -> String {
        let repo = self.root.path().join("wallet");
        let (file, dir) = (repo.join(file), self.root.path().join("mutants"));
        let good = std::fs::read_to_string(&file).unwrap();
        let bad = change(&good);
        assert_ne!(good, bad, "{name} changes nothing");
        std::fs::write(&file, bad).unwrap();
        let diff = git_ok(&repo, &["diff"]);
        std::fs::write(&file, good).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let patch = dir.join(name);
        std::fs::write(&patch, format!("{diff}\n")).unwrap();
        patch.to_string_lossy().into_owned()
    }
}

fn defect(server: &str) -> String {
    let bad = ONCE.replace("self.status[tx] != \"NONE\"", "False");
    assert_eq!(server.matches(ONCE).count(), 1);
    server.replace(ONCE, &bad)
}

fn outcomes(pair: &Value) -> Vec<String> {
    let runs = pair["runs"].as_array().unwrap_or_else(|| panic!("{pair}"));
    let one = |r: &Value| format!("{} {}", r["side"], r["outcome"]).replace('"', "");
    runs.iter().map(one).collect()
}

fn found(mutants: &Value) -> Vec<(String, String)> {
    let all = mutants["mutants"].as_array();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let all = all.unwrap_or_else(|| panic!("{mutants}")).iter();
    all.map(|m| (text(&m["name"]), text(&m["classification"])))
        .collect()
}

/// The commit before has neither the tests nor the `setup` that they read: both come from where the
/// person is, as a YAML does, and are the same on the two sides.
#[test]
fn pair_with_a_test_ends_as_with_its_yaml() {
    let w = Wallet::new();
    let (code, ts, says) = w.pair("wallet.ts", &["--name", "*opens-once"]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(ts["verdict"], "Valid");
    assert_eq!(ts["spec_id"], "wallet.a-transaction-opens-once");
    let (code, yaml, says) = w.pair("yaml/opens.yaml", &[]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(outcomes(&ts), outcomes(&yaml));

    // The commit before gets what the `setup` says too: without it, this balance would be 6.
    let head = TESTS.split("test('a transaction").next().unwrap();
    let balance = "test('balance', async () => {
  expect(await open('t1')).toAnswer(200, { available: 5 })
})
";
    std::fs::write(w.path("balance.ts"), format!("{head}{balance}")).unwrap();
    let (_, pair, says) = w.pair("balance.ts", &[]);
    assert_eq!(pair["verdict"], "DoesNotFailBefore", "{says}");

    // One that does not see the defect.
    let (code, ts, says) = w.pair("wallet.ts", &["--name", "*not-approved"]);
    assert_eq!(code, 1, "{says}");
    assert_eq!(ts["verdict"], "DoesNotFailBefore");
    let (code, yaml, _) = w.pair("yaml/approves.yaml", &[]);
    assert_eq!((code, outcomes(&ts)), (1, outcomes(&yaml)));
}

/// A file that a request sends comes from the commit, in a test and in a YAML. When it is not
/// there, nothing was proved.
#[test]
fn pair_with_a_file_that_the_commit_does_not_have_is_inconclusive() {
    let w = Wallet::new();
    let (code, ts, says) = w.pair("wallet.ts", &["--name", "*photo*"]);
    assert_eq!(code, 2, "{says}");
    let (code, yaml, says) = w.pair("yaml/photo.yaml", &[]);
    assert_eq!(code, 2, "{says}");
    assert_eq!(outcomes(&ts), outcomes(&yaml));
    assert_eq!(outcomes(&ts)[0], "before inconclusive");
}

#[test]
fn pair_takes_one_test() {
    let w = Wallet::new();
    let id = "wallet.a-transaction-opens-once  (a transaction opens once)";
    for (more, why) in [
        (vec![], "there are 3 tests in"),
        (vec!["--name", "*not*"], "matches 2 tests of"),
        (
            vec!["--name", "a transaction opens once"],
            "matches no test",
        ),
    ] {
        let (code, _, says) = w.pair("wallet.ts", &more);
        assert_eq!(code, 3, "{says}");
        assert!(says.contains(why), "{says}");
        assert_eq!(says.contains(id), !why.contains('2'), "{says}");
    }
    let (code, _, says) = w.pair("yaml/opens.yaml", &["--name", "opens"]);
    assert_eq!(code, 3, "{says}");
    assert!(says.contains("needs a file of tests"), "{says}");

    // One test alone needs no name.
    let one = TESTS.split("test('what").next().unwrap();
    std::fs::write(w.path("one.ts"), one).unwrap();
    let (code, pair, says) = w.pair("one.ts", &[]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(pair["spec_id"], "one");
}

/// A patch cannot reach the tests, which were read before it: one that breaks them kills nothing.
#[test]
fn mutant_with_a_file_of_tests_ends_as_with_a_folder_of_yaml() {
    let w = Wallet::new();
    w.patch("1-opens-twice.diff", "server.py", defect);
    w.patch("2-breaks-the-tests.diff", "tests/wallet.ts", |s| {
        s.replace("test('a transaction opens once', async () => {", "test(((")
    });
    let mutants = w.root.path().join("mutants");
    let mutants = mutants.to_str().unwrap();
    let (code, ts, says) = w.run(&["mutant", &w.path("wallet.ts"), "--mutant", mutants]);
    assert_eq!(code, 1, "{says}");
    let (code, yaml, says) = w.run(&["mutant", &w.path("yaml"), "--mutant", mutants]);
    assert_eq!(code, 1, "{says}");
    assert_eq!(found(&ts), found(&yaml));
    let ends: Vec<String> = found(&ts).into_iter().map(|(_, how)| how).collect();
    assert_eq!(ends, ["KilledByConcreteOnly", "Survived"]);
    assert_eq!(ts["spec_ids"].as_array().unwrap().len(), 3);
    assert_eq!(ts["out_of"], Value::Null);
}

/// A mutant is killed only by an answer that is wrong, and a service that does not start gives none.
#[test]
fn a_mutant_that_does_not_start_is_not_killed() {
    let w = Wallet::new();
    let patch = w.patch("does-not-start.diff", "server.py", |s| {
        s.replace("def main() -> None:", "def main() -> None")
    });
    let file = w.path("wallet.ts");
    let args = ["mutant", &file, "--mutant", &patch, "--name", "*opens-once"];
    let (code, ts, says) = w.run(&args);
    assert_eq!(code, 2, "{says}");
    assert_eq!(found(&ts)[0].1, "Inconclusive");
    let (code, yaml, says) = w.run(&["mutant", &w.path("yaml/opens.yaml"), "--mutant", &patch]);
    assert_eq!(
        (code, &yaml["verdict"]),
        (2, &"Inconclusive".into()),
        "{says}"
    );
}

#[test]
fn mutant_with_some_tests_of_a_file_says_that_it_was_some() {
    let w = Wallet::new();
    let patch = w.patch("opens-twice.diff", "server.py", defect);
    let file = w.path("wallet.ts");
    let mutant = |name: &str| {
        w.run(&[
            "mutant",
            &file,
            "--mutant",
            &patch,
            "--name",
            name,
            "--min-score",
            "100",
        ])
    };
    let (code, report, says) = mutant("*opens-once");
    assert_eq!(code, 0, "{says}");
    assert_eq!(
        (&report["out_of"], &report["verdict"]),
        (&3.into(), &"Pass".into())
    );
    assert!(says.contains("only 1 of the 3 of the file"), "{says}");
    let suite = report["json_path"].as_str().unwrap();
    let out = w.root.path().join("proof");
    let args = ["pr-proof", "--mutant-suite", suite, "--out"];
    let (code, _, says) = w.run(&[&args[..], &[out.to_str().unwrap()]].concat());
    assert_eq!(code, 0, "{says}");
    let proof = std::fs::read_to_string(out.join("pr-proof.md")).unwrap();
    assert!(
        proof.contains("2 tests of the file were left out"),
        "{proof}"
    );

    // One test and one patch give the scores too.
    let one = TESTS.split("test('what").next().unwrap();
    std::fs::write(w.path("one.ts"), one).unwrap();
    let (code, one, says) = w.run(&["mutant", &w.path("one.ts"), "--mutant", &patch]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(
        (&one["spec_id"], &one["total_mutants"]),
        (&"one".into(), &1.into())
    );

    let (code, report, says) = mutant("*not-approved");
    assert_eq!(code, 1, "{says}");
    assert_eq!(found(&report)[0].1, "Survived");
    let (code, _, says) = mutant("nothing");
    assert_eq!(code, 3, "{says}");
    assert!(says.contains("matches no test"), "{says}");
    for spec in ["yaml", "yaml/opens.yaml"] {
        let args = [
            "mutant",
            &w.path(spec),
            "--mutant",
            &patch,
            "--name",
            "opens",
        ];
        let (code, _, says) = w.run(&args);
        assert_eq!(code, 3, "{says}");
        assert!(says.contains("needs a file of tests"), "{says}");
    }
}

/// A folder may have YAML and files of tests.
#[test]
fn mutant_with_a_folder_takes_both() {
    let w = Wallet::new();
    let patch = w.patch("opens-twice.diff", "server.py", defect);
    let both = w.root.path().join("both");
    std::fs::create_dir(&both).unwrap();
    std::fs::copy(w.path("yaml/approves.yaml"), both.join("approves.yaml")).unwrap();
    // The setup is not a spec, so it is beside the folder and not in it.
    std::fs::copy(w.path("balance.yaml"), w.root.path().join("balance.yaml")).unwrap();
    let text = TESTS.replace("setup('balance.yaml')", "setup('../balance.yaml')");
    std::fs::write(both.join("wallet.ts"), text).unwrap();
    let args = ["mutant", both.to_str().unwrap(), "--mutant", &patch];
    let (code, report, says) = w.run(&args);
    assert_eq!(code, 0, "{says}");
    assert_eq!(report["spec_ids"].as_array().unwrap().len(), 4, "{report}");
    assert_eq!(found(&report)[0].1, "KilledByConcreteOnly");
}

#[test]
fn run_with_a_name_makes_only_those_tests_and_says_so() {
    let w = Wallet::new();
    let file = w.path("wallet.ts");
    let (code, report, says) = w.run(&["run", &file, "--name", "*opens-once"]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(
        (&report["total"], &report["out_of"]),
        (&1.into(), &3.into())
    );
    assert!(says.contains("Only 1 of the 3 tests of the file"), "{says}");

    // The report of a pull request does not hide it either.
    let suite = Path::new(report["out_dir"].as_str().unwrap()).join("suite.json");
    let args = ["pr-proof", "--suite", suite.to_str().unwrap(), "--out"];
    let out = w.root.path().join("proof");
    let (code, _, says) = w.run(&[&args[..], &[out.to_str().unwrap()]].concat());
    assert_eq!(code, 0, "{says}");
    let proof =
        std::fs::read_to_string(out.join("pr-proof.md")).unwrap_or_else(|_| panic!("{says}"));
    assert!(
        proof.contains("only 1 of the 3 tests of the file"),
        "{proof}"
    );

    let (code, report, says) = w.run(&["run", &file, "--name", "*not*", "--list"]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(report["total"], 2);

    // Every name has to find something, and one that finds them all left nothing out.
    let args = ["run", &file, "--name", "*", "--name", "nothing"];
    let (code, _, says) = w.run(&args);
    assert_eq!(code, 3, "{says}");
    assert!(says.contains("--name 'nothing' matches no test"), "{says}");
    let (code, report, says) = w.run(&["run", &file, "--name", "*"]);
    assert_eq!(code, 0, "{says}");
    assert_eq!(
        (&report["total"], &report["out_of"]),
        (&3.into(), &Value::Null)
    );

    // A tag does not hide a name that it leaves without a test, nor that part was left out.
    let tagged = TESTS.replace("once', async", "once', { tags: ['smoke'] }, async");
    std::fs::write(w.path("tagged.ts"), tagged).unwrap();
    let tagged = w.path("tagged.ts");
    let run = ["run", &tagged, "--tag", "smoke", "--name"];
    let (code, report, says) = w.run(&[&run[..], &["*"]].concat());
    assert_eq!(code, 0, "{says}");
    assert_eq!(
        (&report["total"], &report["out_of"]),
        (&1.into(), &3.into())
    );
    let (code, _, says) = w.run(&[&run[..], &["*once", "--name", "*photo*"]].concat());
    assert_eq!(code, 3, "{says}");
    assert!(says.contains("with these tags"), "{says}");

    let (code, _, says) = w.run(&["run", &w.path("yaml/opens.yaml"), "--name", "opens"]);
    assert_eq!(code, 3, "{says}");
    assert!(
        says.contains("needs a flow file or a file of tests"),
        "{says}"
    );
    let (code, _, says) = w.run(&["run", &w.path("yaml"), "--name", "opens"]);
    assert_eq!(code, 3, "{says}");
    assert!(
        says.contains("needs a flow file or a file of tests"),
        "{says}"
    );
}

#[test]
fn explore_and_replay_say_that_it_is_a_file_of_tests() {
    let w = Wallet::new();
    let file = w.path("wallet.ts");
    let map = w.path("balance.yaml");
    for args in [
        vec!["explore", "--spec", &file, "--map", &map],
        vec!["explore", "--spec", &file, "--map", &map, "--dry-run"],
        vec!["explore", "--spec", "tests/wallet.ts", "--map", &map],
        vec!["replay", &file],
    ] {
        let (code, _, says) = w.run(&args);
        assert_eq!(code, 3, "{says}");
        assert!(says.contains("is a file of tests"), "{says}");
    }
}

#[test]
fn the_mcp_tool_takes_the_name_of_the_test() {
    let w = Wallet::new();
    let call = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "anabasis_pair",
        "arguments": { "spec": w.path("wallet.ts"), "name": "*opens-once", "config": w.config,
                       "before": w.before, "after": w.after },
    } });
    let mut mcp = Command::new(ANABASIS_BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(mcp.stdin.take().unwrap(), "{call}").unwrap();
    let out = mcp.wait_with_output().unwrap();
    let says = String::from_utf8_lossy(&out.stdout);
    assert!(says.contains("wallet.a-transaction-opens-once"), "{says}");
    assert!(says.contains("Valid"), "{says}");
}
