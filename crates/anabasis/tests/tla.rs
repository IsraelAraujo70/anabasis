//! `anabasis tla` (#145): a hand-written spec runs on the built-in checker
//! with TLC's exit status, distinct states and counterexample. Each spec in
//! `tests/fixtures/tla` ends one way; when `ANABASIS_TLC_JAR` is set (and
//! must be, with `ANABASIS_REQUIRE_TLC`), TLC runs it too and has to give
//! the same three numbers.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::Checker;
use common::{BIN, TempDir};

/// What a CI job reads from a run.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    exit: i32,
    /// From the last "N states generated, M distinct states found" line.
    distinct: Option<u64>,
    /// The number of the last "State N:" of the counterexample; 0 without one.
    trace: usize,
}

fn outcome(exit: Option<i32>, stdout: &str) -> Outcome {
    let distinct = stdout.lines().rev().find_map(|l| {
        let (_, rest) = l.split_once("states generated, ")?;
        let (n, _) = rest.split_once(" distinct states found")?;
        n.replace(',', "").parse().ok()
    });
    let trace = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("State ")?.split_once(':')?.0.parse().ok())
        .max()
        .unwrap_or(0);
    Outcome {
        exit: exit.expect("an exit status"),
        distinct,
        trace,
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tla")
}

fn args(spec: &str, flags: &[&str]) -> Vec<String> {
    let mut a = vec!["-config".to_string(), format!("{spec}.cfg")];
    a.extend(flags.iter().map(|f| f.to_string()));
    a.push(format!("{spec}.tla"));
    a
}

/// `anabasis tla` on a fixture, and its whole output.
fn anabasis(spec: &str, flags: &[&str]) -> (Outcome, String) {
    anabasis_in(&fixtures(), spec, flags)
}

fn anabasis_in(dir: &Path, spec: &str, flags: &[&str]) -> (Outcome, String) {
    let out = Command::new(BIN)
        .arg("tla")
        .args(args(spec, flags))
        .current_dir(dir)
        .output()
        .expect("anabasis runs");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (outcome(out.status.code(), &stdout), stdout)
}

fn tlc_checker() -> Option<(PathBuf, PathBuf)> {
    match Checker::tlc() {
        Ok(Checker::Tlc { java, jar }) => Some((java, jar)),
        Ok(Checker::Everystate) => unreachable!("Checker::tlc is TLC"),
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {
            eprintln!("TLC skipped: ANABASIS_TLC_JAR is not set");
            None
        }
    }
}

/// TLC on a copy of the fixtures (it writes its states next to the spec),
/// or `None` when no TLC is configured.
fn tlc(spec: &str, flags: &[&str]) -> Option<Outcome> {
    let tlc = tlc_checker()?;
    let dir = TempDir::new(&format!("tla-{spec}-{}", flags.join("")));
    for f in [format!("{spec}.tla"), format!("{spec}.cfg")] {
        fs::copy(fixtures().join(&f), dir.0.join(&f)).expect("a fixture copies");
    }
    Some(tlc_in(&tlc, &dir.0, spec, flags))
}

/// TLC on `spec` in `dir`, which it writes into.
fn tlc_in((java, jar): &(PathBuf, PathBuf), dir: &Path, spec: &str, flags: &[&str]) -> Outcome {
    let scratch = dir.join(format!("tlc-{spec}"));
    // Each TLC unpacks the standard modules into its temporary directory.
    let out = Command::new(java)
        .arg(format!("-Djava.io.tmpdir={}", scratch.display()))
        .args(["-XX:+UseParallelGC", "-jar"])
        .arg(jar)
        .arg("-metadir")
        .arg(scratch.join("meta"))
        .args(args(spec, flags))
        .current_dir(dir)
        .output()
        .expect("TLC runs");
    outcome(out.status.code(), &String::from_utf8_lossy(&out.stdout))
}

/// The run ends with `exit` (TLC's status for it), the distinct states and
/// the length of the counterexample, on anabasis and on TLC.
fn ends(spec: &str, flags: &[&str], exit: i32, distinct: Option<u64>, trace: usize) -> String {
    let (mine, stdout) = anabasis(spec, flags);
    let want = Outcome {
        exit,
        distinct,
        trace,
    };
    assert_eq!(mine, want, "anabasis tla {spec} {flags:?}:\n{stdout}");
    if let Some(theirs) = tlc(spec, flags) {
        assert_eq!(theirs, want, "TLC on {spec} {flags:?}");
    }
    stdout
}

