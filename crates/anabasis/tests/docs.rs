//! The commands and the snippets that the documentation shows, run as they are written.

#[path = "support/ports.rs"]
mod ports;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn repo_file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn read(path: &str) -> String {
    std::fs::read_to_string(repo_file(path)).unwrap()
}

/// Runs one line in a shell with the built `anabasis` first on `PATH`.
fn shell(line: &str, dir: &Path) -> Output {
    let bin_dir = Path::new(ANABASIS_BIN).parent().unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    Command::new("sh")
        .args(["-c", line])
        .current_dir(dir)
        .env("PATH", format!("{}:{path}", bin_dir.display()))
        .output()
        .unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        // What a local run of the example leaves behind is not part of it.
        if [".anabasis", "__pycache__"]
            .iter()
            .any(|n| entry.file_name() == *n)
        {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// The example service has a fixed port, so what may start it goes one at a time.
fn port() -> File {
    ports::fixed_port(18090)
}

/// The fenced block that follows `marker`.
fn block_after<'a>(text: &'a str, marker: &str) -> &'a str {
    let (_, rest) = text
        .split_once(marker)
        .unwrap_or_else(|| panic!("no {marker}"));
    let (_, rest) = rest.split_once("```").unwrap();
    let (_, body) = rest.split_once('\n').unwrap();
    body.split_once("```").unwrap().0
}

#[test]
fn readme_quickstart_runs_with_the_exit_codes_it_shows() {
    let _port = port();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("python-wallet");
    copy_dir(&repo_file("examples/python-wallet"), &dir);

    let readme = read("README.md");
    let flow = read("examples/python-wallet/anabasis/flows/double-click.ts");
    assert_eq!(block_after(&readme, "tests/docs.rs checks. -->"), flow);
    let blocks = readme.split("<!-- quickstart -->").skip(1);
    let blocks = blocks.map(|rest| block_after(rest, ""));
    let mut ran = 0;
    for line in blocks.flat_map(str::lines) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let expected = line
            .split_once("# exit ")
            .map_or(0, |(_, code)| code.trim().parse().unwrap());
        let out = shell(line, &dir);
        assert_eq!(
            out.status.code(),
            Some(expected),
            "{line}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        ran += 1;
    }
    assert!(ran >= 10, "only {ran} commands");
    assert!(dir.join("found/repro-1-replay.html").is_file());
    assert!(dir.join("report/suite.json").is_file());
}

// ----------------------------------------------------------------------------
// docs/migrating-to-v3.md: the old snippet gives the error it shows, the new one passes.
// ----------------------------------------------------------------------------

/// The fenced blocks of one section of the guide, in order, without the fences.
fn guide_blocks(heading: &str) -> Vec<String> {
    let guide = read("docs/migrating-to-v3.md");
    let (_, rest) = guide
        .split_once(&format!("\n## {heading}\n"))
        .unwrap_or_else(|| panic!("no section {heading}"));
    let section = rest.split("\n## ").next().unwrap();
    section
        .split("\n```")
        .skip(1)
        .step_by(2)
        .map(|block| block.split_once('\n').unwrap().1.to_string() + "\n")
        .collect()
}

/// A copy of the wallet example, and a spec of it with other steps.
struct Wallet {
    _port: File,
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Wallet {
    fn new() -> Self {
        let port = port();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("wallet");
        copy_dir(&repo_file("examples/python-wallet"), &dir);
        Self {
            _port: port,
            _tmp: tmp,
            dir,
        }
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.dir.join(file), text).unwrap();
    }

    fn write_spec(&self, steps: &str) {
        let example = read("examples/python-wallet/specs/happy-path.yaml");
        let (head, _) = example.split_once("steps:\n").unwrap();
        self.write("specs/happy-path.yaml", &format!("{head}steps:\n{steps}"));
    }

    /// Runs a command line and checks its exit code and what it says.
    fn expect(&self, line: &str, code: i32, says: &str) {
        let out = shell(line, &self.dir);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(code), "{line}\n{text}");
        assert!(text.contains(says.trim()), "{line}: no '{says}' in\n{text}");
    }
}

#[test]
fn guide_commands_answer_with_the_new_command() {
    let guide = read("docs/migrating-to-v3.md");
    let wallet = Wallet::new();
    let mut rows = 0;
    for row in guide.lines().filter(|l| l.starts_with("| `anabasis ")) {
        let cells: Vec<&str> = row.split('`').collect();
        wallet.expect(cells[1], 3, &format!("\n    {}\n", cells[3]));
        rows += 1;
    }
    assert_eq!(rows, 3);
    let error = &guide_blocks("Commands")[0];
    wallet.expect("anabasis suite specs --parallel 2 --out out", 3, error);
}

