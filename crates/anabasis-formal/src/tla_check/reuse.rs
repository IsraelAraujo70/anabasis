//! Answers of earlier searches of flow files, kept for the next `anabasis check`.
//!
//! What is kept is one search: the text of its model, its configuration and its limits, and what
//! it found. A report is always made again from the file as it is now, so its lines and its
//! sentences are never old.
//!
//! An answer is used only for the same question to the same program. Anything else that is wrong
//! with an entry (cut short, another format, unreadable) means a new search, without a word: the
//! worst that this may cost is time.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::runner::{Actual, Limits, RunResult, TraceStep};
use anabasis_core::files::write_atomic;

/// The first word of an entry. Another shape of entry has another number.
const FORMAT: &str = "anabasis-search-1";
/// Less than this is soon found again. The first answer that a run keeps or finds also costs the
/// SHA-256 of the program, some 0.1 s.
const WORTH_KEEPING: Duration = Duration::from_secs(1);
const MAX_ENTRY_BYTES: u64 = 8 << 20;
/// Past the first the oldest go, until what is left fits in the second.
const MAX_BYTES: u64 = 64 << 20;
const BYTES_AFTER_A_CLEANUP: u64 = 48 << 20;
/// A file that a process was writing when it died.
const ABANDONED: Duration = Duration::from_secs(3600);

/// Where answers are kept, and which are worth it.
#[derive(Debug)]
pub struct Reuse {
    dir: PathBuf,
    program: Program,
    worth: Duration,
    wrote: AtomicBool,
}

