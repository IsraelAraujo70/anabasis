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
    let tree = tmp.join("tree");
    fs::create_dir_all(&tree).map_err(|e| miette!("{}: {e}", tree.display()))?;
    let snapshot = Snapshot {
        project: tree.join(rel),
        commit: commit.chars().take(12).collect(),
        tmp,
    };
    let index = snapshot.tmp.join("index");
    git(&top, &["read-tree", &commit], Some(&index))?;
    let prefix = format!("{}/", tree.display());
    git(
        &top,
        &["checkout-index", "--all", &format!("--prefix={prefix}")],
        Some(&index),
    )?;
    Ok(snapshot)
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
        return Err(miette!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
