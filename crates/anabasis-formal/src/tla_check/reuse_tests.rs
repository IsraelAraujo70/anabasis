use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::super::runner::run_closed;
use super::super::{BudgetKind, CheckOptions, CheckOutput, run_single, run_text};
use super::*;
use anabasis_core::trace::Vars;

const COUNTER: &str = "---- MODULE Counter ----
EXTENDS Naturals
VARIABLE n
Init == n = 0
Next == n < 3 /\\ n' = n + 1
Spec == Init /\\ [][Next]_n
Small == n <= 5
Tiny == n <= 1
====
";

fn question() -> (Vec<(String, String)>, String, Limits) {
    let limits = Limits {
        timeout: Some(Duration::from_secs(60)),
        max_states: Some(1000),
        max_memory: Some(1 << 30),
        check_deadlock: false,
        workers: 1,
    };
    let modules = vec![
        ("Counter.tla".to_string(), COUNTER.to_string()),
        ("Other.tla".to_string(), "other".to_string()),
    ];
    (
        modules,
        "SPECIFICATION Spec\nINVARIANT Tiny\n".into(),
        limits,
    )
}

fn violated() -> RunResult {
    let step = |action: Option<&str>, n: &str| TraceStep {
        action: action.map(str::to_string),
        state: Vars(vec![("z".into(), n.into()), ("a".into(), "\"é\n\"".into())]),
    };
    RunResult {
        actual: Actual::Violates {
            kind: "invariant".into(),
            name: "Tiny".into(),
        },
        distinct: 3,
        generated: 4,
        depth: 2,
        trace: vec![step(None, "0"), step(Some("Next"), "1")],
        trace_len_override: None,
    }
}

fn parts(r: &RunResult) -> (Actual, u64, u64, u64, Vec<TraceStep>) {
    let all = (r.actual.clone(), r.distinct, r.generated, r.depth);
    (all.0, all.1, all.2, all.3, r.trace.clone())
}

/// Whether the answer to this question is kept, and if so that it is `violated()`.
fn is_kept(
    reuse: &Reuse,
    (modules, cfg, limits): &(Vec<(String, String)>, String, Limits),
) -> bool {
    let other = RunResult::of(Actual::Error("it searched".into()));
    let (found, reused) = reuse.answer(modules, cfg, *limits, || other);
    if reused {
        assert_eq!(parts(&found), parts(&violated()));
    }
    reused
}

fn keep(reuse: &Reuse, (modules, cfg, limits): &(Vec<(String, String)>, String, Limits)) {
    let (_, reused) = reuse.answer(modules, cfg, *limits, violated);
    assert!(!reused);
}

#[test]
fn every_part_of_the_question_counts() {
    let dir = tempfile::tempdir().unwrap();
    let reuse = Reuse::in_dir(dir.path(), "one");
    let asked = question();
    assert!(!is_kept(&reuse, &asked));
    keep(&reuse, &asked);
    assert!(is_kept(&reuse, &asked));

    type Change = fn(&mut (Vec<(String, String)>, String, Limits));
    let changes: [(&str, Change); 12] = [
        ("text of the first module", |q| q.0[0].1.push(' ')),
        ("text of another module", |q| q.0[1].1.push(' ')),
        ("name of a module", |q| q.0[1].0 = "Else.tla".into()),
        ("order of the modules", |q| q.0.swap(0, 1)),
        ("one module less", |q| q.0.truncate(1)),
        ("where a part ends", |q| {
            let first = q.0[1].1.remove(0);
            q.0[1].0.push(first);
        }),
        ("configuration", |q| q.1 = q.1.replace("Tiny", "Small")),
        ("time", |q| q.2.timeout = Some(Duration::from_secs(59))),
        ("no limit of time", |q| q.2.timeout = None),
        ("states", |q| q.2.max_states = Some(999)),
        ("memory", |q| q.2.max_memory = Some(1 << 29)),
        ("deadlocks", |q| q.2.check_deadlock = true),
    ];
    for (what, change) in changes {
        let mut other = question();
        change(&mut other);
        assert!(!is_kept(&reuse, &other), "{what}");
    }
    let mut workers = question();
    workers.2.workers = 8;
    assert!(is_kept(&reuse, &workers), "they do not change an answer");

    let update = Reuse::in_dir(dir.path(), "two");
    assert!(!is_kept(&update, &asked), "another build of the program");
}

