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

fn library_tlc_checker() -> Option<(PathBuf, String)> {
    let cp = match std::env::var("ANABASIS_TLC_LIBRARY") {
        Ok(cp) if !cp.is_empty() => cp,
        _ if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => {
            panic!("set ANABASIS_TLC_LIBRARY to the TLC 1.8.0 + CommunityModules + TLAPS classpath")
        }
        _ => {
            eprintln!("TLC (library) skipped: ANABASIS_TLC_LIBRARY is not set");
            return None;
        }
    };
    let (java, _) = tlc_checker()?;
    Some((java, cp))
}

/// TLC 1.8.0 + CommunityModules + TLAPS on `spec` in `dir`.
fn library_tlc_in(
    (java, cp): &(PathBuf, String),
    dir: &Path,
    spec: &str,
    flags: &[&str],
) -> (Outcome, String) {
    let scratch = dir.join(format!("tlc-lib-{spec}"));
    let out = Command::new(java)
        .arg(format!("-Djava.io.tmpdir={}", scratch.display()))
        .args(["-XX:+UseParallelGC", "-cp"])
        .arg(cp)
        .arg("tlc2.TLC")
        .arg("-metadir")
        .arg(scratch.join("meta"))
        .args(args(spec, flags))
        .current_dir(dir)
        .output()
        .expect("library TLC runs");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (outcome(out.status.code(), &stdout), stdout)
}

/// TLC with the library on a copy of the fixture: the files named after
/// `spec` (`Spec.tla`, `Spec.cfg`, and a module `SpecInner.tla` it loads).
fn library_tlc(spec: &str, flags: &[&str]) -> Option<(Outcome, String)> {
    let tlc = library_tlc_checker()?;
    let dir = TempDir::new(&format!("tla-lib-{spec}-{}", flags.join("")));
    for entry in fs::read_dir(fixtures()).expect("the fixtures") {
        let path = entry.expect("a fixture").path();
        let name = path.file_name().expect("a file name").to_string_lossy();
        if path.is_file() && name.starts_with(spec) {
            fs::copy(&path, dir.0.join(&*name)).expect("a fixture copies");
        }
    }
    Some(library_tlc_in(&tlc, &dir.0, spec, flags))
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

/// The run ends with `exit`, `distinct`, `trace` on anabasis and on TLC
/// 1.8.0 with the CommunityModules jar and TLAPS library.
fn ends_as_library_tlc(
    spec: &str,
    flags: &[&str],
    exit: i32,
    distinct: Option<u64>,
    trace: usize,
) -> (String, Option<String>) {
    let (mine, stdout) = anabasis(spec, flags);
    let want = Outcome {
        exit,
        distinct,
        trace,
    };
    assert_eq!(mine, want, "anabasis tla {spec} {flags:?}:\n{stdout}");
    let tlc_out = library_tlc(spec, flags).map(|(theirs, out)| {
        assert_eq!(theirs, want, "library TLC on {spec} {flags:?}:\n{out}");
        out
    });
    (stdout, tlc_out)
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
         Error: unsupported: the module Json (Helper.tla:3), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC\n\
         Error: unsupported: the module Missing (Helper.tla:3): it is not a standard module the checker implements, and there is no Missing.tla next to the spec\n\
         anabasis tla stops here instead of giving a verdict that could differ from TLC's.\n"
    );
}

