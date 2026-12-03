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

use everystate::ast::{Bound, E, InstNode, LetDef, ModuleNode, Node, SelK, Unit};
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

/// The command line `everystate::cli::run_cli` gets, or the exit status to
/// stop with and what to print.
fn parse(args: &[String]) -> Result<Vec<String>, (u8, String)> {
    let usage = |msg: String| (exit::USAGE, format!("Error: {msg}\n{USAGE}"));
    let mut out: Vec<String> = Vec::new();
    let mut spec: Option<String> = None;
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
            "-config" | "-workers" => {
                out.push(a.to_string());
                out.push(value(i)?);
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
    Ok(out)
}

/// Runs `anabasis tla` with `args` (what follows `tla`) and returns its exit
/// status.
pub fn run(args: &[String]) -> u8 {
    let argv = match parse(args) {
        Ok(argv) => argv,
        Err((code, text)) => {
            print!("{text}");
            return code;
        }
    };
    let spec = Path::new(argv.last().expect("parse names the spec last"));
    // The checker, as TLC, reads the last `-config`.
    let config = argv
        .iter()
        .rposition(|a| a == "-config")
        .map(|i| argv[i + 1].as_str());
    // Run the pre-check on a separate thread so parsing modules and the
    // configuration does not intern strings into the checker's own string
    // table before `run_cli` starts (string ids decide value order).
    let (refused, uses_tlc_180) = std::thread::scope(|s| {
        s.spawn(|| check_unsupported(spec, config))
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
    // Specs that load an embedded library module or use ALIAS are compared
    // against TLC 1.8.0 + library (TLC 1.7.4 does not run them); plain specs
    // follow TLC 1.7.4's string interning order (#156).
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

fn check_unsupported(spec: &Path, config: Option<&str>) -> (Vec<String>, bool) {
    let cfg_path = config_file(spec, config);
    let mut cfg_read_refused = Vec::new();
    let cfg_text = read(&cfg_path, &mut cfg_read_refused);
    let cfg_words = cfg_text.as_deref().map(config_words).unwrap_or_default();
    let cfg = cfg_text
        .as_deref()
        .and_then(|text| everystate::cfg::parse_config(text).ok());

    let mut roles = Roles::default();
    if let Some(c) = &cfg {
        roles.invariants.extend(c.invariants.iter().cloned());
        roles.constraints.extend(c.constraints.iter().cloned());
        roles
            .action_constraints
            .extend(c.action_constraints.iter().cloned());
        roles.alias = c.alias.clone();
        for name in c
            .init
            .iter()
            .chain(c.next.iter())
            .chain(c.spec.iter())
            .chain(c.properties.iter())
            .chain(c.view.iter())
            .chain(c.alias.iter())
            .chain(c.symmetry.iter())
            .chain(c.postconditions.iter())
            .chain(c.possible.iter())
            .chain(c.constants.iter().filter_map(|d| d.subst.as_ref()))
        {
            roles.other.insert(name.clone());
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

    let (mut refused, uses_tlc_180) =
        unsupported(spec, &roles, &cfg_path, &cfg_words, &cfg_names, &cfg_used);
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
    ("Functions", &["Range", "AntiFunction", "FoldFunctionOnSet"]),
    ("FiniteSetsExt", &["Max", "Min"]),
    ("SequencesExt", &["IsPrefix"]),
    ("UndirectedGraphs", &["ConnectedComponents"]),
    ("Bitwise", &["And", "Or", "Xor"]),
];

/// CommunityModules modules with native overrides that are not embedded:
/// refused even with the module's file next to the spec.
const NATIVE_COMMUNITY: &[&str] = &[
    "CSV",
    "Combinatorics",
    "DyadicRationals",
    "Graphs",
    "IOUtils",
    "Json",
    "SVG",
    "Statistics",
    "VectorClocks",
];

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
    (
        "POSTCONDITION",
        "TLC 1.8.0 reads it and the checker answers differently (a constant postcondition, a liveness violation)",
    ),
    (
        "POSTCONDITIONS",
        "TLC 1.8.0 reads it and the checker answers differently (a constant postcondition, a liveness violation)",
    ),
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
                "{word} named in the configuration ({at}): only TLCGet(\"distinct\") and the integer registers written in the spec have been compared with TLC"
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

/// The definitions the configuration names in each role.
#[derive(Default)]
struct Roles {
    invariants: BTreeSet<String>,
    constraints: BTreeSet<String>,
    action_constraints: BTreeSet<String>,
    other: BTreeSet<String>,
    alias: Option<String>,
}

/// Where `TLCGet` and `TLCSet` run as on TLC: TLC rebuilds a counterexample
/// by evaluating the actions again from the initial state, where `TLCGet` or
/// `TLCSet` can give another value (TLC then fails: "Failed to recover the
/// initial state from its fingerprint"), so they may not reach an action.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Distinct,
    Register,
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

/// Collects every applied name and `TLCGet`/`TLCSet` use in an evaluated
/// expression of a user file.
fn collect_user_expr(
    root: &Node,
    enclosing: &str,
    file: &Path,
    used_names: &mut Vec<(String, String)>,
    tlc_uses: &mut Vec<(Use, String, String)>,
    refused: &mut Vec<String>,
) {
    visit_expr(
        root,
        &mut |node| {
            let E::App {
                name, args, sel, ..
            } = &node.e
            else {
                return;
            };
            let at = format!("{}:{}", file.display(), node.loc[0]);
            let nm = name_str(*name);
            used_names.push((nm.to_string(), at.clone()));
            if let Some(sels) = sel {
                for s in sels {
                    if let SelK::Name(n) = s.k {
                        let part = name_str(n);
                        used_names.push((part.to_string(), at.clone()));
                        if matches!(&*part, "TLCGet" | "TLCSet") {
                            refused.push(format!(
                                "{part} ({at}): only TLCGet(\"distinct\") and integer registers have been compared with TLC"
                            ));
                        }
                    }
                }
            } else {
                if &*nm != "!!" && nm.contains('!') {
                    for part in nm.split('!') {
                        used_names.push((part.to_string(), at.clone()));
                        if matches!(part, "TLCGet" | "TLCSet") {
                            refused.push(format!(
                                "{part} ({at}): only TLCGet(\"distinct\") and integer registers have been compared with TLC"
                            ));
                        }
                    }
                }
                if matches!(&*nm, "TLCGet" | "TLCSet") {
                    let want_arity = if &*nm == "TLCGet" { 1 } else { 2 };
                    if &*nm == "TLCGet"
                        && args.len() == 1
                        && matches!(&args[0].e, E::Str(s, _) if &**s == "level")
                    {
                        refused.push(format!(
                            "TLCGet(\"level\") ({at}): TLC 1.7.4 and TLC 1.8.0 give different levels, so tla has no single answer to give"
                        ));
                    } else {
                        let kind = if args.len() == want_arity {
                            match &args[0].e {
                                E::Num(_) => Some(Use::Register),
                                E::Str(s, _) if &**s == "distinct" && &*nm == "TLCGet" => {
                                    Some(Use::Distinct)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        match kind {
                            Some(kind) => tlc_uses.push((kind, enclosing.to_string(), at)),
                            None => refused.push(format!(
                                "{nm} ({at}): only TLCGet(\"distinct\") and integer registers have been compared with TLC"
                            )),
                        }
                    }
                }
            }
        },
        &mut |_| {},
    );
}

/// Walks every evaluated unit of `module` and of modules nested in it.
#[allow(clippy::too_many_arguments)]
fn walk_user_module(
    module: &ModuleNode,
    top_level: bool,
    file: &Path,
    written: &BTreeMap<String, usize>,
    cfg_names: &BTreeSet<String>,
    named_theorems: &mut BTreeSet<String>,
    used_names: &mut Vec<(String, String)>,
    tlc_uses: &mut Vec<(Use, String, String)>,
    refused: &mut Vec<String>,
) {
    for unit in &module.units {
        match unit {
            Unit::Variables(_) | Unit::Constants(_) | Unit::Recursive(_) => {}
            Unit::Def(def) => {
                let enclosing = if top_level {
                    name_str(def.name).to_string()
                } else {
                    String::new()
                };
                collect_user_expr(&def.body, &enclosing, file, used_names, tlc_uses, refused);
            }
            Unit::Assume { e, .. } => {
                let enclosing = if top_level { "ASSUME" } else { "" };
                collect_user_expr(e, enclosing, file, used_names, tlc_uses, refused);
            }
            Unit::Instance(inst) => {
                for (_, e) in &inst.substs {
                    collect_user_expr(e, "", file, used_names, tlc_uses, refused);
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
                        collect_user_expr(e, "", file, used_names, tlc_uses, refused);
                    }
                }
            }
            Unit::Module(inner) => {
                walk_user_module(
                    inner,
                    false,
                    file,
                    written,
                    cfg_names,
                    named_theorems,
                    used_names,
                    tlc_uses,
                    refused,
                );
            }
        }
    }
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
            Unit::Variables(_) | Unit::Constants(_) | Unit::Recursive(_) | Unit::Theorem { .. } => {
            }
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

/// What `tla` refuses in `spec` and the modules it loads from its
/// directory, each with where it is. A file that does not lex or parse is
/// left to the checker, which reports the parse error as TLC does.
fn unsupported(
    spec: &Path,
    roles: &Roles,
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
    let mut tlc_uses: Vec<(Use, String, String)> = Vec::new();
    let mut used_names: Vec<(String, String)> = Vec::new();
    let mut written: BTreeMap<String, usize> = Default::default();
    let mut parsed_users: Vec<(PathBuf, ModuleNode)> = Vec::new();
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
    for (file, module) in &parsed_users {
        walk_user_module(
            module,
            true,
            file,
            &written,
            cfg_names,
            &mut named_theorems,
            &mut used_names,
            &mut tlc_uses,
            &mut refused,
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

    for (kind, def, at) in tlc_uses {
        let alone = written.get(&def) == Some(&1) && !roles.other.contains(&def);
        let ok = match kind {
            Use::Distinct => {
                alone
                    && roles.invariants.contains(&def)
                    && !roles.constraints.contains(&def)
                    && !roles.action_constraints.contains(&def)
            }
            Use::Register => {
                def == "ASSUME"
                    || (alone
                        && roles.action_constraints.contains(&def)
                        && !roles.invariants.contains(&def)
                        && !roles.constraints.contains(&def))
            }
        };
        if !ok {
            match kind {
                Use::Distinct => refused.push(format!(
                    "TLCGet(\"distinct\") ({at}): it runs as on TLC 1.7.4 only in a definition that is an INVARIANT, used nowhere else; TLC evaluates actions again to rebuild a counterexample"
                )),
                Use::Register => refused.push(format!(
                    "a TLC register ({at}): it runs as on TLC 1.7.4 only in an ASSUME or a definition that is an ACTION_CONSTRAINT, used nowhere else; TLC evaluates actions again to rebuild a counterexample"
                )),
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
                if native_pairs.contains(&(module.as_str(), item.name.as_str())) {
                    if compared_pairs.contains(&(module.as_str(), item.name.as_str())) {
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

    let uses_tlc_180 = !mods.loaded_lib.is_empty() || roles.alias.is_some();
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
        for (name, src) in everystate::bundled::BUNDLED {
            parse_module(src, name)
                .unwrap_or_else(|e| panic!("bundled {name} failed to parse: {e:?}"));
        }

        // Every pair in LIBRARY's compared lists is a native override of that module.
        for (module, ops) in LIBRARY {
            for op in *ops {
                assert!(
                    native.contains(&(module, op)),
                    "({module}, {op}) in LIBRARY is not a native override"
                );
            }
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
        // embedded modules is also overridden natively by the checker.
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
        ];
        for (module, ops) in java_overrides {
            for op in *ops {
                assert!(
                    native.contains(&(module, op)),
                    "TLC Java override ({module}, {op}) is missing from everystate native_overrides()"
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