#[test]
fn a_spec_that_holds_exits_0_with_its_distinct_states() {
    let out = ends("Holds", &[], 0, Some(3), 0);
    assert!(
        out.contains("Model checking completed. No error has been found."),
        "{out}"
    );
}

#[test]
fn an_invariant_violation_exits_12_with_the_counterexample() {
    let out = ends("Unsafe", &[], 12, Some(4), 4);
    assert!(out.contains("Invariant Small is violated."), "{out}");
    assert!(
        out.contains("State 4: <Next line 6, col 9 to line 6, col 27 of module Unsafe>\nx = 3"),
        "{out}"
    );
}

#[test]
fn a_deadlock_exits_11_and_with_deadlock_off_the_spec_holds() {
    let out = ends("Stuck", &[], 11, Some(3), 3);
    assert!(out.contains("Deadlock reached."), "{out}");
    ends("Stuck", &["-deadlock"], 0, Some(3), 0);
}

#[test]
fn a_liveness_violation_exits_13_with_the_lasso() {
    let out = ends("Never", &[], 13, Some(2), 2);
    assert!(out.contains("Temporal properties were violated."), "{out}");
    assert!(out.contains("Back to state 1:"), "{out}");
}

#[test]
fn a_false_assumption_exits_10() {
    let out = ends("Assumes", &[], 10, None, 0);
    assert!(
        out.contains("Assumption line 5, col 8 to line 5, col 12 of module Assumes is false."),
        "{out}"
    );
}

#[test]
fn a_spec_that_does_not_parse_exits_150() {
    let out = ends("Garbled", &[], 150, None, 0);
    assert!(
        out.contains("Parsing or semantic analysis failed."),
        "{out}"
    );
}

#[test]
fn a_configuration_naming_what_the_spec_does_not_define_exits_151() {
    let out = ends("Undefined", &[], 151, None, 0);
    assert!(
        out.contains("The invariant Nope specified in the configuration file"),
        "{out}"
    );
}

/// TLC 1.7.4 throws on a configuration it cannot parse, and exits 255.
#[test]
fn a_configuration_that_does_not_parse_exits_255() {
    let out = ends("BadConfig", &[], 255, None, 0);
    assert!(
        out.contains("TLC found an error in the configuration file at line 3"),
        "{out}"
    );
}

#[test]
fn several_workers_find_what_one_finds() {
    ends("Unsafe", &["-workers", "4"], 12, Some(4), 4);
    ends("Holds", &["-workers", "auto"], 0, Some(3), 0);
}