/// TLC 1.7.4 stops on `POSTCONDITION`, and TLC 1.8.0 answers differently from the checker.
#[test]
fn a_configuration_keyword_tlc_does_not_read_is_refused_by_name_with_255() {
    let (mine, stdout) = anabasis("Postcond", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert_eq!(
        stdout,
        "Error: unsupported: the configuration keyword POSTCONDITION (Postcond.cfg:4): TLC 1.8.0 reads it and the checker answers differently (a constant postcondition, a liveness violation)\n\
         anabasis tla stops here instead of giving a verdict that could differ from TLC's.\n"
    );
    if let Some(theirs) = tlc("Postcond", &[]) {
        assert_eq!(
            theirs.exit, 255,
            "TLC 1.7.4 reads POSTCONDITION: re-check refusal"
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
        stdout.contains("the configuration keyword POSTCONDITION (nested/Holds.cfg:3)"),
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
    // TLC 1.7.4 fails to rebuild the counterexample of a spec with a register
    refused("Registers", &[], "a TLC register (Registers.tla:5)", true);
}

#[test]
fn a_module_file_is_scanned_even_when_the_spec_declares_one_of_its_name() {
    refused("Shadow", &[], "the module Json (Helper.tla:3)", false);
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
    // `-config Holds.cfg -config Postcond.cfg Holds.tla`
    refused(
        "Holds",
        &["-config", "Postcond.cfg"],
        "the configuration keyword POSTCONDITION (Postcond.cfg:4)",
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

#[test]
fn tlaps_theorems_and_proofs_run_and_hold() {
    ends_as_library_tlc("TlapsHolds", &[], 0, Some(3), 0);
}

#[test]
fn tlaps_spec_violating_invariant_matches_tlc() {
    let (out, _) = ends_as_library_tlc("TlapsUnsafe", &[], 12, Some(4), 4);
    assert!(out.contains("Invariant Small is violated."), "{out}");
}

#[test]
fn functions_compared_operators_drive_reachable_states() {
    ends_as_library_tlc("LibFunctions", &[], 0, Some(3), 0);
}

#[test]
fn finitesetsext_max_and_min_drive_reachable_states() {
    let (out, _) = ends_as_library_tlc("LibFiniteSetsExt", &[], 12, Some(4), 4);
    assert!(out.contains("Invariant Small is violated."), "{out}");
}

#[test]
fn sequencesext_prefix_and_removeat_drive_reachable_states() {
    ends_as_library_tlc("LibSequencesExt", &[], 0, Some(4), 0);
}

#[test]
fn undirected_graphs_compared_operators_drive_reachable_states() {
    ends_as_library_tlc("LibGraphs", &[], 0, Some(32), 0);
}

#[test]
fn bitwise_and_or_xor_drive_reachable_states() {
    ends_as_library_tlc("LibBitwise", &[], 0, Some(8), 0);
}

#[test]
fn bagsext_add_and_remove_drive_reachable_states() {
    ends_as_library_tlc("LibBagsExt", &[], 0, Some(3), 0);
}

#[test]
fn relation_strict_total_order_drives_reachable_states() {
    ends_as_library_tlc("LibRelation", &[], 0, Some(4), 0);
}

#[test]
fn community_operators_agree_value_by_value_with_tlc() {
    let (mine, tlc_out) = ends_as_library_tlc("LibValues", &[], 0, Some(0), 0);
    let extract = |out: &str| -> Vec<String> {
        out.lines()
            .filter(|l| l.starts_with("<<\"v"))
            .map(str::to_string)
            .collect()
    };
    let mine_lines = extract(&mine);
    let expected: Vec<&str> = vec![
        "<<\"v01\", {}>>",
        "<<\"v02\", {1, 2}>>",
        "<<\"v03\", {1, 2}>>",
        "<<\"v04\", {1, 4, 9}>>",
        "<<\"v05\", <<\"a\", \"b\">>>>",
        "<<\"v06\", [x |-> 1, y |-> 2]>>",
        "<<\"v07\", <<>>>>",
        "<<\"v08\", 4>>",
        "<<\"v09\", <<\"r\", <<\"q\", <<\"p\", <<>>>>>>>>>>",
        "<<\"v10\", <<\"c\", <<\"b\", <<\"a\", <<>>>>>>>>>>",
        "<<\"v11\", 7>>",
        "<<\"v12\", 3>>",
        "<<\"v13\", 1>>",
        "<<\"v14\", -5>>",
        "<<\"v15\", -5>>",
        "<<\"v16\", 4>>",
        "<<\"v17\", 0>>",
        "<<\"v18\", TRUE>>",
        "<<\"v19\", TRUE>>",
        "<<\"v20\", FALSE>>",
        "<<\"v21\", FALSE>>",
        "<<\"v22\", TRUE>>",
        "<<\"v23\", TRUE>>",
        "<<\"v24\", TRUE>>",
        "<<\"v25\", FALSE>>",
        "<<\"v26\", <<1, 3>>>>",
        "<<\"v27\", <<2, 3>>>>",
        "<<\"v28\", <<1, 2>>>>",
        "<<\"v29\", <<>>>>",
        "<<\"v30\", TRUE>>",
        "<<\"v31\", FALSE>>",
        "<<\"v32\", TRUE>>",
        "<<\"v33\", TRUE>>",
        "<<\"v34\", {{3}, {1, 2}}>>",
        "<<\"v35\", TRUE>>",
        "<<\"v36\", FALSE>>",
        "<<\"v37\", TRUE>>",
        "<<\"v38\", FALSE>>",
        "<<\"v39\", 8>>",
        "<<\"v40\", 64>>",
        "<<\"v41\", 1>>",
        "<<\"v42\", TRUE>>",
        "<<\"v43\", TRUE>>",
        "<<\"v44\", 1>>",
        "<<\"v45\", 7>>",
        "<<\"v46\", 6>>",
        "<<\"v47\", 0>>",
        "<<\"v48\", 7>>",
        "<<\"v49\", 0>>",
        "<<\"v50\", 512>>",
        "<<\"v51\", 131071>>",
        "<<\"v52\", 1>>",
        "<<\"v53\", 1>>",
        "<<\"v54\", TRUE>>",
        "<<\"v55\", FALSE>>",
        "<<\"v56\", FALSE>>",
        "<<\"v57\", TRUE>>",
        "<<\"v58\", [a |-> 1]>>",
        "<<\"v59\", [a |-> 2]>>",
        "<<\"v60\", <<1, 1, 1>>>>",
        "<<\"v61\", (2 :> 1)>>",
        "<<\"v62\", <<1>>>>",
        "<<\"v63\", <<1>>>>",
        "<<\"v64\", <<>>>>",
    ];
    assert_eq!(mine_lines, expected, "anabasis printed lines:\n{mine}");
    if let Some(tlc_out) = tlc_out {
        assert_eq!(extract(&tlc_out), mine_lines, "library TLC:\n{tlc_out}");
    }
}

#[test]
fn not_compared_native_operator_used_directly_is_refused() {
    refused(
        "RefuseDirect",
        &[],
        "the operator SetToSeq of the module SequencesExt (RefuseDirect.tla:5): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn not_compared_native_operator_through_plain_library_operator_is_refused() {
    refused(
        "RefuseIndirect",
        &[],
        "the operator IsInjective of the module Functions (RefuseIndirect.tla:5): the checker replaces it with code not compared with TLC (through Injection)",
        false,
    );
}

#[test]
fn not_compared_native_operator_through_instance_is_refused() {
    refused(
        "RefuseInstance",
        &[],
        "the operator IsInjective of the module Functions (RefuseInstance.tla:6): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn not_compared_native_operator_named_in_config_is_refused() {
    refused(
        "RefuseCfgOp",
        &[],
        "the operator IsInjective of the module Functions (named in the configuration (RefuseCfgOp.cfg:3)): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn bitwise_not_is_refused_by_name() {
    refused(
        "RefuseBitwiseNot",
        &[],
        "the operator Not of the module Bitwise (RefuseBitwiseNot.tla:6): the checker replaces it with code not compared with TLC",
        false,
    );
}

/// TLC with the CommunityModules jar replaces `ToCBOR` of any module named
/// `CBOR` with Java, also the spec's own: its `<<99>>` is not what TLC runs.
#[test]
fn a_module_tlc_has_java_for_and_the_checker_has_not_is_refused_with_its_file() {
    let dir = TempDir::new("tla-local-cbor");
    fs::write(
        dir.0.join("CBOR.tla"),
        "---- MODULE CBOR ----\nToCBOR(v) == <<99>>\n====\n",
    )
    .expect("writes CBOR.tla");
    fs::write(
        dir.0.join("LocalCbor.tla"),
        "---- MODULE LocalCbor ----\n\
         EXTENDS Naturals, CBOR, Functions\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 2\n\
         Same == ToCBOR(x) = <<99>>\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("LocalCbor.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Same\n",
    )
    .expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "LocalCbor", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the module CBOR (LocalCbor.tla:2), from the TLA+ CommunityModules: TLC replaces its operators with Java code the checker does not have"
        ),
        "{stdout}"
    );
    // what the refusal is for: with the jar TLC does not see the invariant hold
    if let Some(tlc) = library_tlc_checker() {
        let (theirs, out) = library_tlc_in(&tlc, &dir.0, "LocalCbor", &[]);
        assert_ne!(theirs.exit, 0, "library TLC on LocalCbor:\n{out}");
    }
}

#[test]
fn theorem_named_in_configuration_is_refused_and_tlc_exits_151() {
    refused(
        "TheoremInCfg",
        &[],
        "the theorem Small named in the configuration (TheoremInCfg.cfg:3): TLC takes only definitions",
        false,
    );
    if let Some(theirs) = tlc("TheoremInCfg", &[]) {
        assert_eq!(theirs.exit, 151, "TLC 1.7.4 on TheoremInCfg: {theirs:?}");
    }
}

#[test]
fn named_theorem_referenced_by_definition_is_scanned() {
    refused(
        "TheoremRefOp",
        &[],
        "the operator IsInjective of the module Functions (TheoremRefOp.tla:7): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn not_compared_native_operator_only_in_proof_is_not_refused() {
    ends_as_library_tlc("ProofOnlyOp", &[], 0, Some(3), 0);
}

/// A fold whose result depends on the order it combines in. With copies of
/// `Functions.tla` and `Folds.tla` next to the spec TLC 1.7.4 runs their
/// text and combines one way; TLC with the CommunityModules jar, and the
/// checker, run their own code and combine the other way.
#[test]
fn a_copy_of_an_embedded_module_with_native_code_next_to_the_spec_is_refused() {
    let dir = TempDir::new("tla-local-copies");
    let lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../everystate/lib");
    for module in ["Functions.tla", "Folds.tla"] {
        fs::copy(lib.join(module), dir.0.join(module)).expect("a module copies");
    }
    fs::write(
        dir.0.join("LocalCopies.tla"),
        "---- MODULE LocalCopies ----\n\
         EXTENDS Naturals, Sequences, Functions\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 2\n\
         Order == FoldFunctionOnSet(LAMBDA a, b : <<a>> \\o b, <<>>, <<1, 2>>, {1, 2}) = <<2, 1>>\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("LocalCopies.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Order\n",
    )
    .expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "LocalCopies", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the file Functions.tla next to the spec (LocalCopies.tla:2): the checker and TLC with the CommunityModules jar replace operators of a module of that name, and TLC without the jar runs the file as written"
        ),
        "{stdout}"
    );
    // what the refusal is for: the two TLCs answer differently
    if let (Some(tlc), Some(library)) = (tlc_checker(), library_tlc_checker()) {
        assert_eq!(tlc_in(&tlc, &dir.0, "LocalCopies", &[]).exit, 12);
        let (theirs, out) = library_tlc_in(&library, &dir.0, "LocalCopies", &[]);
        assert_eq!(theirs.exit, 0, "library TLC on LocalCopies:\n{out}");
    }
}

/// The checker looks for `Functions` among the modules it embeds before it
/// looks inside the spec, so the spec's own `Range` was not what it ran.
#[test]
fn a_module_written_inside_the_spec_is_refused() {
    let dir = TempDir::new("tla-nested");
    fs::write(
        dir.0.join("Nested.tla"),
        "---- MODULE Nested ----\n\
         EXTENDS Naturals\n\
         ---- MODULE Functions ----\n\
         Range(f) == {42}\n\
         ====\n\
         ---- MODULE Uses ----\n\
         EXTENDS Functions\n\
         ====\n\
         VARIABLE x\n\
         I == INSTANCE Uses\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 2\n\
         Mine == I!Range(<<x>>) = {42}\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("Nested.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Mine\n",
    )
    .expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "Nested", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the module Functions written inside another (Nested.tla:3): the checker and TLC do not find such a module the same way"
        ),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        let theirs = tlc_in(&tlc, &dir.0, "Nested", &[]);
        assert_eq!((theirs.exit, theirs.distinct), (0, Some(2)), "{theirs:?}");
    }
}

/// The checker replaces `Range` of any module named `Functions` with its
/// own code, also when that module is the spec; TLC 1.7.4 runs the spec's.
#[test]
fn a_spec_named_like_a_module_with_native_code_is_refused() {
    let dir = TempDir::new("tla-root-name");
    fs::write(
        dir.0.join("Functions.tla"),
        "---- MODULE Functions ----\n\
         EXTENDS Naturals\n\
         VARIABLE x\n\
         Range(f) == {42}\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 3\n\
         Mine == Range(<<x>>) = {42}\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("Functions.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Mine\n",
    )
    .expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "Functions", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "a spec's module named Functions (Functions.tla:1): the checker or TLC has its own code for a module of that name"
        ),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        let theirs = tlc_in(&tlc, &dir.0, "Functions", &[]);
        assert_eq!((theirs.exit, theirs.distinct), (0, Some(3)), "{theirs:?}");
    }
}

#[test]
fn another_module_named_like_an_embedded_one_with_native_code_is_refused() {
    let dir = TempDir::new("tla-local-functions");
    fs::write(
        dir.0.join("Functions.tla"),
        "---- MODULE Functions ----\n\
         Range(f) == {}\n\
         IsInjective(f) == FALSE\n\
         ====\n",
    )
    .expect("writes Functions.tla");
    fs::write(
        dir.0.join("LocalFunc.tla"),
        "---- MODULE LocalFunc ----\n\
         EXTENDS Naturals, Functions\n\
         VARIABLE s\n\
         Init == s = Range(<<1, 2>>)\n\
         Next == UNCHANGED s\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(dir.0.join("LocalFunc.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "LocalFunc", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the file Functions.tla next to the spec (LocalFunc.tla:2): the checker and TLC with the CommunityModules jar replace operators of a module of that name, and TLC without the jar runs the file as written"
        ),
        "{stdout}"
    );
}

