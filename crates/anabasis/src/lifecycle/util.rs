use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use sha2::Digest;

use crate::runner::{self, RunResult};
use crate::spec::ReproductionSpec;

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates 32 random bytes encoded as 64 lowercase hexadecimal characters.
pub fn random_hex_32() -> String {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        if File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .is_ok()
        {
            return hex_encode(&bytes);
        }
    }
    // Cross-platform fallback mixing OS-seeded RandomState, high-res time, pid, and counter.
    let counter = RANDOM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = now_nanos();
    let pid = std::process::id();
    let mut hasher = sha2::Sha256::new();
    for i in 0..4usize {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(counter);
        h.write_u128(nanos);
        h.write_u32(pid);
        h.write_usize(i);
        hasher.update(h.finish().to_le_bytes());
    }
    let digest = hasher.finalize();
    bytes.copy_from_slice(&digest);
    hex_encode(&bytes)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&sha2::Sha256::digest(bytes))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The first `max_bytes` of `s`, or all of it when they would end inside of a character.
pub(crate) fn short_prefix(s: &str, max_bytes: usize) -> &str {
    s.get(..s.len().min(max_bytes)).unwrap_or(s)
}

pub(crate) fn short_sha(sha: &str) -> &str {
    short_prefix(sha, 7)
}

/// Formats the current UTC instant as `YYYYMMDD-HHMMSS`.
pub fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (date, time) = utc_date_and_time(secs);
    format!("{date}-{time}")
}

/// `YYYYMMDD` and `HHMMSS` of a Unix time, by Howard Hinnant's `civil_from_days` algorithm (zero
/// external calendar dependencies).
pub(crate) fn utc_date_and_time(secs: u64) -> (String, String) {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    (
        format!("{year:04}{month:02}{day:02}"),
        format!("{hour:02}{minute:02}{second:02}"),
    )
}

/// Exclusively creates a unique subdirectory under `base` named `name`, falling
/// back to `<name>-2`, `<name>-3`, ... when `AlreadyExists` occurs (Lesson U3).
///
/// Uses atomic `std::fs::create_dir` so concurrent runs within the same second
/// (even across separate OS processes) can never share or overwrite each other's
/// evidence directory.
pub fn create_unique_dir(base: &Path, name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(base)
        .with_context(|| format!("failed to create parent directory {}", base.display()))?;
    for k in 1usize.. {
        let candidate = if k == 1 {
            base.join(name)
        } else {
            base.join(format!("{name}-{k}"))
        };
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to create unique directory {}", candidate.display())
                });
            }
        }
    }
    unreachable!()
}

/// Best-effort attaches `replay.json`, `replay.html`, and `replay.md` to a
/// standalone [`RunResult`]. On failure, prints a warning to stderr and leaves
/// `result.replay` as `None` without altering the verdict or exit code.
pub(crate) fn attach_run_replay(
    spec: &ReproductionSpec,
    result: &mut RunResult,
    sha: Option<&str>,
) {
    let outcome_str = match result.outcome {
        runner::Outcome::Pass => "Pass",
        runner::Outcome::Fail => "Fail",
        runner::Outcome::Inconclusive => "Inconclusive",
    };
    let steps = crate::replay::relative_evidence_path(
        &result.steps_file,
        &result.evidence_dir,
        "steps.jsonl",
    )
    .filter(|_| result.steps_file.is_file());
    let formal = result.formal.as_ref().and_then(|f| {
        crate::replay::relative_evidence_path(&f.report_path, &result.evidence_dir, "formal.json")
            .filter(|_| f.report_path.is_file())
    });
    let exec = crate::replay::ReplayExecution {
        label: "run".to_string(),
        side: "run".to_string(),
        sha: sha.map(str::to_string),
        outcome: outcome_str.to_string(),
        summary: result.summary.clone(),
        duration_ms: u64::try_from(result.duration_ms).unwrap_or(u64::MAX),
        steps,
        formal,
        cause: result.cause.map(|c| c.as_str().to_string()),
    };
    let index = crate::replay::ReplayIndex::from_spec(
        crate::replay::ReplayCommand::Run,
        spec,
        outcome_str,
        Vec::new(),
        vec![exec],
    );
    if let Some(outputs) = crate::replay::try_write_replay_files(&result.evidence_dir, &index) {
        result.replay = Some(outputs.html_path);
    }
}

pub(super) fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Converts `path` into a clean absolute [`PathBuf`]:
/// - When `path` already exists on disk, canonicalizes it (stripping Windows `\\?\`
///   verbatim prefixes so shell scripts and git worktrees receive standard paths).
/// - When `path` does not yet exist, joins it with `std::env::current_dir()` if
///   relative and lexically normalizes `.` and `..` components without touching disk.
pub fn absolutize_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to determine current working directory")?
            .join(path)
    };
    if let Ok(canonical) = std::fs::canonicalize(&abs) {
        return Ok(strip_windows_verbatim_prefix(canonical));
    }
    Ok(normalize_lexical(&abs))
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Adds `path` to a list of folders to look in, unless it is empty or already there.
pub(crate) fn push_unique(paths: &mut Vec<PathBuf>, path: &Path) {
    if !path.as_os_str().is_empty() && !paths.iter().any(|existing| existing == path) {
        paths.push(path.to_path_buf());
    }
}

pub(crate) fn resolve_under(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}
