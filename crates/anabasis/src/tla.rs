//! `anabasis tla`: runs a hand-written TLA+ spec on the built-in checker
//! (everystate) with TLC's command line, output and exit codes, so a CI job
//! that runs TLC can run this instead (README, "Replacing TLC in CI").
//!
//! Only the options whose result has been compared with TLC's are accepted;
//! any other is refused as unsupported, by name, instead of being ignored
//! with a warning as everystate's own command line does: a refused run can
//! never be read as a verdict.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use everystate::host::NativeHost;
use everystate::lexer::{T, Tok, lex};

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
    let cfg = std::fs::read_to_string(config_file(spec, config))
        .ok()
        .and_then(|text| everystate::cfg::parse_config(&text).ok());
    let roles = Roles {
        invariants: cfg.iter().flat_map(|c| c.invariants.clone()).collect(),
        action_constraints: cfg
            .iter()
            .flat_map(|c| c.action_constraints.clone())
            .collect(),
    };
    let mut refused = unsupported(spec, &roles);
    refused.extend(unsupported_config(spec, config));
    if !refused.is_empty() {
        for r in refused {
            println!("Error: unsupported: {r}");
        }
        println!(
            "anabasis tla stops here instead of giving a verdict that could differ from TLC's."
        );
        return exit::ERROR;
    }
    status(everystate::cli::run_cli(&argv, Rc::new(NativeHost), &[]))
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

/// Modules whose operators the checker replaces with native code when a
/// spec loads them (the TLA+ CommunityModules): that code has not been
/// compared with TLC's Java overrides, so a spec using them is refused even
/// with the module's file next to it.
const NATIVE_COMMUNITY: &[&str] = &[
    "BagsExt",
    "Bitwise",
    "CSV",
    "Combinatorics",
    "DyadicRationals",
    "FiniteSetsExt",
    "Folds",
    "Functions",
    "Graphs",
    "IOUtils",
    "Json",
    "SVG",
    "SequencesExt",
    "Statistics",
    "UndirectedGraphs",
    "VectorClocks",
];

/// Operators whose value TLC picks at random or from the clock: the states
/// TLC explores, and so its counts, change from run to run.
const RANDOM: &[(&str, &str)] = &[
    ("RandomElement", "TLC picks its element at random"),
    ("JavaTime", "its value is the time of the run"),
];

/// Configuration keywords TLC 1.7.4 does not read (it stops with an
/// exception), which the checker does: a spec using them would get a
/// verdict where TLC gives none.
const NEWER_CONFIG: &[&str] = &[
    "ALIAS",
    "POSTCONDITION",
    "POSTCONDITIONS",
    "_PERIODIC",
    "_POSSIBLE",
    "_RL_REWARD",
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
/// the keywords of [`NEWER_CONFIG`], numbers TLC does not take, and the
/// operators and modules refused in a spec (a configuration can substitute
/// one for a constant). A configuration that cannot be read is left to the
/// checker.
fn unsupported_config(spec: &Path, config: Option<&str>) -> Vec<String> {
    let file = config_file(spec, config);
    let mut refused = Vec::new();
    let Some(text) = read(&file, &mut refused) else {
        return refused;
    };
    for (line, word) in config_words(&text) {
        let at = format!("{}:{line}", file.display());
        if NEWER_CONFIG.contains(&word.as_str()) {
            refused.push(format!(
                "the configuration keyword {word} ({at}): TLC 1.7.4, which tla answers as, does not read it"
            ));
        } else if let Some((_, why)) = RANDOM.iter().find(|(r, _)| *r == word) {
            refused.push(format!("the operator {word} ({at}): {why}"));
        } else if word == "TLCGet" || word == "TLCSet" {
            refused.push(format!(
                "{word} named in the configuration ({at}): only TLCGet(\"distinct\") and the integer registers written in the spec have been compared with TLC 1.7.4"
            ));
        } else if let Some((_, why)) = NOT_IN_TLC.iter().find(|(n, _)| *n == word) {
            refused.push(format!("the module {word} ({at}): {why}"));
        } else if word.starts_with(|c: char| c.is_ascii_digit())
            && let Some(why) = bad_number(&word)
        {
            refused.push(format!("the number {word} ({at}): {why}"));
        }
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

/// The tokens of `text`, strings aside, with every character outside ASCII
/// replaced by a space: when they differ from the tokens of `text`, an
/// operator or a name is written in Unicode, which TLC 1.7.4 does not lex.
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
        Ok(other) => !toks.iter().map(key).eq(other.iter().map(key)),
        Err(_) => true,
    }
}

/// The definitions the configuration names as invariants and as action
/// constraints.
struct Roles {
    invariants: BTreeSet<String>,
    action_constraints: BTreeSet<String>,
}

/// Where `TLCGet` and `TLCSet` run as on TLC 1.7.4: TLC rebuilds a
/// counterexample by evaluating the actions again from the initial state,
/// where `TLCGet` or `TLCSet` can give another value (TLC then fails:
/// "Failed to recover the initial state from its fingerprint"), so they may
/// not reach an action. The models `check` generates use the two forms
/// allowed, which the corpus compares with TLC: `TLCGet("distinct")` in a
/// definition that is an INVARIANT, and integer registers (`TLCGet(1)`,
/// `TLCSet(1, ...)`) in an ASSUME or in a definition that is an
/// ACTION_CONSTRAINT; either definition used nowhere else.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Distinct,
    Register,
}