#[test]
fn an_entry_that_is_not_whole_is_a_new_search() {
    let dir = tempfile::tempdir().unwrap();
    let reuse = Reuse::in_dir(dir.path(), "one");
    let asked = question();
    keep(&reuse, &asked);
    let path = reuse.path(&key(&asked.0, &asked.1, asked.2));
    let good = std::fs::read(&path).unwrap();
    let again = |bytes: &[u8], what: &str| {
        std::fs::write(&path, bytes).unwrap();
        assert!(!is_kept(&reuse, &asked), "{what}");
        keep(&reuse, &asked);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "{what}: it is written again"
        );
    };
    for end in 0..good.len() {
        again(&good[..end], "cut short");
    }
    for at in 0..good.len() {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        again(&bytes, "a byte that changed");
    }
    let text = String::from_utf8(good.clone()).unwrap();
    again(
        text.replacen("search-1", "search-2", 1).as_bytes(),
        "another format",
    );
    again(&[text.as_bytes(), b" "].concat(), "more after its end");
    // A whole entry, of something else.
    let mut other = question();
    other.1.push(' ');
    keep(&reuse, &other);
    let of_other = std::fs::read(reuse.path(&key(&other.0, &other.1, other.2))).unwrap();
    again(&of_other, "the answer to another question");

    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_ENTRY_BYTES + 1)
        .unwrap();
    assert!(!is_kept(&reuse, &asked), "too large to read");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(!is_kept(&reuse, &asked));
    keep(&reuse, &asked);

    // Nowhere to write: the answer is that of the search.
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    keep(&Reuse::in_dir(&file.join("in"), "one"), &asked);
}

#[cfg(unix)]
#[test]
fn only_the_user_may_look_at_what_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("anabasis/searches");
    keep(&Reuse::in_dir(&kept, "one"), &question());
    let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn only_an_answer_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let reuse = Reuse::in_dir(dir.path(), "one");
    let (modules, cfg, limits) = question();
    for actual in [
        Actual::Budget(BudgetKind::Timeout),
        Actual::Budget(BudgetKind::MaxStates),
        Actual::Budget(BudgetKind::MaxMemory),
        Actual::Error("no".into()),
        Actual::Invalid("no".into()),
    ] {
        let search = || RunResult::of(actual.clone());
        assert!(!reuse.answer(&modules, &cfg, limits, search).1);
        assert!(
            !reuse.answer(&modules, &cfg, limits, search).1,
            "{actual:?}"
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let quick = Reuse {
        worth: Duration::from_secs(60),
        ..Reuse::in_dir(dir.path(), "one")
    };
    keep(&quick, &question());
    keep(&quick, &question());
}

#[test]
fn many_at_the_same_time_do_not_spoil_an_entry() {
    let dir = tempfile::tempdir().unwrap();
    let asked = question();
    let reused = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..8 {
            let (asked, reused) = (&asked, &reused);
            // Two programs, which write over each other.
            let reuse = Reuse::in_dir(dir.path(), if t % 2 == 0 { "one" } else { "two" });
            scope.spawn(move || {
                for _ in 0..200 {
                    let (found, kept) = reuse.answer(&asked.0, &asked.1, asked.2, violated);
                    assert_eq!(parts(&found), parts(&violated()));
                    reused.fetch_add(usize::from(kept), Ordering::Relaxed);
                }
            });
        }
    });
    assert!(reused.into_inner() > 0);
    let left = std::fs::read_dir(dir.path()).unwrap().flatten();
    assert_eq!(left.count(), 1, "nothing but the entry stays");
}

#[test]
fn what_was_not_used_for_longest_goes_first() {
    let dir = tempfile::tempdir().unwrap();
    let reuse = Reuse::in_dir(dir.path(), "one");
    let asked = |n: usize| {
        let mut q = question();
        q.1 = format!("{n}");
        q
    };
    let past = |s| SystemTime::now() - Duration::from_secs(s);
    let age = |path: &Path, s| {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(past(s)).unwrap();
    };
    for n in 0..4 {
        keep(&reuse, &asked(n));
        let q = asked(n);
        age(&reuse.path(&key(&q.0, &q.1, q.2)), 100 - n as u64);
    }
    let temporary = |name: &str, s| {
        let path = dir.path().join(name);
        std::fs::write(&path, "x").unwrap();
        age(&path, s);
        path
    };
    let (old, new) = (
        temporary("a.json.1-0.tmp", 7200),
        temporary("b.json.1-0.tmp", 1),
    );
    let mine = temporary("notes.txt", 7200);
    // The oldest is used, so it is the newest.
    assert!(is_kept(&reuse, &asked(0)));
    let q = asked(0);
    let size = std::fs::metadata(reuse.path(&key(&q.0, &q.1, q.2)))
        .unwrap()
        .len();
    reuse.shrink(size * 4, size * 2);
    assert!(!old.exists() && new.exists() && mine.exists());
    assert!((0..4).all(|n| is_kept(&reuse, &asked(n))), "it all fits");
    age(&reuse.path(&key(&q.0, &q.1, q.2)), 1);
    for n in 1..4 {
        let q = asked(n);
        age(&reuse.path(&key(&q.0, &q.1, q.2)), 100 - n as u64);
    }
    reuse.shrink(size * 4 - 1, size * 2);
    let left: Vec<_> = (0..4).filter(|n| is_kept(&reuse, &asked(*n))).collect();
    assert_eq!(left, [0, 3]);
}

