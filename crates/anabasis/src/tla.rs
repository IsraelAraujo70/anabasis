//! `anabasis tla`: runs a hand-written TLA+ spec on the built-in checker
//! (everystate) with TLC's command line, output and exit codes, so a CI job
//! that runs TLC can run this instead (README, "Replacing TLC in CI").
//!
//! Only the options whose result has been compared with TLC's are accepted;
//! any other is refused as unsupported, by name, instead of being ignored
//! with a warning as everystate's own command line does: a refused run can
//! never be read as a verdict.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use everystate::ast::{Bound, E, InstNode, K, LetDef, ModuleNode, Node, SelK, Unit};
use everystate::cfg::Config;
use everystate::host::NativeHost;
use everystate::intern::{name_str, str_of};
use everystate::lexer::{T, Tok, lex};
use everystate::parser::parse_module;

/// The exit statuses `tla` sets itself; every other one is the checker's,
/// which are TLC 1.7.4's (`USAGE`).
mod exit {
    pub const SUCCESS: u8 = 0;
    /// A bad command line, as TLC.
    pub const USAGE: u8 = 1;
    /// TLC's general error; here also every "unsupported" refusal.
    pub const ERROR: u8 = 255;
}

const USAGE: &str = "\
Usage: anabasis tla SPEC[.tla] [-config FILE] [-deadlock] [-workers N|auto]

Runs a TLA+ spec on the checker built into anabasis and reports like TLC:
the verdict, the distinct states, and the counterexample on a violation.

  -config FILE      the configuration (default: SPEC.cfg next to the spec)
  -deadlock         do not check for deadlock
  -workers N|auto   search with N threads (auto: one per core); same result

Accepted and without effect, as in TLC: -cleanup, -nowarning, -noTE,
-noTEBin, -noGenerateSpecTE, -metadir DIR. Any other TLC option is refused
as unsupported.

Exit status, as TLC 1.7.4's: 0 success, 10 assumption, 11 deadlock,
12 safety, 13 liveness, 150 a spec that does not parse, 151 a configuration
that names what the spec does not define, 1 usage, 255 a configuration
that cannot be read or parsed, and anything unsupported. Other errors exit
non-zero, not always with TLC's status.
";

/// Options TLC takes that change nothing `tla` reports: the first take no
/// value, the second one value.
const NO_EFFECT: &[&str] = &[
    "-cleanup",
    "-nowarning",
    "-noTE",
    "-noTEBin",
    "-noGenerateSpecTE",
];
const NO_EFFECT_WITH_VALUE: &[&str] = &["-metadir"];

/// Parsed `anabasis tla` command line.
#[derive(Debug, PartialEq, Eq)]
struct ParsedArgs {
    argv: Vec<String>,
    config: Option<String>,
    multi_worker: Option<String>,
}

/// The command line `everystate::cli::run_cli` gets, along with the last
/// `-config` and `-workers` values parsed directly from option/value pairs
/// (so a `-config` value named `"-workers"` is never mistaken for a flag).
fn parse_args(args: &[String]) -> Result<ParsedArgs, (u8, String)> {
    let usage = |msg: String| (exit::USAGE, format!("Error: {msg}\n{USAGE}"));
    let mut out: Vec<String> = Vec::new();
    let mut spec: Option<String> = None;
    let mut config: Option<String> = None;
    let mut workers: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let value = |i: usize| -> Result<String, (u8, String)> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| usage(format!("{a} needs a value")))
        };
        match a {
            "-h" | "-help" | "--help" => return Err((exit::SUCCESS, USAGE.to_string())),
            "-config" => {
                let v = value(i)?;
                config = Some(v.clone());
                out.push(a.to_string());
                out.push(v);
                i += 1;
            }
            "-workers" => {
                let v = value(i)?;
                workers = Some(v.clone());
                out.push(a.to_string());
                out.push(v);
                i += 1;
            }
            "-deadlock" => out.push(a.to_string()),
            _ if NO_EFFECT.contains(&a) => {}
            _ if NO_EFFECT_WITH_VALUE.contains(&a) => {
                value(i)?;
                i += 1;
            }
            _ if a.starts_with('-') => {
                return Err((
                    exit::ERROR,
                    format!(
                        "Error: unsupported: the TLC option {a} is not supported by anabasis tla (see anabasis tla -help).\n"
                    ),
                ));
            }
            _ => {
                if let Some(s) = &spec {
                    return Err(usage(format!("more than one spec: {s} and {a}")));
                }
                spec = Some(a.to_string());
            }
        }
        i += 1;
    }
    let Some(spec) = spec else {
        return Err(usage("missing the TLA+ spec".into()));
    };
    // With `.tla`, everystate never reads the spec as one of its own
    // subcommands (`conform`, `pcal`).
    out.push(if spec.ends_with(".tla") {
        spec
    } else {
        format!("{spec}.tla")
    });
    let multi_worker = workers.filter(|w| w == "auto" || w.parse::<usize>().is_ok_and(|n| n > 1));
    Ok(ParsedArgs {
        argv: out,
        config,
        multi_worker,
    })
}

/// Runs `anabasis tla` with `args` (what follows `tla`) and returns its exit
/// status.
pub fn run(args: &[String]) -> u8 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err((code, text)) => {
            print!("{text}");
            return code;
        }
    };
    let argv = parsed.argv;
    let spec = Path::new(argv.last().expect("parse names the spec last"));
    let config = parsed.config.as_deref();
    let multi_worker = parsed.multi_worker.as_deref();
    // Run the pre-check on a separate thread so parsing modules and the
    // configuration does not intern strings into the checker's own string
    // table before `run_cli` starts (string ids decide value order).
    let (refused, uses_tlc_180) = std::thread::scope(|s| {
        s.spawn(|| check_unsupported(spec, config, multi_worker))
            .join()
            .expect("pre-check thread")
    });
    if !refused.is_empty() {
        for r in refused {
            println!("Error: unsupported: {r}");
        }
        println!(
            "anabasis tla stops here instead of giving a verdict that could differ from TLC's."
        );
        return exit::ERROR;
    }
    // Specs that load an embedded library module or use TLC 1.8.0 features
    // (ALIAS, POSTCONDITION, TLCGet("config")) are compared against TLC 1.8.0 +
    // library (TLC 1.7.4 does not run them); plain specs follow TLC 1.7.4's
    // string interning order (#156, #158).
    struct Tlc180OrderGuard;
    impl Drop for Tlc180OrderGuard {
        fn drop(&mut self) {
            everystate::intern::set_tlc_180_order(false);
        }
    }
    everystate::intern::set_tlc_180_order(uses_tlc_180);
    let _guard = Tlc180OrderGuard;
    status(everystate::cli::run_cli(&argv, Rc::new(NativeHost), &[]))
}

fn check_unsupported(
    spec: &Path,
    config: Option<&str>,
    multi_worker: Option<&str>,
) -> (Vec<String>, bool) {
    let cfg_path = config_file(spec, config);
    let mut cfg_read_refused = Vec::new();
    let cfg_text = read(&cfg_path, &mut cfg_read_refused);
    let cfg_words = cfg_text.as_deref().map(config_words).unwrap_or_default();
    let cfg = cfg_text
        .as_deref()
        .and_then(|text| everystate::cfg::parse_config(text).ok());

    let mut roles = Roles {
        has_cfg: cfg.is_some(),
        has_postcondition: match &cfg {
            Some(c) => !c.postconditions.is_empty(),
            None => cfg_words
                .iter()
                .any(|(_, w)| w == "POSTCONDITION" || w == "POSTCONDITIONS"),
        },
        ..Roles::default()
    };
    if let Some(c) = &cfg {
        roles.alias = c.alias.clone();
        roles.has_properties = !c.properties.is_empty();
        if let Some(name) = &c.init {
            roles.roots.push((name.clone(), role::INIT));
        }
        if let Some(name) = &c.next {
            roles.roots.push((name.clone(), role::NEXT));
        }
        if let Some(name) = &c.spec {
            roles.roots.push((name.clone(), role::SPEC));
        }
        for name in &c.invariants {
            roles.roots.push((name.clone(), role::INVARIANT));
        }
        for name in &c.constraints {
            roles.roots.push((name.clone(), role::CONSTRAINT));
        }
        for name in &c.action_constraints {
            roles.roots.push((name.clone(), role::ACTION_CONSTRAINT));
        }
        for name in &c.postconditions {
            roles.roots.push((name.clone(), role::POSTCONDITION));
        }
        if let Some(name) = &c.view {
            roles.roots.push((name.clone(), role::VIEW));
        }
        if let Some(name) = &c.alias {
            roles.roots.push((name.clone(), role::ALIAS));
        }
        for name in &c.properties {
            roles.roots.push((name.clone(), role::PROPERTY));
        }
        if let Some(name) = &c.symmetry {
            roles.roots.push((name.clone(), role::SYMMETRY));
        }
        for name in &c.possible {
            roles.roots.push((name.clone(), role::UNKNOWN));
        }
        for d in &c.constants {
            if let Some(sub) = &d.subst {
                roles.const_substs.push((d.name.clone(), sub.clone()));
            }
        }
    }

    let cfg_names: BTreeSet<String> = cfg_words.iter().map(|(_, w)| w.clone()).collect();
    let mut cfg_used: Vec<(String, String)> = cfg_words
        .iter()
        .map(|(line, w)| {
            (
                w.clone(),
                format!("named in the configuration ({}:{line})", cfg_path.display()),
            )
        })
        .collect();
    if let (Some(c), Some(text)) = (&cfg, cfg_text.as_deref()) {
        for d in &c.constants {
            if let Some(sub) = &d.subst
                && !cfg_names.contains(sub)
            {
                let line = text
                    .lines()
                    .enumerate()
                    .find_map(|(i, l)| (l.contains("<-") && l.contains(sub)).then_some(i + 1))
                    .unwrap_or(1);
                cfg_used.push((
                    sub.clone(),
                    format!("named in the configuration ({}:{line})", cfg_path.display()),
                ));
            }
        }
    }

    let (mut refused, uses_tlc_180) = unsupported(
        spec,
        &roles,
        multi_worker,
        &cfg_path,
        &cfg_words,
        &cfg_names,
        &cfg_used,
    );
    refused.extend(cfg_read_refused);
    refused.extend(unsupported_config(&cfg_path, &cfg_words, cfg.as_ref()));
    // one line for two uses on one line
    let mut said = BTreeSet::new();
    refused.retain(|r| said.insert(r.clone()));
    (refused, uses_tlc_180)
}

/// The standard modules the checker implements itself.
const BUILT_IN: &[&str] = &[
    "Naturals",
    "Integers",
    "Sequences",
    "FiniteSets",
    "TLC",
    "Bags",
];

/// Standard modules the checker implements and TLC 1.7.4 does not run:
/// with them it would give a verdict where TLC stops with an error.
const NOT_IN_TLC: &[(&str, &str)] = &[
    ("TLCExt", "TLC 1.7.4 does not have it"),
    (
        "Reals",
        "TLC 1.7.4 does not evaluate real numbers (the checker does)",
    ),
    ("Randomization", "TLC picks its subsets at random"),
    ("_Possible", "TLC 1.7.4 does not have it"),
];

/// The library modules the checker embeds (`everystate::bundled`) and, of
/// the operators it replaces with native code, the ones compared with TLC.
const LIBRARY: &[(&str, &[&str])] = &[
    ("TLAPS", &[]),
    ("NaturalsInduction", &[]),
    ("WellFoundedInduction", &[]),
    ("FiniteSetTheorems", &[]),
    ("SequenceTheorems", &[]),
    ("FunctionTheorems", &[]),
    ("Relation", &[]),
    ("Folds", &[]),
    ("BagsExt", &[]),
    (
        "Functions",
        &["Range", "AntiFunction", "FoldFunction", "FoldFunctionOnSet"],
    ),
    (
        "FiniteSetsExt",
        &["FoldSet", "Quantify", "SumSet", "ProductSet", "Max", "Min"],
    ),
    (
        "SequencesExt",
        &[
            "SetToSeq",
            "SetToSeqs",
            "Contains",
            "FoldSeq",
            "FoldLeft",
            "FoldRight",
            "FoldLeftDomain",
            "FoldRightDomain",
            "ToSet",
            "Reverse",
            "Cons",
            "Front",
            "Last",
            "IsPrefix",
            "IsSuffix",
            "RemoveFirst",
            "RemoveFirstMatch",
            "SelectInSeq",
            "SelectInSubSeq",
            "SelectLastInSeq",
            "SelectLastInSubSeq",
            "Suffixes",
            "AllSubSeqs",
        ],
    ),
    (
        "UndirectedGraphs",
        &["SimplePath", "AreConnectedIn", "ConnectedComponents"],
    ),
    ("Bitwise", &["And", "Or", "Xor", "Not", "shiftR"]),
    (
        "Graphs",
        &["SimplePath", "AreConnectedIn", "IsStronglyConnected"],
    ),
    ("Combinatorics", &["choose"]),
    ("DyadicRationals", &["Reduce"]),
    ("VectorClocks", &[]),
    ("SVG", &["NodeOfRingNetwork"]),
    ("IOUtils", &["atoi"]),
];

/// Operators of embedded `LIBRARY` modules that TLC overrides with Java code
/// in the CommunityModules jar and the checker does not implement natively:
/// refused by name so they never fall back to divergent plain TLA+.
const JAVA_ONLY_LIBRARY_OPS: &[(&str, &str)] = &[
    ("Combinatorics", "factorial"),
    ("SVG", "NodesOfDirectedMultiGraph"),
];

/// Operators of embedded `LIBRARY` modules that read or write outside the run
/// (files, process environment, or subprocesses): refused by name rather than
/// promising TLC parity for external side effects (#157, #33).
const EXTERNAL_EFFECT_LIBRARY_OPS: &[(&str, &str)] = &[
    ("IOUtils", "IOEnv"),
    ("IOUtils", "IOExec"),
    ("IOUtils", "IOEnvExec"),
    ("IOUtils", "IOExecTemplate"),
    ("IOUtils", "IOEnvExecTemplate"),
    ("IOUtils", "IOSerialize"),
    ("IOUtils", "IODeserialize"),
    ("IOUtils", "Serialize"),
    ("IOUtils", "Deserialize"),
];