#[derive(Debug)]
enum Program {
    Running,
    #[cfg(test)]
    Is(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// The key of what was asked: a file with the name of another is not its answer.
    question: String,
    /// The SHA-256 of the program that searched.
    program: String,
    /// What was violated, as its kind and its name. `None`: nothing.
    violates: Option<(String, String)>,
    distinct: u64,
    generated: u64,
    depth: u64,
    trace: Vec<TraceStep>,
}

impl Reuse {
    /// The answers of this user, in `ANABASIS_CACHE_DIR` or in the folder that the system has for
    /// what may be deleted. `None` in CI, and when the environment changes the checker.
    pub fn of_user() -> Option<Reuse> {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let tuned =
            |(name, _): (std::ffi::OsString, _)| name.to_string_lossy().starts_with("EVERYSTATE_");
        if var("CI").is_some() || std::env::vars_os().any(tuned) {
            return None;
        }
        let dir = match (
            var("ANABASIS_CACHE_DIR"),
            var("XDG_CACHE_HOME"),
            var("HOME"),
        ) {
            (Some(dir), ..) => PathBuf::from(dir),
            (None, Some(all), _) if Path::new(&all).is_absolute() => {
                Path::new(&all).join("anabasis")
            }
            (None, _, Some(home)) => Path::new(&home).join(".cache/anabasis"),
            // Windows.
            _ => Path::new(&var("LOCALAPPDATA")?).join("anabasis"),
        };
        Some(Reuse {
            dir: dir.join("searches"),
            program: Program::Running,
            worth: WORTH_KEEPING,
            wrote: AtomicBool::new(false),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[cfg(test)]
    pub(super) fn in_dir(dir: &Path, program: &str) -> Reuse {
        Reuse {
            dir: dir.to_path_buf(),
            program: Program::Is(program.into()),
            worth: Duration::ZERO,
            wrote: AtomicBool::new(false),
        }
    }

    /// The answer kept for this question, or else that of `search`, and whether it was kept.
    pub(super) fn answer(
        &self,
        modules: &[(String, String)],
        cfg: &str,
        asked: Limits,
        search: impl FnOnce() -> RunResult,
    ) -> (RunResult, bool) {
        let question = key(modules, cfg, asked);
        if let Some(found) = self.read(&question) {
            return (found, true);
        }
        let started = Instant::now();
        let result = search();
        if started.elapsed() >= self.worth {
            // Without a place to keep it, the answer is as good.
            let _ = self.keep(question, &result);
        }
        (result, false)
    }

    fn program(&self) -> Option<&str> {
        match &self.program {
            Program::Running => running_program(),
            #[cfg(test)]
            Program::Is(name) => Some(name),
        }
    }

    fn path(&self, question: &str) -> PathBuf {
        self.dir.join(format!("{question}.json"))
    }

    fn read(&self, question: &str) -> Option<RunResult> {
        let mut file = File::open(self.path(question)).ok()?;
        if file.metadata().ok()?.len() > MAX_ENTRY_BYTES {
            return None;
        }
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        let (head, body) = text.split_once('\n')?;
        if head != format!("{FORMAT} {}", sha256(body.as_bytes())) {
            return None;
        }
        let entry: Entry = serde_json::from_str(body).ok()?;
        if entry.question != question || entry.program != self.program()? {
            return None;
        }
        // The cleanup takes first what nobody used for longer.
        let _ = file.set_modified(SystemTime::now());
        Some(RunResult {
            actual: match entry.violates {
                Some((kind, name)) => Actual::Violates { kind, name },
                None => Actual::Pass,
            },
            distinct: entry.distinct,
            generated: entry.generated,
            depth: entry.depth,
            trace: entry.trace,
            trace_len_override: None,
        })
    }

    fn keep(&self, question: String, result: &RunResult) -> Option<()> {
        let violates = match &result.actual {
            Actual::Pass => None,
            Actual::Violates { kind, name } => Some((kind.clone(), name.clone())),
            // Another run may go further, or not fail.
            Actual::Budget(_) | Actual::Error(_) | Actual::Invalid(_) => return None,
        };
        let path = self.path(&question);
        let entry = Entry {
            question,
            program: self.program()?.to_string(),
            violates,
            distinct: result.distinct,
            generated: result.generated,
            depth: result.depth,
            trace: result.trace.clone(),
        };
        let body = serde_json::to_string(&entry).ok()?;
        let text = format!("{FORMAT} {}\n{body}", sha256(body.as_bytes()));
        if text.len() as u64 > MAX_ENTRY_BYTES {
            return None;
        }
        private_dir(&self.dir).ok()?;
        write_atomic(&path, text).ok()?;
        self.wrote.store(true, Ordering::Relaxed);
        Some(())
    }

    /// Takes out what was not used for longest, when there is too much.
    pub(super) fn tidy(&self) {
        if self.wrote.swap(false, Ordering::Relaxed) {
            self.shrink(MAX_BYTES, BYTES_AFTER_A_CLEANUP);
        }
    }

    fn shrink(&self, most: u64, after: u64) {
        let Ok(files) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut all = Vec::new();
        for file in files.flatten() {
            let path = file.path();
            let Ok(about) = file.metadata() else { continue };
            let used = about.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            match path.extension().and_then(|e| e.to_str()) {
                Some("json") => all.push((used, about.len(), path)),
                Some("tmp") if used.elapsed().is_ok_and(|t| t > ABANDONED) => {
                    let _ = fs::remove_file(path);
                }
                _ => {}
            }
        }
        let mut total: u64 = all.iter().map(|(_, size, _)| size).sum();
        if total <= most {
            return;
        }
        all.sort();
        for (_, size, path) in all {
            if total <= after {
                break;
            }
            if fs::remove_file(path).is_ok() {
                total -= size;
            }
        }
    }
}

/// The values of a trace are kept as they are, so only the user may look.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut all = fs::DirBuilder::new();
    all.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut all, 0o700);
    all.create(dir)
}

/// The question of a search. Every part goes with its size, so that no two questions are the same
/// text. The workers are not in it: they change how long a search takes, and not what it finds.
fn key(modules: &[(String, String)], cfg: &str, asked: Limits) -> String {
    let Limits {
        timeout,
        max_states,
        max_memory,
        check_deadlock,
        workers: _,
    } = asked;
    let limits = format!(
        "{:?} {max_states:?} {max_memory:?} {check_deadlock}",
        timeout.map(|t| t.as_nanos())
    );
    let mut all = Sha256::new();
    let mut add = |part: &str| {
        all.update((part.len() as u64).to_le_bytes());
        all.update(part);
    };
    add(FORMAT);
    add(&limits);
    add(cfg);
    for (name, text) in modules {
        add(name);
        add(text);
    }
    hex(all)
}

fn hex(all: Sha256) -> String {
    all.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    let mut all = Sha256::new();
    all.update(bytes);
    hex(all)
}

/// What the file of the program was when it started: an update may put another one in its place.
static STARTED_AS: OnceLock<Option<Stamp>> = OnceLock::new();

type Stamp = (u64, SystemTime, u64);

fn stamp(file: &File) -> Option<Stamp> {
    let about = file.metadata().ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&about);
    #[cfg(not(unix))]
    let inode = 0;
    Some((about.len(), about.modified().ok()?, inode))
}

fn program_file() -> Option<File> {
    // On Linux this is the program that runs, also after another one took its name.
    #[cfg(target_os = "linux")]
    return File::open("/proc/self/exe").ok();
    #[cfg(not(target_os = "linux"))]
    return File::open(std::env::current_exe().ok()?).ok();
}

/// To call when the program starts.
pub fn remember_program() {
    STARTED_AS.get_or_init(|| stamp(&program_file()?));
}

/// The SHA-256 of the program that is running. The version is not enough: two builds of one
/// version may answer different things.
fn running_program() -> Option<&'static str> {
    static IS: OnceLock<Option<String>> = OnceLock::new();
    let read = || {
        remember_program();
        let mut file = program_file()?;
        if stamp(&file)? != (*STARTED_AS.get()?)? {
            return None;
        }
        let mut all = Sha256::new();
        let mut part = vec![0; 1 << 16];
        loop {
            match file.read(&mut part).ok()? {
                0 => return Some(hex(all)),
                n => all.update(&part[..n]),
            }
        }
    };
    IS.get_or_init(read).as_deref()
}

#[cfg(test)]
#[path = "reuse_tests.rs"]
mod tests;