/// What `tla` refuses in `spec` and the modules it loads from its
/// directory, each with where it is. A file that does not lex is left to
/// the checker, which reports the parse error as TLC does.
fn unsupported(spec: &Path, roles: &Roles) -> Vec<String> {
    let dir = spec.parent().unwrap_or(Path::new(""));
    let mut refused = Vec::new();
    // (use, the definition it is in or "ASSUME", where) of each TLCGet and
    // TLCSet ([`Use`]), and how many times each name is written in all the
    // files read
    let mut uses: Vec<(Use, String, String)> = Vec::new();
    let mut written: std::collections::BTreeMap<String, usize> = Default::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<PathBuf> = vec![spec.to_path_buf()];
    while let Some(file) = queue.pop() {
        let Some(text) = read(&file, &mut refused) else {
            continue;
        };
        let Ok(toks) = lex(&text, "", false) else {
            continue;
        };
        // TLC 1.7.4 reads the first module of a file and ignores what
        // follows its end; the checker also loads a module written after.
        let mut depth = 0usize;
        let mut ended = false;
        for w in toks.windows(2) {
            if w[0].t == T::Sep && w[1].t == T::Kw && &*w[1].v == "MODULE" {
                if ended {
                    refused.push(format!(
                        "a module after the end of the first ({}:{}): TLC 1.7.4 ignores what follows the first module's ====",
                        file.display(),
                        w[0].line
                    ));
                    break;
                }
                depth += 1;
            } else if w[0].t == T::End {
                depth = depth.saturating_sub(1);
                ended |= depth == 0;
            }
        }
        let at = |t: &Tok| format!("{}:{}", file.display(), t.line);
        if uses_unicode(&text, &toks) {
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
        let mut used: Vec<&Tok> = Vec::new();
        let mut def = String::new();
        for (i, t) in toks.iter().enumerate() {
            let next = |k: usize| toks.get(i + k);
            if t.t == T::Id {
                *written.entry(t.v.to_string()).or_default() += 1;
            }
            // the definition (or ASSUME) the token is in: a top-level
            // definition starts at column 1 with `Name ==` or `Name(...) ==`
            if t.col == 1 {
                if t.t == T::Kw && matches!(&*t.v, "ASSUME" | "ASSUMPTION") {
                    def = "ASSUME".into();
                } else if t.t == T::Id
                    && toks[i + 1..]
                        .iter()
                        .take_while(|n| n.line == t.line || n.col > 1)
                        .any(|n| &*n.v == "==")
                {
                    def = t.v.to_string();
                } else {
                    def = String::new();
                }
            }
            match (t.t, &*t.v) {
                (T::Kw, "EXTENDS") => {
                    let mut j = i + 1;
                    while let Some(m) = toks.get(j).filter(|m| m.t == T::Id) {
                        used.push(m);
                        match toks.get(j + 1) {
                            Some(c) if &*c.v == "," => j += 2,
                            _ => break,
                        }
                    }
                }
                (T::Kw, "INSTANCE") => used.extend(next(1).filter(|m| m.t == T::Id)),
                (T::Id, "TLCGet" | "TLCSet") => {
                    let key = next(1).filter(|p| &*p.v == "(").and_then(|_| next(2));
                    let close = if &*t.v == "TLCGet" { ")" } else { "," };
                    let kind = match key {
                        Some(k) if next(3).is_some_and(|c| &*c.v == close) => match k.t {
                            T::Num => Some(Use::Register),
                            T::Str if &*k.v == "distinct" && &*t.v == "TLCGet" => {
                                Some(Use::Distinct)
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    match kind {
                        Some(kind) => uses.push((kind, def.clone(), at(t))),
                        None => refused.push(format!(
                            "{} ({}): only TLCGet(\"distinct\") and integer registers have been compared with TLC 1.7.4",
                            t.v,
                            at(t)
                        )),
                    }
                }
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
        for m in used {
            let name = &*m.v;
            let path = dir.join(format!("{name}.tla"));
            if let Some((_, why)) = NOT_IN_TLC.iter().find(|(n, _)| *n == name) {
                refused.push(format!("the module {name} ({}): {why}", at(m)));
            } else if NATIVE_COMMUNITY.contains(&name) {
                refused.push(format!(
                    "the module {name} ({}), from the TLA+ CommunityModules: the checker replaces its operators with code not compared with TLC",
                    at(m)
                ));
            } else if BUILT_IN.contains(&name) {
            } else if path.is_file() {
                // Read even when the file also declares a module of this
                // name: what it loads is refused too.
                if seen.insert(name.to_string()) {
                    queue.push(path);
                }
            } else if !inner.contains(name) && seen.insert(name.to_string()) {
                refused.push(format!(
                    "the module {name} ({}): it is not a standard module the checker implements, and there is no {name}.tla next to the spec",
                    at(m)
                ));
            }
        }
    }
    for (kind, def, at) in uses {
        let alone = written.get(&def) == Some(&1);
        let ok = match kind {
            Use::Distinct => alone && roles.invariants.contains(&def),
            Use::Register => def == "ASSUME" || (alone && roles.action_constraints.contains(&def)),
        };
        if !ok {
            let (what, place) = match kind {
                Use::Distinct => (
                    "TLCGet(\"distinct\")",
                    "in a definition that is an INVARIANT",
                ),
                Use::Register => (
                    "a TLC register",
                    "in an ASSUME or a definition that is an ACTION_CONSTRAINT",
                ),
            };
            refused.push(format!(
                "{what} ({at}): it runs as on TLC 1.7.4 only {place}, used nowhere else; TLC evaluates actions again to rebuild a counterexample"
            ));
        }
    }
    refused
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
    fn every_module_the_checker_overrides_natively_is_refused() {
        for (module, ..) in everystate::community::overrides() {
            assert!(
                NATIVE_COMMUNITY.contains(&module),
                "{module} has native overrides and is not refused"
            );
        }
        // stdlib.rs's own list is private: read its source.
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
        for push in stdlib.split("v.push((\"").skip(1) {
            let module = push.split('"').next().unwrap_or_default();
            assert!(
                NATIVE_COMMUNITY.contains(&module),
                "{module} has native overrides in stdlib.rs and is not refused"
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
        let uses = |src: &str| uses_unicode(src, &lex(src, "", false).expect("lexes"));
        assert!(!uses("---- MODULE M ----\n\\* café\nX == \"ü\"\n===="));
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