/// CommunityModules modules with native overrides that are not embedded:
/// refused even with the module's file next to the spec.
const NATIVE_COMMUNITY: &[&str] = &["CSV", "Json", "Statistics"];

/// CommunityModules modules the checker has no native code for, and whose
/// operators the CommunityModules jar replaces with Java: TLC does that by
/// the module's name, also for a file of that name next to the spec, so
/// they are refused with or without one.
const JAVA_COMMUNITY: &[&str] = &["CBOR", "GraphViz"];

/// Modules TLC itself has built-in Java code for (`tlc2.module.*` and
/// `TLCBuiltInOverrides`) that the checker does not implement: TLC applies
/// its Java overrides to a file of that name next to the spec (or fails
/// looking for its operators, as on `_TLCTrace`), so they are refused by
/// name. As a root spec, `TransitiveClosure` is refused only when it uses
/// `Warshall`, so specs named `TransitiveClosure` that do not (such as
/// `tlaplus/Examples/specifications/TransitiveClosure`) keep running.
const JAVA_TLC: &[&str] = &["AnySet", "TransitiveClosure", "_TLCTrace", "_JsonTrace"];

/// Operators whose value TLC picks at random or from the clock: the states
/// TLC explores, and so its counts, change from run to run.
const RANDOM: &[(&str, &str)] = &[
    ("RandomElement", "TLC picks its element at random"),
    ("JavaTime", "its value is the time of the run"),
];

/// Configuration keywords that are refused by name, with why.
const NEWER_CONFIG: &[(&str, &str)] = &[
    ("_PERIODIC", "it has not been compared with TLC"),
    ("_POSSIBLE", "it has not been compared with TLC"),
    ("_RL_REWARD", "it has not been compared with TLC"),
];

/// The configuration file the checker reads (`run_cli` in everystate's
/// `cli.rs`): `-config` as given or `SPEC.cfg`, with `.cfg` added when
/// neither it nor the same name next to the spec exists; then the one next
/// to the spec when there is one and either no `-config` was given or the
/// name as given does not exist.
fn config_file(spec: &Path, config: Option<&str>) -> PathBuf {
    let dir = spec.parent().unwrap_or(Path::new(""));
    let mut name = match config {
        Some(c) => c.to_string(),
        None => format!(
            "{}.cfg",
            spec.file_stem().unwrap_or_default().to_string_lossy()
        ),
    };
    if !name.ends_with(".cfg") && !Path::new(&name).exists() && !dir.join(&name).exists() {
        name.push_str(".cfg");
    }
    let in_dir = dir.join(&name);
    if (!Path::new(&name).exists() || config.is_none()) && in_dir.exists() {
        in_dir
    } else {
        PathBuf::from(name)
    }
}

/// The largest integer TLC 1.7.4 handles; a larger literal stops it.
const TLC_MAX_INT: u64 = 2_147_483_647;

/// The text of `file`, `None` when it cannot be read (left to the
/// checker), or a refusal when it is not UTF-8: the checker reads such a
/// file with replacement characters, so what it runs is not what was
/// scanned.
fn read(file: &Path, refused: &mut Vec<String>) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(_) => {
            refused.push(format!(
                "{} is not UTF-8: tla checks only what it can read as the checker does",
                file.display()
            ));
            None
        }
    }
}

/// Why TLC 1.7.4 does not take a number: a decimal, or an integer past
/// [`TLC_MAX_INT`].
fn bad_number(word: &str) -> Option<&'static str> {
    if word.contains('.') {
        Some("TLC 1.7.4 does not handle real numbers")
    } else if !word.bytes().all(|b| b.is_ascii_digit()) {
        None
    } else if word.parse::<u64>().map_or(true, |n| n > TLC_MAX_INT) {
        Some("TLC 1.7.4 does not handle integers past 2^31 - 1")
    } else {
        None
    }
}

/// What the run's configuration ([`config_file`]) uses that `tla` refuses:
/// the keywords of [`NEWER_CONFIG`], `VIEW` with a `PROPERTY`, numbers TLC
/// does not take, and the operators and modules refused in a spec (a
/// configuration can substitute one for a constant). A configuration that
/// cannot be read is left to the checker.
fn unsupported_config(file: &Path, words: &[(usize, String)], cfg: Option<&Config>) -> Vec<String> {
    let mut refused = Vec::new();
    for (line, word) in words {
        let at = format!("{}:{line}", file.display());
        if let Some((_, why)) = NEWER_CONFIG.iter().find(|(k, _)| *k == word) {
            refused.push(format!("the configuration keyword {word} ({at}): {why}"));
        } else if let Some((_, why)) = RANDOM.iter().find(|(r, _)| *r == word) {
            refused.push(format!("the operator {word} ({at}): {why}"));
        } else if word == "TLCGet" || word == "TLCSet" {
            refused.push(format!(
                "{word} named in the configuration ({at}): only compared TLCGet/TLCSet forms written in the spec run as on TLC"
            ));
        } else if let Some((_, why)) = NOT_IN_TLC.iter().find(|(n, _)| *n == word) {
            refused.push(format!("the module {word} ({at}): {why}"));
        } else if word.starts_with(|c: char| c.is_ascii_digit())
            && let Some(why) = bad_number(word)
        {
            refused.push(format!("the number {word} ({at}): {why}"));
        }
    }
    if let Some(c) = cfg
        && c.view.is_some()
        && !c.properties.is_empty()
    {
        refused.push(format!(
            "the configuration keyword VIEW with a PROPERTY ({}): TLC rebuilds the counterexample of a temporal property from the view, and it can differ",
            file.display()
        ));
    }
    refused
}