#[test]
fn different_local_copy_of_non_native_embedded_module_runs_as_user_module() {
    let dir = TempDir::new("tla-local-relation");
    fs::write(
        dir.0.join("Relation.tla"),
        "---- MODULE Relation ----\n\
         EXTENDS Naturals\n\
         CustomLt(a, b) == a < b\n\
         ====\n",
    )
    .expect("writes Relation.tla");
    fs::write(
        dir.0.join("LocalRel.tla"),
        "---- MODULE LocalRel ----\n\
         EXTENDS Naturals, Relation\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == IF CustomLt(x, 2) THEN x' = x + 1 ELSE UNCHANGED x\n\
         Inv == CustomLt(x, 3)\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("LocalRel.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Inv\n",
    )
    .expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "LocalRel", &[]);
    let want = Outcome {
        exit: 0,
        distinct: Some(3),
        trace: 0,
    };
    assert_eq!(mine, want, "{stdout}");
    if let Some(tlc) = library_tlc_checker() {
        let (theirs, tlc_out) = library_tlc_in(&tlc, &dir.0, "LocalRel", &[]);
        assert_eq!(theirs, want, "{tlc_out}");
    }
}

#[test]
/// TLC 1.8.0 loads `Sequences` for its own trace module, so the file counts
/// even for a spec that does not extend it.
fn a_file_named_like_a_standard_module_next_to_the_spec_is_refused() {
    let dir = TempDir::new("tla-local-sequences");
    fs::write(
        dir.0.join("Sequences.tla"),
        "---- MODULE Sequences ----\n====\n",
    )
    .expect("writes Sequences.tla");
    fs::write(
        dir.0.join("LocalSeq.tla"),
        "---- MODULE LocalSeq ----\n\
         EXTENDS Naturals\n\
         VARIABLE q\n\
         Init == q = 1\n\
         Next == UNCHANGED q\n\
         ====\n",
    )
    .expect("writes spec");
    fs::write(dir.0.join("LocalSeq.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");

    let (mine, stdout) = anabasis_in(&dir.0, "LocalSeq", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the file Sequences.tla next to the spec: TLC loads it in place of its standard module Sequences, the checker does not"
        ),
        "{stdout}"
    );
}

