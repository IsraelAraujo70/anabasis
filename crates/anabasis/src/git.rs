//! The project as it was at an earlier commit, for `check --changed`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs};

use miette::{Report, miette};

/// A copy of the repository's tree at one commit, in a temporary directory
/// removed on drop.
pub struct Snapshot {
    tmp: PathBuf,
    /// Where the project is inside the copy.
    pub project: PathBuf,
    /// The commit, abbreviated.
    pub commit: String,
    /// Why the copy may not be the project as it was at the commit, when it
    /// may not: then nothing can be assumed unchanged.
    pub incomplete: Option<String>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

/// Copies the tree of the merge base of `rev` and `HEAD` in the repository
/// holding `project`: what the current branch started from.
///
/// The copy is the whole tree, not only the project, so that files outside
/// it that the extractor reads (a `tsconfig.json` another one extends) are
/// as they were. It goes through a temporary index, which leaves the
/// repository, its worktrees and its index untouched.
pub fn snapshot(project: &Path, rev: &str) -> Result<Snapshot, Report> {
    let project = project
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", project.display()))?;
    let top = PathBuf::from(git(&project, &["rev-parse", "--show-toplevel"], None)?);
    let top = top
        .canonicalize()
        .map_err(|e| miette!("{}: {e}", top.display()))?;
    let rel = project
        .strip_prefix(&top)
        .map_err(|_| miette!("{} is not inside {}", project.display(), top.display()))?
        .to_path_buf();
    let commit = git(&top, &["merge-base", rev, "HEAD"], None)
        .map_err(|e| miette!("no common commit between {rev} and HEAD: {e}"))?;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let tmp = env::temp_dir().join(format!(
        "anabasis-base-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    // Left behind by a killed run with the same process id, its files would
    // join the copy.
    let _ = fs::remove_dir_all(&tmp);
    let tree = tmp.join("tree");
    fs::create_dir_all(&tree).map_err(|e| miette!("{}: {e}", tree.display()))?;
    let mut snapshot = Snapshot {
        project: tree.join(&rel),
        commit: commit.chars().take(12).collect(),
        incomplete: None,
        tmp,
    };
    let index = snapshot.tmp.join("index");
    git(&top, &["read-tree", &commit], Some(&index))?;
    // A submodule is copied as an empty directory: its code at the commit is
    // not in the copy, and a project that dropped it since would look the
    // same. The project's path is a path, not a pattern.
    let rel = rel.to_string_lossy().replace('\\', "/");
    let mut args = vec!["--literal-pathspecs", "ls-files", "--stage", "-z"];
    if !rel.is_empty() {
        args.extend(["--", &rel]);
    }
    let staged = git(&top, &args, Some(&index))?;
    if let Some(path) = staged
        .split('\0')
        .find(|entry| entry.starts_with("160000 "))
        .and_then(|entry| entry.split_once('\t'))
        .map(|(_, path)| path)
    {
        snapshot.incomplete = Some(format!(
            "{path} is a git submodule, which the copy of the tree does not hold"
        ));
        return Ok(snapshot);
    }
    let prefix = format!("{}/", tree.display());
    git(
        &top,
        &["checkout-index", "--all", &format!("--prefix={prefix}")],
        Some(&index),
    )?;
    Ok(snapshot)
}

/// The root of the outermost git repository holding `dir` (a submodule's
/// superproject, when `dir` is in one); `None` when `dir` is in no
/// repository or git is not installed. Any other failure of git (such as a
/// repository it refuses to read) is an error, not a quiet `None`.
pub fn toplevel(dir: &Path) -> Result<Option<PathBuf>, Report> {
    let run = |dir: &Path, flag: &str| -> Result<Option<String>, Report> {
        // English messages, so "not a git repository" can be told apart
        // whatever the user's locale.
        let out = match Command::new("git")
            .current_dir(dir)
            .env("LC_ALL", "C")
            .args(["rev-parse", flag])
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(miette!("cannot run git: {e}")),
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            if stderr.contains("not a git repository") {
                return Ok(None);
            }
            return Err(miette!(
                "git rev-parse {flag} in {}: {}",
                dir.display(),
                stderr.trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok((!text.is_empty()).then_some(text))
    };
    let Some(mut top) = run(dir, "--show-toplevel")?.map(PathBuf::from) else {
        return Ok(None);
    };
    while let Some(sup) = run(&top, "--show-superproject-working-tree")? {
        top = PathBuf::from(sup);
    }
    top.canonicalize()
        .map(Some)
        .map_err(|e| miette!("{}: {e}", top.display()))
}

/// Runs git in `dir` and returns its trimmed output.
fn git(dir: &Path, args: &[&str], index: Option<&Path>) -> Result<String, Report> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let out = cmd.output().map_err(|e| miette!("cannot run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let why = match stderr.trim() {
            "" => out.status.to_string(),
            text => text.to_owned(),
        };
        return Err(miette!("git {}: {why}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}
