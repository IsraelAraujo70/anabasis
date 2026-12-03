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

/// Configuration keywords not compared with TLC (such as `_PERIODIC`) are refused by name.
#[test]
fn a_configuration_keyword_tlc_does_not_read_is_refused_by_name_with_255() {
    let dir = TempDir::new("tla-periodic-cfg");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nDone == TRUE\n====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("M.cfg"),
        "INIT Init\nNEXT Next\n\\* _PERIODIC in a comment is not a use\n_PERIODIC Done\n",
    )
    .expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert_eq!(
        stdout,
        "Error: unsupported: the configuration keyword _PERIODIC (M.cfg:4): it has not been compared with TLC\n\
         anabasis tla stops here instead of giving a verdict that could differ from TLC's.\n"
    );
    if let Some(tlc) = tlc_checker() {
        assert_eq!(
            tlc_in(&tlc, &dir.0, "M", &[]).exit,
            255,
            "TLC 1.7.4 reads _PERIODIC: re-check refusal"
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
        stdout.contains("the configuration keyword _PERIODIC (nested/Holds.cfg:3)"),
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
    // `-config Holds.cfg -config nested/Holds.cfg Holds.tla`
    refused(
        "Holds",
        &["-config", "nested/Holds.cfg"],
        "the configuration keyword _PERIODIC (nested/Holds.cfg:3)",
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
        "the operator ReplaceAllSubSeqs of the module SequencesExt (RefuseDirect.tla:5): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn not_compared_native_operator_through_plain_library_operator_is_refused() {
    refused(
        "RefuseIndirect",
        &[],
        "the operator FoldBag of the module BagsExt (RefuseIndirect.tla:5): the checker replaces it with code not compared with TLC (through SumBag)",
        false,
    );
}

#[test]
fn not_compared_native_operator_through_instance_is_refused() {
    refused(
        "RefuseInstance",
        &[],
        "the operator FoldBag of the module BagsExt (RefuseInstance.tla:6): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn not_compared_native_operator_named_in_config_is_refused() {
    refused(
        "RefuseCfgOp",
        &[],
        "the operator FoldBag of the module BagsExt (named in the configuration (RefuseCfgOp.cfg:3)): the checker replaces it with code not compared with TLC",
        false,
    );
}

#[test]
fn bitwise_not_runs_as_on_library_tlc() {
    ends_as_library_tlc("RefuseBitwiseNot", &[], 0, Some(4), 0);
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
        "the operator FoldBag of the module BagsExt (TheoremRefOp.tla:7): the checker replaces it with code not compared with TLC",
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
        "TLCGet(\"level\") (Level.tla:7): TLC 1.7.4 and TLC 1.8.0 give different levels here",
        false,
    );
}

#[test]
fn tlcget_config_fixture_matches_tlc_1_8_0() {
    ends_as_library_tlc("TlcGetConfig", &[], 0, Some(3), 0);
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

/// Runs `anabasis tla` on `spec` in `dir`, and compares against both TLC 1.7.4
/// and TLC 1.8.0 with the library when configured.
fn ends_in_both_tlcs(
    dir: &Path,
    spec: &str,
    flags: &[&str],
    exit: i32,
    distinct: Option<u64>,
    trace: usize,
) -> String {
    let (mine, stdout) = anabasis_in(dir, spec, flags);
    let want = Outcome {
        exit,
        distinct,
        trace,
    };
    assert_eq!(mine, want, "anabasis tla {spec} {flags:?}:\n{stdout}");
    if let Some(tlc) = tlc_checker() {
        let theirs = tlc_in(&tlc, dir, spec, flags);
        assert_eq!(
            theirs,
            want,
            "TLC 1.7.4 on {spec} in {} {flags:?}",
            dir.display()
        );
    }
    if let Some(lib) = library_tlc_checker() {
        let (theirs, tlc_out) = library_tlc_in(&lib, dir, spec, flags);
        assert_eq!(
            theirs,
            want,
            "TLC 1.8.0+lib on {spec} in {} {flags:?}:\n{tlc_out}",
            dir.display()
        );
    }
    stdout
}

/// Issue #160 item 1: duplicate or shadowed symbols in scope (bound variables,
/// operator parameters, LET definitions, recursive declarations, and
/// redefinitions of in-scope declarations/imports) fail semantic analysis with
/// exit 150 as on TLC 1.7.4 and 1.8.0, while textual-order non-shadowing uses
/// still succeed.
#[test]
fn duplicate_and_shadowed_symbols_match_tlc_1_7_4_and_1_8_0() {
    let base = "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x\n";
    let rejected: &[(&str, &str, &str)] = &[
        (
            "bound_vs_var_fndef",
            "Sq == [x \\in {1, 2} |-> x * x]\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_var_quant",
            "Q == \\A x \\in {1, 2} : x > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_var_choose",
            "Q == CHOOSE x \\in {1, 2} : x > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_var_setfilter",
            "Q == {x \\in {1, 2} : x > 0}\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_var_setmap",
            "Q == {x + 1 : x \\in {1, 2}}\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_def_before",
            "Foo == 1\nQ == \\A Foo \\in {1, 2} : Foo > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_extends_nat",
            "Q == \\A Nat \\in {1, 2} : Nat > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_builtin_boolean",
            "Q == \\A BOOLEAN \\in {1, 2} : TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_vs_outer_bound",
            "Q == \\A y \\in {1, 2} : \\E y \\in {1, 2} : y > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_dup_same_quant",
            "Q == \\A y, y \\in {1, 2} : y > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "bound_dup_tuple",
            "Q == \\A <<y, y>> \\in {<<1, 1>>} : y > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        ("param_vs_var", "Op(x) == x + 1\n", "INIT Init\nNEXT Next\n"),
        ("param_dup", "Op(y, y) == y\n", "INIT Init\nNEXT Next\n"),
        (
            "param_vs_extends",
            "Op(Nat) == Nat\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "lambda_vs_var",
            "Ap(F(_), v) == F(v)\nQ == Ap(LAMBDA x : x, 1)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "tquant_vs_var",
            "Q == \\EE x : x = 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_vs_var",
            "Q == LET x == 1 IN x\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_vs_def_before",
            "Foo == 1\nQ == LET Foo == 2 IN Foo\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_vs_param",
            "Op(y) == LET y == 1 IN y\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_vs_bound",
            "Q == \\A y \\in {1} : LET y == 2 IN y = 2\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_dup_same",
            "Q == LET y == 1\n         y == 2\n     IN y\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_param_vs_var",
            "Q == LET F(x) == x IN F(1)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_param_vs_sibling_before",
            "Q == LET y == 1\n         F(y) == y\n     IN F(1)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_let_self",
            "RECURSIVE F(_)\nF(a) == LET F == 1 IN F\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_param_self",
            "RECURSIVE F(_)\nF(F) == F\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recfn_param_vs_self",
            "f[f \\in {1, 2}] == f\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "own_def_redefines_extends",
            "Nat == {1}\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "unused_theorem_shadow",
            "THEOREM T == \\A x \\in {1, 2} : x > 0\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "param_same_as_op_name",
            "Op(Op) == Op\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "let_param_same_as_op_name",
            "Q == LET f(f) == f IN f(1)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_trailing_in_let",
            "Q == LET y == 1 RECURSIVE F(_) IN y\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_missing_module",
            "RECURSIVE F(_)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_missing_let",
            "Q == LET RECURSIVE F(_) y == 1 IN y\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_arity_mismatch_module",
            "RECURSIVE F(_)\nF(a, b) == a\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "recursive_arity_mismatch_let",
            "Q == LET RECURSIVE F(_) F(a, b) == a IN F(1, 2)\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "theorem_assume_prove_shadow",
            "THEOREM ASSUME \\A x \\in {1, 2} : TRUE PROVE TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "theorem_assume_prove_new_shadow",
            "THEOREM ASSUME NEW x PROVE TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "redefine_fixed_eq",
            "a = b == TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "redefine_fixed_cross",
            "a \\X b == TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "param_fixed_eq",
            "Op(_=_, a, b) == a = b\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "param_fixed_cross",
            "Op(_\\X_, a, b) == TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "assume_new_fixed_eq",
            "THEOREM T == ASSUME NEW _=_ PROVE TRUE\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "constant_fixed_eq",
            "CONSTANT _=_\n",
            "INIT Init\nNEXT Next\n",
        ),
    ];
    for (name, extra, cfg) in rejected {
        let dir = TempDir::new(&format!("tla-shadow-{name}"));
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
        assert!(
            out.contains("Parsing or semantic analysis failed."),
            "{name}:\n{out}"
        );
    }

    // Named INSTANCE prefix and named ASSUME..PROVE theorem exported across EXTENDS.
    for (label, extra) in [
        ("inst_prefix_redef", "I == 2\n"),
        ("inst_prefix_bound", "Q == \\A I \\in {1, 2} : TRUE\n"),
        ("assume_prove_thm_redef", "Th == 1\n"),
    ] {
        let dir = TempDir::new(&format!("tla-shadow-ext-{label}"));
        fs::write(dir.0.join("H.tla"), "---- MODULE H ----\nFoo == 1\n====\n").expect("writes H");
        fs::write(
            dir.0.join("Mid.tla"),
            "---- MODULE Mid ----\nI == INSTANCE H\nTHEOREM Th == ASSUME TRUE PROVE TRUE\n====\n",
        )
        .expect("writes Mid");
        fs::write(
            dir.0.join("M.tla"),
            format!("---- MODULE M ----\nEXTENDS Naturals, Mid\nVARIABLE x\n{extra}Init == x = 0\nNext == x' = x\n====\n"),
        )
        .expect("writes M");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
        assert!(
            out.contains("Parsing or semantic analysis failed."),
            "{label}:\n{out}"
        );
    }

    // Unnamed INSTANCE colliding with VARIABLE, CONSTANT, RECURSIVE, named
    // THEOREM/ASSUME (plain or ASSUME..PROVE, in either order, including LOCAL),
    // named INSTANCE prefix, or a different-arity operator.
    let dir = TempDir::new("tla-shadow-unnamed-inst");
    fs::write(dir.0.join("H.tla"), "---- MODULE H ----\nx == 2\n====\n").expect("writes H");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nINSTANCE H\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
    assert!(
        out.contains("Parsing or semantic analysis failed."),
        "unnamed_inst_vs_var:\n{out}"
    );

    for (label, b_body, m_extra) in [
        (
            "inst_ap_thm",
            "THEOREM T == ASSUME TRUE PROVE TRUE\n",
            "T == 1\nINSTANCE B\n",
        ),
        (
            "local_inst_ap_thm",
            "THEOREM T == ASSUME TRUE PROVE TRUE\n",
            "T == 1\nLOCAL INSTANCE B\n",
        ),
        (
            "inst_plain_thm",
            "THEOREM T == TRUE\n",
            "T == 1\nINSTANCE B\n",
        ),
        (
            "inst_named_assume",
            "ASSUME T == TRUE\n",
            "T == 1\nINSTANCE B\n",
        ),
        (
            "earlier_thm_then_inst_op",
            "T == 1\n",
            "THEOREM T == TRUE\nINSTANCE B\n",
        ),
        (
            "earlier_ap_then_inst_op",
            "T == 1\n",
            "THEOREM T == ASSUME TRUE PROVE TRUE\nINSTANCE B\n",
        ),
        (
            "earlier_assume_then_inst_op",
            "T == 1\n",
            "ASSUME T == TRUE\nINSTANCE B\n",
        ),
        ("diff_arity_inst", "Op(a) == a\n", "Op == 1\nINSTANCE B\n"),
    ] {
        let dir = TempDir::new(&format!("tla-shadow-uinst-{label}"));
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(
            dir.0.join("M.tla"),
            format!(
                "---- MODULE M ----\nVARIABLE x\n{m_extra}Init == x = 0\nNext == x' = x\n====\n"
            ),
        )
        .expect("writes M");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
        assert!(
            out.contains("Parsing or semantic analysis failed."),
            "{label}:\n{out}"
        );
    }

    // Unnamed INSTANCE does NOT leak the instantiated module's named INSTANCE
    // prefixes into scope, and re-instantiating the same theorem is allowed.
    let dir = TempDir::new("tla-shadow-uinst-ok");
    fs::write(dir.0.join("C.tla"), "---- MODULE C ----\nFoo == 1\n====\n").expect("writes C");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nI == INSTANCE C\nTHEOREM Th == ASSUME TRUE PROVE TRUE\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nVARIABLE x\nINSTANCE B\nINSTANCE B\nI == 1\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);

    // Also CONSTANT shadowing and non-shadowing textual-order cases.
    let dir = TempDir::new("tla-shadow-const");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals\nCONSTANT C\nVARIABLE x\nInit == x = C\nNext == x' = x\nQ == \\A C \\in {1, 2} : C > 0\n====\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("M.cfg"),
        "CONSTANT C = 1\nINIT Init\nNEXT Next\n",
    )
    .expect("writes cfg");
    let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
    assert!(out.contains("Multiply-defined symbol 'C'"), "{out}");

    // Positive controls: names defined later in textual order, non-recursive
    // LET with same name as enclosing def, sibling quantifiers, recursive
    // functions/LET operators, and re-declaring an EXTENDS VARIABLE.
    let accepted: &[(&str, &str)] = &[
        (
            "bound_vs_def_after",
            "Q == \\A Foo \\in {1, 2} : Foo > 0\nFoo == 1\n",
        ),
        ("param_vs_def_after", "Op(Foo) == Foo + 1\nFoo == 1\n"),
        ("let_vs_def_after", "Q == LET Foo == 2 IN Foo\nFoo == 1\n"),
        ("let_same_as_enclosing_def", "Q == LET Q == 1 IN Q\n"),
        (
            "let_param_vs_sibling_after",
            "Q == LET F(y) == y\n         y == 1\n     IN F(1)\n",
        ),
        (
            "sibling_quantifiers",
            "Q == (\\A y \\in {1, 2} : y > 0) /\\ (\\A y \\in {1, 2} : y > 0)\n",
        ),
        (
            "recfn_and_let_recursive",
            "f[y \\in {1, 2}] == IF y = 1 THEN 1 ELSE f[y - 1]\n\
             Q == LET RECURSIVE G(_)\n          G(a) == IF a = 0 THEN 0 ELSE G(a - 1)\n      IN G(1)\n",
        ),
    ];
    for (name, extra) in accepted {
        let dir = TempDir::new(&format!("tla-shadow-ok-{name}"));
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);
    }

    // Re-declaring a VARIABLE inherited via EXTENDS is accepted by SANY/TLC.
    let dir = TempDir::new("tla-shadow-ext-var");
    fs::write(
        dir.0.join("H.tla"),
        "---- MODULE H ----\nVARIABLE x\n====\n",
    )
    .expect("writes H");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals, H\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);
}

/// Issue #160 item 2: trailing text after the closing `====` of a module
/// (including unbalanced quotes and comments) is ignored as in TLC instead of
/// failing lexing with "Unterminated string" (exit 150).
#[test]
fn unbalanced_quote_and_comment_after_module_end_run_as_in_tlc() {
    let dir = TempDir::new("tla-after-end-quote");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\n\
         EXTENDS Naturals\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 3\n\
         Small == x < 3\n\
         ====\n\
         Notes: \"unbalanced quote here\n\
         (* also an unterminated block comment with ≥ and 1.5\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("M.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Small\n",
    )
    .expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(3), 0);

    // Prose mentioning `---- MODULE Other ----` mid-line, inside a block/line
    // comment, with a numeric/keyword/`_` name, or without a closing `====`
    // after the first module's `====` is also ignored as in TLC.
    let dir = TempDir::new("tla-after-end-fake-header");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\n\
         EXTENDS Naturals\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = (x + 1) % 3\n\
         Small == x < 3\n\
         ====\n\
         See ---- MODULE Other ---- for details with \"unclosed quote\n\
         (*\n\
         ---- MODULE Old ----\n\
         VARIABLE y\n\
         ====\n\
         *)\n\
         ---- MODULE 123 ----\n\
         ---- MODULE IF ----\n\
         ---- MODULE _ ----\n\
         ---- MODULE Fake ----\n\
         \"still ignored\n",
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("M.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Small\n",
    )
    .expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(3), 0);
}