#[test]
fn alias_on_violation_matches_library_tlc_and_prints_alias_fields() {
    let (out, tlc_out) = ends_as_library_tlc("AliasViolation", &[], 12, Some(4), 4);
    assert!(out.contains("/\\ val = 3\n/\\ doubled = 6"), "{out}");
    if let Some(tlc_out) = tlc_out {
        assert!(
            tlc_out.contains("/\\ val = 3\n/\\ doubled = 6"),
            "{tlc_out}"
        );
    }
}

#[test]
fn alias_on_liveness_lasso_with_primed_variables_matches_library_tlc() {
    let (out, tlc_out) = ends_as_library_tlc("AliasLasso", &[], 13, Some(2), 2);
    assert!(out.contains("/\\ cur = 0\n/\\ nxt = 1"), "{out}");
    assert!(out.contains("/\\ cur = 1\n/\\ nxt = 0"), "{out}");
    if let Some(tlc_out) = tlc_out {
        assert!(tlc_out.contains("/\\ cur = 0\n/\\ nxt = 1"), "{tlc_out}");
        assert!(tlc_out.contains("/\\ cur = 1\n/\\ nxt = 0"), "{tlc_out}");
    }
}

#[test]
fn alias_whose_evaluation_fails_matches_library_tlc() {
    let (out, tlc_out) = ends_as_library_tlc("AliasEvalErr", &[], 12, Some(4), 4);
    assert!(out.contains("/\\ _ALIASEvalError ="), "{out}");
    if let Some(tlc_out) = tlc_out {
        assert!(tlc_out.contains("/\\ _ALIASEvalError ="), "{tlc_out}");
    }
}