/// The key has the text that is given and nothing of the disk, so nothing may be read from it.
#[test]
fn a_model_of_a_flow_file_reads_nothing_from_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Counter.tla"), COUNTER).unwrap();
    let main = dir.path().join("Main.tla").to_string_lossy().into_owned();
    let text = "---- MODULE Main ----\nEXTENDS Counter\n====\n";
    // The first says where it is, and the second is what is read there.
    let modules = vec![
        (main, text.to_string()),
        ("Main.tla".into(), text.to_string()),
    ];
    let cfg = "SPECIFICATION Spec\nINVARIANT Small\n";
    let open = run_text(modules.clone(), cfg, Limits::default());
    assert_eq!(open.actual, Actual::Pass);
    let closed = run_closed(modules, cfg, Limits::default(), None);
    assert!(matches!(closed.actual, Actual::Invalid(_)), "{closed:?}");
}

fn corpus() -> Vec<(PathBuf, String)> {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixtures = here.join("../anabasis");
    let mut files = Vec::new();
    for dir in ["tests/fixtures/flow", "tests/fixtures/flow/scenarios"] {
        for file in std::fs::read_dir(fixtures.join(dir)).unwrap() {
            files.push(file.unwrap().path());
        }
    }
    files.push(here.join("../../examples/python-wallet/anabasis/flows/wallet.ts"));
    files.push(here.join("../../examples/python-wallet/anabasis/flows/double-click.ts"));
    files.push(here.join("../../examples/mysql-rental/flows/rental.ts"));
    files.retain(|f| f.extension().is_some_and(|e| e == "ts"));
    files.sort();
    let text = |f: &PathBuf| std::fs::read_to_string(f).unwrap();
    files.iter().map(|f| (f.clone(), text(f))).collect()
}

/// A folder where a flow file is checked with and without what is kept.
struct Desk {
    dir: tempfile::TempDir,
    kept: Arc<Reuse>,
}

impl Desk {
    fn new() -> Desk {
        let dir = tempfile::tempdir().unwrap();
        // The file that the wallet needs beside it.
        std::fs::write(dir.path().join("wallet.setup.yaml"), "requires: {}").unwrap();
        let kept = Arc::new(Reuse::in_dir(&dir.path().join("kept"), "one"));
        Desk { dir, kept }
    }

    fn check(&self, text: &str, reuse: bool, workers: usize) -> CheckOutput {
        let path = self.dir.path().join("flow.ts");
        std::fs::write(&path, text).unwrap();
        let options = CheckOptions {
            jobs: 1,
            workers: Some(workers),
            max_states: Some(30_000),
            reuse: reuse.then(|| self.kept.clone()),
            ..CheckOptions::default()
        };
        run_single(&path, None, &options).unwrap()
    }
}

/// The report without how long it took and what was reused.
fn said(output: &CheckOutput) -> Value {
    let mut all = serde_json::to_value(output).unwrap();
    let top = all.as_object_mut().unwrap();
    for name in ["duration_ms", "reused", "workers"] {
        top.remove(name);
    }
    for check in top["checks"].as_array_mut().unwrap() {
        for name in ["duration_ms", "searches", "workers"] {
            check.as_object_mut().unwrap().remove(name);
        }
    }
    all
}

/// Without the second half a key that is never found would pass every other test.
#[test]
fn the_second_time_the_answers_are_the_same_and_nobody_searches() {
    for (path, text) in corpus() {
        let desk = Desk::new();
        let name = path.display();
        let fresh = desk.check(&text, false, 1);
        let first = desk.check(&text, true, 1);
        let second = desk.check(&text, true, 4);
        assert_eq!(said(&fresh), said(&first), "{name}");
        assert_eq!(said(&fresh), said(&second), "{name}");
        assert_eq!(fresh.budget + fresh.invalid, 0, "{name}");
        for c in &second.checks {
            // Mutants with many rules are searched together, and that is not kept.
            let together = usize::from(c.searches.made > 0);
            assert!(c.searches.made <= 1, "{name} {}: {:?}", c.name, c.searches);
            let siblings = second.checks.iter().filter(|o| {
                let mutant = |c: &super::super::CheckItem| {
                    let flow = c.flow.as_ref().unwrap();
                    flow.mutant.as_ref().map(|m| m.line)
                };
                mutant(c).is_some() && mutant(c) == mutant(o)
            });
            assert_eq!(together == 1, siblings.count() > 1, "{name} {}", c.name);
        }
    }
}

