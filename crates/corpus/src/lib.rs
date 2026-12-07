//! The acceptance corpus: small NestJS + Prisma backends under `corpus/cases`,
//! each with a planted bug (`buggy/`) and its fixed twin (`fixed/`), plus what
//! anabasis must report on every one of them (`expected.toml`) and the input it
//! needs beyond the code (`anabasis.toml`).
//!
//! Every later milestone is accepted against this corpus, so the types here
//! are the shape of an expected result, not of anabasis's own output.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The promises v1 checks without the user writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Promise {
    /// Once a record reaches a terminal status, no write moves it out.
    TerminalIsFinal,
    /// Every status write enforces the status it starts from: in its `where`,
    /// or under a lock taken in the same transaction before the read.
    TransitionIsGuarded,
    /// A status write never acts on a decision that stopped being true: when it
    /// lands, the status still satisfies the condition the code checked.
    NoStaleTransition,
    /// Every status is reachable, and every non-terminal status has a way out.
    NoDeadState,
    /// When the code declares a `*_PREDECESSORS` table, every transition it can
    /// make is listed there.
    FollowsTransitionTable,
}

impl Promise {
    pub const ALL: [Promise; 5] = [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
        Promise::NoDeadState,
        Promise::FollowsTransitionTable,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Promise::TerminalIsFinal => "terminal-is-final",
            Promise::TransitionIsGuarded => "transition-is-guarded",
            Promise::NoStaleTransition => "no-stale-transition",
            Promise::NoDeadState => "no-dead-state",
            Promise::FollowsTransitionTable => "follows-transition-table",
        }
    }
}

impl fmt::Display for Promise {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Verdict {
    #[serde(rename = "holds")]
    Holds,
    #[serde(rename = "violated")]
    Violated,
    /// The promise does not apply: no terminal status, or no transition table.
    #[serde(rename = "n/a")]
    NotApplicable,
}

/// A place in the project's source, relative to the project root.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub file: PathBuf,
    /// 1-based.
    pub line: usize,
    /// Text that must appear on that line, so the location cannot drift.
    pub snippet: String,
    /// For a write: every offending transition (`FROM -> TO`) the v1 model can
    /// produce there. Left out when the model's write is "any status", which
    /// can produce more than the code really does.
    #[serde(default)]
    pub transitions: Vec<String>,
    /// The offending status, for `no-dead-state`.
    pub state: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromiseExpectation {
    pub verdict: Verdict,
    pub why: Option<String>,
    /// For a violation: every write (or status) the counterexample may end at.
    #[serde(default)]
    pub at: Vec<Location>,
}

/// Code that touches a tracked entity in a way v1 does not model exactly.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uncovered {
    pub file: PathBuf,
    pub line: usize,
    pub snippet: String,
    pub why: String,
}

/// A real problem the v1 abstraction cannot see. Recorded so that a pass on
/// that point is never read as proof, and so that a later refinement has a target.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownMiss {
    pub promise: Promise,
    pub why: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expected {
    pub promises: BTreeMap<Promise, PromiseExpectation>,
    /// The promises of `anabasis.promises.ts`, by name. A violation lists
    /// every step that can leave the row breaking it (`transitions` unused).
    #[serde(default)]
    pub user: BTreeMap<String, PromiseExpectation>,
    pub uncovered: Vec<Uncovered>,
    #[serde(default)]
    pub known_misses: Vec<KnownMiss>,
}

/// `anabasis.toml`: what the schema and the code do not say on their own.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub entities: BTreeMap<String, EntityConfig>,
    pub transactions: Option<TransactionConfig>,
    /// The entry points the check is about, as `anabasis` reads it.
    pub scope: Option<toml::Value>,
    /// How the entry points are found, as `anabasis` reads it.
    pub entry_points: Option<toml::Value>,
    /// External packages trusted under contract assumptions H1–H3.
    pub trust: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityConfig {
    pub terminal: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransactionConfig {
    /// Functions that run their callback inside `prisma.$transaction`.
    pub wrappers: Vec<String>,
    /// Injected clients that follow the transaction an ambient wrapper keeps
    /// in async-local storage.
    #[serde(default)]
    pub ambient: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Buggy,
    Fixed,
}

impl Variant {
    pub fn dir_name(self) -> &'static str {
        match self {
            Variant::Buggy => "buggy",
            Variant::Fixed => "fixed",
        }
    }
}

/// One corpus project: the input to `anabasis check <dir>`.
#[derive(Debug)]
pub struct Project {
    pub case: String,
    pub variant: Variant,
    pub dir: PathBuf,
    pub expected: Expected,
    pub config: Config,
}

impl Project {
    /// `02-order-ship-cancel/buggy`.
    pub fn id(&self) -> String {
        format!("{}/{}", self.case, self.variant.dir_name())
    }
}

#[derive(Debug)]
pub struct LoadError {
    pub path: PathBuf,
    pub message: String,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for LoadError {}

/// `corpus/cases` in this repository.
pub fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases")
}

/// Every project under `cases`, sorted by case and variant. A case directory
/// must hold both twins.
pub fn load(cases: &Path) -> Result<Vec<Project>, LoadError> {
    let mut case_dirs = read_dir_sorted(cases)?;
    case_dirs.retain(|p| p.is_dir());
    let mut projects = Vec::new();
    for case_dir in case_dirs {
        let case = file_name(&case_dir);
        for variant in [Variant::Buggy, Variant::Fixed] {
            let dir = case_dir.join(variant.dir_name());
            if !dir.is_dir() {
                return Err(LoadError {
                    path: dir,
                    message: "missing twin".into(),
                });
            }
            projects.push(Project {
                case: case.clone(),
                variant,
                expected: parse_toml(&dir.join("expected.toml"))?,
                config: parse_toml(&dir.join("anabasis.toml"))?,
                dir,
            });
        }
    }
    Ok(projects)
}

fn parse_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, LoadError> {
    let text = fs::read_to_string(path).map_err(|e| LoadError {
        path: path.into(),
        message: e.to_string(),
    })?;
    toml::from_str(&text).map_err(|e| LoadError {
        path: path.into(),
        message: e.to_string(),
    })
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>, LoadError> {
    let entries = fs::read_dir(dir).map_err(|e| LoadError {
        path: dir.into(),
        message: e.to_string(),
    })?;
    let mut paths = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| LoadError {
            path: dir.into(),
            message: e.to_string(),
        })?;
    paths.sort();
    Ok(paths)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