#[test]
fn an_alias_the_spec_cannot_see_is_an_alias_error_as_in_tlc() {
    // `Shown` is a definition of a module the spec instantiates under a
    // name: the spec itself has no `Shown`.
    let (out, tlc_out) = ends_as_library_tlc("AliasUnseen", &[], 12, Some(4), 4);
    let expected = "/\\ _ALIASEvalError = \"The alias Shown specified in the configuration file\\nis not defined in the specification.\"";
    assert!(out.contains(expected), "{out}");
    if let Some(tlc_out) = tlc_out {
        assert!(tlc_out.contains(expected), "{tlc_out}");
    }
}

#[test]
fn an_alias_that_is_not_a_plain_record_of_the_spec_is_refused() {
    let why = |alias: &str, cfg: &str| {
        format!(
            "the ALIAS {alias} ({cfg}.cfg): tla runs an alias only when the spec defines it, without parameters, as a record written [field |-> ...] with no field starting with _"
        )
    };
    // a field TLC treats specially
    refused(
        "AliasUnderscore",
        &[],
        &why("Shown", "AliasUnderscore"),
        false,
    );
    // a record built another way could carry one
    refused("AliasBuilt", &[], &why("Shown", "AliasBuilt"), false);
    // nothing the spec's files define
    refused("AliasUndefined", &[], &why("Nope", "AliasUndefined"), false);
}

