//! End-to-end tests of `anabasis check` on flow files, through the real binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/flow")
}

/// A project with these files, given as (path, text).
fn project(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn check(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .arg("check")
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

/// The file that the wallet of the examples needs beside it.
const WALLET_SETUP: (&str, &str) = ("wallet.setup.yaml", "requires: {}");

const COUNTER: &str = "import { flow, never, one, POST } from 'anabasis'
const w = one('W', { n: 0 })
flow('add', async () => {
  await POST('/add')
  w.n += 1
})
never('below zero', () => w.n < 0)
";

/// `prototype.json` has what the prototype of the format found in these files:
/// the verdict, the rule and the number of states of each check, in order.
#[test]
fn every_file_gives_what_the_prototype_gave() {
    let text = std::fs::read_to_string(fixtures().join("prototype.json")).unwrap();
    let recorded: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(fixtures())
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .filter(|f| f.ends_with(".ts"))
        .collect();
    files.sort();
    assert!(
        files.iter().eq(recorded.keys()),
        "every file has its results"
    );
    for (file, expected) in &recorded {
        let text = std::fs::read_to_string(fixtures().join(file)).unwrap();
        let dir = project(&[(file, &text)]);
        let report = json(&check(dir.path(), &[file]));
        // The names of the rules in the model are not the same in the two.
        let sentence = |c: &Value| match c["flow"]["story"]["never"].as_str() {
            Some(s) => Value::from(s),
            None if c["actual"]["verdict"] == "violates" => c["flow"]["breaks"].clone(),
            None => Value::Null,
        };
        let found: Vec<Value> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            // The prototype did not look at them.
            .filter(|c| c["flow"]["scenario"].is_null())
            .map(|c| {
                serde_json::json!({
                    "mutant": c["flow"]["mutant"]["text"],
                    "verdict": c["actual"]["verdict"],
                    "breaks": sentence(c),
                    "states": c["distinct_states"],
                })
            })
            .collect();
        assert_eq!(&Value::from(found), expected, "{file}");
    }
}

/// The example has its mutant outside the flows (`swap`), and the prototype's
/// file has it inside. Both are the wallet of `WalletLedger.tla`.
#[test]
fn the_wallet_has_the_states_of_the_model_written_by_hand() {
    let wallet = root().join("examples/python-wallet");
    let flow = std::fs::read_to_string(wallet.join("anabasis/flows/wallet.ts")).unwrap();
    // The example starts with less money, so that its guard has something to refuse.
    let same_money = flow.replace("opening = 7", "opening = 10");
    let same_money = same_money.replace("() => true)", "() => true), swap(opening, 5)");
    let dir = project(&[("wallet.ts", &same_money), WALLET_SETUP]);
    let out = check(dir.path(), &["wallet.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let flow = json(&out);
    let by_hand = json(&check(&wallet, &["WalletLedger.tla"]));
    assert_eq!(by_hand["checks"][0]["distinct_states"], 25);
    assert_eq!(flow["checks"][0]["distinct_states"], 25);
    assert_eq!(flow["checks"][1]["flow"]["breaks"], "negative balance");
    assert_eq!(flow["checks"][1]["distinct_states"], 4);
}

#[test]
fn a_violation_is_told_with_the_lines_of_the_file() {
    let text = std::fs::read_to_string(fixtures().join("below-zero.ts")).unwrap();
    let dir = project(&[("anabasis/flows/below-zero.ts", &text)]);
    let file = "anabasis/flows/below-zero.ts";
    let out = check(dir.path(), &[file]);
    assert_eq!(code(&out), 1);
    let told = stderr(&out);
    for line in [
        format!("{file}:11  never('below zero') happens in 2 steps:"),
        format!("  2. {file}:7  'withdraw'  await POST('/withdraw', {{ amount: 3 }})"),
        "       account.balance: 2 -> -1   (line 8)".into(),
    ] {
        assert!(told.contains(&line), "wanted: {line}\n{told}");
    }
    let story = &json(&out)["checks"][0]["flow"]["story"];
    assert_eq!(story["line"], 11);
    assert_eq!(story["steps"][1]["changes"][0]["lines"][0], 8);
}

#[test]
fn the_generated_model_is_there_to_see_and_gives_the_same_answer() {
    let wallet = std::fs::read_to_string(fixtures().join("wallet.ts")).unwrap();
    let dir = project(&[("anabasis/flows/wallet.ts", &wallet)]);
    let out = check(dir.path(), &["anabasis/flows/wallet.ts"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let dist = dir.path().join("anabasis/.dist");
    assert_eq!(
        std::fs::read_to_string(dist.join(".gitignore")).unwrap(),
        "*\n"
    );
    let manifest = dist.join("wallet/checks.yaml");
    let again = check(dir.path(), &["--manifest", manifest.to_str().unwrap()]);
    assert_eq!(code(&again), 0, "{}", stderr(&again));
    for (a, b) in [(0, 25), (1, 4)] {
        assert_eq!(json(&again)["checks"][a]["distinct_states"], b);
    }
    // A mutant that left the file leaves nothing behind.
    let without = COUNTER.replace("n += 1", "n = 1");
    std::fs::write(dir.path().join("anabasis/flows/wallet.ts"), without).unwrap();
    assert_eq!(code(&check(dir.path(), &["anabasis/flows/wallet.ts"])), 0);
    let cfgs = std::fs::read_dir(dist.join("wallet")).unwrap();
    assert_eq!(
        cfgs.count(),
        3,
        "the model, one configuration and the manifest"
    );
}

#[test]
fn a_file_may_have_the_name_of_a_module_of_tla() {
    let dir = project(&[("integers.ts", COUNTER)]);
    let out = check(dir.path(), &["integers.ts", "--max-states", "50"]);
    assert_eq!(code(&out), 2, "{}", stderr(&out));
}

#[test]
fn a_counter_without_a_limit_stops_and_says_which_field_grows() {
    let dir = project(&[("counter.ts", COUNTER)]);
    for (flag, value, budget) in [
        ("--max-states", "2000", "max_states"),
        ("--max-memory-mb", "1", "max_memory"),
    ] {
        let out = check(dir.path(), &["counter.ts", flag, value]);
        assert_eq!(code(&out), 2, "{}", stderr(&out));
        let report = json(&out);
        let item = &report["checks"][0];
        assert_eq!(item["actual"]["budget"], budget);
        assert_eq!(item["flow"]["growth"]["what"], "w.n");
        assert_eq!(item["flow"]["growth"]["lines"], serde_json::json!([5]));
        let message = item["message"].as_str().unwrap();
        assert!(message.contains("`w.n` grows"), "{message}");
    }
}

#[test]
fn a_file_says_how_far_to_search_it() {
    let small = |limit: &str| {
        format!(
            "{}\nlimits({{ {limit} }})\n",
            COUNTER.replace("import { ", "import { limits, ")
        )
    };
    let budget = |dir: &TempDir, args: &[&str]| {
        let out = check(dir.path(), args);
        assert_eq!(code(&out), 2, "{}", stderr(&out));
        let item = json(&out)["checks"][0].clone();
        (
            item["actual"]["budget"].clone(),
            item["distinct_states"].as_u64(),
        )
    };
    let dir = project(&[("counter.ts", &small("states: 3_000"))]);
    let (by, file) = budget(&dir, &["counter.ts"]);
    assert_eq!(by, "max_states");
    // A flag lowers it, and does not raise it.
    let (_, lower) = budget(&dir, &["counter.ts", "--max-states", "1000"]);
    let (_, higher) = budget(&dir, &["counter.ts", "--max-states", "900000"]);
    assert!(
        lower < file && higher == file,
        "{lower:?} {file:?} {higher:?}"
    );
    // The manifest goes before it.
    let checks = "version: 1\ndefaults: { max_states: 6000 }\nchecks: [{ name: counter, spec: counter.ts }]\n";
    std::fs::write(dir.path().join("checks.yaml"), checks).unwrap();
    let (_, manifest) = budget(&dir, &["--manifest", "checks.yaml"]);
    assert!(manifest > file, "{manifest:?} {file:?}");

    let dir = project(&[("counter.ts", &small("memoryMb: 1"))]);
    assert_eq!(budget(&dir, &["counter.ts"]).0, "max_memory");
}

#[test]
fn a_file_that_cannot_be_read_says_its_line_and_exits_three() {
    let typo = COUNTER.replace("w.n += 1", "w.count += 1");
    let dir = project(&[("counter.ts", &typo), ("ok.ts", COUNTER)]);
    let out = check(dir.path(), &["counter.ts"]);
    assert_eq!(code(&out), 3);
    let told = stderr(&out);
    assert!(
        told.contains("counter.ts:5:3  `w` has no field `count`. It has n\n    w.count += 1"),
        "{told}"
    );
    for args in [
        vec!["ok.ts", "--cfg", "ok.cfg"],
        vec!["ok.ts", "--deadlock"],
        vec!["ok.ts", "--max-memory-mb", "0"],
        vec!["missing.ts"],
        vec!["ok.js"],
    ] {
        assert_eq!(code(&check(dir.path(), &args)), 3, "{args:?}");
    }
}

#[test]
fn a_manifest_takes_flow_files_and_models_together() {
    let read = |p: &str| std::fs::read_to_string(root().join("examples/python-wallet").join(p));
    let manifest = "version: 1
checks:
  - { name: ledger, spec: Ledger.tla, expect: pass, tags: [hand] }
  - { name: wallet, spec: flows/wallet.ts, tags: [flows] }
  - { name: broken, spec: flows/broken.ts, tags: [broken] }
";
    let dir = project(&[
        (
            "Ledger.tla",
            &read("WalletLedger.tla")
                .unwrap()
                .replace("WalletLedger", "Ledger"),
        ),
        ("Ledger.cfg", &read("WalletLedger.cfg").unwrap()),
        (
            "flows/wallet.ts",
            &read("anabasis/flows/wallet.ts").unwrap(),
        ),
        ("flows/wallet.setup.yaml", WALLET_SETUP.1),
        ("flows/broken.ts", "const x = 1"),
        ("checks.yaml", manifest),
    ]);
    let run = |extra: &[&str]| {
        let mut args = vec!["--manifest", "checks.yaml"];
        args.extend(extra);
        check(dir.path(), &args)
    };
    let names = |out: &Output| -> Vec<String> {
        let report = json(out);
        let checks = report["checks"].as_array().unwrap();
        let name = |c: &Value| c["name"].as_str().unwrap().to_string();
        checks.iter().map(name).collect()
    };
    let mutant = "wallet.debit_without_looking_at_the_balance";
    // One that cannot be read does not keep the others from running.
    let all = run(&[]);
    assert_eq!(code(&all), 3);
    let scenario = "wallet.open_and_approve";
    assert_eq!(names(&all)[..4], ["ledger", "wallet", mutant, scenario]);
    assert_eq!(names(&all).last().unwrap(), "broken");
    assert_eq!(json(&all)["ok"], 7);
    let good = run(&["--exclude-tag", "broken"]);
    assert_eq!(code(&good), 0, "{}", stderr(&good));
    assert_eq!(names(&run(&["--tag", "flows"]))[..2], ["wallet", mutant]);
    assert_eq!(
        names(&run(&["--dir", "flows", "--name", "wallet*"])).len(),
        6
    );

    for (from, to, says) in [
        (
            "tags: [flows]",
            "expect: pass",
            "`expect` is not for a flow file",
        ),
        (
            "tags: [flows]",
            "cfg: a.cfg",
            "`cfg` is not for a flow file",
        ),
        ("expect: pass, ", "", "`expect` is missing"),
    ] {
        std::fs::write(dir.path().join("checks.yaml"), manifest.replace(from, to)).unwrap();
        let out = run(&[]);
        assert_eq!(code(&out), 3);
        assert!(stderr(&out).contains(says), "{}", stderr(&out));
    }
}

#[test]
fn some_checks_of_a_flow_file_run_and_the_report_says_that_the_others_did_not() {
    let path = root().join("examples/python-wallet/anabasis/flows/wallet.ts");
    let wallet = std::fs::read_to_string(path).unwrap();
    let dir = project(&[
        ("wallet.ts", &wallet),
        WALLET_SETUP,
        ("bad.ts", "const x = 1"),
    ]);
    let names = |out: &Output| -> Vec<String> {
        let report = json(out);
        let checks = report["checks"].as_array().unwrap().iter();
        checks.map(|c| c["name"].as_str().unwrap().into()).collect()
    };
    let all = check(dir.path(), &["wallet.ts"]);
    assert_eq!(names(&all).len(), 6);
    assert!(json(&all)["out_of"].is_null());
    assert!(stderr(&all).contains("PASS (every check as expected)"));

    let one = check(dir.path(), &["wallet.ts", "--name", "*looking_at*"]);
    assert_eq!(code(&one), 0, "{}", stderr(&one));
    assert_eq!(names(&one), ["wallet.debit_without_looking_at_the_balance"]);
    assert_eq!(
        (&json(&one)["total"], &json(&one)["out_of"]),
        (&1.into(), &6.into())
    );
    assert!(stderr(&one).contains("PASS (only 1 of 6 checks ran)"));
    assert!(stderr(&one).contains("| Checks | 1 of 6 |"));

    let mut both = names(&check(dir.path(), &["wallet.ts", "--shard", "1/2"]));
    assert_eq!(both.len(), 3);
    both.extend(names(&check(dir.path(), &["wallet.ts", "--shard", "2/2"])));
    both.sort();
    let mut every = names(&all);
    every.sort();
    assert_eq!(both, every);

    for (args, says) in [
        (["wallet.ts", "--name", "nobody"], "matches no check"),
        (["wallet.ts", "--tag", "a"], "need --manifest"),
        // Why the file cannot be read, and not that it has no such name.
        (["bad.ts", "--name", "nobody"], "there is no `never`"),
    ] {
        let out = check(dir.path(), &args);
        assert_eq!(code(&out), 3, "{args:?}");
        assert!(stderr(&out).contains(says), "{args:?}: {}", stderr(&out));
    }
}

/// Someone takes a guard out, and everything has to stop being green.
#[test]
fn a_guard_that_is_taken_out_is_missed() {
    let path = root().join("examples/python-wallet/anabasis/flows/wallet.ts");
    let wallet = std::fs::read_to_string(path).unwrap();
    let run = |text: &str| {
        let dir = project(&[("wallet.ts", text), WALLET_SETUP]);
        check(dir.path(), &["wallet.ts"])
    };
    let whole = run(&wallet);
    assert_eq!(code(&whole), 0);
    assert!(json(&whole)["checks"][0]["flow"]["warnings"].is_null());

    let guard = "  if (!enoughMoney()) return refused()\n";
    let without = wallet.replace(guard, "");
    assert_ne!(without, wallet);
    let out = run(&without);
    assert_eq!(code(&out), 3);
    assert!(stderr(&out).contains("nothing uses `enoughMoney`"));
    // Without the mutant too, the rule itself is broken.
    let line = wallet.lines().find(|l| l.starts_with("mutant(")).unwrap();
    let out = run(&without.replace(line, ""));
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("never('negative balance') happens in 2 steps"));

    // With money for both, the guard has nothing to do, and the mutant needs other data.
    let loose = wallet.replace("opening = 7", "opening = 10");
    let loose = loose.replace("() => true)", "() => true), swap(opening, 5)");
    let out = run(&loose);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    let warnings = &report["checks"][0]["flow"]["warnings"];
    let text = warnings[0]["text"].as_str().unwrap();
    assert!(
        text.contains("never refuses") && text.contains("enoughMoney"),
        "{text}"
    );
    assert_eq!(warnings.as_array().unwrap().len(), 1);

    // Those data alone break a design without the guard, so the mutant shows nothing.
    let useless = loose.replace(
        guard,
        "  if (!enoughMoney() && tx.debits > 5) return refused()\n",
    );
    let out = run(&useless);
    assert_eq!(code(&out), 1);
    let report = json(&out);
    let mutant = &report["checks"][1];
    assert_eq!(mutant["status"], "unexpected");
    assert!(
        mutant["message"]
            .as_str()
            .unwrap()
            .contains("proves nothing")
    );
    assert_eq!(
        mutant["flow"]["story"]["steps"].as_array().unwrap().len(),
        2
    );
}

/// The rule reads the same data as the start, and a mutant of the rule is not a defect.
#[test]
fn what_a_rule_reads_is_data_of_the_mutant() {
    let head = "import { flow, many, mutant, never, one, POST, refused, swap } from 'anabasis'\n";
    let pay = "const w = one('W', { left: opening, spent: 0 })
const txs = many('Tx', 2, { paid: false })
flow('pay', txs, async (tx) => {
  await POST('/pay', { tx })
  if (tx.paid || w.left < LIMIT) return refused()
  w.left -= 4
  if (!bug) w.spent += 4
  tx.paid = true
})
";
    let files = [
        (
            0,
            "ok",
            format!(
                "const LIMIT = 4\nconst bug = mutant('m', 'lost')\nconst opening = bug ? 5 : 10\n{pay}\
                 never('lost', () => w.left + w.spent !== opening)\n"
            ),
        ),
        // The limit of the flow is the defect, and the function only says how things start.
        (
            0,
            "ok",
            format!(
                "const bug = false\nconst LIMIT = 4\nconst first = () => 10\nconst opening = first()\n{pay}\
                 never('below', () => w.left < 0)\n\
                 mutant('m', 'below', swap(LIMIT, 0), swap(first, () => 5))\n"
            ),
        ),
        // Only the rule is another one.
        (
            1,
            "unexpected",
            format!(
                "const bug = false\nconst LIMIT = 4\nconst opening = 7\n{pay}\
                 never('much', () => w.left < 5 - LIMIT)\nmutant('m', 'much', swap(LIMIT, 1))\n"
            ),
        ),
        // The data alone are too much for the checker, which is not a time limit.
        (
            1,
            "unexpected",
            "const start = 1
const cube = (x: number) => x * x * x
const box = one('Box', { n: start, done: false })
flow('step', async () => {
  await POST('/step')
  if (box.done) return
  box.n = cube(box.n)
  box.done = true
})
never('neg', () => box.n < 0)
mutant('m', 'neg', swap(cube, () => -1), swap(start, 2000000000))
"
            .to_string(),
        ),
    ];
    for (i, (exit, status, text)) in files.iter().enumerate() {
        let dir = project(&[("x.ts", &format!("{head}{text}"))]);
        let out = check(dir.path(), &["x.ts"]);
        assert_eq!(code(&out), *exit, "file {i}: {}", stderr(&out));
        assert_eq!(json(&out)["checks"][1]["status"], *status, "file {i}");
    }
}

/// Two requests at once, a provider and the time between them.
#[test]
fn a_race_is_told_run_by_run_with_what_the_provider_answered() {
    let text = "import { commit, crashes, flow, never, one, oneOf, POST, provider } from 'anabasis'
const order = one('Order', { status: ['NEW', 'PAID'] })
const money = one('Money', { charges: 0 })
const charge = provider('bank', () => {
  money.charges += 1
  return oneOf('paid', 'unknown')
})
flow('pay', async () => {
  await POST('/pay')
  if (order.status !== 'NEW') return
  const answer = await charge()
  if (answer === 'paid') order.status = 'PAID'
})
never('charged twice', () => money.charges > 1)
";
    let dir = project(&[("pay.ts", text)]);
    let out = check(dir.path(), &["pay.ts"]);
    assert_eq!(code(&out), 1);
    let told = stderr(&out);
    assert!(
        told.contains("  1. pay.ts:9  'pay' (run 1)  await POST('/pay')\n"),
        "{told}"
    );
    assert!(
        told.contains(
            "  'pay' (run 2)  const answer = await charge() -> 'paid'\n       money.charges: 1 -> 2   (line 5)"
        ),
        "{told}"
    );
    // The provider does its part and the process dies before the answer.
    let dies = text
        .replace("flow('pay', async", "flow('pay', { atOnce: 1 }, async")
        .replace(
            "money.charges += 1\n  return oneOf('paid', 'unknown')",
            "money.charges += 1\n  return 'paid'",
        )
        .replace("never(", "crashes(1, { duringProvider: true })\nnever(")
        .replace(", oneOf", "");
    let dir = project(&[("pay.ts", &dies)]);
    let out = check(dir.path(), &["pay.ts"]);
    assert_eq!(code(&out), 1);
    let told = stderr(&out);
    assert!(
        told.contains("  2. pay.ts:11  'pay'  the process dies at const answer = await charge()"),
        "{told}"
    );
    assert_eq!(
        json(&out)["checks"][0]["flow"]["story"]["steps"][1]["died"],
        true
    );
}

/// With one run at a time nobody finds the lock taken, so its guard does nothing.
#[test]
fn a_guard_that_waits_for_a_free_place_is_idle() {
    let lock = |runs: &str| {
        let text = format!(
            "import {{ commit, flow, never, one, POST, refused }} from 'anabasis'
const lock = one('Lock', {{ busy: false, inside: 0 }})
flow('work', {{ atOnce: {runs} }}, async () => {{
  await POST('/work')
  if (lock.busy) return refused()
  lock.busy = true
  lock.inside += 1
  await commit()
  lock.busy = false
  lock.inside -= 1
}})
never('two inside', () => lock.inside > 1)
"
        );
        let dir = project(&[("lock.ts", &text)]);
        let out = check(dir.path(), &["lock.ts"]);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        json(&out)["checks"][0]["flow"]["warnings"].clone()
    };
    assert!(lock("2").is_null());
    assert_eq!(lock("1")[0]["line"], 5);
}

const SHOP: &str = "import { answers, commit, expect, flow, never, one, oneOf, POST, provider, refused, regression, scenario, together, until } from 'anabasis'
const order = one('Order', { status: ['NEW', 'PAYING', 'PAID', 'REVIEW'] })
const money = one('Money', { charges: 0 })
const charge = provider('bank', () => {
  const answer = oneOf('paid', 'unknown')
  if (answer === 'paid') money.charges += 1
  return answer
})
const pay = flow('pay', async () => {
  await POST('/pay')
  if (order.status !== 'NEW') return refused()
  order.status = 'PAYING'
  await commit()
  const answer = await charge()
  if (answer === 'paid') order.status = 'PAID'
  else order.status = 'REVIEW'
})
never('charged twice', () => money.charges > 1)
";

/// The report of a shop with this scenario, which begins in line 19.
fn scenario(shop: &str, body: &str) -> (i32, Value) {
    let text = format!("{shop}scenario('s', async () => {{\n{body}\n}})\n");
    let dir = project(&[("shop.ts", &text)]);
    let out = check(dir.path(), &["shop.ts"]);
    (code(&out), json(&out))
}

#[test]
fn a_scenario_has_to_get_to_its_end() {
    for body in [
        "await pay(); await charge.answers('paid'); await until(() => order.status === 'PAID')",
        "await pay(); await charge.called(); expect(order.status).toBe('PAYING')",
        // The second is refused, and that is a step too.
        "await together(pay(), pay()); await charge.answers('paid'); expect(money.charges).toBe(1)",
        "await pay(); await pay(); await charge.answers('unknown'); expect(money.charges).toBe(0)",
        // A call ends with its run.
        "await pay(); expect(order.status).toBeOneOf(['PAID', 'REVIEW'])",
    ] {
        let (code, report) = scenario(SHOP, body);
        assert_eq!(code, 0, "{body}\n{report}");
        assert_eq!(report["checks"][1]["flow"]["scenario"]["text"], "s");
        assert!(report["checks"][0]["flow"]["warnings"].is_null(), "{body}");
    }
    // The line is that of the step it never gets past.
    for (line, body) in [
        (
            21,
            "await pay()\nawait until(() => money.charges > 1)\nexpect(order.status).toBe('PAID')",
        ),
        // Nobody asks the bank before someone pays, nor twice.
        (
            20,
            "await charge.called()\nawait pay()\nexpect(money.charges).toBe(0)",
        ),
        (
            22,
            "await pay()\nawait charge.answers('unknown')\nawait charge.called()",
        ),
        // The provider only says what the scenario makes it say.
        (
            21,
            "await pay()\nawait until(() => order.status === 'PAID')\nawait charge.answers('paid')",
        ),
    ] {
        let (code, report) = scenario(SHOP, body);
        assert_eq!(code, 1, "{body}\n{report}");
        assert_eq!(
            report["checks"][1]["flow"]["stops_at"]["line"], line,
            "{body}"
        );
    }
    let (code, report) = scenario(SHOP, "await pay(); await charge.answers('paid')");
    assert_eq!(code, 0);
    let warning = &report["checks"][0]["flow"]["warnings"][0];
    assert_eq!(warning["line"], 19);
    assert!(
        warning["text"]
            .as_str()
            .unwrap()
            .contains("does not say how it ends")
    );
}

/// `expect` is about every order that gets to its line, and one that finds
/// something else is told, with what it finds.
#[test]
fn an_expect_holds_in_every_order_that_gets_there() {
    // It looks before it saves, so two clicks may both pay.
    let race = SHOP.replace(
        "  if (order.status !== 'NEW') return refused()\n",
        "  const status = order.status; await commit(); if (status !== 'NEW') return\n",
    );
    assert_ne!(race, SHOP);
    let twice = "await together(pay(), pay())\nawait until(() => order.status !== 'NEW')\nexpect(money.charges)";
    let (code, report) = scenario(&race, &format!("{twice}.toBe(1)"));
    assert_eq!(code, 1);
    let item = &report["checks"][1];
    let story = &item["flow"]["story"];
    assert_eq!(story["expect"]["text"], "expect(money.charges).toBe(1)");
    assert_ne!(story["expect"]["found"], "1");
    assert_eq!(story["line"], 22);
    assert!(story["steps"].as_array().unwrap().len() >= 2, "{story}");
    assert!(item["flow"]["stops_at"].is_null());
    // Some order gets there with 1, and that is not enough. Every result is.
    let (_, report) = scenario(&race, &format!("{twice}.toBeOneOf([0, 1, 2])"));
    assert_eq!(report["checks"][1]["status"], "ok", "{report}");

    for (found, line, body) in [
        (
            "0",
            22,
            "await pay()\nawait charge.answers('unknown')\nexpect(money.charges).toBe(1)",
        ),
        // The bank may answer anything when the scenario does not say.
        (
            "'REVIEW'",
            21,
            "await pay()\nexpect(order.status).toBe('PAID')",
        ),
        // What comes after an `until` sees only the orders that it let through.
        (
            "1",
            22,
            "await pay()\nawait until(() => order.status === 'PAID')\nexpect(money.charges).toBe(0)",
        ),
        (
            "'NEW'",
            20,
            "expect(order.status).toBe('PAID')\nawait pay()",
        ),
    ] {
        let (code, report) = scenario(SHOP, body);
        assert_eq!(code, 1, "{body}");
        let story = &report["checks"][1]["flow"]["story"];
        assert_eq!(story["expect"]["found"], found, "{body}\n{report}");
        assert_eq!(story["line"], line, "{body}");
    }
}

/// Time passes only while the scenario waits, and what may go wrong does not.
#[test]
fn a_scenario_does_not_meet_what_its_test_cannot_cause() {
    let late = SHOP
        .replace("import { ", "import { clock, crashes, maybe, ")
        .replace("'REVIEW'] })", "'REVIEW'], late: false })")
        .replace(
            "  order.status = 'PAYING'\n",
            "  if (maybe('the database fails')) return\n  order.status = 'PAYING'\n",
        )
        + "flow('late', async () => { await clock('1 day'); order.late = true })\ncrashes(1)\n";
    let run = |body: &str| scenario(&late, body);
    let paid = "await pay(); await charge.answers('paid'); expect(order.status).toBe('PAID')";
    assert_eq!(run(&format!("{paid}; expect(order.late).toBe(false)")).0, 0);
    assert_eq!(run(&format!("{paid}; await until(() => order.late)")).0, 0);
    // The design has them: its own rules see the day pass and the database fail.
    let (_, report) = run(paid);
    assert!(report["checks"][0]["distinct_states"].as_u64().unwrap() > 10);
}

/// `providers/bank.ts` is data. `check` serves nothing, and says whether it fits.
#[test]
fn what_stands_for_a_provider_is_read_and_has_to_give_its_answers() {
    let bank = "import { on, reply, standsFor } from 'anabasis'
const headers = { bank: 'test', fee: 0.5, note: null }
standsFor('BANK_URL')
on('POST /charges/{order}', {
  paid: reply(201, { ...headers, order: '{order}', items: [1, { amount: '{body.amount}' }] }),
  unknown: reply(503),
})
on('GET /health', reply(200, { ok: true }))
";
    let run = |bank: Option<&str>, more: &str| {
        let shop = format!("{SHOP}answers(charge, 'bank'{more})\n");
        let mut files = vec![("anabasis/flows/shop.ts", shop.as_str())];
        files.extend(bank.map(|b| ("anabasis/providers/bank.ts", b)));
        let dir = project(&files);
        let out = check(dir.path(), &["anabasis/flows/shop.ts"]);
        (code(&out), stderr(&out))
    };
    assert_eq!(run(Some(bank), "").0, 0);
    let modes = ", { paid: 'default', unknown: 'lost' }";
    assert_eq!(run(None, modes).0, 0);
    let without = |from: &str, to: &str| bank.replace(from, to);
    for (bank, more, says) in [
        (None, "", "there is no 'anabasis/providers/bank.ts'"),
        (
            None,
            ", { paid: 'default' }",
            "the mode of 'unknown' is missing",
        ),
        (
            None,
            ", { lost: 'default' }",
            "`charge` answers 'paid', 'unknown', never 'lost'",
        ),
        (Some(without("unknown:", "lost:")), "", "answers 'unknown'"),
        (
            Some(without("reply(503)", "reply(Date.now())")),
            "",
            "bank.ts:6:18",
        ),
        (
            Some(without("standsFor('BANK_URL')", "")),
            "",
            "which variable of the service",
        ),
        (
            Some(without("GET /health", "/health")),
            "",
            "write the route as",
        ),
        (
            Some(without("reply(200", "reply(20")),
            "",
            "a status, from 200 to 599",
        ),
        (
            Some(without("...headers", "...nothing")),
            "",
            "does not declare `nothing`",
        ),
        (
            Some(without("on('GET", "console.log('GET")),
            "",
            "a provider has `const`",
        ),
        (
            Some(without("import {", "import type {")),
            "",
            "import the words",
        ),
        (Some(without("reply, ", "")), "", "import `reply`"),
        (
            Some(without("const headers", "const on")),
            "",
            "already used",
        ),
        (
            Some(without("const headers", "const headers: Any")),
            "",
            "leave the type out",
        ),
        (
            Some(without("standsFor('", "standsFor<string>('")),
            "",
            "a provider has `const`",
        ),
        (
            Some(without("unknown:", "paid:")),
            "",
            "'paid' is here twice",
        ),
        (
            Some(without("items: [1,", "items: [{ a: reply(200) },")),
            "",
            "does not go inside",
        ),
        (
            Some(without("{ ok: true }", "{ ok: reply(200) }")),
            "",
            "does not go inside",
        ),
    ] {
        let (code, told) = run(bank.as_deref(), more);
        assert_eq!(code, 3, "{says}\n{told}");
        assert!(told.contains(says), "wanted: {says}\n{told}");
    }
}

/// An answer may depend on the state, or on a mutant that swaps the provider. The
/// scenario gets the one that it asks for, or does not go on.
#[test]
fn a_provider_answers_what_the_scenario_says_and_nothing_else() {
    let shop = |does: &str| {
        SHOP.replace(
            "const answer = oneOf('paid', 'unknown')\n  if (answer === 'paid') money.charges += 1\n  return answer",
            does,
        )
    };
    let ask = |does: &str, word: &str, status: &str| {
        let body = format!(
            "await pay()\nawait charge.answers('{word}')\nexpect(order.status).toBe('{status}')"
        );
        scenario(&shop(does), &body)
    };
    for does in [
        "if (money.charges === 0) return 'paid'\n  return 'unknown'",
        "return money.charges === 0 ? 'paid' : 'unknown'",
    ] {
        assert_eq!(ask(does, "paid", "PAID").0, 0, "{does}");
        let (code, report) = ask(does, "unknown", "REVIEW");
        assert_eq!(code, 1, "{does}");
        let stops = &report["checks"][1]["flow"]["stops_at"];
        assert!(
            stops["text"]
                .as_str()
                .unwrap()
                .contains("charge.answers('unknown')"),
            "{report}"
        );
    }
    let either = "if (money.charges > 5) return 'unknown'\n  return oneOf('paid', 'unknown')";
    assert_eq!(ask(either, "paid", "PAID").0, 0);
    assert_eq!(ask(either, "unknown", "REVIEW").0, 0);

    // The flow chooses something right after the answer, which is another choice.
    let then = "const answer = await charge()\n  const how = oneOf('a', 'b')\n  if (how === 'b') money.charges += 0\n";
    let depends = shop("return money.charges === 0 ? 'paid' : 'unknown'")
        .replace("const answer = await charge()\n", then);
    let ask = |word: &str| {
        scenario(
            &depends,
            &format!(
                "await pay()\nawait charge.answers('{word}')\nexpect(order.status).toBe('REVIEW')"
            ),
        )
    };
    let (code, report) = ask("unknown");
    assert_eq!(code, 1);
    assert!(
        !report["checks"][1]["flow"]["stops_at"].is_null(),
        "{report}"
    );
    // The story says the answer that was asked for.
    let (_, report) = ask("paid");
    let steps = report["checks"][1]["flow"]["story"]["steps"]
        .as_array()
        .unwrap();
    assert_eq!(steps.last().unwrap()["answer"], "paid", "{report}");

    let swapped = SHOP.replace(", until }", ", until, mutant, swap }")
        + "mutant('m', 'charged twice', swap(charge, () => { money.charges += 2; return 'unknown' }))\n";
    let (code, report) = scenario(
        &swapped,
        "await pay()\nawait charge.answers('paid')\nexpect(order.status).toBe('PAID')",
    );
    assert_eq!(code, 0, "{report}");
}

/// Without time to look for the line, no line is blamed.
#[test]
fn a_search_that_stops_early_blames_no_line() {
    let text =
        "import { commit, flow, many, never, one, POST, scenario, together, until } from 'anabasis'
const rows = many('Row', 9, { n: 0 })
const flag = one('Flag', { done: false })
const work = flow('work', rows, { atOnce: 1 }, async (row) => {
  await POST('/work', { row })
  if (row.n >= 2) return
  row.n += 1
  await commit()
  row.n += 1
  await commit()
})
never('bad', () => flag.done)
scenario('s', async () => {
  await together(work('row1'), work('row2'), work('row3'), work('row4'), work('row5'), work('row6'))
  await until(() => flag.done)
})
";
    let dir = project(&[("work.ts", text)]);
    // The whole path fits, and with the ones that look for the line it does not.
    for limit in ["1", "2", "60"] {
        let out = check(
            dir.path(),
            &["work.ts", "--timeout-s", limit, "--workers", "1"],
        );
        let report = json(&out);
        let stops = &report["checks"][1]["flow"]["stops_at"];
        assert!(stops.is_null() || stops["line"] == 15, "{limit}: {report}");
    }
}

/// A refused call changes no row, and the story still says which it was about.
#[test]
fn a_refused_call_is_told_with_its_row() {
    let text = "import { expect, flow, many, never, POST, refused, scenario } from 'anabasis'
const txs = many('Tx', ['t1', 't2'], { status: ['NONE', 'PAID'] })
const pay = flow('pay', txs, async (tx) => {
  await POST('/pay', { tx })
  if (tx.status !== 'NONE') return refused()
  tx.status = 'PAID'
})
never('bad', () => txs.length > 2 && txs.some((t) => t.status === 'PAID'))
scenario('nobody pays twice in a scenario with a name so long that no manifest would take it, however hard its author insists on it', async () => {
  await pay('t1')
  await pay('t1')
  expect(txs.filter((t) => t.status === 'PAID').length).toBe(2)
})
const next = flow('scenario_1_next', async () => { await POST('/y') })
const nobody = flow('nobody', async () => { await POST('/x') })
scenario('nobody', async () => { await nobody(); await next(); expect(txs.some((t) => t.status === 'PAID')).toBe(false) })
";
    let dir = project(&[("pay.ts", text)]);
    let out = check(dir.path(), &["pay.ts"]);
    assert_eq!(code(&out), 1);
    let told = stderr(&out);
    let line = "  2. pay.ts:4  'pay' t1  await POST('/pay', { tx })  (nothing changes)";
    assert!(told.contains(line), "{told}");
    assert_eq!(json(&out)["checks"][2]["status"], "ok");
    let again = check(dir.path(), &["--manifest", ".dist/pay/checks.yaml"]);
    assert_eq!(code(&again), 1, "{}", stderr(&again));
}

/// A message that fails is tried again, and the last time it goes to the DLQ.
#[test]
fn the_tries_of_a_message_are_told() {
    let text = "import { consumer, finding, flow, many, never, POST, topic } from 'anabasis'
const mails = many('Mail', ['m1', 'm2'], { sent: 0, dead: false })
const asked = topic('mail.asked', mails)
const twice = finding('the retry sends it again', 'sent twice')
flow('ask', mails, { times: 1 }, async (mail) => {
  await POST('/ask', { mail })
  asked.send(mail)
})
consumer(asked, { retries: 1, onDeadLetter: (mail) => { mail.dead = true } }, async (mail) => {
  if (mail.sent === 0 || twice) mail.sent += 1
  throw new Error('the server is down')
})
never('sent twice', () => mails.some((m) => m.sent > 1))
never('lost', () => mails.some((m) => m.dead))
";
    let dir = project(&[("mail.ts", text)]);
    let out = check(dir.path(), &["mail.ts"]);
    assert_eq!(code(&out), 1);
    let report = json(&out);
    let known = &report["checks"][1];
    assert_eq!(known["flow"]["finding"], true);
    assert!(
        known["message"]
            .as_str()
            .unwrap()
            .starts_with("known and still open")
    );
    let steps = &report["checks"][0]["flow"]["story"]["steps"];
    let said = |i: usize| steps[i]["messages"].clone();
    assert_eq!(
        said(0),
        serde_json::json!(["a message about m1 waits in 'mail.asked'"])
    );
    assert_eq!(
        said(1),
        serde_json::json!(["the message about m1 goes to retry 1 of 'mail.asked'"])
    );
    assert_eq!(
        said(2),
        serde_json::json!(["this is retry 1 of the message"])
    );
    assert_eq!(steps[2]["consumer"], true);
    assert_eq!(steps[2]["row"], "m1");
    assert_eq!(steps[2]["changes"][0]["what"], "m1.dead");

    // Once it is fixed, the finding says that it has nothing to show.
    let fixed = text.replace("|| twice", "&& !twice");
    let dir = project(&[("mail.ts", &fixed)]);
    let report = json(&check(dir.path(), &["mail.ts"]));
    let message = report["checks"][1]["message"].as_str().unwrap();
    assert!(
        message.contains("If it was fixed, take it out"),
        "{message}"
    );
}

#[test]
fn a_topic_that_fills_for_ever_is_named() {
    let text = "import { consumer, flow, never, one, POST, topic } from 'anabasis'
const w = one('W', { n: 0 })
const asked = topic('asked')
flow('ask', async () => { await POST('/ask'); asked.send() })
consumer(asked, { retries: 0 }, async () => { w.n = 1 })
never('two', () => w.n > 1)
";
    let dir = project(&[("fill.ts", text)]);
    let out = check(dir.path(), &["fill.ts", "--max-states", "500"]);
    assert_eq!(code(&out), 2);
    let growth = &json(&out)["checks"][0]["flow"]["growth"];
    assert_eq!(growth["what"], "messages in 'asked'");
    assert_eq!(growth["lines"], serde_json::json!([4]));
}

/// The consumers of a scenario work by themselves, so it waits for what they do.
#[test]
fn a_scenario_goes_through_a_queue_and_its_retries() {
    let text = "import { consumer, expect, flow, never, one, oneOf, POST, provider, scenario, topic, until } from 'anabasis'
const order = one('Order', { status: ['NEW', 'PAID', 'DEAD'], tries: 0 })
const asked = topic('asked')
const bank = provider('bank', () => oneOf('paid', 'down'))
const pay = flow('pay', { times: 2 }, async () => { await POST('/pay'); asked.send() })
consumer(asked, { retries: 1, onDeadLetter: () => { order.status = 'DEAD' } }, async () => {
  const answer = await bank()
  order.tries += 1
  if (answer === 'down') throw new Error('down')
  order.status = 'PAID'
})
never('many tries', () => order.tries > 4)
scenario('down once', async () => {
  await pay()
  await bank.answers('down')
  await bank.answers('paid')
  expect(order.status).toBe('PAID')
})
scenario('down twice', async () => {
  await pay()
  await bank.answers('down')
  await bank.answers('down')
  await until(() => order.status === 'DEAD')
  expect(order.tries).toBe(2)
})
scenario('too soon', async () => {
  await pay()
  expect(order.status).toBe('PAID')
})
";
    let dir = project(&[("pay.ts", text)]);
    let out = check(dir.path(), &["pay.ts"]);
    let report = json(&out);
    let status = |i: usize| report["checks"][i]["status"].clone();
    assert_eq!(
        [status(1), status(2), status(3)],
        ["ok", "ok", "unexpected"],
        "{report}"
    );
    // The request ended when the message was sent, and nobody had read it yet.
    assert_eq!(
        report["checks"][3]["flow"]["story"]["expect"]["found"],
        "'NEW'"
    );
}

/// A consumer that sends to its own topic is still about the message it has.
#[test]
fn a_consumer_is_told_with_its_own_row() {
    let text = "import { commit, consumer, flow, many, never, one, POST, topic } from 'anabasis'
const items = many('Item', ['item1', 'item2'], { status: ['NEW', 'DONE'] })
const s = one('S', { bad: false })
const q = topic('q', items)
flow('start', items, { times: 1 }, async (item) => {
  await POST('/start', { item })
  item.status = 'DONE'
  q.send(item)
})
consumer(q, { retries: 0 }, async (item) => {
  await commit()
  for (const other of items) if (other !== item && other.status === 'NEW') { q.send(other); s.bad = true }
})
never('bad', () => s.bad)
";
    let dir = project(&[("own.ts", text)]);
    let report = json(&check(dir.path(), &["own.ts"]));
    let steps = &report["checks"][0]["flow"]["story"]["steps"];
    let rows: Vec<_> = (0..3).map(|i| steps[i]["row"].clone()).collect();
    assert_eq!(rows, ["item1", "item1", "item1"], "{steps}");
}

/// Two counters, so that the search of the design takes long enough to be kept.
const SLOW: &str = "import { flow, mutant, never, one, POST, scenario } from 'anabasis'
const w = one('W', { a: 0, b: 0 })
const tooMuch = mutant('adds too much', 'a is large')
const addA = flow('add a', { times: 1800 }, async () => {
  await POST('/a')
  w.a += tooMuch ? 5000 : 1
})
flow('add b', { times: 1800 }, async () => {
  await POST('/b')
  w.b += 1
})
never('a is large', () => w.a > 1800)
scenario('one', async () => {
  await addA()
})
";

#[test]
fn a_model_that_did_not_change_is_not_searched_again() {
    let dir = project(&[("slow.ts", SLOW)]);
    let kept = dir.path().join("kept");
    let run = |args: &[&str], (name, value): (&str, &str)| {
        let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
            .args(["check", "slow.ts", "--workers", "1"])
            .args(args)
            .current_dir(dir.path())
            .env("ANABASIS_CACHE_DIR", &kept)
            .env("CI", "")
            .env(name, value)
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        out
    };
    let nothing = ("CI", "");
    let searches = kept.join("searches");

    let first = run(&[], nothing);
    assert!(json(&first)["reused"].is_null());
    assert!(!stderr(&first).contains("reuse"), "{}", stderr(&first));
    let entry = std::fs::read_dir(&searches).unwrap().next().unwrap();
    let entry = entry.unwrap().path();

    // A comment moves every line, and the scenario is another one.
    let edited = format!(
        "// a note\n{}",
        SLOW.replace("await addA()", "await addA()\n  await addA()")
    );
    std::fs::write(dir.path().join("slow.ts"), edited).unwrap();
    let again = run(&[], nothing);
    let (report, told) = (json(&again), stderr(&again));
    assert_eq!(report["checks"][0]["searches"]["made"], 0, "{told}");
    assert!(report["checks"][0]["searches"]["reused"].as_u64() > Some(0));
    assert_eq!(report["reused"]["dir"], searches.to_str().unwrap());
    for line in [
        "ok      slow: ",
        "| Reused | ",
        "`--no-reuse` searches again",
        "s, reused)",
    ] {
        assert!(told.contains(line), "wanted: {line}\n{told}");
    }
    let line = |report: &Value| report["checks"][1]["flow"]["mutant"]["line"].clone();
    assert_eq!((line(&json(&first)), line(&report)), (3.into(), 4.into()));

    // Neither used nor written again.
    let written = || std::fs::metadata(&entry).unwrap().modified().unwrap();
    let before = written();
    for (args, env) in [
        (&["--no-reuse"][..], nothing),
        (&[], ("CI", "true")),
        // Another way to search is not the one that the answer is of.
        (&[], ("EVERYSTATE_STEP_CACHE_MB", "32")),
    ] {
        assert!(
            json(&run(args, env))["reused"].is_null(),
            "{args:?} {env:?}"
        );
        assert_eq!(written(), before, "{args:?} {env:?}");
    }
    // A rule that changed is another question.
    let other = SLOW.replace("w.a > 1800", "w.a > 1801");
    std::fs::write(dir.path().join("slow.ts"), other).unwrap();
    assert!(json(&run(&[], nothing))["checks"][0]["searches"].is_null());
}