/// Two rules of one mutant are searched together, and only the one that breaks asks for more.
#[test]
fn a_rule_is_not_told_of_what_another_one_reused() {
    let text = "import { flow, mutant, never, one, POST } from 'anabasis'
const extra = mutant('starts with more', 'too many', 'below zero')
const w = one('W', { n: extra ? 1 : 0 })
flow('add', { times: 2 }, async () => {
  await POST('/add')
  w.n += extra ? 3 : 1
})
never('too many', () => w.n > 3)
never('below zero', () => w.n < 0)
";
    let desk = Desk::new();
    let counts = |output: CheckOutput| {
        let all = output.checks.iter();
        all.map(|c| (c.searches.made, c.searches.reused))
            .collect::<Vec<_>>()
    };
    let first = counts(desk.check(text, true, 1));
    assert_eq!(
        first[1..],
        [(2, 0), (1, 0)],
        "with its data and without its defect"
    );
    let second = desk.check(text, true, 1);
    assert_eq!(second.reused.as_ref().unwrap().checks, 2);
    let second = counts(second);
    assert_eq!(second[1..], [(1, 1), (1, 0)]);
    assert_eq!(second[0].0, 0);
}

/// Numbers of the seed below, the same in every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    /// The text with one thing changed, as somebody who is writing the file does.
    fn edit(&mut self, text: &str) -> String {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let at = 1 + self.roll(lines.len() - 1);
        let swaps = [
            (" >= ", " > "),
            (" > ", " >= "),
            (" === ", " !== "),
            (" !== ", " === "),
            (" < ", " <= "),
            (" && ", " || "),
            ("true", "false"),
            ("false", "true"),
        ];
        match self.roll(6) {
            0 => lines.insert(at, "// a note".into()),
            1 => drop(lines.remove(at)),
            2 => {
                let digit = |l: &String| l.bytes().any(|b| b.is_ascii_digit());
                let some: Vec<_> = (0..lines.len()).filter(|i| digit(&lines[*i])).collect();
                let line = &mut lines[some[self.roll(some.len())]];
                let i = line.bytes().position(|b| b.is_ascii_digit()).unwrap();
                line.replace_range(i..=i, &self.roll(5).to_string());
            }
            _ => {
                let (from, to) = swaps[self.roll(swaps.len())];
                let some: Vec<_> = (0..lines.len())
                    .filter(|i| lines[*i].contains(from))
                    .collect();
                if !some.is_empty() {
                    let line = &mut lines[some[self.roll(some.len())]];
                    *line = line.replacen(from, to, 1);
                }
            }
        }
        lines.join("\n") + "\n"
    }
}

/// The answers of all the edits stay in one folder, so any that is taken for that of another
/// question shows here.
#[test]
fn whatever_is_edited_the_report_is_the_one_of_new_searches() {
    let mut dice = Dice(0x5EED_CAFE_D15C_0001);
    let (mut reused, mut verdicts) = (0, std::collections::BTreeMap::new());
    for (path, original) in corpus() {
        let desk = Desk::new();
        desk.check(&original, true, 1);
        let mut text = original.clone();
        for turn in 0..25 {
            // Now and then back to the start, as after an undo.
            text = match turn % 5 {
                0 => dice.edit(&original),
                _ => dice.edit(&text),
            };
            let fresh = desk.check(&text, false, 1);
            // How far a search gets before a limit is not always the same.
            if fresh.budget > 0 {
                text = original.clone();
                continue;
            }
            let with = desk.check(&text, true, 1);
            assert_eq!(
                said(&fresh),
                said(&with),
                "{} turn {turn}:\n{text}",
                path.display()
            );
            reused += with.reused.map_or(0, |r| r.checks);
            for c in &fresh.checks {
                *verdicts.entry(format!("{:?}", c.status)).or_insert(0) += 1;
            }
        }
    }
    eprintln!("{reused} checks with reuse, {verdicts:?}");
    assert!(reused > 100, "{reused}");
    assert!(
        verdicts["Ok"] > 100 && verdicts["Unexpected"] > 50,
        "{verdicts:?}"
    );
}