#[test]
fn tlcget_level_is_refused_because_tlc_versions_disagree() {
    refused(
        "Level",
        &[],
        "TLCGet(\"level\") (Level.tla:7): TLC 1.7.4 and TLC 1.8.0 give different levels, so tla has no single answer to give",
        false,
    );
}

#[test]
fn tlcget_config_is_refused() {
    refused(
        "TlcGetConfig",
        &[],
        "TLCGet (TlcGetConfig.tla:7): only TLCGet(\"distinct\") and integer registers have been compared with TLC",
        false,
    );
}

#[test]
fn indented_action_with_tlcget_distinct_after_invariant_is_refused() {
    refused(
        "IndentedDistinct",
        &[],
        "TLCGet(\"distinct\") (IndentedDistinct.tla:7)",
        false,
    );
}

#[test]
fn text_after_module_end_with_decimals_and_big_numbers_runs() {
    ends("AfterEnd", &[], 0, Some(3), 0);
}

#[test]
fn view_with_property_is_refused() {
    refused(
        "ViewProp",
        &[],
        "the configuration keyword VIEW with a PROPERTY (ViewProp.cfg): TLC rebuilds the counterexample of a temporal property from the view, and it can differ",
        false,
    );
}

#[test]
fn view_without_property_runs_as_on_tlc() {
    ends("ViewOnly", &[], 0, Some(2), 0);
}
