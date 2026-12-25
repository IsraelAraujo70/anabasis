//! Runs every check of a manifest on anabasis and on TLC, the reference TLA+
//! model checker, and compares the answers. `scripts/tlc-diff.sh` downloads the
//! pinned TLC and calls this.
//!
//! Compared: the verdict, which property is violated and, when the model holds,
//! the number of distinct states. A run without a verdict (time, memory, an
//! error in both) is `no_answer`, never `equal`. Limits of the manifest are
//! ignored: they are about one machine, and `--timeout-s` applies to both.
//!
//! Exit codes: `0` all equal, `1` something differs, `2` nothing differs but
//! something has no answer, `3` invalid input.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anabasis::tla_check::{Actual, Check, Limits, Manifest, Selection, Shard, run_model, select};
use anyhow::{Context, Result, bail};
use clap::Parser;
use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// `tla2tools.jar` of the release v1.7.4 of tlaplus/tlaplus.
const TLC_SHA256: &str = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88";

#[derive(Parser)]
#[command(about = "Compare `anabasis check` with TLC on every check of a manifest")]
struct Args {
    #[arg(long)]
    manifest: PathBuf,
    /// TLC's `tla2tools.jar`.
    #[arg(long)]
    tlc_jar: PathBuf,
    /// The jar must have this SHA-256 (default: the one of TLC 1.7.4).
    #[arg(long, default_value = TLC_SHA256)]
    tlc_sha256: String,
    #[arg(long, default_value = "java")]
    java: PathBuf,
    /// Heap of TLC, in MB.
    #[arg(long, default_value_t = 2048)]
    heap_mb: u32,
    /// Seconds each checker may take on one check.
    #[arg(long, default_value_t = 600)]
    timeout_s: u64,
    /// Workers of each checker. With more than one, TLC may find another
    /// violation first.
    #[arg(long, default_value_t = 1)]
    workers: usize,
    /// Same selectors as `anabasis check`.
    #[arg(long)]
    name: Vec<String>,
    #[arg(long)]
    tag: Vec<String>,
    #[arg(long)]
    exclude_tag: Vec<String>,
    #[arg(long)]
    dir: Vec<String>,
    #[arg(long)]
    shard: Option<String>,
    /// Write one JSON line per check here, as each one finishes.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
struct Counts {
    distinct: u64,
    generated: u64,
    depth: u64,
    /// States of the counterexample.
    trace_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Pass,
    Violates {
        kind: String,
        /// `None`: TLC does not say which temporal property is violated.
        name: Option<String>,
    },
    /// The model cannot be read or evaluated: no verdict about it.
    Failed(String),
    /// Stopped before a verdict.
    Stopped(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Equal,
    Different,
    NoAnswer,
}

#[derive(Serialize)]
struct Line<'a> {
    check: &'a str,
    status: Status,
    reason: String,
    /// Differences that are no disagreement: both searches are breadth-first,
    /// but neither promises these numbers.
    notes: Vec<String>,
    anabasis: &'a Answer,
    anabasis_counts: Counts,
    tlc: &'a Answer,
    tlc_counts: Counts,
}

fn compare(ours: (&Answer, Counts), tlc: (&Answer, Counts)) -> (Status, String) {
    use Answer::{Failed, Pass, Stopped, Violates};
    let ((a, ac), (t, tc)) = (ours, tlc);
    match (a, t) {
        (Stopped(why), _) => (Status::NoAnswer, format!("anabasis: {why}")),
        (_, Stopped(why)) => (Status::NoAnswer, format!("TLC: {why}")),
        (Failed(x), Failed(y)) => (
            Status::NoAnswer,
            format!("both refuse the model; anabasis: {x}; TLC: {y}"),
        ),
        (Pass, Pass) if ac.distinct != tc.distinct => (
            Status::Different,
            format!(
                "distinct states: anabasis {}, TLC {}",
                ac.distinct, tc.distinct
            ),
        ),
        (Pass, Pass) => (Status::Equal, format!("holds, {} states", ac.distinct)),
        (Violates { kind: k, name: n }, Violates { kind, name: None }) if k == kind => (
            Status::NoAnswer,
            format!(
                "both violate a {k}; anabasis says {}, TLC does not say which",
                n.as_deref().unwrap_or("?")
            ),
        ),
        _ if a == t => (Status::Equal, show(a)),
        _ => (
            Status::Different,
            format!("anabasis: {}; TLC: {}", show(a), show(t)),
        ),
    }
}

fn show(a: &Answer) -> String {
    match a {
        Answer::Pass => "holds".into(),
        Answer::Violates { kind, name } => {
            format!("violates {} ({kind})", name.as_deref().unwrap_or("?"))
        }
        Answer::Failed(why) => format!("fails: {why}"),
        Answer::Stopped(why) => format!("stopped: {why}"),
    }
}

fn notes(a: Counts, t: Counts) -> Vec<String> {
    [
        ("distinct states", a.distinct, t.distinct),
        ("generated states", a.generated, t.generated),
        ("depth", a.depth, t.depth),
        (
            "counterexample length",
            a.trace_len as u64,
            t.trace_len as u64,
        ),
    ]
    .iter()
    // TLC leaves out some of them, such as all of a violation by an initial state.
    .filter(|(_, x, y)| x != y && *y != 0)
    .map(|(what, x, y)| format!("{what}: anabasis {x}, TLC {y}"))
    .collect()
}

fn ask_anabasis(check: &Check, args: &Args) -> (Answer, Counts) {
    let r = run_model(
        &check.spec,
        &check.cfg,
        Limits {
            timeout: Some(Duration::from_secs(args.timeout_s)),
            max_states: None,
            max_memory: None,
            check_deadlock: check.deadlock,
            workers: args.workers,
        },
    );
    let answer = match r.actual {
        Actual::Pass => Answer::Pass,
        Actual::Violates { kind, name } => Answer::Violates {
            kind,
            name: Some(name),
        },
        Actual::Error(m) | Actual::Invalid(m) => Answer::Failed(m),
        Actual::Budget(kind) => Answer::Stopped(kind.label().into()),
    };
    let counts = Counts {
        distinct: r.distinct,
        generated: r.generated,
        depth: r.depth,
        trace_len: r.trace.len(),
    };
    (answer, counts)
}

fn ask_tlc(check: &Check, args: &Args) -> Result<(Answer, Counts)> {
    let work = tempfile::tempdir()?;
    let log = work.path().join("out");
    // The modules anabasis embeds, for the specs that extend them.
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../everystate/lib");
    let mut cmd = Command::new(&args.java);
    cmd.current_dir(work.path())
        .arg("-XX:+UseParallelGC")
        .arg("-Xss16m")
        .arg(format!("-Xmx{}m", args.heap_mb))
        .arg(format!("-DTLA-Library={}", library.display()))
        .arg("-cp")
        .arg(std::path::absolute(&args.tlc_jar)?)
        .args(["tlc2.TLC", "-tool", "-fp", "0", "-workers"])
        .arg(args.workers.to_string())
        .arg("-metadir")
        .arg(work.path().join("states"));
    if !check.deadlock {
        cmd.arg("-deadlock");
    }
    let mut child = cmd
        .arg("-config")
        .arg(std::path::absolute(&check.cfg)?)
        .arg(std::path::absolute(&check.spec)?)
        .stdin(Stdio::null())
        .stdout(File::create(&log)?)
        .stderr(File::create(work.path().join("err"))?)
        .spawn()
        .with_context(|| format!("cannot start '{}'", args.java.display()))?;
    let deadline = Instant::now() + Duration::from_secs(args.timeout_s);
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok((Answer::Stopped("timeout".into()), Counts::default()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = String::from_utf8_lossy(&std::fs::read(&log)?).into_owned();
    let (mut answer, counts) = read_tlc(&out, code);
    if let Answer::Violates { kind, name } = &mut answer
        && kind == "property"
        && name.is_none()
    {
        *name = only_property(&check.cfg);
    }
    Ok((answer, counts))
}

/// The property of a configuration that has just one.
fn only_property(cfg: &Path) -> Option<String> {
    let text = std::fs::read_to_string(cfg).ok()?;
    match everystate::cfg::parse_config(&text)
        .ok()?
        .properties
        .as_slice()
    {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// Reads the output of `tlc2.TLC -tool`: messages framed with their number
/// (`tlc2/output/EC.java`), and the exit status (`EC.ExitStatus`).
fn read_tlc(out: &str, exit: Option<i32>) -> (Answer, Counts) {
    let frame =
        Regex::new(r"(?s)@!@!@STARTMSG (\d+):(\d+) @!@!@\r?\n(.*?)\r?\n?@!@!@ENDMSG \d+ @!@!@")
            .expect("valid");
    let messages: Vec<(u32, &str, &str)> = frame
        .captures_iter(out)
        .map(|c| {
            let (_, [code, class, text]) = c.extract();
            (code.parse().unwrap_or(0), class, text.trim())
        })
        .collect();
    let number = |code: u32, pattern: &str| -> Option<u64> {
        let text = messages.iter().rev().find(|m| m.0 == code)?.2;
        let found = Regex::new(pattern).expect("valid").captures(text)?;
        found[1].parse().ok()
    };
    let counts = Counts {
        generated: number(2199, r"^(\d+) states generated").unwrap_or(0),
        distinct: number(2199, r"(\d+) distinct states found").unwrap_or(0),
        depth: number(2194, r"search is (\d+)").unwrap_or(0),
        trace_len: messages.iter().filter(|m| m.0 == 2217).count(),
    };
    let violation = messages.iter().find_map(|&(code, _, text)| {
        let kind = match code {
            2107 | 2110 => "invariant",
            2108 | 2112 | 2116 => "property",
            2114 => "deadlock",
            _ => return None,
        };
        let named = Regex::new(r"^(?:Invariant|Property|Action property) (\S+) is violated")
            .expect("valid");
        let name = match kind {
            "deadlock" => Some("Deadlock".to_string()),
            _ => named.captures(text).map(|c| c[1].to_string()),
        };
        Some(Answer::Violates {
            kind: kind.into(),
            name,
        })
    });
    // Class 1 is an error.
    let error = || {
        let texts: Vec<&str> = messages
            .iter()
            .filter(|m| m.1 == "1")
            .map(|m| m.2)
            .collect();
        match texts.is_empty() {
            true => out.lines().last().unwrap_or("no output").to_string(),
            false => texts.join(" / "),
        }
    };
    let finished = messages.iter().any(|m| m.0 == 2193);
    let answer = match (exit, violation) {
        (Some(0), None) if finished && number(2199, r"^(\d+)").is_some() => Answer::Pass,
        (Some(11..=13), Some(v)) => v,
        // A false assumption, `Assert`, an evaluation error, a parse error.
        (Some(10 | 14 | 75..=77 | 150 | 151), _) if !out.contains("StackOverflowError") => {
            Answer::Failed(error())
        }
        _ => Answer::Stopped(format!("exit {exit:?}: {}", error())),
    };
    (answer, counts)
}

fn run(args: &Args) -> Result<ExitCode> {
    let jar = std::fs::read(&args.tlc_jar)
        .with_context(|| format!("cannot read '{}'", args.tlc_jar.display()))?;
    let sha = format!("{:x}", Sha256::digest(&jar));
    if sha != args.tlc_sha256 {
        bail!(
            "the TLC jar has SHA-256 {sha}, expected {}",
            args.tlc_sha256
        );
    }
    let checks = select(
        Manifest::load(&args.manifest)?.1,
        &Selection {
            names: args.name.clone(),
            tags: args.tag.clone(),
            exclude_tags: args.exclude_tag.clone(),
            dirs: args.dir.clone(),
            shard: args.shard.as_deref().map(Shard::parse).transpose()?,
        },
    )?;
    let mut out = args.out.as_ref().map(File::create).transpose()?;
    let (mut equal, mut different, mut no_answer) = (0, 0, 0);
    for check in &checks {
        let (ours, ours_counts) = ask_anabasis(check, args);
        let (tlc, tlc_counts) = ask_tlc(check, args)?;
        let (status, reason) = compare((&ours, ours_counts), (&tlc, tlc_counts));
        let label = match status {
            Status::Equal => {
                equal += 1;
                "equal    "
            }
            Status::Different => {
                different += 1;
                "DIFFERENT"
            }
            Status::NoAnswer => {
                no_answer += 1;
                "no answer"
            }
        };
        println!("{label} {}: {}", check.name, reason.replace('\n', " "));
        if let Some(out) = &mut out {
            let line = Line {
                check: &check.name,
                status,
                reason,
                notes: match status {
                    Status::NoAnswer => Vec::new(),
                    _ => notes(ours_counts, tlc_counts),
                },
                anabasis: &ours,
                anabasis_counts: ours_counts,
                tlc: &tlc,
                tlc_counts,
            };
            writeln!(out, "{}", serde_json::to_string(&line)?)?;
        }
    }
    println!(
        "{} checks: {equal} equal, {different} different, {no_answer} without an answer",
        checks.len()
    );
    Ok(ExitCode::from(match (different, no_answer) {
        (0, 0) => 0,
        (0, _) => 2,
        _ => 1,
    }))
}

fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() { 3 } else { 0 });
        }
    };
    run(&args).unwrap_or_else(|e| {
        eprintln!("error: {e:#}");
        ExitCode::from(3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(code: u32, class: u32, text: &str) -> String {
        format!("@!@!@STARTMSG {code}:{class} @!@!@\n{text}\n@!@!@ENDMSG {code} @!@!@\n")
    }

    fn stats(generated: u64, distinct: u64) -> String {
        msg(
            2199,
            0,
            &format!(
                "{generated} states generated, {distinct} distinct states found, 0 states left on queue."
            ),
        )
    }

    fn violates(kind: &str, name: Option<&str>) -> Answer {
        Answer::Violates {
            kind: kind.into(),
            name: name.map(Into::into),
        }
    }

    fn states(distinct: u64) -> Counts {
        Counts {
            distinct,
            ..Counts::default()
        }
    }

    #[test]
    fn reads_the_verdicts_of_tlc() {
        let done = msg(
            2193,
            0,
            "Model checking completed. No error has been found.",
        );
        let (answer, counts) = read_tlc(&(done.clone() + &stats(9, 4)), Some(0));
        assert_eq!(
            (answer, counts.distinct, counts.generated),
            (Answer::Pass, 4, 9)
        );

        for (code, exit, text, want) in [
            (
                2110,
                12,
                "Invariant Safe is violated.",
                violates("invariant", Some("Safe")),
            ),
            (
                2107,
                12,
                "Invariant Safe is violated by the initial state:\nx = 0",
                violates("invariant", Some("Safe")),
            ),
            (
                2112,
                13,
                "Action property Up is violated.",
                violates("property", Some("Up")),
            ),
            (
                2116,
                13,
                "Temporal properties were violated.\n",
                violates("property", None),
            ),
            (
                2114,
                11,
                "Deadlock reached.",
                violates("deadlock", Some("Deadlock")),
            ),
        ] {
            assert_eq!(read_tlc(&msg(code, 1, text), Some(exit)).0, want);
        }
        let failed = read_tlc(&msg(2104, 1, "Assumption A is false."), Some(10)).0;
        assert_eq!(failed, Answer::Failed("Assumption A is false.".into()));
    }

    #[test]
    fn a_number_tlc_does_not_print_is_no_difference() {
        assert_eq!(notes(states(4), states(0)), Vec::<String>::new());
        assert_eq!(
            notes(states(4), states(5)),
            ["distinct states: anabasis 4, TLC 5"]
        );
    }

    #[test]
    fn a_run_that_did_not_finish_is_no_verdict() {
        let done = msg(
            2193,
            0,
            "Model checking completed. No error has been found.",
        );
        let memory = msg(1001, 1, "Java ran out of memory.");
        for (out, exit) in [
            (String::new(), Some(0)),
            (done.clone(), Some(0)),
            (stats(9, 4), Some(0)),
            (done + &stats(9, 4), None),
            (memory, Some(1)),
        ] {
            let answer = read_tlc(&out, exit).0;
            assert!(matches!(answer, Answer::Stopped(_)), "{out}: {answer:?}");
        }
    }

    #[test]
    fn equal_needs_the_same_verdict_property_and_states() {
        let status = |a: &Answer, ac, t: &Answer, tc| compare((a, ac), (t, tc)).0;
        let (safe, other) = (
            violates("invariant", Some("Safe")),
            violates("invariant", Some("Other")),
        );
        let failed = Answer::Failed("x".into());
        let stopped = Answer::Stopped("timeout".into());
        let (four, five) = (states(4), states(5));

        assert_eq!(
            status(&Answer::Pass, four, &Answer::Pass, four),
            Status::Equal
        );
        assert_eq!(
            status(&Answer::Pass, four, &Answer::Pass, five),
            Status::Different
        );
        assert_eq!(status(&safe, four, &safe, five), Status::Equal);
        assert_eq!(status(&safe, four, &other, four), Status::Different);
        assert_eq!(status(&safe, four, &Answer::Pass, four), Status::Different);
        assert_eq!(
            status(&failed, four, &Answer::Pass, four),
            Status::Different
        );
        assert_eq!(status(&safe, four, &failed, four), Status::Different);
        assert_eq!(status(&failed, four, &failed, four), Status::NoAnswer);
        assert_eq!(status(&stopped, four, &safe, four), Status::NoAnswer);
        assert_eq!(
            status(&Answer::Pass, four, &stopped, four),
            Status::NoAnswer
        );
        let (named, unnamed) = (violates("property", Some("P")), violates("property", None));
        assert_eq!(status(&named, four, &unnamed, four), Status::NoAnswer);
    }
}