/// Issue #160 item 3: a constant-level invariant that evaluates to FALSE stops
/// before checking with exit 151 ("The invariant of <name> is equal to FALSE")
/// as on TLC 1.7.4 and 1.8.0, instead of reporting a state violation (exit 12).
#[test]
fn constant_false_invariant_stops_before_checking_with_exit_151_as_in_tlc() {
    let base =
        "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x\n";

    // Cases that must stop before checking with exit 151.
    let const_false: &[(&str, &str, &str)] = &[
        (
            "eq_false",
            &format!("{base}Inv == 1 = 2\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "const_param",
            "---- MODULE M ----\nEXTENDS Naturals\nCONSTANT C\nVARIABLE x\nInit == x = 0\nNext == x' = x\nInv == C = 2\n====\n",
            "CONSTANT C = 1\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "no_vars",
            "---- MODULE M ----\nEXTENDS Naturals\nInv == 1 = 2\n====\n",
            "INVARIANT Inv\n",
        ),
        (
            "no_init_states",
            "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == FALSE\nNext == x' = x\nInv == 1 = 2\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "before_assume_false",
            &format!("{base}ASSUME FALSE\nInv == 1 = 2\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "let_const_false",
            &format!("{base}Inv == LET c == 1 IN c = 2\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "const_decl_false",
            "---- MODULE M ----\nEXTENDS Naturals\nCONSTANT Inv\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "CONSTANT Inv = FALSE\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "const_val_override",
            &format!("{base}Inv == x = 0\n====\n"),
            "CONSTANT Inv = FALSE\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
    ];
    for (name, spec, cfg) in const_false {
        let dir = TempDir::new(&format!("tla-const-inv-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 151, None, 0);
        assert!(
            out.contains("The invariant of Inv is equal to FALSE"),
            "{name}:\n{out}"
        );
    }

    // Non-boolean config-assigned constant invariants and non-literal constant
    // expressions also stop with exit 151 (even when Init has 0 initial states).
    for (name, spec, cfg, expected_msg) in [
        (
            "const_decl_int_empty_init",
            "---- MODULE M ----\nCONSTANT Inv\nVARIABLE x\nInit == x \\in {}\nNext == x' = x\n====\n",
            "CONSTANT Inv = 42\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
            "The invariant of Inv is equal to 42",
        ),
        (
            "const_expr_int_empty_init",
            "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x \\in {}\nNext == x' = x\nInv == 1 + 1\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
            "The invariant of Inv is equal to 2",
        ),
    ] {
        let dir = TempDir::new(&format!("tla-const-inv-nonbool-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 151, None, 0);
        assert!(out.contains(expected_msg), "{name}:\n{out}");
    }

    // Constant TRUE invariant still passes (exit 0).
    let dir = TempDir::new("tla-const-inv-true");
    fs::write(dir.0.join("M.tla"), format!("{base}Inv == 1 = 1\n====\n")).expect("writes spec");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);

    // Non-boolean literal invariant imported via `INSTANCE ... WITH` matches
    // TLC: passes (exit 0) when Init has no states and fails at runtime when
    // evaluated on a state, rather than exiting 151 during setup.
    let dir = TempDir::new("tla-const-inv-inst-lit-empty");
    fs::write(
        dir.0.join("H.tla"),
        "---- MODULE H ----\nCONSTANT c\nInv == 1\n====\n",
    )
    .expect("writes H");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nVARIABLE x\nINSTANCE H WITH c <- 0\nInit == x \\in {}\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(0), 0);

    let dir = TempDir::new("tla-const-inv-inst-lit-state");
    fs::write(
        dir.0.join("H.tla"),
        "---- MODULE H ----\nCONSTANT c\nInv == 1\n====\n",
    )
    .expect("writes H");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nVARIABLE x\nINSTANCE H WITH c <- 0\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
    assert!(
        !matches!(mine.exit, 0 | 10..=13 | 151),
        "expected runtime evaluation error (not verdict or setup 151):\n{stdout}"
    );
    assert!(stdout.contains("non-boolean value"), "{stdout}");
    if let Some(tlc) = tlc_checker() {
        assert_eq!(tlc_in(&tlc, &dir.0, "M", &[]).exit, 75);
    }
    if let Some(lib) = library_tlc_checker() {
        assert_eq!(library_tlc_in(&lib, &dir.0, "M", &[]).0.exit, 75);
    }

    // State-level false invariant, PROPERTY []Inv, and impure TLCGet("distinct")
    // invariant still report exit 12 as on TLC.
    let exit_12: &[(&str, &str, &str)] = &[
        (
            "state_level_false",
            &format!("{base}Inv == (x = x) /\\ (1 = 2)\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "property_always_const_false",
            &format!("{base}Inv == 1 = 2\nP == []Inv\n====\n"),
            "INIT Init\nNEXT Next\nPROPERTY P\n",
        ),
        (
            "tlcget_distinct_false",
            &format!("{base}Inv == TLCGet(\"distinct\") < 0\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
    ];
    for (name, spec, cfg) in exit_12 {
        let dir = TempDir::new(&format!("tla-const-inv-12-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 12, None, 0);
    }
}

/// Issue #160 item 4: a local `.tla` file named like a TLC built-in Java-overridden
/// module (`TransitiveClosure`, `AnySet`, `_TLCTrace`, `_JsonTrace`) is refused
/// by name so `anabasis tla` never runs a TLA+ definition that TLC replaces with
/// Java, while a root spec named `TransitiveClosure` without `Warshall` keeps
/// running as on TLC.
#[test]
fn local_files_named_like_tlc_java_modules_are_refused() {
    // 1. Local TransitiveClosure.tla defining Warshall(R) == {} extended by M.tla.
    let dir = TempDir::new("tla-local-tc");
    fs::write(
        dir.0.join("TransitiveClosure.tla"),
        "---- MODULE TransitiveClosure ----\nWarshall(R) == {}\n====\n",
    )
    .expect("writes TransitiveClosure.tla");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\n\
         EXTENDS Naturals, TransitiveClosure\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = x\n\
         Inv == Warshall({<<1, 2>>}) = {}\n\
         ====\n",
    )
    .expect("writes M.tla");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the module TransitiveClosure (M.tla:2): TLC has built-in Java code for a module of that name that the checker does not have"
        ),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        assert_ne!(tlc_in(&tlc, &dir.0, "M", &[]).exit, 0);
    }
    if let Some(lib) = library_tlc_checker() {
        assert_ne!(library_tlc_in(&lib, &dir.0, "M", &[]).0.exit, 0);
    }

    // 2. Root spec named TransitiveClosure.tla defining Warshall(R) == {} is refused.
    let dir = TempDir::new("tla-root-tc-warshall");
    fs::write(
        dir.0.join("TransitiveClosure.tla"),
        "---- MODULE TransitiveClosure ----\n\
         EXTENDS Naturals\n\
         VARIABLE x\n\
         Warshall(R) == {}\n\
         Init == x = 0\n\
         Next == x' = x\n\
         Inv == Warshall({<<1, 2>>}) = {}\n\
         ====\n",
    )
    .expect("writes TransitiveClosure.tla");
    fs::write(
        dir.0.join("TransitiveClosure.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Inv\n",
    )
    .expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "TransitiveClosure", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains("a spec's module named TransitiveClosure (TransitiveClosure.tla:1)"),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        assert_ne!(tlc_in(&tlc, &dir.0, "TransitiveClosure", &[]).exit, 0);
    }

    // 2b. Root spec named TransitiveClosure.tla inheriting Warshall via EXTENDS is refused.
    let dir = TempDir::new("tla-root-tc-inherited-warshall");
    fs::write(
        dir.0.join("H.tla"),
        "---- MODULE H ----\n\
         VARIABLE x\n\
         Warshall(R) == R\n\
         Inv == (x = 0) /\\ (Warshall({<<1, 2>>, <<2, 3>>}) = {<<1, 2>>, <<2, 3>>})\n\
         ====\n",
    )
    .expect("writes H.tla");
    fs::write(
        dir.0.join("TransitiveClosure.tla"),
        "---- MODULE TransitiveClosure ----\n\
         EXTENDS H\n\
         Init == x = 0\n\
         Next == x' = x\n\
         ====\n",
    )
    .expect("writes TransitiveClosure.tla");
    fs::write(
        dir.0.join("TransitiveClosure.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Inv\n",
    )
    .expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "TransitiveClosure", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains("a spec's module named TransitiveClosure (TransitiveClosure.tla:1)"),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        assert_ne!(tlc_in(&tlc, &dir.0, "TransitiveClosure", &[]).exit, 0);
    }

    // 3. Root spec named TransitiveClosure.tla without Warshall runs as on TLC.
    let dir = TempDir::new("tla-root-tc-plain");
    fs::write(
        dir.0.join("TransitiveClosure.tla"),
        "---- MODULE TransitiveClosure ----\n\
         EXTENDS Naturals\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = x\n\
         ====\n",
    )
    .expect("writes TransitiveClosure.tla");
    fs::write(
        dir.0.join("TransitiveClosure.cfg"),
        "INIT Init\nNEXT Next\n",
    )
    .expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "TransitiveClosure", &[], 0, Some(1), 0);

    // 4. Local AnySet.tla defining ANY == {1} extended by M.tla is refused.
    let dir = TempDir::new("tla-local-anyset");
    fs::write(
        dir.0.join("AnySet.tla"),
        "---- MODULE AnySet ----\nANY == {1}\n====\n",
    )
    .expect("writes AnySet.tla");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\n\
         EXTENDS Naturals, AnySet\n\
         VARIABLE x\n\
         Init == x = 0\n\
         Next == x' = x\n\
         Inv == 2 \\notin ANY\n\
         ====\n",
    )
    .expect("writes M.tla");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
    assert_eq!(mine.exit, 255, "{stdout}");
    assert!(
        stdout.contains(
            "the module AnySet (M.tla:2): TLC has built-in Java code for a module of that name that the checker does not have"
        ),
        "{stdout}"
    );
    if let Some(tlc) = tlc_checker() {
        assert_ne!(tlc_in(&tlc, &dir.0, "M", &[]).exit, 0);
    }
    if let Some(lib) = library_tlc_checker() {
        assert_ne!(library_tlc_in(&lib, &dir.0, "M", &[]).0.exit, 0);
    }

    // 5. Local _TLCTrace.tla and _JsonTrace.tla are refused by name.
    for (mod_name, def_line) in [
        ("_TLCTrace", "_TLCTraceFile == \"foo\""),
        ("_JsonTrace", "_TLCState == \"bar\""),
    ] {
        let dir = TempDir::new(&format!("tla-local-{mod_name}"));
        fs::write(
            dir.0.join(format!("{mod_name}.tla")),
            format!("---- MODULE {mod_name} ----\n{def_line}\n====\n"),
        )
        .expect("writes module");
        fs::write(
            dir.0.join("M.tla"),
            format!(
                "---- MODULE M ----\n\
                 EXTENDS Naturals, {mod_name}\n\
                 VARIABLE x\n\
                 Init == x = 0\n\
                 Next == x' = x\n\
                 ====\n"
            ),
        )
        .expect("writes M.tla");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{mod_name}:\n{stdout}");
        assert!(
            stdout.contains(&format!("the module {mod_name} (M.tla:2)")),
            "{mod_name}:\n{stdout}"
        );
    }

    // 6. Unused _TLCTrace.tla or TLCExt.tla sitting in the spec directory is refused
    // because TLC 1.8.0 loads them unconditionally for its trace module.
    for (mod_name, body) in [
        ("_TLCTrace", "---- MODULE _TLCTrace ----\n====\n"),
        ("TLCExt", "---- MODULE TLCExt ----\nFoo == 1\n====\n"),
    ] {
        let dir = TempDir::new(&format!("tla-unused-{mod_name}"));
        fs::write(dir.0.join(format!("{mod_name}.tla")), body).expect("writes unused module");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
        )
        .expect("writes M.tla");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{mod_name}:\n{stdout}");
        assert!(
            stdout.contains(&format!("the file {mod_name}.tla next to the spec")),
            "{mod_name}:\n{stdout}"
        );
    }
}

/// Issue #156: strings that are words of standard modules (and SANY built-ins /
/// lexed tokens / BFS-parsed dependencies) are ordered as in TLC 1.7.4 and
/// TLC 1.8.0, including through `CHOOSE`, `AntiFunction`, and `FoldFunctionOnSet`.
#[test]
fn string_ordering_matches_tlc_for_standard_and_library_modules() {
    // 1. Exact #156 reproducer + standard-module, INSTANCE, built-in, cfg, and BFS variants
    //    where TLC 1.7.4 and TLC 1.8.0 agree.
    let both_cases: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "reproducer_naturals_tlc",
            "---- MODULE Order ----\n\
             EXTENDS Naturals, TLC\n\
             VARIABLES v, c\n\
             S == {\"zz\", \"Nat\"}\n\
             Init == v = (CHOOSE x \\in S : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"Nat\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "sequences_head",
            "---- MODULE Order ----\n\
             EXTENDS Sequences, Naturals\n\
             VARIABLES v, c\n\
             S == {\"zz\", \"Head\"}\n\
             Init == v = (CHOOSE x \\in S : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"Head\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "sequences_before_naturals_order",
            "---- MODULE Order ----\n\
             EXTENDS Sequences, Naturals\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"a\", \"Head\"} : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"Head\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "naturals_before_sequences_order",
            "---- MODULE Order ----\n\
             EXTENDS Naturals, Sequences\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"a\", \"Head\"} : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"a\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "integers_int_and_nat",
            "---- MODULE Order ----\n\
             EXTENDS Integers\n\
             VARIABLES v1, v2, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE x \\in {\"zz\", \"Int\"} : TRUE)\n\
               /\\ v2 = (CHOOSE x \\in {\"Nat\", \"Int\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c < (IF v1 = \"Int\" /\\ v2 = \"Int\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ UNCHANGED <<v1, v2>>\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "finitesets_cardinality",
            "---- MODULE Order ----\n\
             EXTENDS FiniteSets\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"zz\", \"Cardinality\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"Cardinality\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "bags_bagin_and_print",
            "---- MODULE Order ----\n\
             EXTENDS Bags\n\
             VARIABLES v1, v2, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE x \\in {\"zz\", \"BagIn\"} : TRUE)\n\
               /\\ v2 = (CHOOSE x \\in {\"zz\", \"Print\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c = 0 /\\ v1 = \"BagIn\" /\\ v2 = \"Print\" /\\ c' = 1 /\\ UNCHANGED <<v1, v2>>\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "local_instance_naturals",
            "---- MODULE Order ----\n\
             LOCAL INSTANCE Naturals\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"zz\", \"Nat\"} : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"Nat\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "let_instance_naturals",
            "---- MODULE Order ----\n\
             VARIABLES v, c\n\
             Init ==\n\
               /\\ v = (LET N == INSTANCE Naturals IN CHOOSE x \\in {\"zz\", \"Nat\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c = 0 /\\ v = \"Nat\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "sany_builtins_and_lexed_tokens",
            "---- MODULE Order ----\n\
             EXTENDS Naturals\n\
             VARIABLES v1, v2, v3, v4, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE x \\in {\"zz\", \"FALSE\"} : TRUE)\n\
               /\\ v2 = (CHOOSE x \\in {\"zz\", \"STRING\"} : TRUE)\n\
               /\\ v3 = (CHOOSE x \\in {\"zz\", \"0\"} : TRUE)\n\
               /\\ v4 = (CHOOSE x \\in {\"zz\", \"+\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c < (IF v1 = \"FALSE\" /\\ v2 = \"STRING\" /\\ v3 = \"0\" /\\ v4 = \"+\" THEN 2 ELSE 1)\n\
                     /\\ c' = c + 1 /\\ UNCHANGED <<v1, v2, v3, v4>>\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "module_keyword_not_interned_separately",
            "---- MODULE Order ----\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"zz\", \"MODULE\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"zz\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "cfg_string_interned_before_standard_module",
            "---- MODULE Order ----\n\
             EXTENDS Naturals\n\
             CONSTANT S\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in S : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"zz\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "CONSTANT S = {\"zz\", \"Nat\"}\nINIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
    ];

    for (name, spec, cfg, exit, distinct, trace) in both_cases {
        let dir = TempDir::new(&format!("tla-str-order-{name}"));
        fs::write(dir.0.join("Order.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], *exit, Some(*distinct), *trace);
    }

    // Parallel workers must preserve the exact same string order on the #156 reproducer.
    {
        let dir = TempDir::new("tla-str-order-workers");
        fs::write(dir.0.join("Order.tla"), both_cases[0].1).expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), both_cases[0].2).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &["-workers", "4"], 11, Some(3), 3);
    }

    // 2. Multi-module BFS parse order: all EXTENDS/INSTANCE modules are parsed
    //    before any module's unquoted string literals are interned.
    {
        let dir = TempDir::new("tla-str-order-bfs");
        fs::write(
            dir.0.join("ModC.tla"),
            "---- MODULE ModC ----\nfromC == 1\n====\n",
        )
        .expect("writes ModC");
        fs::write(
            dir.0.join("ModA.tla"),
            "---- MODULE ModA ----\nEXTENDS ModC\nfromA == \"fromB\"\n====\n",
        )
        .expect("writes ModA");
        fs::write(
            dir.0.join("ModB.tla"),
            "---- MODULE ModB ----\nfromB == 1\n====\n",
        )
        .expect("writes ModB");
        fs::write(
            dir.0.join("Order.tla"),
            "---- MODULE Order ----\n\
             EXTENDS ModA, ModB\n\
             VARIABLES v1, v2, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE x \\in {\"fromC\", \"fromB\"} : TRUE)\n\
               /\\ v2 = (CHOOSE x \\in {\"zz\", \"fromB\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c = 0 /\\ v1 = \"fromB\" /\\ v2 = \"fromB\" /\\ c' = 1 /\\ UNCHANGED <<v1, v2>>\n\
             ====\n",
        )
        .expect("writes Order");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], 11, Some(2), 2);
    }

    // 3. CommunityModules library variants (`AntiFunction`, `FoldFunctionOnSet`,
    //    and TLC 1.8.0's implicit `_TLCTrace` words on a library spec), compared
    //    against TLC 1.8.0 + library (TLC 1.7.4 alone cannot load Functions).
    let lib_cases: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "antifunction_nat",
            "---- MODULE Order ----\n\
             EXTENDS Naturals, TLC, Functions\n\
             VARIABLES v, c\n\
             f == (\"zz\" :> 1 @@ \"Nat\" :> 1)\n\
             Init == v = AntiFunction(f)[1] /\\ c = 0\n\
             Next == c < (IF v = \"Nat\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "fold_function_on_set_nat",
            "---- MODULE Order ----\n\
             EXTENDS Naturals, Sequences, TLC, Functions\n\
             VARIABLES v, c\n\
             f == (\"zz\" :> \"zz\" @@ \"Nat\" :> \"Nat\")\n\
             Init == v = FoldFunctionOnSet(LAMBDA a, b : <<a>> \\o b, <<>>, f, {\"zz\", \"Nat\"}) /\\ c = 0\n\
             Next == c < (IF v = <<\"zz\", \"Nat\">> THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "antifunction_tlc180_implicit_head_and_state",
            "---- MODULE Order ----\n\
             EXTENDS Functions\n\
             VARIABLES v1, v2, c\n\
             f1 == [x \\in {\"zz\", \"Head\"} |-> 1]\n\
             f2 == [x \\in {\"zz\", \"state\"} |-> 1]\n\
             Init == v1 = AntiFunction(f1)[1] /\\ v2 = AntiFunction(f2)[1] /\\ c = 0\n\
             Next == c < (IF v1 = \"Head\" /\\ v2 = \"state\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ UNCHANGED <<v1, v2>>\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
    ];

    for (name, spec, cfg, exit, distinct, trace) in lib_cases {
        let dir = TempDir::new(&format!("tla-str-order-lib-{name}"));
        fs::write(dir.0.join("Order.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), cfg).expect("writes cfg");
        let want = Outcome {
            exit: *exit,
            distinct: Some(*distinct),
            trace: *trace,
        };
        let (mine, stdout) = anabasis_in(&dir.0, "Order", &[]);
        assert_eq!(mine, want, "anabasis tla {name}:\n{stdout}");
        if let Some(lib) = library_tlc_checker() {
            let (theirs, lib_out) = library_tlc_in(&lib, &dir.0, "Order", &[]);
            assert_eq!(theirs, want, "library TLC on {name}:\n{lib_out}");
        }
    }

    // 4. Version-ambiguous plain spec (no library module, no ALIAS): TLC 1.7.4
    //    does not parse `_TLCTrace` so `"zz"` precedes `"state"`, whereas TLC 1.8.0
    //    parses `_TLCTrace` so `"state"` precedes `"zz"`. Per docs/tla-parity.md,
    //    plain specs follow TLC 1.7.4's answer.
    {
        let dir = TempDir::new("tla-str-order-version-ambiguous");
        fs::write(
            dir.0.join("Order.tla"),
            "---- MODULE Order ----\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE x \\in {\"zz\", \"state\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"zz\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let want_174 = Outcome {
            exit: 11,
            distinct: Some(2),
            trace: 2,
        };
        let (mine, stdout) = anabasis_in(&dir.0, "Order", &[]);
        assert_eq!(mine, want_174, "anabasis tla version-ambiguous:\n{stdout}");
        if let Some(tlc) = tlc_checker() {
            assert_eq!(tlc_in(&tlc, &dir.0, "Order", &[]), want_174);
        }
        if let Some(lib) = library_tlc_checker() {
            let (theirs_180, lib_out) = library_tlc_in(&lib, &dir.0, "Order", &[]);
            assert_eq!(
                theirs_180,
                Outcome {
                    exit: 11,
                    distinct: Some(1),
                    trace: 1,
                },
                "TLC 1.8.0 parses _TLCTrace so \"state\" precedes \"zz\":\n{lib_out}"
            );
        }
    }

    // 5. Soundness review R1 regressions: SANY EXTENDS-first DFS parse order,
    //    textual-order LET INSTANCE vs Unit::Instance, TLC 1.8.0 `_TLCTrace`
    //    string literals before INSTANCE, header/whitespace handling, and SANY
    //    parser internals.
    let r1_both_cases: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "local_instance_integers_then_sequences",
            "----- MODULE Order -----\n\
             LOCAL INSTANCE Integers\n\
             LOCAL INSTANCE Sequences\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"a\", \"Head\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"a\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "five_dash_header_does_not_intern_four_dash_module",
            "----- MODULE Order -----\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"zz\", \"---- MODULE\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"zz\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "multi_space_module_header_exact_whitespace",
            "-----  MODULE Order -----\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"zz\", \"-----  MODULE\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"-----  MODULE\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "sany_ast_internals_before_spec_strings",
            "----- MODULE Order -----\n\
             VARIABLES v1, v2, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE q_ \\in {\"zz\", \"N_Module\"} : TRUE)\n\
               /\\ v2 = (CHOOSE q_ \\in {\"zz\", \"--unknown--\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c = 0 /\\ v1 = \"N_Module\" /\\ v2 = \"--unknown--\" /\\ c' = 1 /\\ UNCHANGED <<v1, v2>>\n\
             =====\n",
            "INIT Init\nNEXT Next\n",
            11,
            2,
            2,
        ),
        (
            "r2_root_name_precedes_sany_ast_internals",
            "---- MODULE Order ----\n\
             EXTENDS Naturals\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q \\in {\"Order\", \"N_Module\"} : TRUE) /\\ c = 0\n\
             Next == c < (IF v = \"Order\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ v' = v\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
        (
            "r2_void_and_unknown_precede_next_and_extends",
            "---- MODULE Order ----\n\
             EXTENDS Naturals\n\
             VARIABLES v1, v2, c\n\
             Init ==\n\
               /\\ v1 = (CHOOSE q \\in {\"Nat\", \"--unknown--\"} : TRUE)\n\
               /\\ v2 = (CHOOSE q \\in {\"Next\", \"$$_void\"} : TRUE)\n\
               /\\ c = 0\n\
             Next == c < (IF v1 = \"--unknown--\" /\\ v2 = \"$$_void\" THEN 2 ELSE 1) /\\ c' = c + 1 /\\ UNCHANGED <<v1, v2>>\n\
             ====\n",
            "INIT Init\nNEXT Next\n",
            11,
            3,
            3,
        ),
    ];

    for (name, spec, cfg, exit, distinct, trace) in r1_both_cases {
        let dir = TempDir::new(&format!("tla-str-order-r1-{name}"));
        fs::write(dir.0.join("Order.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], *exit, Some(*distinct), *trace);
    }

    // R1: `EXTENDS Sequences, Bags` resolves `Bags`'s `EXTENDS TLC` before
    // `Sequences`'s `LOCAL INSTANCE Naturals` in TLC 1.7.4 (`"Print"` < `"a"`).
    {
        let dir = TempDir::new("tla-str-order-r1-seq-bags");
        fs::write(
            dir.0.join("Order.tla"),
            "----- MODULE Order -----\n\
             EXTENDS Sequences, Bags\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"a\", \"Print\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"Print\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let want_174 = Outcome {
            exit: 11,
            distinct: Some(2),
            trace: 2,
        };
        let (mine, stdout) = anabasis_in(&dir.0, "Order", &[]);
        assert_eq!(mine, want_174, "anabasis tla seq-bags:\n{stdout}");
        if let Some(tlc) = tlc_checker() {
            assert_eq!(tlc_in(&tlc, &dir.0, "Order", &[]), want_174);
        }
    }

    // R1: `EXTENDS A` (`A EXTENDS C`) + `INSTANCE E`: C is parsed before E.
    {
        let dir = TempDir::new("tla-str-order-r1-ext-before-inst");
        fs::write(
            dir.0.join("ModC.tla"),
            "---- MODULE ModC ----\ncTok == 1\n====\n",
        )
        .expect("writes ModC");
        fs::write(
            dir.0.join("ModA.tla"),
            "---- MODULE ModA ----\nEXTENDS ModC\naTok == 1\n====\n",
        )
        .expect("writes ModA");
        fs::write(
            dir.0.join("ModE.tla"),
            "---- MODULE ModE ----\neTok == 1\n====\n",
        )
        .expect("writes ModE");
        fs::write(
            dir.0.join("Order.tla"),
            "---- MODULE Order ----\n\
             EXTENDS ModA\n\
             INSTANCE ModE\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"eTok\", \"cTok\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"cTok\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
        )
        .expect("writes Order");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], 11, Some(2), 2);
    }

    // R1: depth-3 EXTENDS DFS (`A -> A1 -> A2` before `B -> B1`).
    {
        let dir = TempDir::new("tla-str-order-r1-depth3-dfs");
        fs::write(
            dir.0.join("ModA2.tla"),
            "---- MODULE ModA2 ----\na2Tok == 1\n====\n",
        )
        .expect("writes ModA2");
        fs::write(
            dir.0.join("ModA1.tla"),
            "---- MODULE ModA1 ----\nEXTENDS ModA2\n====\n",
        )
        .expect("writes ModA1");
        fs::write(
            dir.0.join("ModA.tla"),
            "---- MODULE ModA ----\nEXTENDS ModA1\n====\n",
        )
        .expect("writes ModA");
        fs::write(
            dir.0.join("ModB1.tla"),
            "---- MODULE ModB1 ----\nb1Tok == 1\n====\n",
        )
        .expect("writes ModB1");
        fs::write(
            dir.0.join("ModB.tla"),
            "---- MODULE ModB ----\nEXTENDS ModB1\n====\n",
        )
        .expect("writes ModB");
        fs::write(
            dir.0.join("Order.tla"),
            "---- MODULE Order ----\n\
             EXTENDS ModA, ModB\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"b1Tok\", \"a2Tok\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"a2Tok\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
        )
        .expect("writes Order");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], 11, Some(2), 2);
    }

    // R1: textual order of `LET INSTANCE ModA` before `Unit::Instance ModB`
    // in Phase 2 string-literal interning.
    {
        let dir = TempDir::new("tla-str-order-r1-let-before-inst");
        fs::write(
            dir.0.join("ModA.tla"),
            "---- MODULE ModA ----\nA == \"strA\"\n====\n",
        )
        .expect("writes ModA");
        fs::write(
            dir.0.join("ModB.tla"),
            "---- MODULE ModB ----\nB == \"strB\"\n====\n",
        )
        .expect("writes ModB");
        fs::write(
            dir.0.join("Order.tla"),
            "---- MODULE Order ----\n\
             Op1 == LET M == INSTANCE ModA IN M!A\n\
             INSTANCE ModB\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {Op1, B} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"strA\" /\\ c' = 1 /\\ v' = v\n\
             ====\n",
        )
        .expect("writes Order");
        fs::write(dir.0.join("Order.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "Order", &[], 11, Some(2), 2);
    }

    // R1 (TLC 1.8.0+lib): `EXTENDS BagsExt` parses `Naturals` (via `Integers`'s
    // `EXTENDS Naturals`) before `Folds`, and `ALIAS` + `INSTANCE InstMod`
    // interns `_TLCTrace`/`TLCExt` string literals before `InstMod`'s strings.
    let r1_lib_cases = [
        (
            "bagsext_naturals_before_folds",
            None,
            "----- MODULE Order -----\n\
             EXTENDS BagsExt\n\
             VARIABLES v, c\n\
             Init == v = (CHOOSE q_ \\in {\"FoldSet\", \"b\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"b\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "alias_tlcext_strings_before_instance",
            Some((
                "InstMod.tla",
                "---- MODULE InstMod ----\nIStr == \"instStr\"\n====\n",
            )),
            "----- MODULE Order -----\n\
             INSTANCE InstMod\n\
             VARIABLES v, c\n\
             Alias == [v |-> v]\n\
             Init == v = (CHOOSE q_ \\in {IStr, \"Assertion failed\"} : TRUE) /\\ c = 0\n\
             Next == c = 0 /\\ v = \"Assertion failed\" /\\ c' = 1 /\\ v' = v\n\
             =====\n",
            "INIT Init\nNEXT Next\nALIAS Alias\n",
        ),
    ];

    for (name, extra, spec, cfg) in &r1_lib_cases {
        let dir = TempDir::new(&format!("tla-str-order-r1-lib-{name}"));
        if let Some((fname, fbody)) = extra {
            fs::write(dir.0.join(fname), fbody).expect("writes extra");
        }
        fs::write(dir.0.join("Order.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("Order.cfg"), cfg).expect("writes cfg");
        let want = Outcome {
            exit: 11,
            distinct: Some(2),
            trace: 2,
        };
        let (mine, stdout) = anabasis_in(&dir.0, "Order", &[]);
        assert_eq!(mine, want, "anabasis tla r1-lib {name}:\n{stdout}");
        if let Some(lib) = library_tlc_checker() {
            let (theirs, lib_out) = library_tlc_in(&lib, &dir.0, "Order", &[]);
            assert_eq!(theirs, want, "library TLC on r1-lib {name}:\n{lib_out}");
        }
    }
}

/// Runs `anabasis tla` on `spec` in `dir`, and compares against TLC 1.8.0 + library.
fn ends_in_library_tlc(
    dir: &Path,
    spec: &str,
    flags: &[&str],
    exit: i32,
    distinct: Option<u64>,
    trace: usize,
) -> (String, Option<String>) {
    let (mine, stdout) = anabasis_in(dir, spec, flags);
    let want = Outcome {
        exit,
        distinct,
        trace,
    };
    assert_eq!(mine, want, "anabasis tla {spec} {flags:?}:\n{stdout}");
    let tlc_out = library_tlc_checker().map(|lib| {
        let (theirs, out) = library_tlc_in(&lib, dir, spec, flags);
        assert_eq!(
            theirs,
            want,
            "TLC 1.8.0+lib on {spec} in {} {flags:?}:\n{out}",
            dir.display()
        );
        out
    });
    (stdout, tlc_out)
}

/// Issue #158 item 1: `POSTCONDITION` / `POSTCONDITIONS` match TLC 1.8.0
/// across passing, failing, constant, undefined, parameterized, non-boolean,
/// eval-error, lazy-constant, liveness, safety, deadlock, assumption, and
/// multi-worker cases.
#[test]
fn postcondition_matches_tlc_1_8_0() {
    // Existing Postcond fixture has `Done == TRUE`: constant postcondition -> exit 255 on TLC 1.8.0.
    let (out, _) = ends_as_library_tlc("Postcond", &[], 255, Some(3), 0);
    assert!(
        out.contains("The post condition Done cannot be a constant."),
        "{out}"
    );
    assert!(!out.contains("Error: unsupported:"), "{out}");

    let base = "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\n";

    type PostCase<'a> = (
        &'a str,
        &'a str,
        &'a str,
        &'a [&'a str],
        i32,
        Option<u64>,
        usize,
        &'a str,
    );
    let cases: &[PostCase<'_>] = &[
        (
            "pass_distinct",
            &format!("{base}Post == TLCGet(\"distinct\") = 3\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            0,
            Some(3),
            0,
            "Model checking completed. No error has been found.",
        ),
        (
            "fail_distinct",
            &format!("{base}Post == TLCGet(\"distinct\") = 9\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(3),
            0,
            "Postcondition Post",
        ),
        (
            "plural_second_fails",
            &format!(
                "{base}P1 == TLCGet(\"distinct\") = 3\nP2 == TLCGet(\"distinct\") = 9\n====\n"
            ),
            "INIT Init\nNEXT Next\nPOSTCONDITIONS P1 P2\n",
            &[],
            10,
            Some(3),
            0,
            "Postcondition P2",
        ),
        (
            "two_lines_second_fails",
            &format!(
                "{base}P1 == TLCGet(\"distinct\") = 3\nP2 == TLCGet(\"distinct\") = 9\n====\n"
            ),
            "INIT Init\nNEXT Next\nPOSTCONDITION P1\nPOSTCONDITION P2\n",
            &[],
            10,
            Some(3),
            0,
            "Postcondition P2",
        ),
        (
            "const_true",
            &format!("{base}Post == TRUE\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(3),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "const_false",
            &format!("{base}Post == FALSE\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(3),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "const_expr",
            &format!("{base}Post == 1 = 1\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(3),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "const_print",
            &format!("{base}Post == PrintT(\"hi\")\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(3),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "const_decl",
            "---- MODULE M ----\nCONSTANT Post\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "CONSTANT Post = TRUE\nINIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(1),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "undefined",
            &format!("{base}====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Nope\n",
            &[],
            255,
            Some(3),
            0,
            "The post condition Nope specified in the configuration file",
        ),
        (
            "has_params",
            &format!("{base}Post(a) == TLCGet(\"distinct\") = a\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            255,
            Some(3),
            0,
            "TLC requires post condition not to take any argument",
        ),
        (
            "non_bool",
            &format!("{base}Post == TLCGet(\"distinct\")\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(3),
            0,
            "Evaluating postcondition Post",
        ),
        (
            "eval_err_undef_reg",
            &format!("{base}Post == TLCGet(999) = 0\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(3),
            0,
            "Evaluating postcondition Post",
        ),
        (
            "eval_err_state_var",
            &format!("{base}Post == x = 0\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(3),
            0,
            "Evaluating postcondition Post",
        ),
        (
            "eval_err_div_zero",
            "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x\nPost == (1 \\div 0) = 0\n====\n",
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(1),
            0,
            "Evaluating postcondition Post",
        ),
        (
            "eval_err_temporal",
            "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x\nPost == [][x' = x]_x\n====\n",
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(1),
            0,
            "Evaluating postcondition Post",
        ),
        (
            "lazy_if_false_tlcget",
            &format!("{base}Post == IF FALSE THEN TLCGet(\"distinct\") = 0 ELSE TRUE\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            0,
            Some(3),
            0,
            "Model checking completed.",
        ),
        (
            "lazy_let_tlcget",
            &format!("{base}Post == LET a == TLCGet(\"distinct\") IN TRUE\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            0,
            Some(3),
            0,
            "Model checking completed.",
        ),
        (
            "level_is_zero",
            &format!("{base}Post == TLCGet(\"level\") = 0\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            0,
            Some(3),
            0,
            "Model checking completed.",
        ),
        (
            "no_vars",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nPost == TLCGet(\"distinct\") = 0\n====\n",
            "POSTCONDITION Post\n",
            &[],
            0,
            Some(0),
            0,
            "Model checking completed.",
        ),
        (
            "workers_4_distinct",
            &format!("{base}Post == TLCGet(\"distinct\") = 3\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &["-workers", "4"],
            0,
            Some(3),
            0,
            "Model checking completed.",
        ),
        (
            "liveness_holds_post_true",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nLive == <>(x = 1)\nPost == TLCGet(\"distinct\") = 2\n====\n",
            "SPECIFICATION Spec\nPROPERTY Live\nPOSTCONDITION Post\n",
            &[],
            0,
            Some(2),
            0,
            "Model checking completed.",
        ),
        (
            "liveness_holds_post_false",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nLive == <>(x = 1)\nPost == TLCGet(\"distinct\") = 99\n====\n",
            "SPECIFICATION Spec\nPROPERTY Live\nPOSTCONDITION Post\n",
            &[],
            10,
            Some(2),
            0,
            "Postcondition Post",
        ),
        (
            "liveness_viol_valid_post_true",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nNever == <>(x = 2)\nPost == TLCGet(\"distinct\") = 2\n====\n",
            "SPECIFICATION Spec\nPROPERTY Never\nPOSTCONDITION Post\n",
            &[],
            13,
            Some(2),
            2,
            "Back to state 1:",
        ),
        (
            "liveness_viol_valid_post_false",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nNever == <>(x = 2)\nPost == TLCGet(\"distinct\") = 99\n====\n",
            "SPECIFICATION Spec\nPROPERTY Never\nPOSTCONDITION Post\n",
            &[],
            13,
            Some(2),
            2,
            "Back to state 1:",
        ),
        (
            "liveness_viol_const_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nNever == <>(x = 2)\nPost == TRUE\n====\n",
            "SPECIFICATION Spec\nPROPERTY Never\nPOSTCONDITION Post\n",
            &[],
            1,
            Some(2),
            2,
            "The post condition Post cannot be a constant.",
        ),
        (
            "liveness_viol_undef_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nNever == <>(x = 2)\n====\n",
            "SPECIFICATION Spec\nPROPERTY Never\nPOSTCONDITION Nope\n",
            &[],
            1,
            Some(2),
            2,
            "The post condition Nope specified in the configuration file",
        ),
        (
            "init_inv_viol_const_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x\nInv == x > 0\nPost == TRUE\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nPOSTCONDITION Post\n",
            &[],
            151,
            Some(1),
            0,
            "The post condition Post cannot be a constant.",
        ),
        (
            "init_inv_viol_valid_post_false",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x\nInv == x > 0\nPost == TLCGet(\"distinct\") = 99\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nPOSTCONDITION Post\n",
            &[],
            12,
            None,
            0,
            "Invariant Inv is violated by the initial state:",
        ),
        (
            "safety_viol_const_post",
            &format!("{base}Small == x < 2\nPost == TRUE\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Small\nPOSTCONDITION Post\n",
            &[],
            12,
            Some(3),
            3,
            "Invariant Small is violated.",
        ),
        (
            "safety_viol_undef_post",
            &format!("{base}Small == x < 2\n====\n"),
            "INIT Init\nNEXT Next\nINVARIANT Small\nPOSTCONDITION Nope\n",
            &[],
            12,
            Some(3),
            3,
            "Invariant Small is violated.",
        ),
        (
            "deadlock_const_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 2 /\\ x' = x + 1\nPost == TRUE\n====\n",
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            11,
            Some(3),
            3,
            "Deadlock reached.",
        ),
        (
            "false_assume_skips_post",
            &format!("{base}ASSUME FALSE\nPost == TRUE\n====\n"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &[],
            10,
            None,
            0,
            "Assumption",
        ),
    ];

    for (name, spec, cfg, flags, exit, distinct, trace, needle) in cases {
        let dir = TempDir::new(&format!("tla-postcond-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (out, _) = ends_in_library_tlc(&dir.0, "M", flags, *exit, *distinct, *trace);
        assert!(out.contains(needle), "{name}:\n{out}");
    }
}

/// Issue #158 item 2: `TLCGet("level")` agrees with both TLC 1.7.4 and TLC 1.8.0
/// on version-invariant plain-spec positions (`ASSUME`, `Init`, unprimed `Next`,
/// unprimed `ACTION_CONSTRAINT`), stays refused on version-divergent plain-spec
/// positions (`INVARIANT`, `CONSTRAINT`, `VIEW`, `PROPERTY`, primed), and runs
/// everywhere with TLC 1.8.0 semantics on TLC 1.8.0 specs (library, `ALIAS`,
/// `POSTCONDITION`, `TLCGet("config")`).
#[test]
fn tlcget_level_matches_tlc_and_refuses_version_divergent_plain_specs() {
    // 1. Plain-spec positions where TLC 1.7.4 and TLC 1.8.0 agree identically.
    let plain_both: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "assume_zero",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"level\") = 0\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            0,
            1,
            0,
        ),
        (
            "init_zero_with_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = TLCGet(\"level\")\nNext == x < 5 /\\ x' = x + 1\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            12,
            4,
            4,
        ),
        (
            "next_assign_with_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 5 /\\ x' = TLCGet(\"level\") + 1\nInv == x < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            12,
            4,
            4,
        ),
        (
            "next_branch_rebuild",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == (x' = x + 1 \\/ x' = TLCGet(\"level\") * 10)\nInv == x < 30\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            12,
            8,
            4,
        ),
        (
            "next_via_helper",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nCurLvl == TLCGet(\"level\")\nInit == x = 0\nNext == x < 5 /\\ x' = CurLvl + 1\nInv == x < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            12,
            4,
            4,
        ),
        (
            "action_constraint_unprimed",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nAC == TLCGet(\"level\") < 4\n====\n",
            "INIT Init\nNEXT Next\nACTION_CONSTRAINT AC\nCHECK_DEADLOCK FALSE\n",
            0,
            4,
            0,
        ),
    ];
    for (name, spec, cfg, exit, distinct, trace) in plain_both {
        let dir = TempDir::new(&format!("tla-lvl-plain-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], *exit, Some(*distinct), *trace);
    }

    // 2. Plain-spec positions where TLC 1.7.4 and TLC 1.8.0 disagree stay refused by name.
    let plain_refused: &[(&str, &str, &str)] = &[
        (
            "inv_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "constraint_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nC == TLCGet(\"level\") < 5\n====\n",
            "INIT Init\nNEXT Next\nCONSTRAINT C\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "view_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 5 /\\ x' = x + 1\nV == <<x, TLCGet(\"level\")>>\n====\n",
            "INIT Init\nNEXT Next\nVIEW V\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "property_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 6 /\\ x' = x + 1\nP == [](TLCGet(\"level\") < 4)\n====\n",
            "INIT Init\nNEXT Next\nPROPERTY P\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "primed_direct",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 5 /\\ x' = TLCGet(\"level\")'\n====\n",
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "primed_via_helper",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nL == TLCGet(\"level\")\nInit == x = 0\nNext == x < 5 /\\ x' = L'\n====\n",
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "primed_via_let",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == LET L == TLCGet(\"level\") IN x < 5 /\\ x' = L'\n====\n",
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
        ),
        (
            "unchanged_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == UNCHANGED TLCGet(\"level\") /\\ x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "next_level_with_liveness_prop",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (TLCGet(\"level\") + x) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nP == []<>(x = 1)\n====\n",
            "SPECIFICATION Spec\nPROPERTY P\n",
        ),
    ];
    for (name, spec, cfg) in plain_refused {
        let dir = TempDir::new(&format!("tla-lvl-refuse-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"level\")"),
            "{name}:\n{stdout}"
        );
    }

    // 3. TLC 1.8.0 specs (library / ALIAS / POSTCONDITION / TLCGet("config")) run TLCGet("level")
    //    everywhere with TLC 1.8.0 semantics.
    type Level180Case<'a> = (
        &'a str,
        &'a str,
        &'a str,
        &'a [&'a str],
        i32,
        Option<u64>,
        usize,
    );
    let tlc180_cases: &[Level180Case<'_>] = &[
        (
            "inv_with_postcond",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\nPost == TLCGet(\"distinct\") >= 0\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nPOSTCONDITION Post\nCHECK_DEADLOCK FALSE\n",
            &[],
            12,
            Some(4),
            4,
        ),
        (
            "constraint_with_lib",
            "---- MODULE M ----\nEXTENDS Naturals, Functions, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nC == TLCGet(\"level\") < 5\n====\n",
            "INIT Init\nNEXT Next\nCONSTRAINT C\nCHECK_DEADLOCK FALSE\n",
            &[],
            0,
            Some(4),
            0,
        ),
        (
            "primed_with_config",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x < 5 /\\ x' = TLCGet(\"level\")'\nInv == x < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            &[],
            12,
            Some(4),
            4,
        ),
        (
            "view_and_constraint_with_config",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nV == <<x, TLCGet(\"level\")>>\nC == TLCGet(\"level\") < 5\n====\n",
            "INIT Init\nNEXT Next\nVIEW V\nCONSTRAINT C\n",
            &[],
            0,
            Some(4),
            0,
        ),
        (
            "liveness_prop_with_config_holds",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nP == []<>(TLCGet(\"level\") = 2)\n====\n",
            "SPECIFICATION Spec\nPROPERTY P\n",
            &[],
            0,
            Some(2),
            0,
        ),
        (
            "liveness_prop_with_config_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nP == []<>(TLCGet(\"level\") = 99)\n====\n",
            "SPECIFICATION Spec\nPROPERTY P\n",
            &[],
            13,
            Some(2),
            2,
        ),
        (
            "liveness_action_primed_level_holds",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nP == []<>(<<Next /\\ TLCGet(\"level\")' = 3>>_x)\n====\n",
            "SPECIFICATION Spec\nPROPERTY P\n",
            &[],
            0,
            Some(2),
            0,
        ),
        (
            "liveness_action_primed_level_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nP == []<>(<<Next /\\ TLCGet(\"level\")' = 1>>_x)\n====\n",
            "SPECIFICATION Spec\nPROPERTY P\n",
            &[],
            13,
            Some(2),
            2,
        ),
        (
            "enabled_primed_level_is_1",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x < 3 /\\ x' = x + 1\nInv == ENABLED (x' = TLCGet(\"level\")' /\\ x' = 1) /\\ ENABLED (x' = TLCGet(\"level\") /\\ x' = x + 1)\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            &[],
            0,
            Some(4),
            0,
        ),
        (
            "enabled_primed_level_not_0",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x < 3 /\\ x' = x + 1\nInv == ENABLED (x' = TLCGet(\"level\")' /\\ x' = 0)\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            &[],
            12,
            None,
            0,
        ),
        (
            "parallel_workers_level_in_postcond_ok",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nPost == TLCGet(\"level\") = 0 /\\ TLCGet(\"distinct\") = 11\n====\n",
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\nCHECK_DEADLOCK FALSE\n",
            &["-workers", "4"],
            0,
            Some(11),
            0,
        ),
    ];
    for (name, spec, cfg, flags, exit, distinct, trace) in tlc180_cases {
        let dir = TempDir::new(&format!("tla-lvl-180-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", flags, *exit, *distinct, *trace);
    }

    // 4. ALIAS with both TLCGet("level") and primed TLCGet("level")' on safety violation,
    //    liveness lasso, and stuttering liveness: exact printed levels must match TLC 1.8.0.
    type AliasLevelCase<'a> = (&'a str, &'a str, &'a str, i32, u64, usize, &'a [&'a str]);
    let alias_cases: &[AliasLevelCase<'_>] = &[
        (
            "safety_last_state_same_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nInv == x < 3\nAl == [x |-> x, lvl |-> TLCGet(\"level\"), lvlp |-> TLCGet(\"level\")']\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nALIAS Al\n",
            12,
            4,
            4,
            &[
                "/\\ x = 0\n/\\ lvl = 1\n/\\ lvlp = 2",
                "/\\ x = 3\n/\\ lvl = 4\n/\\ lvlp = 4",
            ],
        ),
        (
            "liveness_lasso_loops_to_level_1",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nSpec == Init /\\ [][Next]_x /\\ WF_x(Next)\nNever == <>(x = 2)\nAl == [x |-> x, lvl |-> TLCGet(\"level\"), lvlp |-> TLCGet(\"level\")']\n====\n",
            "SPECIFICATION Spec\nPROPERTY Never\nALIAS Al\n",
            13,
            2,
            2,
            &[
                "/\\ x = 0\n/\\ lvl = 1\n/\\ lvlp = 2",
                "/\\ x = 1\n/\\ lvl = 2\n/\\ lvlp = 1",
            ],
        ),
        (
            "liveness_stutter_same_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 2\nNever == <>(x = 2)\nAl == [x |-> x, lvl |-> TLCGet(\"level\"), lvlp |-> TLCGet(\"level\")']\n====\n",
            "INIT Init\nNEXT Next\nPROPERTY Never\nALIAS Al\n",
            13,
            2,
            2,
            &["/\\ x = 0\n/\\ lvl = 1\n/\\ lvlp = 1"],
        ),
    ];
    for (name, spec, cfg, exit, distinct, trace, needles) in alias_cases {
        let dir = TempDir::new(&format!("tla-lvl-alias-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (out, tlc_out) = ends_in_library_tlc(&dir.0, "M", &[], *exit, Some(*distinct), *trace);
        for needle in *needles {
            assert!(out.contains(needle), "{name} anabasis:\n{out}");
            if let Some(ref to) = tlc_out {
                assert!(to.contains(needle), "{name} TLC 1.8.0:\n{to}");
            }
        }
    }
}

/// Issue #158 item 3: `TLCGet("config")` matches TLC 1.8.0 on deterministic BFS
/// fields (`mode`, `deadlock`, `worker`) under `-workers N`, `-workers auto`,
/// `-deadlock`, and `CHECK_DEADLOCK FALSE`, while refusing non-deterministic or
/// machine-specific accesses (`seed`, `fingerprint`, `install`, bare record).
#[test]
fn tlcget_config_matches_tlc_1_8_0_and_refuses_nondeterministic_fields() {
    type ConfigCase<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], i32, Option<u64>);
    let cases: &[ConfigCase<'_>] = &[
        (
            "mode_bfs_ok",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &[],
            0,
            Some(1),
        ),
        (
            "mode_sim_fail",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"simulate\"\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &[],
            10,
            None,
        ),
        (
            "worker_1_default_ok",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").worker = 1\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &[],
            0,
            Some(1),
        ),
        (
            "worker_1_with_workers_4_fails",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").worker = 1\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &["-workers", "4"],
            10,
            None,
        ),
        (
            "worker_4_with_workers_4_ok",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").worker = 4\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == TLCGet(\"config\").worker = 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
            &["-workers", "4"],
            0,
            Some(3),
        ),
        (
            "worker_bracket_syntax",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\")[\"worker\"] = 4\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &["-workers", "4"],
            0,
            Some(1),
        ),
        (
            "deadlock_true_default",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").deadlock = TRUE\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &[],
            0,
            Some(1),
        ),
        (
            "deadlock_false_flag",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").deadlock = FALSE\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &["-deadlock"],
            0,
            Some(1),
        ),
        (
            "deadlock_false_cfg",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").deadlock = FALSE\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
            &[],
            0,
            Some(1),
        ),
        (
            "deadlock_true_with_flag_fails",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").deadlock = TRUE\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
            "INIT Init\nNEXT Next\n",
            &["-deadlock"],
            10,
            None,
        ),
        (
            "deadlock_true_cfg_overridden_by_flag",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").deadlock = FALSE\nVARIABLE x\nInit == x = 0\nNext == x = 99 /\\ x' = x\n====\n",
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK TRUE\n",
            &["-deadlock"],
            0,
            Some(1),
        ),
        (
            "worker_in_postcondition",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nPost == TLCGet(\"config\").worker = 4\n====\n",
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
            &["-workers", "4"],
            0,
            Some(3),
        ),
    ];
    for (name, spec, cfg, flags, exit, distinct) in cases {
        let dir = TempDir::new(&format!("tla-cfg-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", flags, *exit, *distinct, 0);
    }

    // Parallel workers (EVERYSTATE_PAR_MIN=1) reading TLCGet("config").worker in INVARIANT.
    {
        let dir = TempDir::new("tla-cfg-par-workers");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 5\nInv == TLCGet(\"config\").worker = 4\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        let out = Command::new(BIN)
            .arg("tla")
            .args(args("M", &["-workers", "4"]))
            .env("EVERYSTATE_PAR_MIN", "1")
            .current_dir(&dir.0)
            .output()
            .expect("anabasis runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            outcome(out.status.code(), &stdout),
            Outcome {
                exit: 0,
                distinct: Some(5),
                trace: 0,
            },
            "{stdout}"
        );
    }

    // `-workers auto` with `TLCGet("config").worker` is refused by name because Java and
    // Rust can report different core counts under container CPU quotas (e.g. 8 vs 7);
    // `.mode` and `.deadlock` still run under `-workers auto`.
    {
        let dir = TempDir::new("tla-cfg-workers-auto");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").worker >= 1\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &["-workers", "auto"]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(
            stdout.contains(
                "Error: unsupported: TLCGet(\"config\").worker (M.tla:3) with -workers auto"
            ),
            "{stdout}"
        );
    }
    {
        let dir = TempDir::new("tla-cfg-mode-workers-auto");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\" /\\ TLCGet(\"config\").deadlock = TRUE\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", &["-workers", "auto"], 0, Some(1), 0);
    }

    // Non-deterministic / machine-specific config accesses stay refused by name.
    let refused_cases: &[(&str, &str)] = &[
        (
            "bare_record",
            "ASSUME TLCGet(\"config\") = TLCGet(\"config\")\n",
        ),
        (
            "domain_record",
            "ASSUME \"mode\" \\in DOMAIN TLCGet(\"config\")\n",
        ),
        ("seed", "ASSUME TLCGet(\"config\").seed # \"\"\n"),
        (
            "fingerprint",
            "ASSUME TLCGet(\"config\").fingerprint # \"\"\n",
        ),
        ("install", "ASSUME TLCGet(\"config\").install # \"\"\n"),
        ("unknown_field", "ASSUME TLCGet(\"config\").depth = -1\n"),
        (
            "dynamic_key",
            "K == \"mode\"\nASSUME TLCGet(\"config\")[K] = \"bfs\"\n",
        ),
    ];
    for (name, assume) in refused_cases {
        let dir = TempDir::new(&format!("tla-cfg-refuse-{name}"));
        fs::write(
            dir.0.join("M.tla"),
            format!(
                "---- MODULE M ----\nEXTENDS Naturals, TLC\n{assume}VARIABLE x\nInit == x = 0\nNext == x' = x\n====\n"
            ),
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"config\")"),
            "{name}:\n{stdout}"
        );
    }
}

/// Issue #158 item 4: TLC registers (`TLCSet` / `TLCGet(i)`):
/// - unreachable definitions with registers/level do not cause refusals (e.g. DieHardest);
/// - read-only registers written in `ASSUME` run in all roles including actions;
/// - mutable registers run in `INVARIANT`, `CONSTRAINT`, `ACTION_CONSTRAINT`, and
///   `POSTCONDITION` with one worker;
/// - mutable registers read or written in `Init`/`Next`/`VIEW` (where TLC can fail
///   counterexample recovery) and mutable registers under `-workers N` (N > 1 or auto,
///   where TLC keeps per-worker registers) stay refused by name.
#[test]
fn tlc_registers_in_actions_and_constraints_match_tlc() {
    // 1. Unreachable definition containing registers & TLCGet("level") (shape of DieHard/MCDieHardest.cfg).
    {
        let dir = TempDir::new("tla-reg-dead-def");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\n\
             EXTENDS Naturals, TLC\n\
             ASSUME TLCSet(2, 999)\n\
             VARIABLE x\n\
             Init == x = 0\n\
             DeadNext == IF TLCGet(\"level\") >= TLCGet(2) THEN x' = x ELSE TLCSet(2, TLCGet(\"level\") + 1) /\\ x' = x + 1\n\
             Next == x' = x + 1\n\
             Inv == x < 3\n\
             ====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 12, Some(4), 4);
        // TLC inherits ASSUME registers to worker threads under `-workers 4`, too.
        ends_in_both_tlcs(&dir.0, "M", &["-workers", "4"], 12, Some(4), 4);
    }

    // 2. Read-only register set in ASSUME and read in Init/Next/INVARIANT (both TLCs).
    {
        let dir = TempDir::new("tla-reg-readonly-action");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\n\
             EXTENDS Naturals, TLC\n\
             ASSUME TLCSet(1, 2)\n\
             VARIABLE x\n\
             Init == x = 0\n\
             Next == x < TLCGet(1) + 1 /\\ x' = x + 1\n\
             Inv == x < 3\n\
             ====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 12, Some(4), 4);
        // TLC inherits ASSUME registers to worker threads under `-workers 4`, too.
        ends_in_both_tlcs(&dir.0, "M", &["-workers", "4"], 12, Some(4), 4);
    }

    // 3. Mutable registers in INVARIANT, CONSTRAINT, and ACTION_CONSTRAINT (with violation
    //    AND with POSTCONDITION verifying exact evaluation counts on TLC 1.8.0).
    let mut_cases: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "inv_mut_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nInv == TLCSet(1, x) /\\ x < 3\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
            12,
            4,
            4,
        ),
        (
            "constraint_mut_tight_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nC == TLCSet(1, TLCGet(1) + 1) /\\ TLCGet(1) <= 4\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nCONSTRAINT C\nINVARIANT Inv\n",
            12,
            4,
            4,
        ),
        (
            "ac_mut_viol",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nAC == TLCSet(1, TLCGet(1) + 1) /\\ TLCGet(1) < 5\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nACTION_CONSTRAINT AC\nINVARIANT Inv\n",
            12,
            4,
            4,
        ),
    ];
    for (name, spec, cfg, exit, distinct, trace) in mut_cases {
        let dir = TempDir::new(&format!("tla-reg-mut-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], *exit, Some(*distinct), *trace);
    }

    // Exact register counts checked in POSTCONDITION against TLC 1.8.0.
    let mut_post_cases: &[(&str, &str, &str, i32, u64)] = &[
        (
            "inv_count_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == TLCSet(1, TLCGet(1) + 1) /\\ x < 10\nPost == TLCGet(1) = 3\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nPOSTCONDITION Post\n",
            0,
            3,
        ),
        (
            "constraint_count_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nC == TLCSet(1, TLCGet(1) + 1) /\\ x < 10\nPost == TLCGet(1) = 4\n====\n",
            "INIT Init\nNEXT Next\nCONSTRAINT C\nPOSTCONDITION Post\n",
            0,
            3,
        ),
        (
            "ac_count_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nAC == TLCSet(1, TLCGet(1) + 1) /\\ TRUE\nPost == TLCGet(1) = 3\n====\n",
            "INIT Init\nNEXT Next\nACTION_CONSTRAINT AC\nPOSTCONDITION Post\n",
            0,
            3,
        ),
        (
            "c_before_ac_post",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nC == x < 2\nAC == TLCSet(1, TLCGet(1) + 1)\nPost == TLCGet(1) = 1\n====\n",
            "INIT Init\nNEXT Next\nCONSTRAINT C\nACTION_CONSTRAINT AC\nPOSTCONDITION Post\n",
            0,
            2,
        ),
    ];
    for (name, spec, cfg, exit, distinct) in mut_post_cases {
        let dir = TempDir::new(&format!("tla-reg-post-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", &[], *exit, Some(*distinct), 0);
    }

    // 4. Genuinely divergent cases stay refused by name:
    //    (a) mutable register in Next / Init / VIEW (TLC fails trace recovery with exit 1 or NPE)
    let refused_action_cases: &[(&str, &str, &str)] = &[
        (
            "next_mutates_and_reads",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x < 3 /\\ TLCSet(1, TLCGet(1) + 1) /\\ x' = TLCGet(1)\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "ac_mutates_next_reads",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = TLCGet(1) + 1\nAC == TLCSet(1, TLCGet(1) + 1)\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nACTION_CONSTRAINT AC\nINVARIANT Inv\n",
        ),
        (
            "view_mutates",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nV == <<x, TLCSet(1, TLCGet(1) + 1), TLCGet(1)>>\nInv == x < 3\n====\n",
            "INIT Init\nNEXT Next\nVIEW V\nINVARIANT Inv\n",
        ),
    ];
    for (name, spec, cfg) in refused_action_cases {
        let dir = TempDir::new(&format!("tla-reg-refuse-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(
            stdout.contains("Error: unsupported: a TLC register"),
            "{name}:\n{stdout}"
        );
    }

    //    (b) multi-worker register race (-workers 4 and -workers auto): refused by name,
    //        while -workers 1 runs and matches TLC.
    {
        let dir = TempDir::new("tla-reg-multiworker-race");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\n\
             EXTENDS Naturals, TLC\n\
             ASSUME TLCSet(3, 0)\n\
             VARIABLES x, y\n\
             Init == x = 0 /\\ y = 0\n\
             Next == (x < 5 /\\ x' = x + 1 /\\ y' = y) \\/ (y < 5 /\\ y' = y + 1 /\\ x' = x)\n\
             AC == TLCSet(3, TLCGet(3) + 1) /\\ TLCGet(3) < 6\n\
             ====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nACTION_CONSTRAINT AC\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        // Single worker agrees with both TLC 1.7.4 and TLC 1.8.0 (5 distinct states).
        ends_in_both_tlcs(&dir.0, "M", &["-workers", "1"], 0, Some(5), 0);
        // Multi-worker (-workers 4 and -workers auto) is refused by name.
        for w in ["4", "auto"] {
            let (mine, stdout) = anabasis_in(&dir.0, "M", &["-workers", w]);
            assert_eq!(mine.exit, 255, "-workers {w}:\n{stdout}");
            assert!(
                stdout.contains(&format!(
                    "with -workers {w}: TLC keeps registers per worker"
                )),
                "-workers {w}:\n{stdout}"
            );
        }
    }
}

/// Regression tests for Soundness Review Round 1 (#158):
/// - named `ASSUME`/`AXIOM`, `INSTANCE`-only `ASSUME`, `LOCAL` cross-module collisions,
///   unused `LET`, and model value `POSTCONDITION` cannot bypass refusals or falsely flip `uses_tlc_180`;
/// - `LET` and call-by-name operator arguments with `TLCSet`/`TLCGet(i)` are not cached per state;
/// - constant-level `INVARIANT` with `TLCSet`/lazy `TLCGet` is not evaluated during setup;
/// - priming via operator params, higher-order ops, `LAMBDA`, and parameterized `INSTANCE` is caught;
/// - multiple `POSTCONDITION`s validate all before evaluating any, `implied-init` + invalid `POSTCONDITION`
///   exits 151, `Onfly` finite liveness + invalid `POSTCONDITION` exits 12, empty `Init` runs `POSTCONDITION`,
///   `LET INSTANCE` in `POSTCONDITION` is not constant-folded, and `POSTCONDITION x` for `VARIABLE x` reports undefined;
/// - `TLCGet("config")` in `SYMMETRY` is refused (exit 255) and `CONSTANT` subst exits 151 as on TLC 1.8.0;
/// - `TLCGet("distinct")` in `INVARIANT` and `TLCGet("level")` in search roles are refused under `-workers N`.
#[test]
fn issue_158_soundness_review_regressions() {
    // 1. Named ASSUME / AXIOM bypasses (Findings 1 & 7).
    {
        let dir = TempDir::new("tla-r1-named-assume-level");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nASSUME Bad == TLCGet(\"level\") < 4\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == Bad\n====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(stdout.contains("TLCGet(\"level\")"), "{stdout}");
    }
    {
        let dir = TempDir::new("tla-r1-named-assume-reg");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nASSUME Bump == TLCSet(1, TLCGet(1) + 1)\nVARIABLE x\nInit == x = 0\nNext == x < 3 /\\ Bump /\\ x' = TLCGet(1)\nInv == x < 3\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        for flags in [&[][..], &["-workers", "4"][..]] {
            let (mine, stdout) = anabasis_in(&dir.0, "M", flags);
            assert_eq!(mine.exit, 255, "{flags:?}:\n{stdout}");
            assert!(
                stdout.contains("Error: unsupported: a TLC register"),
                "{stdout}"
            );
        }
    }

    // 2. Call-by-need parity for LET and operator arguments with TLCSet/TLCGet(i):
    //    both TLC 1.7.4 and TLC 1.8.0 memoize LazyValue within a single evaluation,
    //    matching everystate's per-state force_cell cache.
    {
        type CacheCase<'a> = (&'a str, &'a str, i32, Option<u64>, usize);
        let cases: &[CacheCase<'_>] = &[
            (
                "let_bump_twice",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == LET bump == TLCSet(1, TLCGet(1) + 1) IN bump /\\ bump /\\ TLCGet(1) <= 4\n====\n",
                0,
                Some(3),
                0,
            ),
            (
                "op_arg_bump_twice",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nTwice(a) == a /\\ a\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == Twice(TLCSet(1, TLCGet(1) + 1)) /\\ TLCGet(1) <= 4\n====\n",
                0,
                Some(3),
                0,
            ),
            (
                "let_rereads_mutated_reg",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = x\nInv == LET r == TLCGet(1) IN r = 0 /\\ TLCSet(1, 1) /\\ r = 1\n====\n",
                12,
                None,
                0,
            ),
            (
                "op_arg_rereads_mutated_reg",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCSet(1, 0)\nVARIABLE x\nCheck(r) == r = 0 /\\ TLCSet(1, 1) /\\ r = 1\nInit == x = 0\nNext == x' = x\nInv == Check(TLCGet(1))\n====\n",
                12,
                None,
                0,
            ),
        ];
        for (name, spec, exit, distinct, trace) in cases {
            let dir = TempDir::new(&format!("tla-r1-cache-{name}"));
            fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
            fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
                .expect("writes cfg");
            ends_in_both_tlcs(&dir.0, "M", &[], *exit, *distinct, *trace);
        }
    }

    // 3. Constant-level INVARIANT with TLCSet / lazy TLCGet (Finding 3).
    {
        let dir = TempDir::new("tla-r1-const-inv-tlcset");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == TLCSet(1, 42)\nASSUME TLCGet(1) = 42\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 10, None, 0);
    }
    {
        // Plain spec follows TLC 1.7.4 (exit 151); TLC 1.8.0 spec follows TLC 1.8.0 (exit 12).
        let dir = TempDir::new("tla-r1-const-inv-lazy-tlcget-174");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == IF FALSE THEN TLCGet(\"distinct\") = 0 ELSE FALSE\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        let want = Outcome {
            exit: 151,
            distinct: None,
            trace: 0,
        };
        assert_eq!(mine, want, "{stdout}");
        if let Some(tlc) = tlc_checker() {
            assert_eq!(tlc_in(&tlc, &dir.0, "M", &[]), want);
        }
    }
    {
        let dir = TempDir::new("tla-r1-const-inv-lazy-tlcget-180");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == IF FALSE THEN TLCGet(\"distinct\") = 0 ELSE FALSE\n====\n",
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n")
            .expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", &[], 12, None, 0);
    }

    // 4. Priming through operator params, higher-order ops, LAMBDA, and parameterized INSTANCE (Finding 4).
    let primed_bypasses: &[(&str, &str)] = &[
        (
            "value_param",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nPrimeIt(e) == e'\nInit == x = 0\nNext == x < 5 /\\ x' = PrimeIt(TLCGet(\"level\"))\n====\n",
        ),
        (
            "unchanged_param",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nUnchIt(e) == UNCHANGED e\nInit == x = 0\nNext == x < 5 /\\ x' = x + 1 /\\ UnchIt(TLCGet(\"level\"))\n====\n",
        ),
        (
            "higher_order_op",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nL(a) == TLCGet(\"level\") + a\nPrimeCall(F(_)) == F(0)'\nInit == x = 0\nNext == x < 5 /\\ x' = PrimeCall(L)\n====\n",
        ),
        (
            "higher_order_lambda",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nPrimeCall(F(_)) == F(0)'\nInit == x = 0\nNext == x < 5 /\\ x' = PrimeCall(LAMBDA a : TLCGet(\"level\") + a)\n====\n",
        ),
        (
            "apply_priming_lambda",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nApply(F(_), e) == F(e)\nInit == x = 0\nNext == x < 5 /\\ x' = Apply(LAMBDA a : a', TLCGet(\"level\"))\n====\n",
        ),
    ];
    for (name, spec) in primed_bypasses {
        let dir = TempDir::new(&format!("tla-r1-prime-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"level\")"),
            "{name}:\n{stdout}"
        );
    }
    {
        let dir = TempDir::new("tla-r1-prime-param-inst");
        fs::write(
            dir.0.join("Sub.tla"),
            "---- MODULE Sub ----\nCONSTANT P\nOp == P'\n====\n",
        )
        .expect("writes Sub");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nI(a) == INSTANCE Sub WITH P <- a\nInit == x = 0\nNext == x < 5 /\\ x' = I(TLCGet(\"level\"))!Op\n====\n",
        )
        .expect("writes M");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"level\")"),
            "{stdout}"
        );
    }

    // 5. Multiple POSTCONDITIONs, implied-init, Onfly finite, empty Init, LET INSTANCE, VARIABLE postcond (Findings 5, 9, 11, 13).
    {
        type PostRegCase<'a> = (&'a str, &'a str, &'a str, i32, Option<u64>, usize);
        let cases: &[PostRegCase<'_>] = &[
            (
                "multi_false_then_const",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nP1 == TLCGet(\"distinct\") = 99\nP2 == TRUE\n====\n",
                "INIT Init\nNEXT Next\nPOSTCONDITIONS P1 P2\n",
                255,
                Some(3),
                0,
            ),
            (
                "implied_init_plus_invalid_post",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x\nProp == x > 0\nPost == TRUE\n====\n",
                "INIT Init\nNEXT Next\nPROPERTY Prop\nPOSTCONDITION Post\n",
                151,
                Some(1),
                0,
            ),
            (
                "onfly_finite_plus_invalid_post",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 3 /\\ x' = x + 1\nProp == [](x = 1 => [](x < 2))\nPost == TRUE\n====\n",
                "INIT Init\nNEXT Next\nPROPERTY Prop\nPOSTCONDITION Post\nCHECK_DEADLOCK FALSE\n",
                12,
                Some(4),
                3,
            ),
            (
                "empty_init_valid_post",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x \\in {}\nNext == x' = x\nPost == TLCGet(\"distinct\") = 0\n====\n",
                "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
                0,
                Some(0),
                0,
            ),
            (
                "empty_init_invalid_post",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x \\in {}\nNext == x' = x\nPost == TRUE\n====\n",
                "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
                255,
                Some(0),
                0,
            ),
            (
                "post_variable_undefined",
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
                "INIT Init\nNEXT Next\nPOSTCONDITION x\n",
                255,
                Some(1),
                0,
            ),
        ];
        for (name, spec, cfg, exit, distinct, trace) in cases {
            let dir = TempDir::new(&format!("tla-r1-post-{name}"));
            fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
            fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
            let (out, _) = ends_in_library_tlc(&dir.0, "M", &[], *exit, *distinct, *trace);
            if *name == "post_variable_undefined" {
                assert!(
                    out.contains("is not defined in the specification."),
                    "{out}"
                );
            }
        }
    }
    {
        let dir = TempDir::new("tla-r1-post-let-inst");
        fs::write(
            dir.0.join("Sub.tla"),
            "---- MODULE Sub ----\nEXTENDS Naturals, TLC\nOp == IF FALSE THEN TLCGet(\"distinct\") = 0 ELSE TRUE\n====\n",
        )
        .expect("writes Sub");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nPost == LET I == INSTANCE Sub IN I!Op\n====\n",
        )
        .expect("writes M");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nPOSTCONDITION Post\n",
        )
        .expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", &[], 0, Some(3), 0);
    }

    // 6. False uses_tlc_180 triggers (Finding 7): AXIOM, INSTANCE-only ASSUME, LOCAL collision,
    //    unused LET, and model value named POSTCONDITION must NOT lift plain-spec TLCGet("level") refusal.
    {
        type No180Case<'a> = (&'a str, Option<(&'a str, &'a str)>, &'a str, &'a str);
        let plain_cases: &[No180Case<'_>] = &[
            (
                "axiom_config",
                None,
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nAXIOM TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
                "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            ),
            (
                "inst_only_assume",
                Some((
                    "Sub.tla",
                    "---- MODULE Sub ----\nEXTENDS TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nOk == TRUE\n====\n",
                )),
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nI == INSTANCE Sub\nInit == x = 0 /\\ I!Ok\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
                "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            ),
            (
                "local_name_collision",
                Some((
                    "Sub.tla",
                    "---- MODULE Sub ----\nEXTENDS TLC\nLOCAL Helper == TLCGet(\"config\").mode = \"bfs\"\nOk == TRUE\n====\n",
                )),
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nI == INSTANCE Sub\nHelper == x = 0\nInit == Helper /\\ I!Ok\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
                "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            ),
            (
                "unused_let_config",
                None,
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == LET dead == TLCGet(\"config\").mode IN x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
                "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            ),
            (
                "model_value_postcondition",
                None,
                "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT C\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4 /\\ C = C\n====\n",
                "CONSTANT C = { POSTCONDITION }\nINIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            ),
        ];
        for (name, extra, spec, cfg) in plain_cases {
            let dir = TempDir::new(&format!("tla-r1-no180-{name}"));
            if let Some((f, c)) = extra {
                fs::write(dir.0.join(f), c).expect("writes helper module");
            }
            fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
            fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
            let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
            assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
            assert!(
                stdout.contains("Error: unsupported: TLCGet(\"level\")"),
                "{name}:\n{stdout}"
            );
        }
    }

    // 7. Multi-worker refusals for TLCGet("distinct") in INVARIANT and TLCGet("level") in search roles (Finding 8).
    {
        let dir = TempDir::new("tla-r1-multiworker-distinct-inv");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLES x, y\nInit == x = 0 /\\ y = 0\nNext == (x < 5 /\\ x' = x + 1 /\\ y' = y) \\/ (y < 5 /\\ y' = y + 1 /\\ x' = x)\nInv == TLCGet(\"distinct\") < 10\n====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &["-workers", "4"]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"distinct\")")
                && stdout.contains("with -workers 4"),
            "{stdout}"
        );
    }
    {
        let dir = TempDir::new("tla-r1-multiworker-level-search");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nASSUME TLCGet(\"config\").mode = \"bfs\"\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nC == TLCGet(\"level\") < 5\n====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "INIT Init\nNEXT Next\nCONSTRAINT C\nCHECK_DEADLOCK FALSE\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &["-workers", "4"]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"level\")")
                && stdout.contains("with -workers 4"),
            "{stdout}"
        );
    }

    // 8. TLCGet("config") in SYMMETRY (refused, exit 255) and CONSTANT subst (exit 151 matching TLC 1.8.0) (Finding 10).
    {
        let dir = TempDir::new("tla-r1-config-symmetry");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT S\nVARIABLE x\nSym == IF TLCGet(\"config\").mode = \"bfs\" THEN Permutations(S) ELSE {}\nInit == x \\in S\nNext == x' = x\n====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "CONSTANT S = {a, b}\nSYMMETRY Sym\nINIT Init\nNEXT Next\n",
        )
        .expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{stdout}");
        assert!(
            stdout.contains("Error: unsupported: TLCGet(\"config\")"),
            "{stdout}"
        );
    }
    {
        let dir = TempDir::new("tla-r1-config-const-subst");
        fs::write(
            dir.0.join("M.tla"),
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT Mode\nGetMode == TLCGet(\"config\").mode\nVARIABLE x\nInit == x = Mode\nNext == x' = x\n====\n",
        )
        .expect("writes spec");
        fs::write(
            dir.0.join("M.cfg"),
            "CONSTANT Mode <- GetMode\nINIT Init\nNEXT Next\n",
        )
        .expect("writes cfg");
        ends_in_library_tlc(&dir.0, "M", &[], 151, None, 0);
    }
}

/// Regression tests for Soundness Review Round 2 (#158):
/// - implicit `INSTANCE` substitutions binding `LET` or non-root `LOCAL` definitions;
/// - `!` subexpression selectors (`Box!Bad`, `Box!lab` on `LET`);
/// - formal parameter shadowing a standard non-priming op (`Max`) or later definition (`F`);
/// - dead `INSTANCE ... WITH` / `INSTANCE`-only module defs not flipping `uses_tlc_180`;
/// - `.cfg` `CONSTANT C <- Op` with `TLCSet` / `TLCGet("level")`;
/// - read-only `TLCGet(i)` in `SYMMETRY`.
#[test]
fn issue_158_soundness_review_r2_regressions() {
    type RefusalCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, &'a str, &'a str);
    let cases: &[RefusalCase<'_>] = &[
        // R2-1(a): LET + implicit LetDef::Inst
        (
            "implicit_inst_let",
            &[(
                "Sub.tla",
                "---- MODULE Sub ----\nCONSTANT P\nOp == P\n====\n",
            )],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == LET P == TLCGet(\"level\") < 4\n           S == INSTANCE Sub\n       IN S!Op\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-1(b): non-root LOCAL + implicit Unit::Instance
        (
            "implicit_inst_local",
            &[
                (
                    "Sub.tla",
                    "---- MODULE Sub ----\nCONSTANT P\nOp == P\n====\n",
                ),
                (
                    "Helper.tla",
                    "---- MODULE Helper ----\nEXTENDS TLC\nLOCAL P == TLCGet(\"level\") < 4\nS == INSTANCE Sub\nCheck == S!Op\n====\n",
                ),
            ],
            "---- MODULE M ----\nEXTENDS Naturals, Helper\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == Check\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-2(a): Box!Bad selecting LET def via `!`
        (
            "selector_let_def",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nBox == LET Bad == TLCGet(\"level\") < 4 IN TRUE\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == Box!Bad\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-2(b): Box!lab on LET definition
        (
            "selector_let_label",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nInit == x = 0\nNext == x < 10 /\\ x' = x + 1\nInv == LET Box == lab:: (TLCGet(\"level\") < 4) IN Box!lab\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-3(a): formal param shadowing is_std_non_priming_op (`Max`)
        (
            "param_shadows_std_op",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nApply(Max(_), e) == Max(e)\nPrimeIt(z) == z'\nInit == x = 0\nNext == x < 5 /\\ x' = Apply(PrimeIt, TLCGet(\"level\"))\nInv == x # 1\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-3(b): formal param shadowing later user def (`F`)
        (
            "param_shadows_user_def",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nApply(F(_), e) == F(e)\nF(y) == y\nPrimeIt(z) == z'\nInit == x = 0\nNext == x < 5 /\\ x' = Apply(PrimeIt, TLCGet(\"level\"))\nInv == x # 1\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-4(a): dead INSTANCE ... WITH P <- TLCGet("config").mode colliding with live P
        (
            "dead_inst_with_collision",
            &[(
                "Sub.tla",
                "---- MODULE Sub ----\nCONSTANT P\nOp == P\n====\n",
            )],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nDead == INSTANCE Sub WITH P <- TLCGet(\"config\").mode\nP == x = 0\nInit == P\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-4(b): dead Sub!Op in INSTANCE-only module colliding with live Op in root
        (
            "dead_inst_mod_op_collision",
            &[(
                "Sub.tla",
                "---- MODULE Sub ----\nEXTENDS TLC\nOk == TRUE\nOp == TLCGet(\"config\").mode = \"bfs\"\n====\n",
            )],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nS == INSTANCE Sub\nOp == x = 0\nInit == Op /\\ S!Ok\nNext == x < 10 /\\ x' = x + 1\nInv == TLCGet(\"level\") < 4\n====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-5(a): CONSTANT C <- SetIt with TLCSet
        (
            "const_subst_tlcset",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT C\nSetIt == TLCSet(1, 99)\nASSUME TLCSet(1, 0)\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nInv == C /\\ TLCGet(1) = 0\n====\n",
            "CONSTANT C <- SetIt\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
            "Error: unsupported: a TLC register",
        ),
        // R2-5(b): CONSTANT C <- GetLevel with TLCGet("level")
        (
            "const_subst_level",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT C\nGetLevel == TLCGet(\"level\")\nVARIABLE x\nInit == x = C\nNext == x' = x\n====\n",
            "CONSTANT C <- GetLevel\nINIT Init\nNEXT Next\n",
            "Error: unsupported: TLCGet(\"level\")",
        ),
        // R2-6: read-only TLCGet(i) in SYMMETRY
        (
            "readonly_reg_in_symmetry",
            &[],
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nCONSTANT S\nASSUME TLCSet(1, 1)\nSym == IF TLCGet(1) = 1 THEN Permutations(S) ELSE {}\nVARIABLE x\nInit == x \\in S\nNext == x' = x\n====\n",
            "CONSTANT S = {a, b}\nSYMMETRY Sym\nINIT Init\nNEXT Next\n",
            "Error: unsupported: a TLC register",
        ),
    ];

    for (name, extras, spec, cfg, needle) in cases {
        let dir = TempDir::new(&format!("tla-r2-{name}"));
        for (fname, content) in *extras {
            fs::write(dir.0.join(fname), content).expect("writes helper module");
        }
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(stdout.contains(needle), "{name}:\n{stdout}");
    }
}

/// Issue #157: value-by-value parity with TLC 1.8.0 + CommunityModules jar for
/// every one of the 36 newly lifted native operators across Functions,
/// Issue #157: value-by-value parity with TLC 1.8.0 + CommunityModules jar for
/// all 31 newly lifted native operators across Functions, FiniteSetsExt,
/// SequencesExt, UndirectedGraphs, and Bitwise (normal values, empty/edge
/// inputs, non-commutative fold orders, derived sets, `@@`, non-canonical
/// interval/enum graph nodes, short-circuiting, and recursive `LazyFcn`
/// sequences).
#[test]
fn lifted_community_operators_agree_value_by_value_with_tlc() {
    let dir = TempDir::new("tla-157-lifted-values");
    let spec = r#"---- MODULE M ----
EXTENDS Integers, Sequences, FiniteSets, TLC,
        Functions, FiniteSetsExt, SequencesExt,
        UndirectedGraphs, Bitwise

RecSeq[i \in 1..3] == IF i = 1 THEN 10 ELSE RecSeq[i - 1] + 5
UGNonCanon == [node |-> {{1, 2}, {3}}, edge |-> {{1..2, {3}}}]

\* Functions: FoldFunction (including derived-set domain & overflow order)
ASSUME PrintT(<<"c01", FoldFunction(+, 0, <<>>), FoldFunction(+, 0, <<1, 2, 3>>), FoldFunction(+, 0, RecSeq)>>)
ASSUME PrintT(<<"c02", FoldFunction(LAMBDA a, b : <<a, b>>, <<>>, (3 :> 30) @@ (1 :> 10) @@ (2 :> 20))>>)
ASSUME PrintT(<<"c03", FoldFunction(LAMBDA a, b : <<a, b>>, <<>>, [c |-> 3, a |-> 1, b |-> 2])>>)
ASSUME PrintT(<<"c04", FoldFunction(LAMBDA x, acc : Append(acc, x), <<>>, [x \in {3} \cup {1} |-> x * 10]), FoldFunction(+, 0, [x \in ({1500000000, 1500000001} \cup {-2000000000}) |-> x])>>)

\* FiniteSetsExt: FoldSet, Quantify, SumSet, ProductSet (including derived sets)
ASSUME PrintT(<<"c05", FoldSet(+, 42, {}), FoldSet(+, 0, 1..4)>>)
ASSUME PrintT(<<"c06", FoldSet(LAMBDA a, b : <<a, b>>, <<>>, {3, 1, 2}), FoldSet(LAMBDA x, acc : Append(acc, x), <<>>, {2, 3} \cup {1}), FoldSet(LAMBDA x, acc : <<x, acc>>, <<>>, UNION {{3}, {1, 2}})>>)
ASSUME PrintT(<<"c07", FoldSet(LAMBDA a, b : <<a, b>>, <<>>, {"zz", "aa", "mm"}), FoldSet(LAMBDA x, acc : Append(acc, x), <<>>, SUBSET {1, 2})>>)
ASSUME PrintT(<<"c08", Quantify({}, LAMBDA x : x > 0), Quantify(1..9, LAMBDA n : n % 2 = 0), Quantify(SUBSET {1, 2, 3}, LAMBDA s : Cardinality(s) = 2)>>)
ASSUME PrintT(<<"c09", Quantify({1, 2} \cup {3}, LAMBDA x : x > 1), Quantify({1, 2, 3} \ {2}, LAMBDA x : x > 1), Quantify({x \in 1..3 : x > 0}, LAMBDA x : x > 1), Quantify({1, 2} \cap {2, 3}, LAMBDA x : x > 1)>>)
ASSUME PrintT(<<"c10", SumSet({}), SumSet({-3, 0, 5, 10}), SumSet(1..10), SumSet({1500000000, 1500000001} \cup {-2000000000})>>)
ASSUME PrintT(<<"c11", ProductSet({}), ProductSet({2, 3, -4}), ProductSet({100000, 100001} \cup {0})>>)

\* SequencesExt: all 22 newly lifted native operators
ASSUME PrintT(<<"c12", SetToSeq({}), SetToSeq({3, 1, 2}), SetToSeq({"zz", "aa", "mm"})>>)
ASSUME PrintT(<<"c13", SetToSeqs({}), SetToSeqs({"t", "l"}), Cardinality(SetToSeqs({1, 2, 3}))>>)
ASSUME PrintT(<<"c14", Contains(<<1, 2, 3>>, 2), Contains(<<>>, 1), Contains((2 :> "b") @@ (1 :> "a"), "a"), Contains(RecSeq, 15)>>)
ASSUME PrintT(<<"c15", FoldSeq(+, 7, <<>>), FoldSeq(LAMBDA a, b : <<a, b>>, <<>>, (2 :> 20) @@ (1 :> 10)), FoldSeq(+, 0, RecSeq), FoldSeq(LAMBDA x, acc : Append(acc, x), <<>>, [x \in {3} \cup {1} |-> x * 10])>>)
ASSUME PrintT(<<"c16", FoldLeft(LAMBDA a, b : <<a, b>>, 0, <<3, 1, 2>>), FoldLeft(+, 0, RecSeq), FoldLeft(+, 5, <<>>)>>)
ASSUME PrintT(<<"c17", FoldRight(LAMBDA a, b : <<a, b>>, <<3, 1, 2>>, 0), FoldRight(+, RecSeq, 0), FoldRight(+, <<>>, 5)>>)
ASSUME PrintT(<<"c18", FoldLeftDomain(LAMBDA a, b : <<a, b>>, 0, <<"x", "y">>), FoldLeftDomain(+, 0, RecSeq)>>)
ASSUME PrintT(<<"c19", FoldRightDomain(LAMBDA a, b : <<a, b>>, <<"x", "y">>, 0), FoldRightDomain(+, RecSeq, 0)>>)
ASSUME PrintT(<<"c20", ToSet(<<>>), ToSet(<<1, 2, 1, 3>>), ToSet([a |-> 1, b |-> 2]), ToSet(RecSeq)>>)
ASSUME PrintT(<<"c21", Reverse(<<>>), Reverse(""), Reverse(<<1, 2, 3>>), Reverse(RecSeq)>>)
ASSUME PrintT(<<"c22", Cons(1, <<>>), Cons(0, <<1, 2>>), Cons(5, RecSeq)>>)
ASSUME PrintT(<<"c23", Front(<<1, 2, 3>>), Front(<<>>), Front("abc"), Front(""), Front(RecSeq)>>)
ASSUME PrintT(<<"c24", Last(<<1, 2, 3>>), Last(<<9>>), Last(RecSeq)>>)
ASSUME PrintT(<<"c25", IsSuffix(<<2, 3>>, <<1, 2, 3>>), IsSuffix(<<1, 2>>, <<1, 2, 3>>), IsSuffix(<<>>, <<>>), IsSuffix("", ""), IsSuffix("", <<1, 2>>), IsSuffix(<<>>, ""), IsSuffix(<<"a", 1>>, <<2, 2>>), IsSuffix(<<15, 20>>, RecSeq)>>)
ASSUME PrintT(<<"c26", RemoveFirst(<<1, 2, 3, 2>>, 2), RemoveFirst(<<1, 2>>, 9), RemoveFirst(RecSeq, 15)>>)
ASSUME PrintT(<<"c27", RemoveFirstMatch(<<1, 4, 3, 6>>, LAMBDA x : x % 2 = 0), RemoveFirstMatch(RecSeq, LAMBDA x : x > 12)>>)
ASSUME PrintT(<<"c28", SelectInSeq(<<1, 4, 3, 6>>, LAMBDA x : x % 2 = 0), SelectInSeq(<<>>, LAMBDA x : TRUE), SelectInSeq(RecSeq, LAMBDA x : x >= 15)>>)
ASSUME PrintT(<<"c29", SelectInSubSeq(<<2, 4, 6, 8>>, 2, 4, LAMBDA x : x > 4), SelectInSubSeq(<<1, 2>>, 5, 3, LAMBDA x : TRUE), SelectInSubSeq(RecSeq, 2, 3, LAMBDA x : x > 15)>>)
ASSUME PrintT(<<"c30", SelectLastInSeq(<<1, 4, 3, 6, 5>>, LAMBDA x : x % 2 = 0), SelectLastInSeq(RecSeq, LAMBDA x : x <= 15)>>)
ASSUME PrintT(<<"c31", SelectLastInSubSeq(<<2, 4, 6, 8>>, 1, 3, LAMBDA x : x % 2 = 0), SelectLastInSubSeq(<<1, 2>>, 5, 3, LAMBDA x : TRUE), SelectLastInSubSeq(RecSeq, 1, 2, LAMBDA x : x >= 10)>>)
ASSUME PrintT(<<"c32", Suffixes(<<>>), Suffixes(<<1, 2>>), Suffixes(RecSeq)>>)
ASSUME PrintT(<<"c33", AllSubSeqs(<<>>), AllSubSeqs(<<1, 2>>), Cardinality(AllSubSeqs(RecSeq))>>)

\* UndirectedGraphs: SimplePath, AreConnectedIn, ConnectedComponents (non-canonical 1..2 vs {1, 2} & short-circuit bsearch)
ASSUME PrintT(<<"c34", SimplePath([node |-> {}, edge |-> {}]), SimplePath([node |-> {1, 2}, edge |-> {{1, 2}, {2, 99}}])>>)
ASSUME PrintT(<<"c35", Cardinality(SimplePath([node |-> {1, 2, 3}, edge |-> {{1, 2}, {2, 3}, {1, 3}}])), Cardinality(SimplePath(UGNonCanon))>>)
ASSUME PrintT(<<"c36", AreConnectedIn(1, 1, [node |-> {1, 2}, edge |-> {}]), AreConnectedIn(9, 9, [node |-> {1, 2}, edge |-> {}]), AreConnectedIn(99, "a", [node |-> {1, 2}, edge |-> {}]), AreConnectedIn(3, 1, [node |-> {1, 2, 3}, edge |-> {{1, 2}, {2, 3}}]), AreConnectedIn(1, 3, [node |-> {1, 2, 3}, edge |-> {{1, 2}}]), AreConnectedIn({1, 2}, {3}, UGNonCanon), ConnectedComponents(UGNonCanon)>>)

\* Bitwise: Not, shiftR
ASSUME PrintT(<<"c37", Not(0), Not(1), Not(5), Not(8), Not(2147483647), Not(-1), Not((-2147483647) - 1)>>)
ASSUME PrintT(<<"c38", shiftR(8, 1), shiftR(8, 0), shiftR(8, 32), shiftR(8, 33), shiftR(-1, 1), shiftR(8, -1), shiftR((-2147483647) - 1, 1)>>)
====
"#;
    fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
    fs::write(dir.0.join("M.cfg"), "").expect("writes cfg");

    let (mine_out, mine_text) = anabasis_in(&dir.0, "M", &[]);
    let want = Outcome {
        exit: 0,
        distinct: Some(0),
        trace: 0,
    };
    assert_eq!(mine_out, want, "anabasis tla:\n{mine_text}");

    let extract = |out: &str| -> Vec<String> {
        let mut lines = Vec::new();
        let mut cur: Option<String> = None;
        for line in out.lines() {
            if line.starts_with("<<\"c") || line.starts_with("<< \"c") {
                if let Some(prev) = cur.take() {
                    lines.push(prev);
                }
                cur = Some(line.trim().to_string());
            } else if let Some(ref mut buf) = cur {
                if line.starts_with(' ') {
                    buf.push(' ');
                    buf.push_str(line.trim());
                } else {
                    lines.push(cur.take().unwrap());
                }
            }
        }
        if let Some(prev) = cur {
            lines.push(prev);
        }
        lines
            .into_iter()
            .map(|s| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace("{ ", "{")
                    .replace(" }", "}")
                    .replace("<< ", "<<")
                    .replace(" >>", ">>")
            })
            .collect()
    };

    let mine_lines = extract(&mine_text);
    assert_eq!(mine_lines.len(), 38, "anabasis lines:\n{mine_text}");
    assert_eq!(mine_lines[0], "<<\"c01\", 0, 6, 45>>");
    assert_eq!(mine_lines[1], "<<\"c02\", <<30, <<20, <<10, <<>>>>>>>>>>");
    assert_eq!(mine_lines[3], "<<\"c04\", <<10, 30>>, 1000000001>>");
    assert_eq!(
        mine_lines[5],
        "<<\"c06\", <<3, <<2, <<1, <<>>>>>>>>, <<1, 2, 3>>, <<3, <<2, <<1, <<>>>>>>>>>>"
    );
    assert_eq!(mine_lines[8], "<<\"c09\", 2, 1, 2, 1>>");
    assert_eq!(mine_lines[9], "<<\"c10\", 0, 12, 55, 1000000001>>");
    assert_eq!(mine_lines[10], "<<\"c11\", 1, -24, 0>>");
    assert_eq!(
        mine_lines[11],
        "<<\"c12\", <<>>, <<1, 2, 3>>, <<\"zz\", \"aa\", \"mm\">>>>"
    );
    assert_eq!(
        mine_lines[20],
        "<<\"c21\", <<>>, <<>>, <<3, 2, 1>>, <<20, 15, 10>>>>"
    );
    assert_eq!(
        mine_lines[24],
        "<<\"c25\", TRUE, FALSE, TRUE, TRUE, TRUE, TRUE, FALSE, TRUE>>"
    );
    assert_eq!(mine_lines[34], "<<\"c35\", 15, 4>>");
    assert_eq!(
        mine_lines[35],
        "<<\"c36\", TRUE, FALSE, FALSE, TRUE, FALSE, TRUE, {{{3}, {1, 2}}}>>"
    );
    assert_eq!(mine_lines[36], "<<\"c37\", 0, 0, 2, 7, 0, 0, 0>>");
    assert_eq!(
        mine_lines[37],
        "<<\"c38\", 4, 8, 8, 4, 2147483647, 0, 1073741824>>"
    );

    if let Some(tlc) = library_tlc_checker() {
        let (theirs, tlc_text) = library_tlc_in(&tlc, &dir.0, "M", &[]);
        assert_eq!(theirs, want, "library TLC:\n{tlc_text}");
        assert_eq!(
            extract(&tlc_text),
            mine_lines,
            "library TLC output mismatch:\n{tlc_text}"
        );
    }
}

/// Issue #157: value-by-value parity with TLC 1.8.0 + CommunityModules jar for
/// all 6 newly embedded CommunityModules (`Graphs`, `Combinatorics`,
/// `DyadicRationals`, `VectorClocks`, `SVG`, `IOUtils`).
#[test]
fn newly_embedded_community_modules_agree_value_by_value_with_tlc() {
    let dir = TempDir::new("tla-157-embedded-modules");
    let spec = r#"---- MODULE M ----
EXTENDS Integers, Sequences, FiniteSets, TLC,
        Graphs, Combinatorics, DyadicRationals,
        VectorClocks, SVG, IOUtils

GLine == [node |-> {1, 2, 3}, edge |-> {<<1, 2>>, <<2, 3>>}]
GCycle == [node |-> {1, 2, 3}, edge |-> {<<1, 2>>, <<2, 3>>, <<3, 1>>}]
GNonCanon == [node |-> {{1, 2}, {3}}, edge |-> {<<1..2, {3}>>}]
GNonCanonSC == [node |-> {{1, 2}, {3}}, edge |-> {<<1..2, {3}>>, <<{3}, 1..2>>}]
RecGraph[k \in {"node", "edge"}] == IF k = "node" THEN {1, 2} ELSE {<<1, 2>>, <<2, 1>>}
RecEdge[i \in 1..2] == IF i = 1 THEN 1 ELSE RecEdge[i - 1] + 1
GLazyEdge == [node |-> {1, 2}, edge |-> {RecEdge}]

\* Graphs (non-canonical 1..2 vs {1, 2} nodes, LazyFcn edge, short-circuit bsearch)
ASSUME PrintT(<<"m01", SimplePath(EmptyGraph), SimplePath([node |-> {1, 2}, edge |-> {<<1, 2>>, <<2, 99>>}]), SimplePath([node |-> {1, 2}, edge |-> {<<99, "a">>}]), Cardinality(SimplePath(GNonCanon)), Cardinality(SimplePath(GLazyEdge))>>)
ASSUME PrintT(<<"m02", AreConnectedIn(1, 3, GLine), AreConnectedIn(3, 1, GLine), AreConnectedIn(1, 1, GLine), AreConnectedIn(9, 9, GLine), AreConnectedIn(99, "a", [node |-> {1, 2}, edge |-> {}]), AreConnectedIn({1, 2}, {3}, GNonCanon), AreConnectedIn(1, 2, GLazyEdge)>>)
ASSUME PrintT(<<"m03", IsStronglyConnected(EmptyGraph), IsStronglyConnected(GCycle), IsStronglyConnected(GLine), IsStronglyConnected(RecGraph), IsStronglyConnected(GNonCanonSC), IsStronglyConnected([node |-> {1, 2}, edge |-> {<<1, 2>>, <<2, 1>>, <<99, "a">>}])>>)
ASSUME PrintT(<<"m04", IsDag(GLine), Roots(GLine), Leaves(GLine), Ancestors(GLine, 3), Descendants(GLine, 1)>>)

\* Combinatorics (pure choose)
ASSUME PrintT(<<"m05", choose(5, 0), choose(5, 2), choose(5, 5), choose(5, 6), choose(0, 0), choose(30, 15), choose(2147483647, 1)>>)

\* DyadicRationals (plain ops + native Reduce)
ASSUME PrintT(<<"m06", Zero, One, Half(One), Half(Zero), Add(Half(One), Half(One)), Add(Half(One), Half(Half(One)))>>)
ASSUME PrintT(<<"m07", IsDyadicRational(Half(One)), IsDyadicRational([num |-> 1, den |-> 3]), PrettyPrint(Zero), PrettyPrint(One), PrettyPrint(Half(Half(One)))>>)

\* VectorClocks (pure IsCausalOrder)
ASSUME PrintT(<<"m08", IsCausalOrder(<<[vc |-> [a |-> 1]], [vc |-> [a |-> 1, b |-> 1]]>>, LAMBDA e : e.vc), IsCausalOrder(<<[vc |-> [a |-> 2]], [vc |-> [a |-> 1]]>>, LAMBDA e : e.vc)>>)

\* SVG (pure builders + NodeOfRingNetwork)
ASSUME PrintT(<<"m09", Rect(1, 2, 3, 4, <<>>).name, Circle(1, 2, 3, <<>>).attrs.r, Text(1, 2, "hi", <<>>).innerText>>)
ASSUME PrintT(<<"m10", NodeOfRingNetwork(100, 100, 50, 1, 4), NodeOfRingNetwork(100, 100, 50, 1, 0), NodeOfRingNetwork(-10, -20, 30, 3, 5)>>)

\* IOUtils (pure atoi + zeroPadN)
ASSUME PrintT(<<"m11", atoi("0"), atoi("42"), atoi("-17"), atoi("+5"), atoi("2147483647"), atoi("-2147483648"), atoi("١")>>)
ASSUME PrintT(<<"m12", zeroPadN(42, 5), zeroPadN(123, 3), zeroPadN(7, 1), zeroPadN(0, 4)>>)
====
"#;
    fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
    fs::write(dir.0.join("M.cfg"), "").expect("writes cfg");

    let (mine_out, mine_text) = anabasis_in(&dir.0, "M", &[]);
    let want = Outcome {
        exit: 0,
        distinct: Some(0),
        trace: 0,
    };
    assert_eq!(mine_out, want, "anabasis tla:\n{mine_text}");

    let extract = |out: &str| -> Vec<String> {
        let mut lines = Vec::new();
        let mut cur: Option<String> = None;
        for line in out.lines() {
            if line.starts_with("<<\"m") || line.starts_with("<< \"m") {
                if let Some(prev) = cur.take() {
                    lines.push(prev);
                }
                cur = Some(line.trim().to_string());
            } else if let Some(ref mut buf) = cur {
                if line.starts_with(' ') {
                    buf.push(' ');
                    buf.push_str(line.trim());
                } else {
                    lines.push(cur.take().unwrap());
                }
            }
        }
        if let Some(prev) = cur {
            lines.push(prev);
        }
        lines
            .into_iter()
            .map(|s| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace("{ ", "{")
                    .replace(" }", "}")
                    .replace("<< ", "<<")
                    .replace(" >>", ">>")
            })
            .collect()
    };

    let mine_lines = extract(&mine_text);
    assert_eq!(mine_lines.len(), 12, "anabasis lines:\n{mine_text}");
    assert_eq!(
        mine_lines[0],
        "<<\"m01\", {}, {<<1>>, <<2>>, <<1, 2>>}, {<<1>>, <<2>>}, 3, 3>>"
    );
    assert_eq!(
        mine_lines[1],
        "<<\"m02\", TRUE, FALSE, TRUE, FALSE, FALSE, TRUE, TRUE>>"
    );
    assert_eq!(
        mine_lines[2],
        "<<\"m03\", TRUE, TRUE, FALSE, TRUE, TRUE, TRUE>>"
    );
    assert_eq!(
        mine_lines[4],
        "<<\"m05\", 1, 10, 1, 0, 1, 155117520, 2147483647>>"
    );
    assert_eq!(mine_lines[7], "<<\"m08\", TRUE, FALSE>>");
    assert_eq!(mine_lines[8], "<<\"m09\", \"rect\", \"3\", \"hi\">>");
    assert_eq!(
        mine_lines[10],
        "<<\"m11\", 0, 42, -17, 5, 2147483647, -2147483648, 1>>"
    );
    assert_eq!(
        mine_lines[11],
        "<<\"m12\", \"00042\", \"123\", \"7\", \"0000\">>"
    );

    if let Some(tlc) = library_tlc_checker() {
        let (theirs, tlc_text) = library_tlc_in(&tlc, &dir.0, "M", &[]);
        assert_eq!(theirs, want, "library TLC:\n{tlc_text}");
        assert_eq!(
            extract(&tlc_text),
            mine_lines,
            "library TLC output mismatch:\n{tlc_text}"
        );
    }
}

/// Issue #157: failing/error-input parity with TLC 1.8.0 + CommunityModules jar
/// across all lifted native operators and newly embedded modules (both sides
/// fail with exit 10 — never a false pass or false safety verdict).
#[test]
fn lifted_community_operators_and_modules_agree_on_failing_inputs_with_tlc() {
    let cases: &[(&str, &str, &str)] = &[
        // Functions
        ("fn_fold_nonfcn", "Functions", "FoldFunction(+, 0, {1, 2})"),
        // FiniteSetsExt
        (
            "fse_fold_nonset",
            "FiniteSetsExt",
            "FoldSet(+, 0, <<1, 2>>)",
        ),
        (
            "fse_quant_nonbool",
            "FiniteSetsExt",
            "Quantify({1, 2}, LAMBDA x : x)",
        ),
        (
            "fse_sum_overflow",
            "FiniteSetsExt",
            "SumSet({2147483647, 1})",
        ),
        (
            "fse_prod_overflow",
            "FiniteSetsExt",
            "ProductSet({100000, 100001})",
        ),
        // SequencesExt
        ("se_settoseq_nonset", "SequencesExt", "SetToSeq(<<1, 2>>)"),
        ("se_settoseqs_inf", "SequencesExt", "SetToSeqs(Nat)"),
        ("se_contains_nonseq", "SequencesExt", "Contains({1, 2}, 1)"),
        ("se_foldseq_nonseq", "SequencesExt", "FoldSeq(+, 0, {1, 2})"),
        (
            "se_foldleft_nonseq",
            "SequencesExt",
            "FoldLeft(+, 0, [a |-> 1])",
        ),
        (
            "se_foldright_nonseq",
            "SequencesExt",
            "FoldRight(+, {1, 2}, 0)",
        ),
        (
            "se_foldleftdom_nonseq",
            "SequencesExt",
            "FoldLeftDomain(+, 0, {1, 2})",
        ),
        (
            "se_foldrightdom_nonseq",
            "SequencesExt",
            "FoldRightDomain(+, {1, 2}, 0)",
        ),
        ("se_toset_str", "SequencesExt", "ToSet(\"ab\")"),
        ("se_toset_empty_str", "SequencesExt", "ToSet(\"\")"),
        ("se_rev_nonseq", "SequencesExt", "Reverse({1, 2})"),
        ("se_cons_nonseq", "SequencesExt", "Cons(1, {2})"),
        ("se_front_nonseq", "SequencesExt", "Front({1, 2})"),
        ("se_last_empty", "SequencesExt", "Last(<<>>)"),
        ("se_issuffix_str", "SequencesExt", "IsSuffix(\"b\", \"ab\")"),
        (
            "se_issuffix_backward_incomp",
            "SequencesExt",
            "IsSuffix(<<1, \"a\">>, <<2, 2>>)",
        ),
        (
            "se_remfirst_nonseq",
            "SequencesExt",
            "RemoveFirst({1, 2}, 1)",
        ),
        (
            "se_remfirstm_nonbool",
            "SequencesExt",
            "RemoveFirstMatch(<<1>>, LAMBDA x : x)",
        ),
        (
            "se_selin_nonbool",
            "SequencesExt",
            "SelectInSeq(<<1>>, LAMBDA x : 1)",
        ),
        (
            "se_selinsub_oob",
            "SequencesExt",
            "SelectInSubSeq(<<1, 2>>, 0, 2, LAMBDA x : TRUE)",
        ),
        (
            "se_sellast_nonbool",
            "SequencesExt",
            "SelectLastInSeq(<<1>>, LAMBDA x : 1)",
        ),
        (
            "se_sellastsub_oob",
            "SequencesExt",
            "SelectLastInSubSeq(<<1, 2>>, 1, 3, LAMBDA x : TRUE)",
        ),
        ("se_suffixes_str", "SequencesExt", "Suffixes(\"ab\")"),
        ("se_allsubseqs_str", "SequencesExt", "AllSubSeqs(\"ab\")"),
        // UndirectedGraphs
        ("ug_sp_nonrec", "UndirectedGraphs", "SimplePath({1, 2})"),
        (
            "ug_conn_nonrec",
            "UndirectedGraphs",
            "AreConnectedIn(1, 2, 42)",
        ),
        // Bitwise
        ("bw_not_nonint", "Bitwise", "Not(\"a\")"),
        ("bw_shr_nonint", "Bitwise", "shiftR(\"a\", 1)"),
        // Newly embedded: Graphs, Combinatorics, DyadicRationals, SVG, IOUtils
        ("gr_sp_nonrec", "Graphs", "SimplePath(1)"),
        ("gr_conn_nonrec", "Graphs", "AreConnectedIn(1, 2, 1)"),
        ("gr_sc_nonrec", "Graphs", "IsStronglyConnected(1)"),
        ("comb_choose_overflow", "Combinatorics", "choose(34, 17)"),
        (
            "comb_choose_huge_overflow",
            "Combinatorics",
            "choose(2000000000, 1000000000)",
        ),
        ("comb_choose_neg", "Combinatorics", "choose(-1, 0)"),
        (
            "dr_zero_den",
            "DyadicRationals",
            "Half([num |-> 0, den |-> 0])",
        ),
        (
            "dr_i32_min_gcd",
            "DyadicRationals",
            "Half([num |-> (-2147483647) - 1, den |-> 0])",
        ),
        (
            "svg_ring_nonint",
            "SVG",
            "NodeOfRingNetwork(\"a\", 0, 10, 1, 4)",
        ),
        ("io_atoi_overflow", "IOUtils", "atoi(\"2147483648\")"),
        ("io_atoi_bad", "IOUtils", "atoi(\"abc\")"),
    ];

    let tlc = library_tlc_checker();
    for (name, exts, expr) in cases {
        let dir = TempDir::new(&format!("tla-157-err-{name}"));
        let spec = format!(
            "---- MODULE M ----\nEXTENDS Integers, Sequences, FiniteSets, TLC, {exts}\nASSUME PrintT({expr})\n====\n"
        );
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 10, "anabasis tla {name}:\n{stdout}");
        if let Some(ref tlc) = tlc {
            let (theirs, tlc_out) = library_tlc_in(tlc, &dir.0, "M", &[]);
            assert_eq!(theirs.exit, 10, "library TLC {name}:\n{tlc_out}");
        }
    }
}

/// Issue #157: state-space model checking (exit status, distinct states,
/// violated invariant, counterexample length) agrees with TLC 1.8.0 +
/// CommunityModules jar when newly lifted operators and newly embedded modules
/// drive Init/Next/INVARIANT.
#[test]
fn lifted_community_operators_and_modules_drive_state_space_as_on_tlc() {
    let cases: &[(&str, &str, &str, i32, u64, usize)] = &[
        (
            "settoseq_and_reverse_holds",
            "---- MODULE M ----\n\
             EXTENDS Integers, Sequences, FiniteSets, FiniteSetsExt, SequencesExt\n\
             VARIABLE s\n\
             Init == s \\in {SetToSeq(sub) : sub \\in {u \\in SUBSET {1, 2, 3} : Cardinality(u) = 2}}\n\
             Next == s' = Reverse(s)\n\
             Inv == Len(s) = 2 /\\ SumSet(ToSet(s)) >= 3 /\\ Contains(s, Last(s))\n\
             ====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
            0,
            6,
            0,
        ),
        (
            "graphs_and_combinatorics_violation",
            "---- MODULE M ----\n\
             EXTENDS Integers, Graphs, Combinatorics\n\
             VARIABLE e\n\
             G == [node |-> {1, 2, 3}, edge |-> e]\n\
             Init == e = {}\n\
             Next == \\E p \\in {<<1, 2>>, <<2, 3>>, <<3, 1>>} : e' = e \\cup {p}\n\
             NotStrong == ~IsStronglyConnected(G) /\\ Cardinality(e) <= choose(3, 2)\n\
             ====\n",
            "INIT Init\nNEXT Next\nINVARIANT NotStrong\n",
            12,
            8,
            4,
        ),
        (
            "dyadic_svg_ioutils_vectorclocks_holds",
            "---- MODULE M ----\n\
             EXTENDS Integers, DyadicRationals, SVG, IOUtils, VectorClocks\n\
             VARIABLE step\n\
             Init == step = 0\n\
             Next == step < 2 /\\ step' = step + 1\n\
             Inv == /\\ IsDyadicRational(Half(One))\n\
                    /\\ NodeOfRingNetwork(0, 0, 10, step, 4).x \\in -10..10\n\
                    /\\ atoi(zeroPadN(step, 3)) = step\n\
                    /\\ IsCausalOrder(<<[vc |-> [a |-> step]]>>, LAMBDA x : x.vc)\n\
             ====\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\nCHECK_DEADLOCK FALSE\n",
            0,
            3,
            0,
        ),
    ];

    let tlc = library_tlc_checker();
    for (name, spec, cfg, exit, distinct, trace) in cases {
        let dir = TempDir::new(&format!("tla-157-model-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let want = Outcome {
            exit: *exit,
            distinct: Some(*distinct),
            trace: *trace,
        };
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine, want, "anabasis tla {name}:\n{stdout}");
        if let Some(ref tlc) = tlc {
            let (theirs, tlc_out) = library_tlc_in(tlc, &dir.0, "M", &[]);
            assert_eq!(theirs, want, "library TLC {name}:\n{tlc_out}");
        }
    }
}

/// Issue #157: operators/modules that diverge from TLC 1.8.0+lib, have
/// Java-only overrides missing from `everystate`, or perform external side
/// effects (files, environment, processes) stay refused by name — as do local
/// `.tla` files named like the newly embedded modules.
#[test]
fn divergent_java_only_and_external_effect_community_ops_stay_refused() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "foldbag_divergent",
            "---- MODULE M ----\nEXTENDS Integers, Bags, BagsExt, TLC\nVARIABLE x\nInit == x = FoldBag(LAMBDA a, b : <<a, b>>, <<>>, (2 :> 1) @@ (1 :> 2))\nNext == UNCHANGED x\n====\n",
            "the operator FoldBag of the module BagsExt (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "functions_isinjective_divergent",
            "---- MODULE M ----\nEXTENDS Integers, Functions\nVARIABLE x\nInit == x = IsInjective(<< <<1>>, [a |-> 1] >>)\nNext == UNCHANGED x\n====\n",
            "the operator IsInjective of the module Functions (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "finitesetsext_ksubset_divergent",
            "---- MODULE M ----\nEXTENDS Integers, FiniteSetsExt\nVARIABLE x\nInit == x = (CHOOSE s \\in kSubset(10, 1..25) : TRUE)\nNext == UNCHANGED x\n====\n",
            "the operator kSubset of the module FiniteSetsExt (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "sequencesext_lcp_divergent",
            "---- MODULE M ----\nEXTENDS Integers, SequencesExt\nVARIABLE x\nInit == x = LongestCommonPrefix({\"abcdef\", \"abc\"})\nNext == UNCHANGED x\n====\n",
            "the operator LongestCommonPrefix of the module SequencesExt (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "folds_mapthenfoldset_divergent",
            "---- MODULE M ----\nEXTENDS Integers, Folds\nVARIABLE x\nInit == x = MapThenFoldSet(+, 0, LAMBDA z : z, LAMBDA s : CHOOSE y \\in s : TRUE, {1})\nNext == UNCHANGED x\n====\n",
            "the operator MapThenFoldSet of the module Folds (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "svg_pointonline_divergent",
            "---- MODULE M ----\nEXTENDS Integers, TLC, SVG\nVARIABLE x\nInit == x = PointOnLine((\"x\" :> 0) @@ (\"y\" :> 0), [x |-> 10, y |-> 10], 2)\nNext == UNCHANGED x\n====\n",
            "the operator PointOnLine of the module SVG (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "replace_first_subseq_divergent",
            "---- MODULE M ----\nEXTENDS Integers, SequencesExt\nVARIABLE x\nInit == x = ReplaceFirstSubSeq(42, \"z\", \"ab\")\nNext == UNCHANGED x\n====\n",
            "the operator ReplaceFirstSubSeq of the module SequencesExt (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "replace_all_subseqs_divergent",
            "---- MODULE M ----\nEXTENDS Integers, SequencesExt\nVARIABLE x\nInit == x = ReplaceAllSubSeqs(<<9>>, <<2, 3>>, <<1, 2, 3, 4>>)\nNext == UNCHANGED x\n====\n",
            "the operator ReplaceAllSubSeqs of the module SequencesExt (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "user_shadow_priming_tlcget_level",
            "---- MODULE M ----\nEXTENDS Naturals, TLC\nVARIABLE x\nReduce(a) == a'\nInit == x = 0\nNext == x' = x + 1 /\\ Reduce(TLCGet(\"level\")) = 2 /\\ x < 1\n====\n",
            "TLCGet(\"level\")",
        ),
        (
            "vectorclocks_causalorder_divergent",
            "---- MODULE M ----\nEXTENDS Integers, VectorClocks\nVARIABLE x\nInit == x = CausalOrder(<<>>, LAMBDA e : e, LAMBDA e : e, LAMBDA c : c)\nNext == UNCHANGED x\n====\n",
            "the operator CausalOrder of the module VectorClocks (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "combinatorics_factorial_java_only",
            "---- MODULE M ----\nEXTENDS Naturals, Combinatorics\nVARIABLE x\nInit == x = factorial[5]\nNext == UNCHANGED x\n====\n",
            "the operator factorial of the module Combinatorics (M.tla:4): TLC replaces it with Java code the checker does not have",
        ),
        (
            "svg_elem_to_string_divergent",
            "---- MODULE M ----\nEXTENDS Integers, SVG\nVARIABLE x\nInit == x = SVGElemToString(Rect(1, 2, 3, 4, <<>>))\nNext == UNCHANGED x\n====\n",
            "the operator SVGElemToString of the module SVG (M.tla:4): the checker replaces it with code not compared with TLC",
        ),
        (
            "svg_directed_multigraph_java_only",
            "---- MODULE M ----\nEXTENDS Integers, SVG\nVARIABLE x\nInit == x = NodesOfDirectedMultiGraph({1}, {}, <<>>)\nNext == UNCHANGED x\n====\n",
            "the operator NodesOfDirectedMultiGraph of the module SVG (M.tla:4): TLC replaces it with Java code the checker does not have",
        ),
        (
            "svg_serialize_external_effect",
            "---- MODULE M ----\nEXTENDS Integers, SVG\nVARIABLE x\nInit == x = SVGSerialize(Rect(1, 2, 3, 4, <<>>), \"frame_\", 1)\nNext == UNCHANGED x\n====\n",
            "the operator Serialize of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes) (through SVGSerialize)",
        ),
        (
            "ioutils_ioenv",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = (\"K\" \\in DOMAIN IOEnv)\nNext == UNCHANGED x\n====\n",
            "the operator IOEnv of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_ioexec",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IOExec(<<\"true\">>)\nNext == UNCHANGED x\n====\n",
            "the operator IOExec of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_ioenvexec",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IOEnvExec([a |-> \"1\"], <<\"true\">>)\nNext == UNCHANGED x\n====\n",
            "the operator IOEnvExec of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_ioexectemplate",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IOExecTemplate(<<\"%s\">>, <<\"true\">>)\nNext == UNCHANGED x\n====\n",
            "the operator IOExecTemplate of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_ioenvexectemplate",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IOEnvExecTemplate([a |-> \"1\"], <<\"%s\">>, <<\"true\">>)\nNext == UNCHANGED x\n====\n",
            "the operator IOEnvExecTemplate of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_ioserialize",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IOSerialize(1, \"out.bin\", FALSE)\nNext == UNCHANGED x\n====\n",
            "the operator IOSerialize of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_iodeserialize",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = IODeserialize(\"in.bin\", FALSE)\nNext == UNCHANGED x\n====\n",
            "the operator IODeserialize of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_serialize",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = Serialize(\"a\", \"out.txt\", [format |-> \"TXT\", charset |-> \"UTF-8\", openOptions |-> <<\"CREATE\">>])\nNext == UNCHANGED x\n====\n",
            "the operator Serialize of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "ioutils_deserialize",
            "---- MODULE M ----\nEXTENDS Integers, IOUtils\nVARIABLE x\nInit == x = Deserialize(\"in.txt\", [format |-> \"TXT\", charset |-> \"UTF-8\"])\nNext == UNCHANGED x\n====\n",
            "the operator Deserialize of the module IOUtils (M.tla:4): it reads or writes outside the run (files, environment, or processes)",
        ),
        (
            "json_unembedded",
            "---- MODULE M ----\nEXTENDS Integers, Json\nVARIABLE x\nInit == x = ToJson(1)\nNext == UNCHANGED x\n====\n",
            "the module Json (M.tla:2), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC",
        ),
        (
            "csv_unembedded",
            "---- MODULE M ----\nEXTENDS Integers, CSV\nVARIABLE x\nInit == x = CSVRecords(\"a.csv\")\nNext == UNCHANGED x\n====\n",
            "the module CSV (M.tla:2), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC",
        ),
        (
            "statistics_unembedded",
            "---- MODULE M ----\nEXTENDS Integers, Statistics\nVARIABLE x\nInit == x = ChiSquare(<<10, 10>>, <<15, 5>>, \"0.0253473186774675\")\nNext == UNCHANGED x\n====\n",
            "the module Statistics (M.tla:2), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC",
        ),
    ];

    for (name, spec, needle) in cases {
        let dir = TempDir::new(&format!("tla-157-refuse-{name}"));
        fs::write(dir.0.join("M.tla"), spec).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{name}:\n{stdout}");
        assert!(stdout.contains(needle), "{name}:\n{stdout}");
    }

    // Local copies of any newly embedded module next to the spec stay refused.
    for mod_name in [
        "Graphs",
        "Combinatorics",
        "DyadicRationals",
        "VectorClocks",
        "SVG",
        "IOUtils",
    ] {
        let dir = TempDir::new(&format!("tla-157-local-{mod_name}"));
        fs::write(
            dir.0.join(format!("{mod_name}.tla")),
            format!("---- MODULE {mod_name} ----\n====\n"),
        )
        .expect("writes local copy");
        fs::write(
            dir.0.join("M.tla"),
            format!("---- MODULE M ----\nEXTENDS Naturals, {mod_name}\nVARIABLE x\nInit == x = 0\nNext == UNCHANGED x\n====\n"),
        )
        .expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "local {mod_name}:\n{stdout}");
        assert!(
            stdout.contains(&format!("the file {mod_name}.tla next to the spec")),
            "local {mod_name}:\n{stdout}"
        );
    }
}

/// Issue #172 item 1: shadowing inside theorem proof bodies (`DEFINE`, `TAKE`,
/// `PICK`, `ASSUME..PROVE`, `SUFFICES`, `HAVE`, `WITNESS`, `CASE`, `BY`, `USE`,
/// `HIDE`, `INSTANCE`, and bare step definitions) fails semantic analysis with
/// exit 150 as on TLC 1.7.4 and TLC 1.8.0, while valid proof scoping (sibling
/// subproofs, `PICK`/`SUFFICES` subproof exclusion, omitted step proofs,
/// post-theorem module defs) still exits 0.
#[test]
fn proof_body_shadowing_matches_tlc_1_7_4_and_1_8_0() {
    let base =
        "---- MODULE M ----\nEXTENDS Naturals\nVARIABLE x\nD == 1\nInit == x = 0\nNext == x' = x\n";
    let rejected: &[(&str, &str)] = &[
        (
            "define_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE x == 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_param_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE F(x) == x\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_body_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE F == \\A x \\in {1} : x = 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_outer_def",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE D == 2\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_theorem_self",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE T == 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_two_steps_same",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == 1\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "define_same_block_dup",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == 1\n               y == 2\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_outer_then_subproof",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == 1\n  <1>2. TRUE\n    <2>1. DEFINE y == 2\n    <2>2. QED OBVIOUS\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "define_nested_let",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == LET x == 1 IN x\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "define_fn_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE f[x \\in {1}] == x\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "bare_def_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. x == 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "no_proof_kw",
            "THEOREM T == TRUE\n  <1>1. DEFINE x == 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "take_in_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE x \\in {1}\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "take_unbound_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE x\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "take_tuple_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE <<y, x>> \\in {<<1, 2>>}\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "take_then_define_same",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE y \\in {1}\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "take_twice",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE y \\in {1}\n  <1>2. TAKE y \\in {1}\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "take_dup_same_step",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TAKE y \\in {1}, y \\in {1}\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "pick_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK x \\in {1} : TRUE\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "pick_unbound_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK x : TRUE\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "pick_set_shadow",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK y \\in {z \\in {1} : \\A x \\in {1} : TRUE} : TRUE\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "pick_body_shadow_self",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK y \\in {1} : \\A y \\in {1} : TRUE\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "pick_then_next_step_shadow",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK y \\in {1} : TRUE\n    OBVIOUS\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "pick_twice",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK y \\in {1} : TRUE OBVIOUS\n  <1>2. PICK y \\in {1} : TRUE OBVIOUS\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "have_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. HAVE \\A x \\in {1} : x = 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "witness_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. WITNESS \\A x \\in {1} : x = 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "case_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. CASE \\A x \\in {1} : x = 1\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "claim_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. \\A x \\in {1} : x = 1\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "assume_prove_new_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. ASSUME NEW x \\in {1} PROVE TRUE\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "assume_prove_new_in_subproof",
            "THEOREM T == TRUE\nPROOF\n  <1>1. ASSUME NEW y \\in {1} PROVE TRUE\n    <2>1. DEFINE y == 2\n    <2>2. QED OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "suffices_expr_quant",
            "THEOREM T == TRUE\nPROOF\n  <1>1. SUFFICES \\A x \\in {1} : x = 1\n    OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "suffices_assume_new_after_step",
            "THEOREM T == TRUE\nPROOF\n  <1>1. SUFFICES ASSUME NEW y \\in {1} PROVE TRUE\n    OBVIOUS\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "thm_assume_new_in_proof",
            "THEOREM T == ASSUME NEW y \\in {1} PROVE TRUE\nPROOF\n  <1>1. DEFINE y == 2\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "unnamed_thm_assume_new_in_proof",
            "THEOREM ASSUME NEW y \\in {1} PROVE TRUE\nPROOF\n  <1>1. DEFINE y == 2\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "proof_by_quant_var",
            "THEOREM T == TRUE\nPROOF BY \\A x \\in {1} : x = 1\n",
        ),
        (
            "use_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. USE \\A x \\in {1} : x = 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "hide_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. HIDE \\A x \\in {1} : x = 1\n  <1>2. QED OBVIOUS\n",
        ),
        ("top_use_quant_var", "USE \\A x \\in {1} : x = 1\n"),
        (
            "qed_by_quant_var",
            "THEOREM T == TRUE\nPROOF\n  <1>1. QED BY \\A x \\in {1} : x = 1\n",
        ),
        (
            "qed_structured_shadow",
            "THEOREM T == TRUE\nPROOF\n  <1>1. QED\n    <2>1. DEFINE x == 1\n    <2>2. QED OBVIOUS\n",
        ),
        (
            "qed_structured_outer_bind",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == 1\n  <1>2. QED\n    <2>1. DEFINE y == 2\n    <2>2. QED OBVIOUS\n",
        ),
        (
            "plus_pick_sibling_shadow",
            "THEOREM T == TRUE\nPROOF\n  <+>1. PICK y \\in {1} : TRUE\n  <*>2. DEFINE y == 2\n  <*>3. QED OBVIOUS\n",
        ),
    ];
    for (label, extra) in rejected {
        let dir = TempDir::new(&format!("tla-172-proof-rej-{label}"));
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
        assert!(
            out.contains("Parsing or semantic analysis failed."),
            "{label}:\n{out}"
        );
    }

    // Proof-body INSTANCE shadowing (unnamed and named, plus substitution bodies).
    let inst_rejected: &[(&str, &str, &str)] = &[
        (
            "unnamed_inst_var",
            "x == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "unnamed_inst_then_def",
            "y == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "named_inst_var",
            "y == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE x == INSTANCE B\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "named_inst_then_shadow",
            "y == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE I == INSTANCE B\n  <1>2. DEFINE I == 1\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "named_inst_subst_shadow",
            "CONSTANT c\nFoo == c\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE I == INSTANCE B WITH c <- \\A x \\in {1} : TRUE\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "unnamed_inst_subst_shadow",
            "CONSTANT c\nFoo == c\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B WITH c <- \\A x \\in {1} : TRUE\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "unnamed_inst_diff_arity_op",
            "D(a) == a\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "unnamed_inst_bogus_with",
            "Foo == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B WITH bogus <- 1\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "named_inst_bogus_with",
            "Foo == 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE I == INSTANCE B WITH bogus <- 1\n  <1>2. QED OBVIOUS\n",
        ),
    ];
    for (label, b_body, extra) in inst_rejected {
        let dir = TempDir::new(&format!("tla-172-proof-inst-{label}"));
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes M");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
        assert!(
            out.contains("Parsing or semantic analysis failed."),
            "{label}:\n{out}"
        );
    }

    // Proof-body shadowing of a CONSTANT.
    let dir = TempDir::new("tla-172-proof-const");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals\nCONSTANT C\nVARIABLE x\nInit == x = C\nNext == x' = x\nTHEOREM T == TRUE\nPROOF\n  <1>1. DEFINE C == 1\n  <1>2. QED OBVIOUS\n====\n",
    )
    .expect("writes M");
    fs::write(
        dir.0.join("M.cfg"),
        "CONSTANT C = 1\nINIT Init\nNEXT Next\n",
    )
    .expect("writes cfg");
    let out = ends_in_both_tlcs(&dir.0, "M", &[], 150, None, 0);
    assert!(out.contains("Multiply-defined symbol 'C'"), "{out}");

    // Positive controls: valid proof-body scoping must exit 0 on both TLCs.
    let accepted: &[(&str, &str)] = &[
        (
            "sibling_subproofs",
            "THEOREM T == TRUE\nPROOF\n  <1>1. TRUE\n    <2>1. DEFINE y == 1\n    <2>2. QED OBVIOUS\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "define_then_module_def",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE y == 1\n  <1>2. QED OBVIOUS\ny == 2\n",
        ),
        (
            "pick_own_subproof_ok",
            "THEOREM T == TRUE\nPROOF\n  <1>1. PICK y \\in {1} : TRUE\n    <2>1. DEFINE y == 2\n    <2>2. QED OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "assume_prove_after_step_ok",
            "THEOREM T == TRUE\nPROOF\n  <1>1. ASSUME NEW y \\in {1} PROVE TRUE\n    OBVIOUS\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "omitted_step_proof_sibling_ok",
            "THEOREM T == TRUE\nPROOF\n  <1>1. ASSUME NEW y \\in {1} PROVE TRUE\n  <1>2. DEFINE y == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "suffices_own_subproof_ok",
            "THEOREM T == TRUE\nPROOF\n  <1>1. SUFFICES ASSUME NEW y \\in {1} PROVE TRUE\n    <2>1. DEFINE y == 2\n    <2>2. QED OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "nested_assume_prove_does_not_leak",
            "THEOREM T == TRUE\nPROOF\n  <1>1. SUFFICES ASSUME NEW y \\in {1}, ASSUME NEW z \\in {1} PROVE TRUE PROVE TRUE\n    OBVIOUS\n  <1>2. DEFINE z == 2\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "define_local_and_sibling_param",
            "THEOREM T == TRUE\nPROOF\n  <1>1. DEFINE LOCAL f(y) == y\n               g == \\A y \\in {1} : TRUE\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "step_name_equals_var",
            "THEOREM T == TRUE\nPROOF\n  <1>x. TRUE OBVIOUS\n  <1>2. QED OBVIOUS\n",
        ),
    ];
    for (label, extra) in accepted {
        let dir = TempDir::new(&format!("tla-172-proof-ok-{label}"));
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes spec");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);
    }

    // Proof-body INSTANCE positive controls: shared EXTENDS Naturals, repeated INSTANCE,
    // same-arity operator, and same-origin theorem all exit 0 on both TLCs.
    let inst_ok: &[(&str, &str, &str)] = &[
        (
            "shared_naturals",
            "EXTENDS Naturals\nFoo == 1 + 1\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. QED OBVIOUS\n",
        ),
        (
            "inst_twice_and_same_origin_thm",
            "Foo == 1\nTHEOREM Th == ASSUME TRUE PROVE TRUE\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. INSTANCE B\n  <1>3. QED OBVIOUS\n",
        ),
        (
            "same_arity_op",
            "D == 2\n",
            "THEOREM T == TRUE\nPROOF\n  <1>1. INSTANCE B\n  <1>2. QED OBVIOUS\n",
        ),
    ];
    for (label, b_body, extra) in inst_ok {
        let dir = TempDir::new(&format!("tla-172-proof-inst-ok-{label}"));
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(dir.0.join("M.tla"), format!("{base}{extra}====\n")).expect("writes M");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);
    }
}

/// Issue #172 item 2: `EXTENDS A, B` where `A` declares `VARIABLE x` and `B`
/// declares `CONSTANT x` (or vice versa, or both declare `VARIABLE x`) follows
/// SANY's first-`EXTENDS`-wins rule on both TLC 1.7.4 and TLC 1.8.0.
#[test]
fn extends_variable_vs_constant_matches_tlc_1_7_4_and_1_8_0() {
    // A: VARIABLE x, B: CONSTANT x -> x is a variable (exit 0), not an unassigned constant.
    let dir = TempDir::new("tla-172-ext-var-const");
    fs::write(
        dir.0.join("A.tla"),
        "---- MODULE A ----\nVARIABLE x\n====\n",
    )
    .expect("writes A");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nCONSTANT x\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS A, B\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);

    // Re-declaring `VARIABLE x` in M after `EXTENDS A, B` (A: VARIABLE x, B: CONSTANT x) also exits 0.
    let dir = TempDir::new("tla-172-ext-var-const-redecl");
    fs::write(
        dir.0.join("A.tla"),
        "---- MODULE A ----\nVARIABLE x\n====\n",
    )
    .expect("writes A");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nCONSTANT x\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);

    // Diamond EXTENDS sharing a single origin module C (`VARIABLE x`) with B referencing x runs as on TLC.
    let dir = TempDir::new("tla-172-ext-diamond-var");
    fs::write(
        dir.0.join("C.tla"),
        "---- MODULE C ----\nVARIABLE x\n====\n",
    )
    .expect("writes C");
    fs::write(dir.0.join("A.tla"), "---- MODULE A ----\nEXTENDS C\n====\n").expect("writes A");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nEXTENDS Naturals, C\nUseB == x + 1\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals, A, B\nInit == x = 0\nNext == x' = (x + 1) % 2\nInv == UseB = x + 1\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\nINVARIANT Inv\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(2), 0);

    // Reversed: A: CONSTANT x, B: VARIABLE x -> x is a constant (exit 151 unassigned, 0 when assigned).
    let dir = TempDir::new("tla-172-ext-const-var-unassigned");
    fs::write(
        dir.0.join("A.tla"),
        "---- MODULE A ----\nCONSTANT x\n====\n",
    )
    .expect("writes A");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nVARIABLE x\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS A, B\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 151, None, 0);

    let dir = TempDir::new("tla-172-ext-const-var-assigned");
    fs::write(
        dir.0.join("A.tla"),
        "---- MODULE A ----\nCONSTANT x\n====\n",
    )
    .expect("writes A");
    fs::write(
        dir.0.join("B.tla"),
        "---- MODULE B ----\nVARIABLE x\n====\n",
    )
    .expect("writes B");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS A, B\nVARIABLE y\nInit == y = x\nNext == y' = y\nInv == y = 5\n====\n",
    )
    .expect("writes M");
    fs::write(
        dir.0.join("M.cfg"),
        "CONSTANT x = 5\nINIT Init\nNEXT Next\nINVARIANT Inv\n",
    )
    .expect("writes cfg");
    ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);

    // Conservative Round-2 closure: when a shadowed EXTENDS declaration from a
    // distinct origin module is referenced inside the shadowed module (e.g.
    // `UseB == x + 1`, `P == [](x' = x)`, `Bad == 11 \in {n \in Nat : n = x}`,
    // or `Op == ENABLED (x' = 1)`), refuse by name (status 255) instead of
    // mutating B's declaration globally.
    for (label, b_body, m_extra) in [
        (
            "var_const_use_b",
            "EXTENDS Naturals\nCONSTANT x\nUseB == x + 1\n",
            "Inv == UseB = x + 1\n",
        ),
        (
            "var_const_temporal_prime",
            "CONSTANT x\nP == [](x' = x)\n",
            "",
        ),
        (
            "var_const_inst_setfilter",
            "EXTENDS Naturals\nCONSTANT x\nBad == 11 \\in {n \\in Nat : n = x}\n",
            "I == INSTANCE B WITH x <- 10\nInv == I!Bad\n",
        ),
        (
            "var_const_inst_enabled",
            "CONSTANT x\nOp == ENABLED (x' = 1)\n",
            "I == INSTANCE B WITH x <- 10\nInv == ~I!Op\n",
        ),
    ] {
        let dir = TempDir::new(&format!("tla-172-ext-shadowed-decl-refuse-{label}"));
        fs::write(
            dir.0.join("A.tla"),
            "---- MODULE A ----\nVARIABLE x\n====\n",
        )
        .expect("writes A");
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(
            dir.0.join("M.tla"),
            format!(
                "---- MODULE M ----\nEXTENDS Naturals, A, B\nInit == x = 0\nNext == x' = x\n{m_extra}====\n"
            ),
        )
        .expect("writes M");
        let cfg = if m_extra.contains("Inv ==") {
            "INIT Init\nNEXT Next\nINVARIANT Inv\n"
        } else {
            "INIT Init\nNEXT Next\n"
        };
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{label}:\n{stdout}");
        assert!(
            stdout.contains("shadowed EXTENDS declaration 'x' referenced in B (shadowed by A"),
            "{label}:\n{stdout}"
        );
    }
}

/// Issue #172 item 3: cross-class `EXTENDS A, B` conflicts (e.g. `THEOREM T`
/// vs `T == 1`, `ASSUME T` vs `T == 1`, `VARIABLE`/`CONSTANT` vs `Def` or
/// `THEOREM`) cause TLC 1.7.4 to print a SANY error and continue while TLC
/// 1.8.0 exits 150. `anabasis tla` refuses them by name (status 255) instead
/// of giving a verdict that disagrees with either TLC, while allowing same-class
/// `EXTENDS`, `LOCAL` symbols, and diamond `EXTENDS`.
#[test]
fn extends_cross_class_conflicts_are_refused_by_name() {
    let refused_cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "thm_vs_def",
            "THEOREM T == TRUE\n",
            "T == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "def_vs_thm",
            "T == 1\n",
            "THEOREM T == TRUE\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "thm_ap_vs_def",
            "THEOREM T == ASSUME TRUE PROVE TRUE\n",
            "T == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "assume_vs_def",
            "ASSUME T == TRUE\n",
            "T == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "var_vs_def",
            "VARIABLE x\n",
            "x == 1\n",
            "EXTENDS A, B\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'x' between A and B",
        ),
        (
            "const_vs_def",
            "CONSTANT c\n",
            "c == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'c' between A and B",
        ),
        (
            "thm_vs_var",
            "THEOREM T == TRUE\n",
            "VARIABLE T\n",
            "EXTENDS A, B\nInit == T = 0\nNext == T' = T\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "thm_vs_inst",
            "THEOREM I == TRUE\n",
            "I == INSTANCE C\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'I' between A and B",
        ),
        (
            "var_vs_inst",
            "VARIABLE I\n",
            "I == INSTANCE C\n",
            "EXTENDS A, B\nInit == I = 0\nNext == I' = I\n",
            "EXTENDS conflict on 'I' between A and B",
        ),
        (
            "transitive_ext_thm_vs_def",
            "EXTENDS C\n",
            "T == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
        (
            "transitive_inst_thm_vs_def",
            "INSTANCE C\n",
            "T == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "EXTENDS conflict on 'T' between A and B",
        ),
    ];
    for (label, a_body, b_body, m_body, needle) in refused_cases {
        let dir = TempDir::new(&format!("tla-172-ext-refuse-{label}"));
        fs::write(
            dir.0.join("C.tla"),
            "---- MODULE C ----\nTHEOREM T == TRUE\nFoo == 1\n====\n",
        )
        .expect("writes C");
        fs::write(
            dir.0.join("A.tla"),
            format!("---- MODULE A ----\n{a_body}====\n"),
        )
        .expect("writes A");
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(
            dir.0.join("M.tla"),
            format!("---- MODULE M ----\n{m_body}====\n"),
        )
        .expect("writes M");
        fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
        let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
        assert_eq!(mine.exit, 255, "{label}:\n{stdout}");
        assert!(stdout.contains(needle), "{label}:\n{stdout}");
        // Verify empirically on the canonical #172 item 3 case that TLC 1.7.4 and TLC 1.8.0 disagree.
        if *label == "thm_vs_def" {
            if let Some(tlc) = tlc_checker() {
                assert_eq!(tlc_in(&tlc, &dir.0, "M", &[]).exit, 0);
            }
            if let Some(lib) = library_tlc_checker() {
                assert_eq!(library_tlc_in(&lib, &dir.0, "M", &[]).0.exit, 150);
            }
        }
    }

    // Conflict against a built-in standard module export (`Naturals!Nat` vs `THEOREM Nat`).
    let dir = TempDir::new("tla-172-ext-refuse-nat");
    fs::write(
        dir.0.join("A.tla"),
        "---- MODULE A ----\nTHEOREM Nat == TRUE\n====\n",
    )
    .expect("writes A");
    fs::write(
        dir.0.join("M.tla"),
        "---- MODULE M ----\nEXTENDS Naturals, A\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n",
    )
    .expect("writes M");
    fs::write(dir.0.join("M.cfg"), "INIT Init\nNEXT Next\n").expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "M", &[]);
    assert_eq!(mine.exit, 255, "nat_vs_thm:\n{stdout}");
    assert!(
        stdout.contains("EXTENDS conflict on 'Nat' between Naturals and A"),
        "nat_vs_thm:\n{stdout}"
    );

    // Positive controls: LOCAL defs, diamond EXTENDS, and same-class EXTENDS run as on both TLCs.
    let ok_cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "local_no_conflict",
            "LOCAL T == 1\n",
            "THEOREM T == TRUE\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "diamond_thm",
            "EXTENDS C\n",
            "EXTENDS C\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "thm_vs_assume_same_class",
            "THEOREM T == TRUE\n",
            "ASSUME T == TRUE\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "INIT Init\nNEXT Next\n",
        ),
        (
            "def_vs_def_first_wins",
            "Op == 1\n",
            "Op == 2\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = Op\nNext == x' = x\nInv == x = 1\n",
            "INIT Init\nNEXT Next\nINVARIANT Inv\n",
        ),
        (
            "inst_vs_def_same_class",
            "I == INSTANCE C\n",
            "I == 1\n",
            "EXTENDS A, B\nVARIABLE x\nInit == x = 0\nNext == x' = x\n",
            "INIT Init\nNEXT Next\n",
        ),
    ];
    for (label, a_body, b_body, m_body, cfg) in ok_cases {
        let dir = TempDir::new(&format!("tla-172-ext-ok-{label}"));
        fs::write(
            dir.0.join("C.tla"),
            "---- MODULE C ----\nTHEOREM T == TRUE\nFoo == 1\n====\n",
        )
        .expect("writes C");
        fs::write(
            dir.0.join("A.tla"),
            format!("---- MODULE A ----\n{a_body}====\n"),
        )
        .expect("writes A");
        fs::write(
            dir.0.join("B.tla"),
            format!("---- MODULE B ----\n{b_body}====\n"),
        )
        .expect("writes B");
        fs::write(
            dir.0.join("M.tla"),
            format!("---- MODULE M ----\n{m_body}====\n"),
        )
        .expect("writes M");
        fs::write(dir.0.join("M.cfg"), cfg).expect("writes cfg");
        ends_in_both_tlcs(&dir.0, "M", &[], 0, Some(1), 0);
    }
}

/// Issue #159: `VIEW` with `PROPERTY` or `PROPERTIES` stays refused by name
/// (status 255) because TLC rebuilds liveness counterexamples from the view
/// (non-deterministic across single-worker runs on real specs, tlaplus/tlaplus#1045,
/// and 3 vs 4 states on `ViewProp`).
#[test]
fn view_with_properties_is_refused_and_viewprop_tlc_lasso_is_pinned() {
    let dir = TempDir::new("tla-159-view-properties");
    fs::write(
        dir.0.join("ViewPropPlural.tla"),
        fs::read_to_string(fixtures().join("ViewProp.tla"))
            .expect("reads ViewProp.tla")
            .replace("MODULE ViewProp", "MODULE ViewPropPlural"),
    )
    .expect("writes spec");
    fs::write(
        dir.0.join("ViewPropPlural.cfg"),
        "SPECIFICATION Spec\nVIEW View\nPROPERTIES Often\n",
    )
    .expect("writes cfg");
    let (mine, stdout) = anabasis_in(&dir.0, "ViewPropPlural", &[]);
    assert_eq!(mine.exit, 255, "plural PROPERTIES:\n{stdout}");
    assert!(
        stdout.contains("the configuration keyword VIEW with a PROPERTY (ViewPropPlural.cfg)"),
        "{stdout}"
    );
    // Confirm on real TLC 1.7.4 and 1.8.0 that ViewProp itself violates with a 3-state lasso.
    let want_tlc = Outcome {
        exit: 13,
        distinct: Some(3),
        trace: 3,
    };
    if let Some(tlc) = tlc_checker() {
        assert_eq!(tlc_in(&tlc, &dir.0, "ViewPropPlural", &[]), want_tlc);
    }
    if let Some(lib) = library_tlc_checker() {
        assert_eq!(
            library_tlc_in(&lib, &dir.0, "ViewPropPlural", &[]).0,
            want_tlc
        );
    }
}