/// The words of a configuration with their lines: runs of letters, digits
/// and `_`, outside `\*` and nested `(* *)` comments and strings (as
/// everystate's `cfg.rs` reads them), so `{1}ALIAS` is two words.
fn config_words(text: &str) -> Vec<(usize, String)> {
    let c: Vec<char> = text.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let (mut i, mut line) = (0, 1);
    let mut words = Vec::new();
    while i < c.len() {
        match (c[i], at(i + 1)) {
            ('\n', _) => {
                line += 1;
                i += 1;
            }
            ('\\', '*') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            ('(', '*') => {
                let mut depth = 0;
                while i < c.len() {
                    match (c[i], at(i + 1)) {
                        ('(', '*') => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', ')') => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        ('\n', _) => {
                            line += 1;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            ('"', _) => {
                i += 1;
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' {
                        i += 1;
                    }
                    if at(i) == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            (ch, _) if ch.is_alphanumeric() || ch == '_' => {
                let start = i;
                // a decimal (`1.5`) is one word
                while i < c.len()
                    && (c[i].is_alphanumeric()
                        || c[i] == '_'
                        || (c[i] == '.' && c[i - 1].is_ascii_digit() && at(i + 1).is_ascii_digit()))
                {
                    i += 1;
                }
                words.push((line, c[start..i].iter().collect()));
            }
            _ => i += 1,
        }
    }
    words
}

/// Index just past the `====` that closes the first module, or `toks.len()`.
fn first_module_end(toks: &[Tok]) -> usize {
    let mut depth = 0usize;
    for (i, w) in toks.windows(2).enumerate() {
        if w[0].t == T::Sep && w[1].t == T::Kw && &*w[1].v == "MODULE" {
            depth += 1;
        } else if w[0].t == T::End {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
    }
    toks.len()
}

/// Line number of a second top-level module (`---- MODULE Name ---- ... ====`)
/// written outside comments after the first module's closing `====` on `end_line`.
fn second_module_line(text: &str, end_line: u32) -> Option<u32> {
    let b = text.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut line = 1u32;
    while i < n && line < end_line {
        if b[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }
    // Skip past the closing `====` on `end_line` (ignoring any `(* ... *)` before it).
    let mut comment_depth = 0usize;
    let mut found_end = false;
    while i < n {
        if comment_depth > 0 {
            if i + 1 < n && b[i] == b'(' && b[i + 1] == b'*' {
                comment_depth += 1;
                i += 2;
            } else if i + 1 < n && b[i] == b'*' && b[i + 1] == b')' {
                comment_depth -= 1;
                i += 2;
            } else {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < n && b[i] == b'(' && b[i + 1] == b'*' {
            comment_depth = 1;
            i += 2;
        } else if i + 3 < n && &b[i..i + 4] == b"====" {
            while i < n && b[i] == b'=' {
                i += 1;
            }
            found_end = true;
            break;
        } else if b[i] == b'\n' {
            break;
        } else {
            i += 1;
        }
    }
    if !found_end {
        return None;
    }

    let mut at_line_start = false;
    let mut header_line: Option<u32> = None;
    while i < n {
        if comment_depth > 0 {
            if i + 1 < n && b[i] == b'(' && b[i + 1] == b'*' {
                comment_depth += 1;
                i += 2;
            } else if i + 1 < n && b[i] == b'*' && b[i + 1] == b')' {
                comment_depth -= 1;
                i += 2;
            } else {
                if b[i] == b'\n' {
                    line += 1;
                    at_line_start = true;
                }
                i += 1;
            }
            continue;
        }
        if b[i] == b'\n' {
            line += 1;
            at_line_start = true;
            i += 1;
            continue;
        }
        if i + 1 < n && b[i] == b'\\' && b[i + 1] == b'*' {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            at_line_start = false;
            continue;
        }
        if i + 1 < n && b[i] == b'(' && b[i + 1] == b'*' {
            comment_depth = 1;
            at_line_start = false;
            i += 2;
            continue;
        }
        if at_line_start && matches!(b[i], b' ' | b'\t' | b'\r') {
            i += 1;
            continue;
        }
        if header_line.is_none() && at_line_start && i + 3 < n && &b[i..i + 4] == b"----" {
            let mut j = i;
            while j < n && b[j] == b'-' {
                j += 1;
            }
            while j < n && matches!(b[j], b' ' | b'\t') {
                j += 1;
            }
            if j + 6 <= n
                && &b[j..j + 6] == b"MODULE"
                && (j + 6 == n || !(b[j + 6].is_ascii_alphanumeric() || b[j + 6] == b'_'))
            {
                j += 6;
                let ws0 = j;
                while j < n && matches!(b[j], b' ' | b'\t') {
                    j += 1;
                }
                if j > ws0 {
                    let id0 = j;
                    while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                        j += 1;
                    }
                    let word = &text[id0..j];
                    while j < n && matches!(b[j], b' ' | b'\t') {
                        j += 1;
                    }
                    if !word.is_empty()
                        && word != "_"
                        && word.bytes().any(|c| !c.is_ascii_digit())
                        && j + 3 < n
                        && &b[j..j + 4] == b"----"
                        && lex(&format!("---- MODULE {word} ----\n===="), "", false)
                            .is_ok_and(|ts| ts.get(2).is_some_and(|t| t.t == T::Id))
                    {
                        header_line = Some(line);
                        while j < n && b[j] == b'-' {
                            j += 1;
                        }
                        i = j;
                        at_line_start = false;
                        continue;
                    }
                }
            }
        }
        if header_line.is_some() && i + 3 < n && &b[i..i + 4] == b"====" {
            return header_line;
        }
        at_line_start = false;
        i += 1;
    }
    None
}

/// The tokens of `text`, strings aside, with every character outside ASCII
/// replaced by a space: when they differ from the tokens of `text`, an
/// operator or a name is written in Unicode, which TLC 1.7.4 does not lex.
/// Only tokens up to the end of the first module are compared.
fn uses_unicode(text: &str, toks: &[Tok]) -> bool {
    if text.is_ascii() {
        return false;
    }
    let ascii: String = text
        .chars()
        .map(|c| if c.is_ascii() { c } else { ' ' })
        .collect();
    let key = |t: &Tok| {
        (
            t.t,
            if t.t == T::Str {
                "".into()
            } else {
                t.v.clone()
            },
        )
    };
    match lex(&ascii, "", false) {
        Ok(other) => {
            let end = first_module_end(&other);
            !toks.iter().map(key).eq(other[..end].iter().map(key))
        }
        Err(_) => true,
    }
}

/// Role bitflags propagated through the user-module call graph from `.cfg`
/// roots and top-level `ASSUME`s.
mod role {
    pub const ASSUME: u16 = 1 << 0;
    pub const INIT: u16 = 1 << 1;
    pub const NEXT: u16 = 1 << 2;
    pub const SPEC: u16 = 1 << 3;
    pub const INVARIANT: u16 = 1 << 4;
    pub const CONSTRAINT: u16 = 1 << 5;
    pub const ACTION_CONSTRAINT: u16 = 1 << 6;
    pub const POSTCONDITION: u16 = 1 << 7;
    pub const VIEW: u16 = 1 << 8;
    pub const ALIAS: u16 = 1 << 9;
    pub const PROPERTY: u16 = 1 << 10;
    pub const SYMMETRY: u16 = 1 << 11;
    pub const UNKNOWN: u16 = 1 << 12;
    pub const CONST_SUBST: u16 = 1 << 13;

    /// Roles evaluated during the state-space search (not `ASSUME`, `POSTCONDITION`, or setup-only).
    pub const SEARCH: u16 = INIT
        | NEXT
        | SPEC
        | INVARIANT
        | CONSTRAINT
        | ACTION_CONSTRAINT
        | VIEW
        | ALIAS
        | PROPERTY
        | SYMMETRY
        | UNKNOWN
        | CONST_SUBST;
}

/// The definitions the configuration names in each role.
#[derive(Default)]
struct Roles {
    roots: Vec<(String, u16)>,
    const_substs: Vec<(String, String)>,
    has_cfg: bool,
    has_properties: bool,
    has_postcondition: bool,
    alias: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum TlcUseKind {
    Distinct,
    Level,
    /// `TLCGet("config").mode | .deadlock` (or `["..."]`).
    ConfigDet,
    /// `TLCGet("config").worker` (or `["worker"]`): deterministic with default or explicit `-workers N`, refused with `-workers auto`.
    ConfigWorker,
    /// Any other `TLCGet("config")` access (bare, `.seed`, `.fingerprint`, `.install`, ...).
    ConfigOther,
    RegGet(i64),
    RegSet(i64),
    Other(String),
}

struct TlcUse {
    kind: TlcUseKind,
    owner: String,
    at: String,
    primed: bool,
}

#[derive(Default)]
struct UserGraph {
    edges: BTreeMap<String, Vec<(String, bool)>>,
    tlc_uses: Vec<TlcUse>,
    all_defs: Vec<String>,
    defined_nodes: BTreeSet<String>,
    /// Named `INSTANCE` node -> instantiated user module name.
    inst_targets: BTreeMap<String, String>,
    /// Nodes whose body directly uses a priming operator (`'`, `UNCHANGED`,
    /// `[A]_v`, `<<A>>_v`, `WF_v`, `SF_v`).
    has_prime: BTreeSet<String>,
    /// `(caller, callee, arg_node)` for arguments passed to non-builtin calls,
    /// so priming inside `callee` (or an unknown/higher-order callee) propagates
    /// into the call-by-name argument.
    call_args: Vec<(String, String, String)>,
    next_let: usize,
    next_arg: usize,
    next_param: usize,
    next_inst: usize,
}

impl UserGraph {
    fn add_edge(&mut self, from: &str, to: String, primed: bool) {
        self.edges
            .entry(from.to_string())
            .or_default()
            .push((to, primed));
    }

    fn fresh_let(&mut self) -> String {
        let id = self.next_let;
        self.next_let += 1;
        format!("$let#{id}")
    }

    fn fresh_arg(&mut self) -> String {
        let id = self.next_arg;
        self.next_arg += 1;
        format!("$arg#{id}")
    }

    fn fresh_param(&mut self) -> String {
        let id = self.next_param;
        self.next_param += 1;
        format!("$param#{id}")
    }

    fn fresh_inst(&mut self) -> String {
        let id = self.next_inst;
        self.next_inst += 1;
        format!("$inst#{id}")
    }
}

/// Pre-indexed metadata across all parsed user modules so `INSTANCE`
/// substitutions (explicit and implicit) and `!`-selectors resolve to the
/// right module-qualified nodes without cross-module collisions.
#[derive(Default)]
struct UserModIndex {
    names: BTreeSet<String>,
    extends_mods: BTreeSet<String>,
    /// Declared `VARIABLE` / `CONSTANT` names per user module (transitively via `EXTENDS`).
    decls: BTreeMap<String, BTreeSet<String>>,
    /// Exported (non-local) member names -> owning graph node per user module.
    exports: BTreeMap<String, BTreeMap<String, String>>,
    /// User modules that syntactically contain a priming operator (transitively via `EXTENDS`).
    has_prime: BTreeSet<String>,
}

fn node_has_prime(node: &Node) -> bool {
    let mut found = false;
    visit_expr(
        node,
        &mut |n| {
            if matches!(
                &n.e,
                E::Op(
                    K::Prime | K::Unchanged | K::BoxAct | K::AngleAct | K::Wf | K::Sf,
                    _
                )
            ) {
                found = true;
            }
        },
        &mut |_| {},
    );
    found
}

fn build_user_mod_index(parsed_users: &[(PathBuf, ModuleNode)]) -> UserModIndex {
    let mut idx = UserModIndex::default();
    let by_name: BTreeMap<String, &ModuleNode> = parsed_users
        .iter()
        .map(|(_, m)| (name_str(m.name).to_string(), m))
        .collect();
    idx.names = by_name.keys().cloned().collect();

    // Modules transitively `EXTENDS`-reachable from the root module.
    if let Some((_, root_mod)) = parsed_users.first() {
        let mut eq = VecDeque::new();
        let rname = name_str(root_mod.name).to_string();
        idx.extends_mods.insert(rname.clone());
        eq.push_back(rname);
        while let Some(cur) = eq.pop_front() {
            if let Some(m) = by_name.get(&cur) {
                for ext in &m.extends {
                    let ename = name_str(*ext).to_string();
                    if by_name.contains_key(&ename) && idx.extends_mods.insert(ename.clone()) {
                        eq.push_back(ename);
                    }
                }
            }
        }
    }

    // Direct declarations, exported members, and syntactic primes per module.
    let mut direct_decls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut direct_exports: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut direct_prime: BTreeSet<String> = BTreeSet::new();
    for (mname, m) in &by_name {
        let in_ext = idx.extends_mods.contains(mname);
        let qual = |nm: &str| {
            if in_ext {
                nm.to_string()
            } else {
                format!("$mod#{mname}!{nm}")
            }
        };
        let dset = direct_decls.entry(mname.clone()).or_default();
        let eset = direct_exports.entry(mname.clone()).or_default();
        for unit in &m.units {
            match unit {
                Unit::Variables(vs) => {
                    for v in vs {
                        dset.insert(name_str(*v).to_string());
                    }
                }
                Unit::Constants(cs) => {
                    for c in cs {
                        dset.insert(name_str(c.name).to_string());
                    }
                }
                Unit::Def(def) => {
                    if !def.local {
                        let nm = name_str(def.name).to_string();
                        eset.insert(nm.clone(), qual(&nm));
                    }
                    if node_has_prime(&def.body) {
                        direct_prime.insert(mname.clone());
                    }
                }
                Unit::Instance(inst) => {
                    if !inst.local
                        && let Some(iname) = inst.name
                    {
                        let nm = name_str(iname).to_string();
                        eset.insert(nm.clone(), qual(&nm));
                    }
                    if inst.substs.iter().any(|(_, e)| node_has_prime(e)) {
                        direct_prime.insert(mname.clone());
                    }
                }
                Unit::Assume { name, e, .. } => {
                    if let Some(nm) = name {
                        let nm = name_str(*nm).to_string();
                        eset.insert(nm.clone(), qual(&nm));
                    }
                    if node_has_prime(e) {
                        direct_prime.insert(mname.clone());
                    }
                }
                Unit::Theorem { name, e, .. } => {
                    if let Some(nm) = name {
                        let nm = name_str(*nm).to_string();
                        eset.insert(nm.clone(), qual(&nm));
                    }
                    if node_has_prime(e) {
                        direct_prime.insert(mname.clone());
                    }
                }
                Unit::Recursive(_) | Unit::Use(_) | Unit::Module(_) => {}
            }
        }
    }

    // Close `decls`, `exports`, and `has_prime` transitively over `EXTENDS`.
    for mname in by_name.keys() {
        let mut seen = BTreeSet::new();
        let mut q = VecDeque::new();
        seen.insert(mname.clone());
        q.push_back(mname.clone());
        let mut decls = BTreeSet::new();
        let mut exports = BTreeMap::new();
        let mut hp = false;
        while let Some(cur) = q.pop_front() {
            if let Some(ds) = direct_decls.get(&cur) {
                decls.extend(ds.iter().cloned());
            }
            if let Some(es) = direct_exports.get(&cur) {
                for (k, v) in es {
                    exports.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            if direct_prime.contains(&cur) {
                hp = true;
            }
            if let Some(m) = by_name.get(&cur) {
                for ext in &m.extends {
                    let ename = name_str(*ext).to_string();
                    if by_name.contains_key(&ename) && seen.insert(ename.clone()) {
                        q.push_back(ename);
                    }
                }
            }
        }
        idx.decls.insert(mname.clone(), decls);
        idx.exports.insert(mname.clone(), exports);
        if hp {
            idx.has_prime.insert(mname.clone());
        }
    }
    idx
}

/// Built-in / standard / compared-library operators that never prime their
/// arguments when evaluating them.
fn is_std_non_priming_op(nm: &str) -> bool {
    matches!(
        nm,
        "+" | "-"
            | "*"
            | "/"
            | "\\div"
            | "%"
            | "^"
            | ".."
            | "<"
            | ">"
            | "<="
            | "=<"
            | "\\leq"
            | ">="
            | "\\geq"
            | "-."
            | "\\o"
            | "\\circ"
            | ":>"
            | "@@"
            | "Len"
            | "Head"
            | "Tail"
            | "Append"
            | "SubSeq"
            | "SelectSeq"
            | "Seq"
            | "Cardinality"
            | "IsFiniteSet"
            | "Print"
            | "PrintT"
            | "Assert"
            | "ToString"
            | "Permutations"
            | "SortSeq"
            | "TLCGet"
            | "TLCSet"
            | "RandomElement"
            | "JavaTime"
            | "IsABag"
            | "BagToSet"
            | "SetToBag"
            | "BagIn"
            | "EmptyBag"
            | "CopiesIn"
            | "(+)"
            | "\\oplus"
            | "(-)"
            | "\\ominus"
            | "BagUnion"
            | "\\sqsubseteq"
            | "SubBag"
            | "BagOfAll"
            | "BagCardinality"
            | "Range"
            | "AntiFunction"
            | "FoldFunction"
            | "FoldFunctionOnSet"
            | "FoldSet"
            | "Quantify"
            | "SumSet"
            | "ProductSet"
            | "Max"
            | "Min"
            | "SetToSeq"
            | "SetToSeqs"
            | "Contains"
            | "FoldSeq"
            | "FoldLeft"
            | "FoldRight"
            | "FoldLeftDomain"
            | "FoldRightDomain"
            | "ToSet"
            | "Reverse"
            | "Cons"
            | "Front"
            | "Last"
            | "IsPrefix"
            | "IsSuffix"
            | "RemoveFirst"
            | "RemoveFirstMatch"
            | "SelectInSeq"
            | "SelectInSubSeq"
            | "SelectLastInSeq"
            | "SelectLastInSubSeq"
            | "Suffixes"
            | "AllSubSeqs"
            | "SimplePath"
            | "AreConnectedIn"
            | "ConnectedComponents"
            | "IsStronglyConnected"
            | "And"
            | "Or"
            | "Xor"
            | "Not"
            | "shiftR"
            | "&"
            | "|"
            | "^^"
            | "choose"
            | "Reduce"
            | "NodeOfRingNetwork"
            | "atoi"
    )
}

fn is_tlc_get_config(node: &Node) -> bool {
    matches!(
        &node.e,
        E::App { name, args, sel: None, .. }
            if &*name_str(*name) == "TLCGet"
                && args.len() == 1
                && matches!(&args[0].e, E::Str(s, _) if &**s == "config")
    )
}

fn config_field_kind(field: &str) -> TlcUseKind {
    match field {
        "mode" | "deadlock" => TlcUseKind::ConfigDet,
        "worker" => TlcUseKind::ConfigWorker,
        _ => TlcUseKind::ConfigOther,
    }
}

fn visit_bounds(
    bounds: &[Bound],
    on_node: &mut impl FnMut(&Node),
    on_inst: &mut impl FnMut(&InstNode),
) {
    for b in bounds {
        if let Some(set) = &b.set {
            visit_expr(set, on_node, on_inst);
        }
    }
}

/// Visits every node in `node` exhaustively (no `_ =>` arm on `ast::E`).
fn visit_expr(node: &Node, on_node: &mut impl FnMut(&Node), on_inst: &mut impl FnMut(&InstNode)) {
    on_node(node);
    match &node.e {
        E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => {}
        E::App { args, .. } | E::Op(_, args) => {
            for a in args {
                visit_expr(a, on_node, on_inst);
            }
        }
        E::Case { arms, other } => {
            for (cond, expr) in arms {
                visit_expr(cond, on_node, on_inst);
                visit_expr(expr, on_node, on_inst);
            }
            if let Some(o) = other {
                visit_expr(o, on_node, on_inst);
            }
        }
        E::Let { defs, body } => {
            for d in *defs {
                match d {
                    LetDef::Def(def) => visit_expr(&def.body, on_node, on_inst),
                    LetDef::Inst(inst) => {
                        on_inst(inst);
                        for (_, e) in &inst.substs {
                            visit_expr(e, on_node, on_inst);
                        }
                    }
                }
            }
            visit_expr(body, on_node, on_inst);
        }
        E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => {
            visit_bounds(bounds, on_node, on_inst);
            visit_expr(body, on_node, on_inst);
        }
        E::Choose { bound, body } => {
            if let Some(set) = &bound.set {
                visit_expr(set, on_node, on_inst);
            }
            visit_expr(body, on_node, on_inst);
        }
        E::SetFilter { bound, pred } => {
            if let Some(set) = &bound.set {
                visit_expr(set, on_node, on_inst);
            }
            visit_expr(pred, on_node, on_inst);
        }
        E::SetMap { e, bounds } => {
            visit_expr(e, on_node, on_inst);
            visit_bounds(bounds, on_node, on_inst);
        }
        E::Rec(fields, _) | E::RecSet(fields) => {
            for (_, e) in fields {
                visit_expr(e, on_node, on_inst);
            }
        }
        E::Except { base, updates } => {
            visit_expr(base, on_node, on_inst);
            for (path, val) in updates {
                for p in path {
                    visit_expr(p, on_node, on_inst);
                }
                visit_expr(val, on_node, on_inst);
            }
        }
        E::FnApp { f, args } => {
            visit_expr(f, on_node, on_inst);
            for a in args {
                visit_expr(a, on_node, on_inst);
            }
        }
        E::Dot { e, .. } | E::Lambda { body: e, .. } | E::TQuant { body: e, .. } => {
            visit_expr(e, on_node, on_inst);
        }
    }
}

/// Collects every applied name, call-graph edge, and `TLCGet`/`TLCSet` use in
/// an evaluated expression of a user file, tracking priming (`'`, `UNCHANGED`,
/// `[A]_v`, `<<A>>_v`, `WF_v`, `SF_v`) and `LET`-local definitions.
#[allow(clippy::too_many_arguments)]
fn collect_user_expr(
    node: &Node,
    owner: &str,
    prime_depth: usize,
    file: &Path,
    mod_index: &UserModIndex,
    local_defs: &BTreeMap<String, String>,
    let_scopes: &mut Vec<BTreeMap<String, String>>,
    used_names: &mut Vec<(String, String)>,
    graph: &mut UserGraph,
) {
    let at_node = |n: &Node| format!("{}:{}", file.display(), n.loc[0]);
    let resolve_name = |nm: &str, scopes: &[BTreeMap<String, String>]| -> String {
        scopes
            .iter()
            .rev()
            .find_map(|s| s.get(nm).cloned())
            .or_else(|| local_defs.get(nm).cloned())
            .unwrap_or_else(|| nm.to_string())
    };
    match &node.e {
        E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => {}
        E::Dot { e, field } => {
            if is_tlc_get_config(e) {
                let at = at_node(e);
                used_names.push(("TLCGet".to_string(), at.clone()));
                let f = str_of(*field);
                let kind = config_field_kind(&f);
                graph.tlc_uses.push(TlcUse {
                    kind,
                    owner: owner.to_string(),
                    at,
                    primed: prime_depth > 0,
                });
                return;
            }
            collect_user_expr(
                e,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
        }
        E::FnApp { f, args } => {
            if is_tlc_get_config(f) {
                let at = at_node(f);
                used_names.push(("TLCGet".to_string(), at.clone()));
                let kind = if args.len() == 1
                    && let E::Str(s, _) = &args[0].e
                {
                    config_field_kind(s)
                } else {
                    TlcUseKind::ConfigOther
                };
                graph.tlc_uses.push(TlcUse {
                    kind,
                    owner: owner.to_string(),
                    at,
                    primed: prime_depth > 0,
                });
                for a in args {
                    collect_user_expr(
                        a,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
                return;
            }
            collect_user_expr(
                f,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
            for a in args {
                collect_user_expr(
                    a,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
        }
        E::App {
            name, args, sel, ..
        } => {
            let at = at_node(node);
            let nm = name_str(*name);
            used_names.push((nm.to_string(), at.clone()));
            let mut arg_callees: Vec<String> = Vec::new();
            let mut is_tlc_op = false;
            if let Some(sels) = sel {
                let mut cur_mod: Option<String> = None;
                for (sidx, s) in sels.iter().enumerate() {
                    if let SelK::Name(n) = s.k {
                        let part = name_str(n);
                        used_names.push((part.to_string(), at.clone()));
                        if matches!(&*part, "TLCGet" | "TLCSet") {
                            graph.tlc_uses.push(TlcUse {
                                kind: TlcUseKind::Other(part.to_string()),
                                owner: owner.to_string(),
                                at: at.clone(),
                                primed: prime_depth > 0,
                            });
                        }
                        if sidx == 0 {
                            let target = resolve_name(&part, let_scopes);
                            graph.add_edge(owner, target.clone(), prime_depth > 0);
                            arg_callees.push(target.clone());
                            cur_mod = graph.inst_targets.get(&target).cloned();
                        } else if let Some(cm) = cur_mod.take() {
                            let target = mod_index
                                .exports
                                .get(&cm)
                                .and_then(|e| e.get(&*part))
                                .cloned()
                                .unwrap_or_else(|| {
                                    if mod_index.extends_mods.contains(&cm) {
                                        part.to_string()
                                    } else {
                                        format!("$mod#{cm}!{part}")
                                    }
                                });
                            graph.add_edge(owner, target.clone(), prime_depth > 0);
                            arg_callees.push(target.clone());
                            cur_mod = graph.inst_targets.get(&target).cloned();
                        } else {
                            // Subexpression selector (`Box!Bad`, `Box!lab`, `Box!1!Bad`):
                            // connect to `$sel_let#{part}` so selecting a `LET` def reaches it.
                            let sel_let = format!("$sel_let#{part}");
                            graph.add_edge(owner, sel_let.clone(), prime_depth > 0);
                            arg_callees.push(sel_let);
                            graph.add_edge(owner, part.to_string(), prime_depth > 0);
                            arg_callees.push(part.to_string());
                        }
                    } else {
                        cur_mod = None;
                    }
                }
            } else if &*nm != "!!" && nm.contains('!') {
                let mut cur_mod: Option<String> = None;
                for (pidx, part) in nm.split('!').enumerate() {
                    used_names.push((part.to_string(), at.clone()));
                    if matches!(part, "TLCGet" | "TLCSet") {
                        graph.tlc_uses.push(TlcUse {
                            kind: TlcUseKind::Other(part.to_string()),
                            owner: owner.to_string(),
                            at: at.clone(),
                            primed: prime_depth > 0,
                        });
                    }
                    if pidx == 0 {
                        let target = resolve_name(part, let_scopes);
                        graph.add_edge(owner, target.clone(), prime_depth > 0);
                        arg_callees.push(target.clone());
                        cur_mod = graph.inst_targets.get(&target).cloned();
                    } else if let Some(cm) = cur_mod.take() {
                        let target = mod_index
                            .exports
                            .get(&cm)
                            .and_then(|e| e.get(part))
                            .cloned()
                            .unwrap_or_else(|| {
                                if mod_index.extends_mods.contains(&cm) {
                                    part.to_string()
                                } else {
                                    format!("$mod#{cm}!{part}")
                                }
                            });
                        graph.add_edge(owner, target.clone(), prime_depth > 0);
                        arg_callees.push(target.clone());
                        cur_mod = graph.inst_targets.get(&target).cloned();
                    } else {
                        let sel_let = format!("$sel_let#{part}");
                        graph.add_edge(owner, sel_let.clone(), prime_depth > 0);
                        arg_callees.push(sel_let);
                        graph.add_edge(owner, part.to_string(), prime_depth > 0);
                        arg_callees.push(part.to_string());
                    }
                }
            } else if matches!(&*nm, "TLCGet" | "TLCSet") {
                is_tlc_op = true;
                let want_arity = if &*nm == "TLCGet" { 1 } else { 2 };
                let kind = if args.len() == want_arity {
                    match (&*nm, &args[0].e) {
                        ("TLCGet", E::Str(s, _)) if &**s == "level" => TlcUseKind::Level,
                        ("TLCGet", E::Str(s, _)) if &**s == "distinct" => TlcUseKind::Distinct,
                        ("TLCGet", E::Str(s, _)) if &**s == "config" => TlcUseKind::ConfigOther,
                        ("TLCGet", E::Num(n)) => TlcUseKind::RegGet(*n),
                        ("TLCSet", E::Num(n)) => TlcUseKind::RegSet(*n),
                        _ => TlcUseKind::Other(nm.to_string()),
                    }
                } else {
                    TlcUseKind::Other(nm.to_string())
                };
                graph.tlc_uses.push(TlcUse {
                    kind,
                    owner: owner.to_string(),
                    at,
                    primed: prime_depth > 0,
                });
            } else {
                let target = resolve_name(&nm, let_scopes);
                graph.add_edge(owner, target.clone(), prime_depth > 0);
                // Always record `target` as an argument callee: a spec can define
                // its own priming operator sharing a library/standard name (e.g.
                // `Reduce(a) == a'`), and `propagate_roles` filters out built-ins
                // only when `!defined.contains(callee)`.
                arg_callees.push(target);
            }
            for a in args {
                if !is_tlc_op && !arg_callees.is_empty() {
                    let aid = graph.fresh_arg();
                    graph.add_edge(owner, aid.clone(), prime_depth > 0);
                    for callee in &arg_callees {
                        graph
                            .call_args
                            .push((owner.to_string(), callee.clone(), aid.clone()));
                    }
                    collect_user_expr(
                        a,
                        &aid,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                } else {
                    collect_user_expr(
                        a,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
        }
        E::Op(k, args) => match k {
            K::Prime | K::Unchanged => {
                graph.has_prime.insert(owner.to_string());
                for a in args {
                    collect_user_expr(
                        a,
                        owner,
                        prime_depth + 1,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
            K::BoxAct | K::AngleAct => {
                graph.has_prime.insert(owner.to_string());
                if let Some(act) = args.first() {
                    collect_user_expr(
                        act,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
                if let Some(vars) = args.get(1) {
                    collect_user_expr(
                        vars,
                        owner,
                        prime_depth + 1,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
            K::Wf | K::Sf => {
                graph.has_prime.insert(owner.to_string());
                if let Some(vars) = args.first() {
                    collect_user_expr(
                        vars,
                        owner,
                        prime_depth + 1,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
                if let Some(act) = args.get(1) {
                    collect_user_expr(
                        act,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
            _ => {
                for a in args {
                    collect_user_expr(
                        a,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
        },
        E::Case { arms, other } => {
            for (cond, expr) in arms {
                collect_user_expr(
                    cond,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
                collect_user_expr(
                    expr,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
            if let Some(o) = other {
                collect_user_expr(
                    o,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
        }
        E::Let { defs, body } => {
            let mut frame = BTreeMap::new();
            for d in *defs {
                match d {
                    LetDef::Def(def) => {
                        let lid = graph.fresh_let();
                        let dname = name_str(def.name).to_string();
                        graph.defined_nodes.insert(lid.clone());
                        graph.add_edge(&format!("$sel_let#{dname}"), lid.clone(), false);
                        frame.insert(dname, lid);
                    }
                    LetDef::Inst(inst) => {
                        if let Some(iname) = inst.name {
                            let lid = graph.fresh_let();
                            let tmod = name_str(inst.module).to_string();
                            graph.defined_nodes.insert(lid.clone());
                            if mod_index.names.contains(&tmod) {
                                graph.inst_targets.insert(lid.clone(), tmod);
                            }
                            frame.insert(name_str(iname).to_string(), lid);
                        }
                    }
                }
            }
            let_scopes.push(frame);
            for d in *defs {
                match d {
                    LetDef::Def(def) => {
                        let lid = let_scopes
                            .last()
                            .and_then(|f| f.get(&*name_str(def.name)).cloned())
                            .unwrap_or_else(|| owner.to_string());
                        let mut pframe = BTreeMap::new();
                        for p in &def.params {
                            pframe.insert(name_str(p.name).to_string(), graph.fresh_param());
                        }
                        let_scopes.push(pframe);
                        collect_user_expr(
                            &def.body,
                            &lid,
                            prime_depth,
                            file,
                            mod_index,
                            local_defs,
                            let_scopes,
                            used_names,
                            graph,
                        );
                        let_scopes.pop();
                    }
                    LetDef::Inst(inst) => {
                        let target_mod = name_str(inst.module).to_string();
                        let target_is_user = mod_index.names.contains(&target_mod);
                        let inst_primed = mod_index.has_prime.contains(&target_mod);
                        let inst_id = graph.fresh_inst();
                        let inst_owner = inst
                            .name
                            .and_then(|n| {
                                let_scopes
                                    .last()
                                    .and_then(|f| f.get(&*name_str(n)).cloned())
                            })
                            .unwrap_or_else(|| owner.to_string());
                        let mut explicit = BTreeSet::new();
                        for (param, e) in &inst.substs {
                            let pname = name_str(*param).to_string();
                            explicit.insert(pname.clone());
                            let slot = format!("{inst_id}!{pname}");
                            graph.add_edge(
                                &inst_owner,
                                slot.clone(),
                                prime_depth > 0 || inst_primed,
                            );
                            if inst.name.is_none() && target_is_user {
                                let target_param = if mod_index.extends_mods.contains(&target_mod) {
                                    pname
                                } else {
                                    format!("$mod#{target_mod}!{pname}")
                                };
                                graph.add_edge(
                                    &target_param,
                                    slot.clone(),
                                    prime_depth > 0 || inst_primed,
                                );
                            }
                            collect_user_expr(
                                e,
                                &slot,
                                prime_depth,
                                file,
                                mod_index,
                                local_defs,
                                let_scopes,
                                used_names,
                                graph,
                            );
                        }
                        // Implicitly substituted declarations from the enclosing scope
                        // (including `LET` and non-root `LOCAL` definitions).
                        if target_is_user && let Some(decls) = mod_index.decls.get(&target_mod) {
                            for dname in decls {
                                if explicit.contains(dname) {
                                    continue;
                                }
                                let resolved = resolve_name(dname, let_scopes);
                                if inst.name.is_some() {
                                    graph.add_edge(
                                        &inst_owner,
                                        resolved,
                                        prime_depth > 0 || inst_primed,
                                    );
                                } else {
                                    let target_param =
                                        if mod_index.extends_mods.contains(&target_mod) {
                                            dname.clone()
                                        } else {
                                            format!("$mod#{target_mod}!{dname}")
                                        };
                                    if target_param != resolved {
                                        graph.add_edge(
                                            &target_param,
                                            resolved,
                                            prime_depth > 0 || inst_primed,
                                        );
                                    }
                                }
                            }
                        }
                        if inst.name.is_none()
                            && target_is_user
                            && let Some(exps) = mod_index.exports.get(&target_mod)
                        {
                            for (k, v) in exps {
                                if k != v {
                                    graph.add_edge(k, v.clone(), false);
                                }
                            }
                        }
                    }
                }
            }
            collect_user_expr(
                body,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
            let_scopes.pop();
        }
        E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => {
            for b in bounds {
                if let Some(set) = &b.set {
                    collect_user_expr(
                        set,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
            collect_user_expr(
                body,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
        }
        E::Choose { bound, body } => {
            if let Some(set) = &bound.set {
                collect_user_expr(
                    set,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
            collect_user_expr(
                body,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
        }
        E::SetFilter { bound, pred } => {
            if let Some(set) = &bound.set {
                collect_user_expr(
                    set,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
            collect_user_expr(
                pred,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
        }
        E::SetMap { e, bounds } => {
            collect_user_expr(
                e,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
            for b in bounds {
                if let Some(set) = &b.set {
                    collect_user_expr(
                        set,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
        }
        E::Rec(fields, _) | E::RecSet(fields) => {
            for (_, e) in fields {
                collect_user_expr(
                    e,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
        }
        E::Except { base, updates } => {
            collect_user_expr(
                base,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
            for (path, val) in updates {
                for p in path {
                    collect_user_expr(
                        p,
                        owner,
                        prime_depth,
                        file,
                        mod_index,
                        local_defs,
                        let_scopes,
                        used_names,
                        graph,
                    );
                }
                collect_user_expr(
                    val,
                    owner,
                    prime_depth,
                    file,
                    mod_index,
                    local_defs,
                    let_scopes,
                    used_names,
                    graph,
                );
            }
        }
        E::Lambda { params, body } => {
            let mut pframe = BTreeMap::new();
            for p in params {
                pframe.insert(name_str(p.name).to_string(), graph.fresh_param());
            }
            let_scopes.push(pframe);
            collect_user_expr(
                body,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
            let_scopes.pop();
        }
        E::TQuant { body: e, .. } => {
            collect_user_expr(
                e,
                owner,
                prime_depth,
                file,
                mod_index,
                local_defs,
                let_scopes,
                used_names,
                graph,
            );
        }
    }
}

/// Walks every evaluated unit of `module` and of modules nested in it.
#[allow(clippy::too_many_arguments)]
fn walk_user_module(
    module: &ModuleNode,
    top_level: bool,
    is_root: bool,
    in_extends: bool,
    file: &Path,
    written: &BTreeMap<String, usize>,
    cfg_names: &BTreeSet<String>,
    mod_index: &UserModIndex,
    named_theorems: &mut BTreeSet<String>,
    used_names: &mut Vec<(String, String)>,
    graph: &mut UserGraph,
) {
    let mod_name = name_str(module.name).to_string();
    // Qualify `LOCAL` definitions/instances in non-root modules, and qualify
    // all definitions/declarations/instances in `INSTANCE`-only modules so dead
    // helpers never collide with same-named definitions in the root module.
    let mut local_defs: BTreeMap<String, String> = BTreeMap::new();
    if top_level && !in_extends {
        if let Some(exps) = mod_index.exports.get(&mod_name) {
            for (k, v) in exps {
                local_defs.insert(k.clone(), v.clone());
            }
        }
        if let Some(decls) = mod_index.decls.get(&mod_name) {
            for d in decls {
                local_defs
                    .entry(d.clone())
                    .or_insert_with(|| format!("$mod#{mod_name}!{d}"));
            }
        }
    }
    if top_level && !is_root {
        for unit in &module.units {
            match unit {
                Unit::Def(def) if def.local => {
                    let nm = name_str(def.name).to_string();
                    local_defs.insert(nm.clone(), format!("$local#{mod_name}!{nm}"));
                }
                Unit::Instance(inst) if inst.local => {
                    if let Some(iname) = inst.name {
                        let nm = name_str(iname).to_string();
                        local_defs.insert(nm.clone(), format!("$local#{mod_name}!{nm}"));
                    }
                }
                _ => {}
            }
        }
    }
    let mut let_scopes = Vec::new();
    for unit in &module.units {
        match unit {
            Unit::Variables(_) | Unit::Constants(_) | Unit::Recursive(_) | Unit::Use(_) => {}
            Unit::Def(def) => {
                let owner = if top_level {
                    let raw = name_str(def.name).to_string();
                    let nm = local_defs.get(&raw).cloned().unwrap_or(raw);
                    graph.all_defs.push(nm.clone());
                    graph.defined_nodes.insert(nm.clone());
                    nm
                } else {
                    "$unknown".to_string()
                };
                let mut pframe = BTreeMap::new();
                for p in &def.params {
                    pframe.insert(name_str(p.name).to_string(), graph.fresh_param());
                }
                let_scopes.push(pframe);
                collect_user_expr(
                    &def.body,
                    &owner,
                    0,
                    file,
                    mod_index,
                    &local_defs,
                    &mut let_scopes,
                    used_names,
                    graph,
                );
                let_scopes.pop();
            }
            Unit::Assume { name, e, axiom, .. } => {
                // TLC evaluates `ASSUME` (not `AXIOM`) in the root module and
                // modules it transitively `EXTENDS` (not `INSTANCE`-only ones).
                // A named `ASSUME Foo == ...` / `AXIOM Foo == ...` is also a
                // callable zero-arg definition, so collect it under `Foo` and
                // add `$assume -> Foo` only when TLC evaluates it as an assumption.
                if let Some(nm) = name {
                    let owner = if top_level {
                        let raw = name_str(*nm).to_string();
                        let n = local_defs.get(&raw).cloned().unwrap_or(raw);
                        graph.all_defs.push(n.clone());
                        graph.defined_nodes.insert(n.clone());
                        if !*axiom && in_extends {
                            graph.add_edge("$assume", n.clone(), false);
                        }
                        n
                    } else {
                        "$unknown".to_string()
                    };
                    collect_user_expr(
                        e,
                        &owner,
                        0,
                        file,
                        mod_index,
                        &local_defs,
                        &mut let_scopes,
                        used_names,
                        graph,
                    );
                } else if !top_level {
                    collect_user_expr(
                        e,
                        "$unknown",
                        0,
                        file,
                        mod_index,
                        &local_defs,
                        &mut let_scopes,
                        used_names,
                        graph,
                    );
                } else if !*axiom && in_extends {
                    collect_user_expr(
                        e,
                        "$assume",
                        0,
                        file,
                        mod_index,
                        &local_defs,
                        &mut let_scopes,
                        used_names,
                        graph,
                    );
                }
            }
            Unit::Instance(inst) => {
                let target_mod = name_str(inst.module).to_string();
                let target_is_user = mod_index.names.contains(&target_mod);
                let inst_primed = mod_index.has_prime.contains(&target_mod);
                let inst_id = graph.fresh_inst();
                let inst_node = inst.name.map(|iname| {
                    let raw = name_str(iname).to_string();
                    let n = local_defs.get(&raw).cloned().unwrap_or(raw);
                    if top_level {
                        graph.defined_nodes.insert(n.clone());
                    }
                    n
                });
                let mut explicit = BTreeSet::new();
                for (param, e) in &inst.substs {
                    let p = name_str(*param).to_string();
                    explicit.insert(p.clone());
                    let owner = if top_level && target_is_user {
                        let slot = format!("{inst_id}!{p}");
                        if let Some(in_node) = &inst_node {
                            graph.add_edge(in_node, slot.clone(), inst_primed);
                        } else {
                            let target_param = if mod_index.extends_mods.contains(&target_mod) {
                                p
                            } else {
                                format!("$mod#{target_mod}!{p}")
                            };
                            graph.add_edge(&target_param, slot.clone(), inst_primed);
                        }
                        slot
                    } else {
                        "$unknown".to_string()
                    };
                    collect_user_expr(
                        e,
                        &owner,
                        0,
                        file,
                        mod_index,
                        &local_defs,
                        &mut let_scopes,
                        used_names,
                        graph,
                    );
                }
                if top_level && target_is_user {
                    // Implicitly substituted declarations from the instantiating scope
                    // (including non-root `LOCAL` definitions).
                    if let Some(decls) = mod_index.decls.get(&target_mod) {
                        for dname in decls {
                            if explicit.contains(dname) {
                                continue;
                            }
                            let resolved = local_defs
                                .get(dname)
                                .cloned()
                                .unwrap_or_else(|| dname.clone());
                            if let Some(in_node) = &inst_node {
                                graph.add_edge(in_node, resolved, inst_primed);
                            } else {
                                let target_param = if mod_index.extends_mods.contains(&target_mod) {
                                    dname.clone()
                                } else {
                                    format!("$mod#{target_mod}!{dname}")
                                };
                                if target_param != resolved {
                                    graph.add_edge(&target_param, resolved, inst_primed);
                                }
                            }
                        }
                    }
                    // Unnamed `INSTANCE Sub` brings `Sub`'s exported definitions into scope.
                    if inst_node.is_none()
                        && let Some(exps) = mod_index.exports.get(&target_mod)
                    {
                        for (k, v) in exps {
                            let imported = if in_extends {
                                k.clone()
                            } else {
                                format!("$mod#{mod_name}!{k}")
                            };
                            if imported != *v {
                                graph.add_edge(&imported, v.clone(), false);
                            }
                        }
                    }
                }
            }
            Unit::Theorem { name, e, .. } => {
                if let Some(nm) = name {
                    let tname = name_str(*nm);
                    if top_level {
                        named_theorems.insert(tname.to_string());
                    }
                    // A named theorem can be used as an expression by other
                    // definitions, so skip its statement only when its name
                    // is written nowhere else and not in the configuration.
                    let unused = written.get(&*tname) == Some(&1) && !cfg_names.contains(&*tname);
                    if !unused {
                        let owner = if top_level {
                            let raw = tname.to_string();
                            let n = local_defs.get(&raw).cloned().unwrap_or(raw);
                            graph.defined_nodes.insert(n.clone());
                            n
                        } else {
                            "$unknown".to_string()
                        };
                        collect_user_expr(
                            e,
                            &owner,
                            0,
                            file,
                            mod_index,
                            &local_defs,
                            &mut let_scopes,
                            used_names,
                            graph,
                        );
                    }
                }
            }
            Unit::Module(inner) => {
                walk_user_module(
                    inner,
                    false,
                    false,
                    false,
                    file,
                    written,
                    cfg_names,
                    mod_index,
                    named_theorems,
                    used_names,
                    graph,
                );
            }
        }
    }
}

/// Propagates `(unprimed_roles, primed_roles)` through `graph` from `.cfg`
/// roots and top-level `ASSUME`s.
fn propagate_roles(
    graph: &UserGraph,
    roles: &Roles,
    unparsed: bool,
) -> BTreeMap<String, (u16, u16)> {
    let mut all_edges = graph.edges.clone();
    let mut defined = graph.defined_nodes.clone();
    for (from, to) in &roles.const_substs {
        defined.insert(from.clone());
        all_edges
            .entry(from.clone())
            .or_default()
            .push((to.clone(), false));
    }

    // Compute which callees can evaluate an argument at prime_depth > 0:
    // anything that transitively reaches a priming operator (`has_prime`),
    // plus any unknown/formal-parameter callee (not a parsed definition and
    // not a known non-priming built-in).
    let mut rev: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (u, neighbors) in &all_edges {
        for (v, _) in neighbors {
            rev.entry(v.clone()).or_default().push(u.clone());
        }
    }
    let mut may_prime: BTreeSet<String> = BTreeSet::new();
    let mut pqueue: VecDeque<String> = VecDeque::new();
    for n in &graph.has_prime {
        if may_prime.insert(n.clone()) {
            pqueue.push_back(n.clone());
        }
    }
    for (_, callee, _) in &graph.call_args {
        if !defined.contains(callee)
            && !is_std_non_priming_op(callee)
            && may_prime.insert(callee.clone())
        {
            pqueue.push_back(callee.clone());
        }
    }
    while let Some(v) = pqueue.pop_front() {
        if let Some(preds) = rev.get(&v) {
            for u in preds {
                if may_prime.insert(u.clone()) {
                    pqueue.push_back(u.clone());
                }
            }
        }
    }
    for (caller, callee, aid) in &graph.call_args {
        if may_prime.contains(callee) {
            all_edges
                .entry(caller.clone())
                .or_default()
                .push((aid.clone(), true));
        }
    }

    let mut map: BTreeMap<String, (u16, u16)> = BTreeMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let push_role = |node: String,
                     u: u16,
                     p: u16,
                     map: &mut BTreeMap<String, (u16, u16)>,
                     queue: &mut VecDeque<String>| {
        let entry = map.entry(node.clone()).or_insert((0, 0));
        let nu = entry.0 | u;
        let np = entry.1 | p;
        if nu != entry.0 || np != entry.1 {
            *entry = (nu, np);
            queue.push_back(node);
        }
    };

    push_role("$assume".to_string(), role::ASSUME, 0, &mut map, &mut queue);
    push_role(
        "$unknown".to_string(),
        role::UNKNOWN,
        0,
        &mut map,
        &mut queue,
    );
    if !roles.has_cfg || unparsed {
        for def in &graph.all_defs {
            push_role(def.clone(), role::UNKNOWN, 0, &mut map, &mut queue);
        }
    } else {
        for (name, r) in &roles.roots {
            push_role(name.clone(), *r, 0, &mut map, &mut queue);
        }
        for (_, to) in &roles.const_substs {
            push_role(to.clone(), role::CONST_SUBST, 0, &mut map, &mut queue);
        }
    }

    while let Some(u) = queue.pop_front() {
        let (ur, pr) = map.get(&u).copied().unwrap_or((0, 0));
        if let Some(neighbors) = all_edges.get(&u) {
            for (v, edge_primed) in neighbors {
                let (nu, np) = if *edge_primed { (0, ur | pr) } else { (ur, pr) };
                push_role(v.clone(), nu, np, &mut map, &mut queue);
            }
        }
    }
    map
}

/// Collects the modules an embedded library module extends or instantiates,
/// and the names each of its top-level definitions applies.
fn index_library_module(
    module: &ModuleNode,
    mod_name: &str,
    refs: &mut Vec<String>,
    lib_defs: &mut BTreeMap<String, Vec<(String, Vec<String>)>>,
) {
    for ext in &module.extends {
        refs.push(name_str(*ext).to_string());
    }
    for unit in &module.units {
        match unit {
            Unit::Variables(_)
            | Unit::Constants(_)
            | Unit::Recursive(_)
            | Unit::Use(_)
            | Unit::Theorem { .. } => {}
            Unit::Def(def) => {
                let mut callees = BTreeSet::new();
                visit_expr(
                    &def.body,
                    &mut |node| {
                        if let E::App { name, sel, .. } = &node.e {
                            let nm = name_str(*name);
                            callees.insert(nm.to_string());
                            if let Some(sels) = sel {
                                for s in sels {
                                    if let SelK::Name(n) = s.k {
                                        callees.insert(name_str(n).to_string());
                                    }
                                }
                            } else if &*nm != "!!" && nm.contains('!') {
                                for part in nm.split('!') {
                                    callees.insert(part.to_string());
                                }
                            }
                        }
                    },
                    &mut |inst| {
                        refs.push(name_str(inst.module).to_string());
                    },
                );
                lib_defs
                    .entry(name_str(def.name).to_string())
                    .or_default()
                    .push((mod_name.to_string(), callees.into_iter().collect()));
            }
            Unit::Instance(inst) => {
                refs.push(name_str(inst.module).to_string());
                for (_, e) in &inst.substs {
                    visit_expr(e, &mut |_| {}, &mut |inner_inst| {
                        refs.push(name_str(inner_inst.module).to_string())
                    });
                }
            }
            Unit::Assume { e, .. } => {
                visit_expr(e, &mut |_| {}, &mut |inner_inst| {
                    refs.push(name_str(inner_inst.module).to_string())
                });
            }
            Unit::Module(inner) => {
                index_library_module(inner, mod_name, refs, lib_defs);
            }
        }
    }
}

/// Whether the definitions named `alias` at the top of the user's files are
/// what `tla` has compared with TLC 1.8.0: at least one, each without
/// parameters and written as a record `[field |-> ...]` with no field
/// starting with `_` (TLC treats fields such as `_format` specially). A
/// record TLC is given in any other way (a function with strings for
/// domain, a library operator) could carry such a field.
fn alias_is_a_plain_record(alias: &str, files: &[(PathBuf, ModuleNode)]) -> bool {
    let mut defs = files
        .iter()
        .flat_map(|(_, module)| &module.units)
        .filter_map(|unit| match unit {
            Unit::Def(def) if &*name_str(def.name) == alias => Some(def),
            _ => None,
        })
        .peekable();
    defs.peek().is_some()
        && defs.all(|def| {
            def.params.is_empty()
                && matches!(&def.body.e, E::Rec(fields, _)
                    if fields.iter().all(|(field, _)| !str_of(*field).starts_with('_')))
        })
}

/// Whether the checker or TLC runs code of its own for a module named
/// `name`, whatever file it was read from: a standard module, or one whose
/// operators they replace by the module's name.
fn has_own_code(name: &str, native_modules: &BTreeSet<&'static str>) -> bool {
    BUILT_IN.contains(&name)
        || NOT_IN_TLC.iter().any(|(n, _)| *n == name)
        || native_modules.contains(name)
        || NATIVE_COMMUNITY.contains(&name)
        || JAVA_COMMUNITY.contains(&name)
        || (JAVA_TLC.contains(&name) && name != "TransitiveClosure")
}

struct ModuleState<'a> {
    dir: &'a Path,
    native_modules: &'a BTreeSet<&'static str>,
    seen_user: BTreeSet<String>,
    loaded_lib: BTreeMap<String, String>,
    lib_queue: Vec<String>,
    user_queue: Vec<PathBuf>,
}

impl ModuleState<'_> {
    fn classify(
        &mut self,
        name: &str,
        where_at: &str,
        inner: &BTreeSet<&str>,
        refused: &mut Vec<String>,
    ) {
        let path = self.dir.join(format!("{name}.tla"));
        if let Some((_, why)) = NOT_IN_TLC.iter().find(|(n, _)| *n == name) {
            refused.push(format!("the module {name} ({where_at}): {why}"));
        } else if BUILT_IN.contains(&name) {
            // the checker's own; a file of that name is refused for the
            // whole directory ([`unsupported`])
        } else if LIBRARY.iter().any(|(n, _)| *n == name) {
            if !path.is_file() {
                if !self.loaded_lib.contains_key(name) {
                    self.loaded_lib
                        .insert(name.to_string(), where_at.to_string());
                    self.lib_queue.push(name.to_string());
                }
            } else if self.native_modules.contains(name) {
                // Even a copy of the embedded module: TLC 1.7.4 runs the
                // file as written, the checker and TLC with the
                // CommunityModules jar their own code for its operators.
                refused.push(format!(
                    "the file {name}.tla next to the spec ({where_at}): the checker and TLC with the CommunityModules jar replace operators of a module of that name, and TLC without the jar runs the file as written"
                ));
            } else if self.seen_user.insert(name.to_string()) {
                self.user_queue.push(path);
            }
        } else if NATIVE_COMMUNITY.contains(&name) {
            refused.push(format!(
                "the module {name} ({where_at}), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC"
            ));
        } else if JAVA_COMMUNITY.contains(&name) {
            refused.push(format!(
                "the module {name} ({where_at}), from the TLA+ CommunityModules: TLC replaces its operators with Java code the checker does not have"
            ));
        } else if JAVA_TLC.contains(&name) {
            refused.push(format!(
                "the module {name} ({where_at}): TLC has built-in Java code for a module of that name that the checker does not have"
            ));
        } else if path.is_file() {
            // Read even when the file also declares a module of this
            // name: what it loads is refused too.
            if self.seen_user.insert(name.to_string()) {
                self.user_queue.push(path);
            }
        } else if !inner.contains(name) && self.seen_user.insert(name.to_string()) {
            refused.push(format!(
                "the module {name} ({where_at}): it is not a standard module the checker implements, and there is no {name}.tla next to the spec"
            ));
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum ExtExport {
    Decl,
    Def,
    Inst,
    Fact,
}

impl ExtExport {
    /// SANY's symbol-table conflict class for `EXTENDS`: two extended modules
    /// exporting the same name in the same class warn and let the first win on
    /// both TLC 1.7.4 and TLC 1.8.0 (`VARIABLE` vs `CONSTANT`, `Def` vs `Def`
    /// or named `INSTANCE`, `THEOREM` vs `ASSUME`). Cross-class conflicts
    /// (`Decl` vs `Def`, `Decl` vs `Fact`, `Def` vs `Fact`) cause TLC 1.7.4 to
    /// print a SANY error and continue (exit 0 or 75) while TLC 1.8.0 exits 150.
    fn sany_class(self) -> u8 {
        match self {
            ExtExport::Decl => 0,
            ExtExport::Def | ExtExport::Inst => 1,
            ExtExport::Fact => 2,
        }
    }
}

/// Refuses `EXTENDS` symbol conflicts where TLC 1.7.4, TLC 1.8.0, or the
/// checker diverge (#172):
/// 1. Cross-class conflicts (`Decl` vs `Def`, `Decl` vs `Fact`, `Def` vs `Fact`
///    across two extended modules): TLC 1.7.4 prints a SANY error and continues
///    while TLC 1.8.0 aborts with exit 150.
/// 2. Shadowed `EXTENDS` declarations (`VARIABLE`/`CONSTANT` from distinct
///    origin modules) that are referenced inside the shadowed module's
///    operators/assumptions: TLC re-binds shadowed declarations dynamically by
///    name while keeping SANY's per-module declaration levels and `INSTANCE`
///    substitutions separate.
fn check_extends_conflicts(
    parsed_users: &[(PathBuf, ModuleNode)],
    parsed_libs: &BTreeMap<String, ModuleNode>,
    refused: &mut Vec<String>,
) {
    if !parsed_users.iter().any(|(_, m)| m.extends.len() >= 2) {
        return;
    }
    let stdlib_exports: BTreeMap<String, BTreeMap<String, (ExtExport, String)>> =
        everystate::arena::run(|| {
            everystate::stdlib::build_stdlib()
                .into_iter()
                .map(|(mname, info)| {
                    let ms = name_str(mname).to_string();
                    let syms = info
                        .exports
                        .items
                        .iter()
                        .map(|(k, _)| (name_str(*k).to_string(), (ExtExport::Def, ms.clone())))
                        .collect();
                    (ms, syms)
                })
                .collect()
        });

    let mut by_name: BTreeMap<String, (Option<&Path>, &ModuleNode)> = BTreeMap::new();
    for (name, m) in parsed_libs {
        by_name.insert(name.clone(), (None, m));
    }
    for (file, m) in parsed_users {
        by_name.insert(name_str(m.name).to_string(), (Some(file.as_path()), m));
    }

    fn module_subtree_mentions_ident(
        mname: &str,
        ident: &str,
        by_name: &BTreeMap<String, (Option<&Path>, &ModuleNode)>,
        seen: &mut BTreeSet<String>,
    ) -> bool {
        if !seen.insert(mname.to_string()) {
            return false;
        }
        let Some(&(_, module)) = by_name.get(mname) else {
            return false;
        };
        let check_expr = |expr: &Node| -> bool {
            let mut found = false;
            visit_expr(
                expr,
                &mut |node| {
                    if let E::App { name, .. } = &node.e
                        && &*name_str(*name) == ident
                    {
                        found = true;
                    }
                },
                &mut |_| {},
            );
            found
        };
        for unit in &module.units {
            let hit = match unit {
                Unit::Def(def) => check_expr(&def.body),
                Unit::Assume { e, .. } | Unit::Theorem { e, .. } => check_expr(e),
                Unit::Instance(inst) => inst.substs.iter().any(|(_, se)| check_expr(se)),
                _ => false,
            };
            if hit {
                return true;
            }
        }
        for ext in &module.extends {
            if module_subtree_mentions_ident(&name_str(*ext), ident, by_name, seen) {
                return true;
            }
        }
        false
    }

    fn exports_of(
        mname: &str,
        by_name: &BTreeMap<String, (Option<&Path>, &ModuleNode)>,
        stdlib: &BTreeMap<String, BTreeMap<String, (ExtExport, String)>>,
        cache: &mut BTreeMap<String, BTreeMap<String, (ExtExport, String)>>,
        visiting: &mut BTreeSet<String>,
        refused: &mut Vec<String>,
    ) -> BTreeMap<String, (ExtExport, String)> {
        if let Some(hit) = cache.get(mname) {
            return hit.clone();
        }
        if let Some(std_syms) = stdlib.get(mname) {
            return std_syms.clone();
        }
        let Some(&(file_opt, module)) = by_name.get(mname) else {
            return BTreeMap::new();
        };
        if !visiting.insert(mname.to_string()) {
            return BTreeMap::new();
        }

        let mut ext_seen: BTreeMap<String, (ExtExport, String, String)> = BTreeMap::new();
        let mut reported: BTreeSet<String> = BTreeSet::new();
        for ext in &module.extends {
            let ext_name = name_str(*ext).to_string();
            let sub = exports_of(&ext_name, by_name, stdlib, cache, visiting, refused);
            for (sym, (kind, origin)) in sub {
                if let Some((prev_kind, prev_origin, prev_mod)) = ext_seen.get(&sym) {
                    if prev_kind.sany_class() != kind.sany_class() {
                        if let Some(file) = file_opt
                            && reported.insert(sym.clone())
                        {
                            refused.push(format!(
                                "EXTENDS conflict on '{sym}' between {prev_mod} and {ext_name} ({}): TLC 1.7.4 prints a SANY error and continues while TLC 1.8.0 exits 150",
                                file.display()
                            ));
                        }
                    } else if *prev_kind == ExtExport::Decl
                        && kind == ExtExport::Decl
                        && *prev_origin != origin
                        && let Some(file) = file_opt
                        && module_subtree_mentions_ident(
                            &ext_name,
                            &sym,
                            by_name,
                            &mut BTreeSet::new(),
                        )
                        && reported.insert(sym.clone())
                    {
                        refused.push(format!(
                            "shadowed EXTENDS declaration '{sym}' referenced in {ext_name} (shadowed by {prev_mod}, {}): TLC re-binds shadowed declarations dynamically while keeping per-module declaration levels",
                            file.display()
                        ));
                    }
                } else {
                    ext_seen.insert(sym, (kind, origin, ext_name.clone()));
                }
            }
        }

        let mut out: BTreeMap<String, (ExtExport, String)> = ext_seen
            .into_iter()
            .map(|(k, (v, origin, _))| (k, (v, origin)))
            .collect();
        for unit in &module.units {
            match unit {
                Unit::Variables(vs) => {
                    for v in vs {
                        out.entry(name_str(*v).to_string())
                            .or_insert_with(|| (ExtExport::Decl, mname.to_string()));
                    }
                }
                Unit::Constants(cs) => {
                    for c in cs {
                        out.entry(name_str(c.name).to_string())
                            .or_insert_with(|| (ExtExport::Decl, mname.to_string()));
                    }
                }
                Unit::Def(def) if !def.local => {
                    out.entry(name_str(def.name).to_string())
                        .or_insert_with(|| (ExtExport::Def, mname.to_string()));
                }
                Unit::Instance(inst) if !inst.local => {
                    if let Some(iname) = inst.name {
                        out.entry(name_str(iname).to_string())
                            .or_insert_with(|| (ExtExport::Inst, mname.to_string()));
                    } else {
                        let target = name_str(inst.module).to_string();
                        let sub = exports_of(&target, by_name, stdlib, cache, visiting, refused);
                        for (sym, (kind, origin)) in sub {
                            if matches!(kind, ExtExport::Def | ExtExport::Fact) {
                                out.entry(sym).or_insert((kind, origin));
                            }
                        }
                    }
                }
                Unit::Assume { name: Some(nm), .. } | Unit::Theorem { name: Some(nm), .. } => {
                    out.entry(name_str(*nm).to_string())
                        .or_insert_with(|| (ExtExport::Fact, mname.to_string()));
                }
                _ => {}
            }
        }

        visiting.remove(mname);
        cache.insert(mname.to_string(), out.clone());
        out
    }

    let mut cache = BTreeMap::new();
    let mut visiting = BTreeSet::new();
    for (_, module) in parsed_users {
        let mname = name_str(module.name).to_string();
        exports_of(
            &mname,
            &by_name,
            &stdlib_exports,
            &mut cache,
            &mut visiting,
            refused,
        );
    }
}

/// What `tla` refuses in `spec` and the modules it loads from its
/// directory, each with where it is. A file that does not lex or parse is
/// left to the checker, which reports the parse error as TLC does.
fn unsupported(
    spec: &Path,
    roles: &Roles,
    multi_worker: Option<&str>,
    cfg_path: &Path,
    cfg_words: &[(usize, String)],
    cfg_names: &BTreeSet<String>,
    cfg_used: &[(String, String)],
) -> (Vec<String>, bool) {
    let dir = spec.parent().unwrap_or(Path::new(""));
    let native_pairs: BTreeSet<(&'static str, &'static str)> =
        everystate::stdlib::native_overrides().into_iter().collect();
    let native_modules: BTreeSet<&'static str> = native_pairs.iter().map(|(m, _)| *m).collect();
    let compared_pairs: BTreeSet<(&'static str, &'static str)> = LIBRARY
        .iter()
        .flat_map(|(m, ops)| ops.iter().map(move |op| (*m, *op)))
        .collect();
    let java_only_pairs: BTreeSet<(&'static str, &'static str)> =
        JAVA_ONLY_LIBRARY_OPS.iter().copied().collect();
    let external_effect_pairs: BTreeSet<(&'static str, &'static str)> =
        EXTERNAL_EFFECT_LIBRARY_OPS.iter().copied().collect();

    let mut refused = Vec::new();
    // TLC reads a module from the spec's directory before its own, also the
    // standard modules its own trace module (`_TLCTrace` -> `TLCExt`,
    // `Sequences`, ...) loads, whatever the spec extends; the checker always
    // uses the ones it implements.
    for name in BUILT_IN.iter().copied().chain(["TLCExt", "_TLCTrace"]) {
        let file = dir.join(format!("{name}.tla"));
        if file.is_file() {
            refused.push(format!(
                "the file {} next to the spec: TLC loads it in place of its standard module {name}, the checker does not",
                file.display()
            ));
        }
    }
    let mut graph = UserGraph::default();
    let mut used_names: Vec<(String, String)> = Vec::new();
    let mut written: BTreeMap<String, usize> = Default::default();
    let mut parsed_users: Vec<(PathBuf, ModuleNode)> = Vec::new();
    let mut parsed_libs: BTreeMap<String, ModuleNode> = BTreeMap::new();
    // a file that does not parse: the checker stops there, as TLC
    let mut unparsed = false;
    let mut lib_defs: BTreeMap<String, Vec<(String, Vec<String>)>> = Default::default();
    let mut mods = ModuleState {
        dir,
        native_modules: &native_modules,
        seen_user: BTreeSet::new(),
        loaded_lib: BTreeMap::new(),
        lib_queue: Vec::new(),
        user_queue: vec![spec.to_path_buf()],
    };

    while !mods.user_queue.is_empty() || !mods.lib_queue.is_empty() {
        while let Some(file) = mods.user_queue.pop() {
            let Some(text) = read(&file, &mut refused) else {
                continue;
            };
            let Ok(all_toks) = lex(&text, "", false) else {
                continue;
            };
            // TLC 1.7.4 reads the first module of a file and ignores what
            // follows its end; the checker also loads a module written after.
            let first_end = first_module_end(&all_toks);
            if let Some(second_line) = first_end
                .checked_sub(1)
                .and_then(|i| all_toks.get(i))
                .filter(|t| t.t == T::End)
                .and_then(|end_tok| second_module_line(&text, end_tok.line))
            {
                refused.push(format!(
                    "a module after the end of the first ({}:{}): TLC 1.7.4 ignores what follows the first module's ====",
                    file.display(),
                    second_line
                ));
            }
            let toks = &all_toks[..first_end];
            let at = |t: &Tok| format!("{}:{}", file.display(), t.line);
            if uses_unicode(&text, toks) {
                refused.push(format!(
                    "Unicode operators or names ({}): TLC 1.7.4 reads only ASCII",
                    file.display()
                ));
            }
            // Modules this file declares (`---- MODULE Name ----` past the
            // first): one may be extended when no file of that name exists.
            let inner: BTreeSet<&str> = toks
                .windows(3)
                .filter(|w| {
                    w[0].t == T::Sep && w[1].t == T::Kw && &*w[1].v == "MODULE" && w[2].t == T::Id
                })
                .map(|w| &*w[2].v)
                .collect();
            for (n, w) in toks
                .windows(3)
                .filter(|w| {
                    w[0].t == T::Sep && w[1].t == T::Kw && &*w[1].v == "MODULE" && w[2].t == T::Id
                })
                .enumerate()
            {
                let name = &*w[2].v;
                if n > 0 {
                    // The checker looks for a module in the spec's
                    // directory, then among the ones it embeds, and only
                    // then inside the files it read; TLC does not.
                    refused.push(format!(
                        "the module {name} written inside another ({}): the checker and TLC do not find such a module the same way",
                        at(&w[2])
                    ));
                } else if has_own_code(name, &native_modules) {
                    refused.push(format!(
                        "a spec's module named {name} ({}): the checker or TLC has its own code for a module of that name",
                        at(&w[2])
                    ));
                }
            }
            let mut used_mods: Vec<&Tok> = Vec::new();
            for (i, t) in toks.iter().enumerate() {
                let next = |k: usize| toks.get(i + k);
                if t.t == T::Id {
                    *written.entry(t.v.to_string()).or_default() += 1;
                }
                match (t.t, &*t.v) {
                    (T::Kw, "EXTENDS") => {
                        let mut j = i + 1;
                        while let Some(m) = toks.get(j).filter(|m| m.t == T::Id) {
                            used_mods.push(m);
                            match toks.get(j + 1) {
                                Some(c) if &*c.v == "," => j += 2,
                                _ => break,
                            }
                        }
                    }
                    (T::Kw, "INSTANCE") => used_mods.extend(next(1).filter(|m| m.t == T::Id)),
                    (T::Id, op) => {
                        if let Some((_, why)) = RANDOM.iter().find(|(r, _)| *r == op) {
                            refused.push(format!("the operator {op} ({}): {why}", at(t)));
                        }
                    }
                    (T::Num, n) => {
                        if let Some(why) = bad_number(n) {
                            refused.push(format!("the number {n} ({}): {why}", at(t)));
                        }
                    }
                    _ => {}
                }
            }
            for m in used_mods {
                mods.classify(&m.v, &at(m), &inner, &mut refused);
            }
            match parse_module(&text, "") {
                Ok(module) => parsed_users.push((file, module)),
                Err(_) => unparsed = true,
            }
        }
        while let Some(mod_name) = mods.lib_queue.pop() {
            let Some((_, src)) = everystate::bundled::BUNDLED
                .iter()
                .find(|(n, _)| *n == mod_name)
            else {
                continue;
            };
            let Ok(module) = parse_module(src, &mod_name) else {
                continue;
            };
            let mut refs = Vec::new();
            index_library_module(&module, &mod_name, &mut refs, &mut lib_defs);
            parsed_libs.insert(mod_name.clone(), module);
            let where_at = mods.loaded_lib[&mod_name].clone();
            let empty = BTreeSet::new();
            for r in refs {
                mods.classify(&r, &where_at, &empty, &mut refused);
            }
        }
    }

    let mut named_theorems: BTreeSet<String> = BTreeSet::new();
    // A root spec named `TransitiveClosure` triggers TLC's built-in Java
    // override `tlc2.module.TransitiveClosure.Warshall` whenever `Warshall`
    // appears anywhere in the root spec or its loaded user modules (e.g.
    // inherited via EXTENDS or INSTANCE).
    if let Some((root_file, root_mod)) = parsed_users.first()
        && &*name_str(root_mod.name) == "TransitiveClosure"
        && written.contains_key("Warshall")
    {
        refused.push(format!(
            "a spec's module named TransitiveClosure ({}:1): the checker or TLC has its own code for a module of that name",
            root_file.display()
        ));
    }
    check_extends_conflicts(&parsed_users, &parsed_libs, &mut refused);

    let mod_index = build_user_mod_index(&parsed_users);
    // Pre-populate top-level named `INSTANCE` targets before walking any module
    // so `S!Op` and chained `S!T!Op` resolve regardless of module walk order.
    for (idx, (_, module)) in parsed_users.iter().enumerate() {
        let mname = name_str(module.name).to_string();
        let in_ext = mod_index.extends_mods.contains(&mname);
        for unit in &module.units {
            if let Unit::Instance(inst) = unit
                && let Some(iname) = inst.name
            {
                let tmod = name_str(inst.module).to_string();
                if mod_index.names.contains(&tmod) {
                    let raw = name_str(iname).to_string();
                    let key = if idx != 0 && inst.local {
                        format!("$local#{mname}!{raw}")
                    } else if !in_ext {
                        format!("$mod#{mname}!{raw}")
                    } else {
                        raw
                    };
                    graph.inst_targets.insert(key, tmod);
                }
            }
        }
    }
    for (idx, (file, module)) in parsed_users.iter().enumerate() {
        let mname = name_str(module.name).to_string();
        walk_user_module(
            module,
            true,
            idx == 0,
            mod_index.extends_mods.contains(&mname),
            file,
            &written,
            cfg_names,
            &mod_index,
            &mut named_theorems,
            &mut used_names,
            &mut graph,
        );
    }
    for (line, word) in cfg_words {
        if named_theorems.contains(word) {
            refused.push(format!(
                "the theorem {word} named in the configuration ({}:{line}): TLC takes only definitions",
                cfg_path.display()
            ));
        }
    }

    if let Some(alias) = &roles.alias
        && !unparsed
        && !alias_is_a_plain_record(alias, &parsed_users)
    {
        refused.push(format!(
            "the ALIAS {alias} ({}): tla runs an alias only when the spec defines it, without parameters, as a record written [field |-> ...] with no field starting with _",
            cfg_path.display()
        ));
    }

    let role_map = propagate_roles(&graph, roles, unparsed);
    let uses_tlc_config = graph.tlc_uses.iter().any(|u| {
        matches!(u.kind, TlcUseKind::ConfigDet | TlcUseKind::ConfigWorker)
            && role_map
                .get(&u.owner)
                .is_some_and(|(ur, pr)| (ur | pr) != 0)
    });
    let uses_tlc_180 = !mods.loaded_lib.is_empty()
        || roles.alias.is_some()
        || roles.has_postcondition
        || uses_tlc_config;

    let mut mutated_regs: BTreeSet<i64> = BTreeSet::new();
    for u in &graph.tlc_uses {
        if let TlcUseKind::RegSet(reg) = u.kind
            && let Some(&(ur, pr)) = role_map.get(&u.owner)
            && ((ur | pr) & role::SEARCH) != 0
        {
            mutated_regs.insert(reg);
        }
    }

    for u in &graph.tlc_uses {
        let Some(&(ur, pr)) = role_map.get(&u.owner) else {
            continue;
        };
        let all_r = ur | pr;
        if all_r == 0 {
            continue;
        }
        let is_primed = u.primed || pr != 0;
        let at = &u.at;
        match &u.kind {
            TlcUseKind::ConfigDet => {
                if (all_r & (role::SYMMETRY | role::UNKNOWN)) != 0 {
                    refused.push(format!(
                        "TLCGet(\"config\") ({at}): cannot be evaluated in SYMMETRY or an unknown configuration position"
                    ));
                }
            }
            TlcUseKind::ConfigWorker => {
                if (all_r & (role::SYMMETRY | role::UNKNOWN)) != 0 {
                    refused.push(format!(
                        "TLCGet(\"config\") ({at}): cannot be evaluated in SYMMETRY or an unknown configuration position"
                    ));
                } else if multi_worker == Some("auto") {
                    refused.push(format!(
                        "TLCGet(\"config\").worker ({at}) with -workers auto: Java and Rust can report different core counts inside containers; pass an explicit -workers N"
                    ));
                }
            }
            TlcUseKind::ConfigOther => refused.push(format!(
                "TLCGet(\"config\") ({at}): only the deterministic fields mode, deadlock and worker have been compared with TLC 1.8.0 (seed, fingerprint and install differ between runs or machines)"
            )),
            TlcUseKind::Other(nm) => refused.push(format!(
                "{nm} ({at}): only TLCGet(\"distinct\"), TLCGet(\"level\"), TLCGet(\"config\").mode/deadlock/worker, and integer registers have been compared with TLC"
            )),
            TlcUseKind::Distinct => {
                if (all_r & !(role::INVARIANT | role::POSTCONDITION)) != 0 {
                    refused.push(format!(
                        "TLCGet(\"distinct\") ({at}): it runs as on TLC only in an INVARIANT or POSTCONDITION, used nowhere else; TLC evaluates actions again to rebuild a counterexample"
                    ));
                } else if let Some(w) = multi_worker
                    && (all_r & role::INVARIANT) != 0
                {
                    refused.push(format!(
                        "TLCGet(\"distinct\") ({at}) with -workers {w}: TLC explores states concurrently across workers, so distinct counts during search can differ from one worker"
                    ));
                }
            }
            TlcUseKind::Level => {
                if (all_r & role::CONST_SUBST) != 0 {
                    refused.push(format!(
                        "TLCGet(\"level\") ({at}): cannot be evaluated inside a CONSTANT substitution (TLC evaluates CONSTANT substitutions once during setup)"
                    ));
                } else if let Some(w) = multi_worker
                    && (all_r & role::SEARCH) != 0
                {
                    refused.push(format!(
                        "TLCGet(\"level\") ({at}) with -workers {w}: TLC workers explore levels concurrently, so discovery levels can differ from one worker"
                    ));
                } else {
                    let ok = if uses_tlc_180 {
                        (all_r & (role::SYMMETRY | role::UNKNOWN)) == 0
                    } else {
                        !is_primed
                            && (all_r
                                & !(role::ASSUME
                                    | role::INIT
                                    | role::NEXT
                                    | role::SPEC
                                    | role::ACTION_CONSTRAINT))
                                == 0
                            && (!roles.has_properties
                                || (all_r & (role::NEXT | role::SPEC | role::ACTION_CONSTRAINT))
                                    == 0)
                    };
                    if !ok {
                        refused.push(format!(
                            "TLCGet(\"level\") ({at}): TLC 1.7.4 and TLC 1.8.0 give different levels here (plain specs follow TLC 1.7.4; specs using library modules, ALIAS, POSTCONDITION, or TLCGet(\"config\") follow TLC 1.8.0)"
                        ));
                    }
                }
            }
            TlcUseKind::RegGet(reg) | TlcUseKind::RegSet(reg) => {
                if (all_r & role::CONST_SUBST) != 0 {
                    refused.push(format!(
                        "a TLC register ({at}): cannot be used inside a CONSTANT substitution (TLC evaluates CONSTANT substitutions once during setup)"
                    ));
                } else if mutated_regs.contains(reg) {
                    if let Some(w) = multi_worker {
                        refused.push(format!(
                            "a TLC register ({at}) with -workers {w}: TLC keeps registers per worker, so multi-worker runs can diverge from one worker"
                        ));
                    }
                    if (all_r
                        & !(role::ASSUME
                            | role::INVARIANT
                            | role::CONSTRAINT
                            | role::ACTION_CONSTRAINT
                            | role::POSTCONDITION))
                        != 0
                    {
                        refused.push(format!(
                            "a TLC register ({at}): TLC evaluates Init, Next and VIEW again to rebuild a counterexample and can fail when a register was mutated during search"
                        ));
                    }
                } else if (all_r & (role::SYMMETRY | role::UNKNOWN)) != 0 {
                    refused.push(format!(
                        "a TLC register ({at}): could not determine how the register is reached from the configuration, or it is used in SYMMETRY"
                    ));
                }
            }
        }
    }

    // A2: walk from every name the user's evaluated units or configuration
    // mention through the loaded embedded library modules.
    if !lib_defs.is_empty() {
        struct Work {
            name: String,
            origin: String,
            through: Option<String>,
        }
        let mut work: VecDeque<Work> = VecDeque::new();
        for (name, origin) in used_names.into_iter().chain(cfg_used.iter().cloned()) {
            work.push_back(Work {
                name,
                origin,
                through: None,
            });
        }
        let mut expanded: BTreeSet<(String, String)> = BTreeSet::new();
        let mut reported: BTreeSet<(String, String)> = BTreeSet::new();
        while let Some(item) = work.pop_front() {
            let Some(defs) = lib_defs.get(&item.name) else {
                continue;
            };
            for (module, callees) in defs {
                let pair = (module.as_str(), item.name.as_str());
                if external_effect_pairs.contains(&pair) {
                    if reported.insert((module.clone(), item.name.clone())) {
                        let via = match &item.through {
                            Some(first) => format!(" (through {first})"),
                            None => String::new(),
                        };
                        refused.push(format!(
                            "the operator {} of the module {} ({}): it reads or writes outside the run (files, environment, or processes){via}",
                            item.name, module, item.origin
                        ));
                    }
                } else if java_only_pairs.contains(&pair) {
                    if reported.insert((module.clone(), item.name.clone())) {
                        let via = match &item.through {
                            Some(first) => format!(" (through {first})"),
                            None => String::new(),
                        };
                        refused.push(format!(
                            "the operator {} of the module {} ({}): TLC replaces it with Java code the checker does not have{via}",
                            item.name, module, item.origin
                        ));
                    }
                } else if native_pairs.contains(&pair) {
                    if compared_pairs.contains(&pair) {
                        continue;
                    }
                    if reported.insert((module.clone(), item.name.clone())) {
                        let via = match &item.through {
                            Some(first) => format!(" (through {first})"),
                            None => String::new(),
                        };
                        refused.push(format!(
                            "the operator {} of the module {} ({}): the checker replaces it with code not compared with TLC{via}",
                            item.name, module, item.origin
                        ));
                    }
                } else if expanded.insert((module.clone(), item.name.clone())) {
                    let through = item.through.clone().or_else(|| Some(item.name.clone()));
                    for callee in callees {
                        work.push_back(Work {
                            name: callee.clone(),
                            origin: item.origin.clone(),
                            through: through.clone(),
                        });
                    }
                }
            }
        }
    }

    (refused, uses_tlc_180)
}

/// everystate's exit status as a process's; none is outside 0..=255.
fn status(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(exit::ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn parse(a: &[String]) -> Result<Vec<String>, (u8, String)> {
        parse_args(a).map(|p| p.argv)
    }

    #[test]
    fn parse_args_tracks_option_values_not_flat_argv_positions() {
        let p = parse_args(&args("-workers 4 -config -workers Spec.tla")).expect("parses");
        assert_eq!(p.config.as_deref(), Some("-workers"));
        assert_eq!(p.multi_worker.as_deref(), Some("4"));
        let p2 = parse_args(&args("-workers 4 -workers 1 Spec.tla")).expect("parses");
        assert_eq!(p2.multi_worker, None);
    }

    #[test]
    fn passes_the_supported_options_and_names_the_spec_with_its_extension() {
        assert_eq!(
            parse(&args(
                "Spec -config M.cfg -deadlock -workers 4 -cleanup -metadir m"
            )),
            Ok(args("-config M.cfg -deadlock -workers 4 Spec.tla"))
        );
    }

    #[test]
    fn refuses_any_other_option_by_name() {
        for opt in [
            "-simulate",
            "-continue",
            "-dfid",
            "-view",
            "-tool",
            "-dump",
            "-fp",
        ] {
            let (code, text) = parse(&args(&format!("Spec.tla {opt}"))).unwrap_err();
            assert_eq!(code, exit::ERROR, "{opt}");
            assert!(
                text.contains(&format!("unsupported: the TLC option {opt} ")),
                "{text}"
            );
        }
    }

    #[test]
    fn a_spec_named_like_a_subcommand_is_still_a_spec() {
        assert_eq!(
            parse(&args("conform -deadlock")),
            Ok(args("-deadlock conform.tla"))
        );
    }

    #[test]
    fn library_and_native_override_tables_match_the_checker_and_tlc() {
        let native: BTreeSet<(&str, &str)> =
            everystate::stdlib::native_overrides().into_iter().collect();
        let library_mods: BTreeSet<&str> = LIBRARY.iter().map(|(m, _)| *m).collect();
        let bundled_mods: BTreeSet<&str> = everystate::bundled::BUNDLED
            .iter()
            .map(|(m, _)| *m)
            .collect();

        // Every bundled module is in LIBRARY and the reverse, and parses cleanly.
        assert_eq!(library_mods, bundled_mods);
        let mut bundled_defs: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (name, src) in everystate::bundled::BUNDLED {
            let module = parse_module(src, name)
                .unwrap_or_else(|e| panic!("bundled {name} failed to parse: {e:?}"));
            let mut refs = Vec::new();
            let mut defs = BTreeMap::new();
            index_library_module(&module, name, &mut refs, &mut defs);
            bundled_defs.insert(name, defs.into_keys().collect());
        }

        // Every pair in LIBRARY's compared lists is a native override of that module
        // and is not in JAVA_ONLY_LIBRARY_OPS or EXTERNAL_EFFECT_LIBRARY_OPS.
        let mut compared_set: BTreeSet<(&str, &str)> = BTreeSet::new();
        for (module, ops) in LIBRARY {
            for op in *ops {
                assert!(
                    native.contains(&(module, op)),
                    "({module}, {op}) in LIBRARY is not a native override"
                );
                assert!(
                    compared_set.insert((module, op)),
                    "({module}, {op}) listed twice in LIBRARY"
                );
            }
        }
        let java_only_set: BTreeSet<(&str, &str)> = JAVA_ONLY_LIBRARY_OPS.iter().copied().collect();
        for &(module, op) in JAVA_ONLY_LIBRARY_OPS {
            assert!(
                library_mods.contains(module),
                "({module}, {op}) in JAVA_ONLY_LIBRARY_OPS is not in LIBRARY"
            );
            assert!(
                !native.contains(&(module, op)),
                "({module}, {op}) in JAVA_ONLY_LIBRARY_OPS has a native override"
            );
            assert!(
                !compared_set.contains(&(module, op)),
                "({module}, {op}) in JAVA_ONLY_LIBRARY_OPS is also in LIBRARY compared ops"
            );
            assert!(
                bundled_defs[module].contains(op),
                "({module}, {op}) in JAVA_ONLY_LIBRARY_OPS is not defined in bundled {module}"
            );
        }
        for &(module, op) in EXTERNAL_EFFECT_LIBRARY_OPS {
            assert!(
                library_mods.contains(module),
                "({module}, {op}) in EXTERNAL_EFFECT_LIBRARY_OPS is not in LIBRARY"
            );
            assert!(
                native.contains(&(module, op)),
                "({module}, {op}) in EXTERNAL_EFFECT_LIBRARY_OPS is not a native override"
            );
            assert!(
                !compared_set.contains(&(module, op)),
                "({module}, {op}) in EXTERNAL_EFFECT_LIBRARY_OPS is also in LIBRARY compared ops"
            );
            assert!(
                bundled_defs[module].contains(op),
                "({module}, {op}) in EXTERNAL_EFFECT_LIBRARY_OPS is not defined in bundled {module}"
            );
        }

        // Every module with a native override is in LIBRARY or NATIVE_COMMUNITY (not both).
        for (module, _) in &native {
            let in_lib = library_mods.contains(module);
            let in_refused = NATIVE_COMMUNITY.contains(module);
            assert!(
                in_lib ^ in_refused,
                "{module} has native overrides: in_lib={in_lib}, in_refused={in_refused}"
            );
        }

        // Every built-in module the checker implements is either run or refused.
        let stdlib = include_str!("../../everystate/src/stdlib.rs");
        for new in stdlib.split("MB::new(\"").skip(1) {
            let module = new.split('"').next().unwrap_or_default();
            assert!(
                module == "<builtin>"
                    || BUILT_IN.contains(&module)
                    || NOT_IN_TLC.iter().any(|(n, _)| *n == module),
                "the checker implements the module {module}, which tla neither runs nor refuses"
            );
        }

        // Every Java override in the pinned CommunityModules jar for the
        // embedded modules is either overridden natively by the checker or
        // refused by name in JAVA_ONLY_LIBRARY_OPS.
        let java_overrides: &[(&str, &[&str])] = &[
            (
                "Functions",
                &[
                    "IsInjective",
                    "AntiFunction",
                    "FoldFunction",
                    "FoldFunctionOnSet",
                ],
            ),
            ("FiniteSetsExt", &["Quantify", "kSubset", "FoldSet"]),
            (
                "SequencesExt",
                &[
                    "SetToSeq",
                    "SetToSeqs",
                    "Contains",
                    "LongestCommonPrefix",
                    "FoldSeq",
                    "FoldLeft",
                    "FoldRight",
                    "FoldLeftDomain",
                    "FoldRightDomain",
                    "IsPrefix",
                    "SelectInSeq",
                    "SelectInSubSeq",
                    "SelectLastInSeq",
                    "SelectLastInSubSeq",
                    "RemoveFirst",
                    "RemoveFirstMatch",
                    "Suffixes",
                    "AllSubSeqs",
                    "ReplaceFirstSubSeq",
                    "ReplaceAllSubSeqs",
                ],
            ),
            (
                "UndirectedGraphs",
                &["SimplePath", "AreConnectedIn", "ConnectedComponents"],
            ),
            ("Bitwise", &["And", "Or", "Xor", "Not", "shiftR"]),
            ("BagsExt", &["FoldBag"]),
            (
                "Graphs",
                &["SimplePath", "AreConnectedIn", "IsStronglyConnected"],
            ),
            ("Combinatorics", &["factorial", "choose"]),
            ("DyadicRationals", &["Reduce"]),
            ("VectorClocks", &["CausalOrder"]),
            ("Statistics", &["ChiSquare"]),
            (
                "SVG",
                &[
                    "SVGElemToString",
                    "NodeOfRingNetwork",
                    "NodesOfDirectedMultiGraph",
                    "PointOnLine",
                ],
            ),
            (
                "IOUtils",
                &[
                    "IODeserialize",
                    "IOSerialize",
                    "Serialize",
                    "Deserialize",
                    "atoi",
                    "IOEnv",
                    "IOExec",
                    "IOEnvExec",
                    "IOExecTemplate",
                    "IOEnvExecTemplate",
                ],
            ),
        ];
        for (module, ops) in java_overrides {
            for op in *ops {
                assert!(
                    native.contains(&(module, op)) || java_only_set.contains(&(module, op)),
                    "TLC Java override ({module}, {op}) is missing from everystate native_overrides() and JAVA_ONLY_LIBRARY_OPS"
                );
            }
        }

        // Every module the jar has Java for (the classes its
        // `tlc2/overrides/TLCOverrides` lists) is embedded or refused by
        // name: TLC applies them to any module of that name.
        for module in [
            "BagsExt",
            "Bitwise",
            "CBOR",
            "CSV",
            "Combinatorics",
            "DyadicRationals",
            "FiniteSetsExt",
            "Functions",
            "GraphViz",
            "Graphs",
            "IOUtils",
            "Json",
            "SVG",
            "SequencesExt",
            "Statistics",
            "UndirectedGraphs",
            "VectorClocks",
        ] {
            assert!(
                library_mods.contains(module)
                    || NATIVE_COMMUNITY.contains(&module)
                    || JAVA_COMMUNITY.contains(&module),
                "TLC has Java code for the module {module}, which tla neither embeds nor refuses"
            );
        }

        // Every module TLC itself has built-in Java code for (`tlc2.module.*`
        // in `BuiltInModuleHelper` and `TLCBuiltInOverrides`) is built-in,
        // refused by name, or only overrides a built-in global (`Strings` ->
        // `STRING`, which SANY and the checker reject as already defined).
        for module in [
            "AnySet",
            "Bags",
            "FiniteSets",
            "Integers",
            "Json",
            "Naturals",
            "Randomization",
            "Sequences",
            "Strings",
            "TLC",
            "TLCExt",
            "TransitiveClosure",
            "_JsonTrace",
            "_Possible",
            "_TLCTrace",
        ] {
            assert!(
                module == "Strings"
                    || BUILT_IN.contains(&module)
                    || NOT_IN_TLC.iter().any(|(n, _)| *n == module)
                    || NATIVE_COMMUNITY.contains(&module)
                    || JAVA_TLC.contains(&module),
                "TLC has built-in Java code for the module {module}, which tla neither implements nor refuses"
            );
        }
    }

    #[test]
    fn configuration_words_skip_comments_and_strings_and_split_at_symbols() {
        let words = config_words(
            "INIT Init \\* ALIAS A\n(* ALIAS (* x *)\n B *) CONSTANT S = \"(* ALIAS\"\nC = {1}ALIAS A",
        );
        let words: Vec<(usize, &str)> = words.iter().map(|(l, w)| (*l, w.as_str())).collect();
        assert_eq!(
            words,
            [
                (1, "INIT"),
                (1, "Init"),
                (3, "CONSTANT"),
                (3, "S"),
                (4, "C"),
                (4, "1"),
                (4, "ALIAS"),
                (4, "A")
            ]
        );
        let words = config_words("N = 1.5 M = {1}");
        let words: Vec<&str> = words.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(words, ["N", "1.5", "M", "1"]);
    }

    #[test]
    fn unicode_counts_in_tokens_only() {
        let uses = |src: &str| {
            let toks = lex(src, "", false).expect("lexes");
            let end = first_module_end(&toks);
            uses_unicode(src, &toks[..end])
        };
        assert!(!uses("---- MODULE M ----\n\\* café\nX == \"ü\"\n===="));
        assert!(!uses("---- MODULE M ----\nX == 1\n====\nSection 1.3 ≥ 2"));
        assert!(uses("---- MODULE M ----\nX ≜ 1\n===="));
        assert!(uses("---- MODULE M ----\nX == 1 ∧ 2\n===="));
    }

    #[test]
    fn a_missing_spec_or_value_is_a_usage_error() {
        assert_eq!(parse(&args("-deadlock")).unwrap_err().0, exit::USAGE);
        assert_eq!(parse(&args("Spec -config")).unwrap_err().0, exit::USAGE);
        assert_eq!(parse(&args("A B")).unwrap_err().0, exit::USAGE);
    }
}