#[test]
fn an_option_tla_does_not_support_is_refused_by_name_with_255() {
    let (mine, stdout) = anabasis("Holds", &["-simulate"]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert_eq!(
        stdout,
        "Error: unsupported: the TLC option -simulate is not supported by anabasis tla (see anabasis tla -help).\n"
    );
}

#[test]
fn a_spec_using_what_tla_does_not_support_is_refused_by_name_with_255() {
    let (mine, stdout) = anabasis("Random", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert_eq!(
        stdout,
        "Error: unsupported: the operator RandomElement (Random.tla:6): TLC picks its element at random\n\
         Error: unsupported: the module SequencesExt (Helper.tla:3), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC\n\
         Error: unsupported: the module Missing (Helper.tla:3): it is not a standard module the checker implements, and there is no Missing.tla next to the spec\n\
         anabasis tla stops here instead of giving a verdict that could differ from TLC's.\n"
    );
}

/// TLC 1.7.4 stops on `ALIAS` with an exception; the checker reads it.
#[test]
fn a_configuration_keyword_tlc_does_not_read_is_refused_by_name_with_255() {
    let (mine, stdout) = anabasis("Aliased", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert_eq!(
        stdout,
        "Error: unsupported: the configuration keyword ALIAS (Aliased.cfg:4): TLC 1.7.4, which tla answers as, does not read it\n\
         anabasis tla stops here instead of giving a verdict that could differ from TLC's.\n"
    );
    if let Some(theirs) = tlc("Aliased", &[]) {
        assert_eq!(
            theirs.exit, 255,
            "TLC reads ALIAS: drop it from NEWER_CONFIG"
        );
    }
}

/// Every model `check` generates for the corpus, run as a hand-written
/// spec: `anabasis tla` gives TLC's exit status, distinct states and
/// counterexample length.
#[test]
fn every_corpus_model_runs_on_tla_as_on_tlc() {
    let Some(tlc) = tlc_checker() else { return };
    let projects =
        anabasis_corpus::load(&anabasis_corpus::cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let queue = std::sync::Mutex::new(projects.iter().collect::<Vec<_>>());
    let models = std::sync::atomic::AtomicUsize::new(0);
    let disagree: Vec<String> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    while let Some(project) = queue.lock().expect("the queue").pop() {
                        let id = project.id();
                        let dir = TempDir::new(&format!("tla-corpus-{}", id.replace('/', "-")));
                        let check = Command::new(BIN)
                            .arg("check")
                            .arg(&project.dir)
                            .arg("--out")
                            .arg(&dir.0)
                            .output()
                            .expect("anabasis check runs");
                        assert!(
                            matches!(check.status.code(), Some(0 | 1)),
                            "{id}: check failed\n{}",
                            String::from_utf8_lossy(&check.stderr)
                        );
                        let mut specs: Vec<String> = fs::read_dir(&dir.0)
                            .expect("the models")
                            .filter_map(|e| {
                                let p = e.ok()?.path();
                                let stem = p.file_stem()?.to_str()?.to_string();
                                (p.extension()? == "cfg").then_some(stem)
                            })
                            .collect();
                        specs.sort();
                        assert!(!specs.is_empty(), "{id}: no model written");
                        for spec in specs {
                            models.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let (mine, stdout) = anabasis_in(&dir.0, &spec, &[]);
                            let theirs = tlc_in(&tlc, &dir.0, &spec, &[]);
                            if mine != theirs || mine.distinct.is_none() {
                                out.push(format!(
                                    "{id} {spec}: anabasis {mine:?}, TLC {theirs:?}\n{stdout}"
                                ));
                            }
                        }
                    }
                    out
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("a worker"))
            .collect()
    });
    assert!(disagree.is_empty(), "{}", disagree.join("\n"));
    assert!(models.into_inner() >= projects.len());
}

/// Without `-config` the checker reads the `.cfg` next to the spec, not the
/// one of the same name in the working directory; so does the refusal.
#[test]
fn the_configuration_refusals_read_is_the_one_the_checker_reads() {
    let out = Command::new(BIN)
        .args(["tla", "nested/Holds.tla"])
        .current_dir(fixtures())
        .output()
        .expect("anabasis runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(255), "{stdout}");
    assert!(
        stdout.contains("the configuration keyword ALIAS (nested/Holds.cfg:3)"),
        "{stdout}"
    );
}

/// `anabasis tla` refuses `spec` with 255 and a line containing `why`; when
/// `tlc_fails`, TLC 1.7.4 gives no verdict on it either.
fn refused(spec: &str, flags: &[&str], why: &str, tlc_fails: bool) {
    let (mine, stdout) = anabasis(spec, flags);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("Error: unsupported: ") && l.contains(why)),
        "{stdout}"
    );
    if tlc_fails && let Some(theirs) = tlc(spec, flags) {
        assert!(
            !matches!(theirs.exit, 0 | 10..=13),
            "TLC 1.7.4 gives a verdict on {spec}: {theirs:?}"
        );
    }
}

#[test]
fn what_tlc_1_7_4_does_not_run_is_refused() {
    refused(
        "Ext",
        &[],
        "the module TLCExt (Ext.tla:3): TLC 1.7.4 does not have it",
        true,
    );
    refused("Uni", &[], "Unicode operators or names (Uni.tla)", true);
    refused("Real", &[], "the module Reals (Real.tla:3)", true);
}

#[test]
fn tlcget_runs_only_as_a_bound_listed_as_an_invariant() {
    ends("Bound", &[], 12, Some(3), 3);
    refused(
        "BoundInAction",
        &[],
        "TLCGet(\"distinct\") (BoundInAction.tla:6)",
        false,
    );
    refused("Level", &[], "TLCGet (Level.tla:7)", false);
    // TLC 1.7.4 fails to rebuild the counterexample of a spec with a register
    refused("Registers", &[], "a TLC register (Registers.tla:5)", true);
}

#[test]
fn a_module_file_is_scanned_even_when_the_spec_declares_one_of_its_name() {
    refused(
        "Shadow",
        &[],
        "the module SequencesExt (Helper.tla:3)",
        false,
    );
}

#[test]
fn a_refused_operator_substituted_in_the_configuration_is_refused() {
    refused(
        "Picked",
        &[],
        "the operator RandomElement (Picked.cfg:1)",
        false,
    );
}