#[test]
fn guide_unobserved_step() {
    let [old, error, new] = &guide_blocks("Every step has to be observed")[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    wallet.write_spec(old);
    wallet.expect("anabasis run specs/happy-path.yaml", 1, error);
    wallet.write_spec(new);
    wallet.expect("anabasis run specs/happy-path.yaml", 0, "conforms");
}

/// A section with a spec before, its error, and the spec after, which conforms.
fn guide_steps(heading: &str, head: impl Fn(&str) -> String, code: i32) {
    let [old, error, new] = &guide_blocks(heading)[..] else {
        panic!("blocks of {heading}");
    };
    let wallet = Wallet::new();
    let run = "anabasis run specs/happy-path.yaml";
    wallet.write("specs/happy-path.yaml", &head(old));
    wallet.expect(run, code, error);
    if code == 3 {
        wallet.expect("anabasis validate specs", 3, error);
    }
    wallet.write("specs/happy-path.yaml", &head(new));
    wallet.expect("anabasis validate specs", 0, "");
    wallet.expect(run, 0, "conforms");
}

fn happy_path(steps: &str) -> String {
    let example = read("examples/python-wallet/specs/happy-path.yaml");
    let (head, _) = example.split_once("steps:\n").unwrap();
    format!("{head}steps:\n{steps}")
}

#[test]
fn guide_observation_without_an_action() {
    guide_steps(
        "An observation without an action is not a step",
        happy_path,
        1,
    );
}

#[test]
fn guide_read_that_shows_nothing() {
    let only_the_balance = |steps: &str| {
        let read = |line: &&str| {
            !["      status:", "      debits:", "      refunds:"]
                .iter()
                .any(|v| line.starts_with(v))
        };
        let spec = happy_path("");
        let head: Vec<&str> = spec.lines().filter(read).collect();
        format!("{}\n{steps}", head.join("\n"))
    };
    guide_steps(
        "A read has to show the action it names",
        only_the_balance,
        2,
    );
}

#[test]
fn guide_answer_says_whether_it_happened() {
    guide_steps("The answer says whether the action happened", happy_path, 3);
}

#[test]
fn guide_all_the_parameters() {
    let heading = "An action says all of its parameters";
    let [old, error, new] = &guide_blocks(heading)[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    wallet.write_spec(old);
    wallet.expect("anabasis validate specs", 3, error);
    wallet.expect("anabasis run specs/happy-path.yaml", 2, error);
    wallet.write_spec(new);
    wallet.expect("anabasis validate specs", 0, "");
    wallet.expect("anabasis run specs/happy-path.yaml", 0, "conforms");
}

#[test]
fn guide_something_is_read() {
    let steps = &guide_blocks("An action says all of its parameters")[2];
    let spec =
        |formal: &str| format!("id: wallet\ntitle: Wallet\nsource: guide\n{formal}steps:\n{steps}");
    guide_steps("A spec has to read something", spec, 3);
}

#[test]
fn guide_hidden_without_the_list() {
    let [old, error, new] = &guide_blocks("`hidden` above 0 needs `hidden_actions`")[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    let config = read("examples/python-wallet/anabasis.yaml");
    let (services, _) = config.split_once("formal:\n").unwrap();
    wallet.write("anabasis.yaml", &format!("{services}{old}"));
    wallet.expect("anabasis validate specs", 3, error);
    wallet.expect("anabasis run specs", 3, error);
    wallet.write("anabasis.yaml", &format!("{services}{new}"));
    wallet.expect("anabasis validate specs", 0, "");
}

#[test]
fn guide_next_is_not_a_hidden_action() {
    hidden_action_is_refused("`Next` cannot be a hidden action", "Next", "Release");
}

#[test]
fn guide_a_group_is_not_a_hidden_action() {
    let heading = "The name of a group cannot be a hidden action";
    hidden_action_is_refused(heading, "System", "AnyDrop");
}

fn hidden_action_is_refused(heading: &str, refused: &str, accepted: &str) {
    let [old, error, new] = &guide_blocks(heading)[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    let write = |next: &str, hidden: &str| {
        wallet.write(
            "Stock.tla",
            &format!(
                "---- MODULE Stock ----\nEXTENDS Integers\nVARIABLE held\nInit == held = 0\n\
                 Reserve == held = 0 /\\ held' = 1\n{next}\n====\n"
            ),
        );
        wallet.write("Stock.cfg", "INIT Init\nNEXT Next\n");
        wallet.write(
            "stock.yaml",
            &format!(
                "id: stock\ntitle: Stock\nsource: guide\nformal:\n  spec: Stock.tla\n  hidden: 1\n  \
                 hidden_actions: [{hidden}]\nsteps:\n  - type: http\n    name: reserve\n    \
                 service: wallet\n    method: GET\n    path: /state\n    expect: {{ status: 200 }}\n    \
                 observe: {{ action: Reserve, state: {{ held: {{ from: step.held }} }} }}\n"
            ),
        );
    };
    write(old, refused);
    wallet.expect("anabasis validate stock.yaml", 3, error);
    write(new, accepted);
    wallet.expect("anabasis validate stock.yaml", 0, "");
}

#[test]
fn guide_concurrent_requests() {
    let [old, error, new] = &guide_blocks("Concurrent requests say what each one does")[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    wallet.write_spec(old);
    wallet.expect("anabasis validate specs", 3, error);
    wallet.expect("anabasis run specs/happy-path.yaml", 3, error);
    wallet.write_spec(new);
    wallet.expect("anabasis run specs/happy-path.yaml", 0, "conforms");
}

#[test]
fn guide_models_the_checker_refuses() {
    let heading = "Models the checker refuses";
    let [old, error, new] = &guide_blocks(heading)[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    let step = "Next == n < 3 /\\ n' = n + 1\n";
    let sum = "Sum(k) == IF k = 0 THEN 0 ELSE k + Sum(k - 1)\nSmall == Sum(n) <= 6\n";
    let recursive = format!("{step}{sum}");
    let declared = format!("{step}RECURSIVE Sum(_)\n{sum}");
    let both = "INIT Init\nNEXT Next\n";
    let twice = format!("{both}NEXT Next\n");
    let alias = format!("{both}ALIAS Gone\n");
    let cases = [
        (old.as_str(), both, 3, error.trim()),
        (new.as_str(), both, 0, ""),
        (&recursive, both, 3, "Unknown operator: `Sum'."),
        (&declared, both, 0, ""),
        (step, &twice, 3, "The keyword NEXT appeared twice."),
        (step, "", 3, "did not specify the initial state predicate"),
        (step, &alias, 3, "is not defined in the specification."),
        (step, both, 0, ""),
    ];
    let guide = read("docs/migrating-to-v3.md");
    for (body, cfg, code, says) in cases {
        assert!(guide.contains(says), "{says}");
        wallet.write(
            "M.tla",
            &format!(
                "---- MODULE M ----\nEXTENDS Integers\nVARIABLE n\nInit == n = 0\n{body}\n====\n"
            ),
        );
        wallet.write("M.cfg", cfg);
        wallet.expect("anabasis check M.tla", code, says);
    }
}

#[test]
fn guide_action_maps() {
    map_is_refused("Action maps: calls, internal, simulated");
    map_is_refused("A call that accepts a 4xx says what it means");
}

fn map_is_refused(heading: &str) {
    let [old, error, new] = &guide_blocks(heading)[..] else {
        panic!("blocks");
    };
    let wallet = Wallet::new();
    let example = read("examples/python-wallet/action-map.yaml");
    let (head, _) = example.split_once("# Every action").unwrap();
    let line = "anabasis synthesize --spec WalletLedger.tla --map map.yaml --target-action OpenAndDebit --out o.yaml";
    wallet.write("map.yaml", &format!("{head}{old}"));
    wallet.expect(line, 3, error);
    wallet.write("map.yaml", &format!("{head}{new}"));
    wallet.expect(line, 0, "synthesized");
    wallet.expect("anabasis run o.yaml", 0, "conforms");
}

/// The action maps of the README and of the skill that `init` writes, with a model that has their
/// actions: a call, what a third party does, and what the service does after it.
#[test]
fn readme_and_skill_action_maps() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let write = |file: &str, text: String| std::fs::write(dir.join(file), text).unwrap();
    assert!(shell("anabasis init", dir).status.success());
    let skill = std::fs::read_to_string(dir.join(".agents/skills/anabasis/SKILL.md")).unwrap();
    let readme = read("README.md");
    for (text, call, bank, spec) in [
        (&readme, "Open", "BankPays", "withdrawal"),
        (&skill, "Pay", "BankConfirms", "pay"),
    ] {
        let map = text
            .split("```yaml\n")
            .find(|block| block.starts_with("base:"))
            .unwrap();
        write("map.yaml", map.split("```").next().unwrap().to_string());
        write(
            "M.tla",
            format!(
                "---- MODULE M ----\nVARIABLES st, paid\nInit == st = \"NEW\" /\\ paid = FALSE\n\
                 {call}(o) == st = \"NEW\" /\\ st' = \"OPEN\" /\\ UNCHANGED paid\n\
                 {bank} == st = \"OPEN\" /\\ ~paid /\\ paid' = TRUE /\\ UNCHANGED st\n\
                 Settle == st = \"OPEN\" /\\ paid /\\ st' = \"SETTLED\" /\\ UNCHANGED paid\n\
                 Next == (\\E o \\in {{\"o1\"}} : {call}(o)) \\/ {bank} \\/ Settle\n====\n"
            ),
        );
        write("M.cfg", "INIT Init\nNEXT Next\n".to_string());
        write(
            &format!("specs/{spec}.yaml"),
            "id: base\ntitle: base\nsource: docs\nrequires: { services: [api] }\nformal:\n  \
             spec: M.tla\n  probes: { s: { type: sql, query: SELECT 1 } }\n  initial: { probes: [s], \
             state: { st: { from: probe.s.0.st } } }\nsteps:\n  - { type: http, name: a, service: api, \
             method: GET, path: /health, expect: { status: 200 } }\n"
                .to_string(),
        );
        let line =
            "anabasis synthesize --spec M.tla --map map.yaml --target-action Settle --out o.yaml";
        let out = shell(line, dir);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{call}: {stderr}");
        let made = std::fs::read_to_string(dir.join("o.yaml")).unwrap();
        for action in [call, bank, "Settle"] {
            assert!(made.contains(&format!("action: {action}\n")), "{made}");
        }
    }
}