#[test]
fn the_last_config_is_the_one_scanned_as_the_checker_reads_the_last() {
    // `-config Holds.cfg -config Aliased.cfg Holds.tla`
    refused(
        "Holds",
        &["-config", "Aliased.cfg"],
        "the configuration keyword ALIAS (Aliased.cfg:4)",
        false,
    );
}

/// A configuration that exists and cannot be read stops the run with 255,
/// as TLC, instead of being read as empty.
#[cfg(unix)]
#[test]
fn an_unreadable_configuration_exits_255() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("tla-unreadable");
    for f in ["Unreadable.tla", "Unreadable.cfg"] {
        let from = if f.ends_with(".cfg") { "Holds.cfg" } else { f };
        fs::copy(fixtures().join(from), dir.0.join(f)).expect("a fixture copies");
    }
    let cfg = dir.0.join("Unreadable.cfg");
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o000)).expect("chmod");
    if fs::read(&cfg).is_ok() {
        eprintln!("skipped: this user reads files without permission (root)");
        return;
    }
    let (mine, stdout) = anabasis_in(&dir.0, "Unreadable", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    if let Some(tlc) = tlc_checker() {
        assert_eq!(tlc_in(&tlc, &dir.0, "Unreadable", &[]).exit, 255);
    }
}

#[test]
fn numbers_tlc_1_7_4_does_not_take_are_refused() {
    refused("Big", &[], "the number 3000000000 (Big.tla:6)", true);
    refused(
        "Big",
        &[],
        "the number 1.5 (Big.tla:6): TLC 1.7.4 does not handle real numbers",
        true,
    );
    refused("Big", &[], "the number 3000000000 (Big.cfg:1)", true);
}

#[test]
fn a_module_after_the_end_of_the_first_is_refused() {
    refused(
        "Sibling",
        &[],
        "a module after the end of the first (Sibling.tla:8)",
        true,
    );
}

#[test]
fn tlcget_substituted_in_the_configuration_is_refused() {
    refused(
        "CfgGet",
        &[],
        "TLCGet named in the configuration (CfgGet.cfg:1)",
        false,
    );
}

/// The checker clamped the bounds of a substring; TLC stops with an error.
#[test]
fn a_substring_out_of_bounds_is_an_error_as_in_tlc() {
    let (mine, stdout) = anabasis("Substring", &[]);
    assert!(!matches!(mine.exit, 0 | 10..=13), "{stdout}");
    assert!(
        stdout.contains("The third argument of SubSeq must be in the domain of its first argument"),
        "{stdout}"
    );
    if let Some(theirs) = tlc("Substring", &[]) {
        assert!(!matches!(theirs.exit, 0 | 10..=13), "{theirs:?}");
    }
    ends("SubstringIn", &[], 0, Some(1), 0);
}

#[test]
fn a_file_that_is_not_utf8_is_refused() {
    let dir = TempDir::new("tla-latin1");
    let mut spec = b"\\* caf\xe9\n".to_vec();
    spec.extend_from_slice(&fs::read(fixtures().join("Real.tla")).expect("Real.tla"));
    fs::write(dir.0.join("Real.tla"), spec).expect("writes");
    fs::copy(fixtures().join("Real.cfg"), dir.0.join("Real.cfg")).expect("copies");
    let (mine, stdout) = anabasis_in(&dir.0, "Real", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains("Error: unsupported: Real.tla is not UTF-8"),
        "{stdout}"
    );
}

/// `EVERYSTATE_PAR_MIN=1` starts the workers on the first level, so the
/// parallel search runs even on a small spec.
#[test]
fn the_parallel_search_gives_tlcs_one_worker_answer() {
    for (spec, exit, distinct, trace) in [("Wide", 12, 896, 51), ("Holds", 0, 3, 0)] {
        let out = Command::new(BIN)
            .arg("tla")
            .args(args(spec, &["-workers", "4"]))
            .env("EVERYSTATE_PAR_MIN", "1")
            .current_dir(fixtures())
            .output()
            .expect("anabasis runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("with 4 workers"), "{stdout}");
        let want = Outcome {
            exit,
            distinct: Some(distinct),
            trace,
        };
        assert_eq!(
            outcome(out.status.code(), &stdout),
            want,
            "{spec}:\n{stdout}"
        );
        if let Some(theirs) = tlc(spec, &[]) {
            assert_eq!(theirs, want, "TLC with one worker on {spec}");
        }
    }
}
