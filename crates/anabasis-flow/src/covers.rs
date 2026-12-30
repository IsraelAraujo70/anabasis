//! What the files of a folder cover, with `anabasis validate --covers`, and which of its `.ts`
//! files are flows or files of tests: the others are modules that those import.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::bundle::{self, FLOW_CALLS};

/// Which kind of file is a `.ts` that is not a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Flow,
    Test,
}

/// A flow file or a file of tests, and what it covers.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub file: PathBuf,
    pub kind: Kind,
    /// Paths of the repository, without repeats, in order.
    pub covers: Vec<String>,
    /// The other files that it imports, in the order they are read.
    pub imports: Vec<PathBuf>,
    /// Every file that it reads, the real paths, itself last.
    #[serde(skip)]
    pub reads: Vec<PathBuf>,
}

/// The output of `validate --covers`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub target: PathBuf,
    pub files: Vec<Entry>,
    /// Every path that any file covers, without repeats.
    pub covers: Vec<String>,
}

/// Every `.ts` file of a folder, and of the folders inside it, in order of name. Folders that
/// start with a `.`, `node_modules` and links to folders are left out.
pub fn ts_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let root = dir
        .canonicalize()
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;
    let mut out = Vec::new();
    files_in(dir, Some(&root), &mut out)?;
    Ok(out)
}

/// [`ts_files`] for who has its own limit: a link is listed wherever it leads.
pub fn ts_files_listed(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    files_in(dir, None, &mut out)?;
    Ok(out)
}

fn files_in(dir: &Path, root: Option<&Path>, out: &mut Vec<PathBuf>) -> Result<()> {
    let ctx = || format!("failed to read directory '{}'", dir.display());
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(ctx)?
        .collect::<std::io::Result<_>>()
        .with_context(ctx)?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let kind = entry.file_type().with_context(ctx)?;
        if kind.is_dir() {
            if !name.starts_with('.') && name != "node_modules" {
                files_in(&path, root, out)?;
            }
        } else if name.ends_with(".ts") && !name.ends_with(".d.ts") {
            // A link to a file is read only when what it leads to is in the folder.
            if path.is_file() {
                match (root, path.canonicalize()) {
                    (None, _) => out.push(path),
                    (Some(root), Ok(real)) if real.starts_with(root) => out.push(path),
                    _ => bail!("{}: link points outside the folder", path.display()),
                }
            }
        }
    }
    Ok(())
}

/// What a file of `.ts` is, and what it covers; `None` for a module.
pub fn entry(path: &Path) -> Result<Option<Entry>> {
    let bundle = bundle::load(path, &path.display().to_string())?;
    let kind = if bundle.calls.contains("test") {
        Kind::Test
    } else if FLOW_CALLS.iter().any(|w| bundle.calls.contains(*w)) {
        Kind::Flow
    } else {
        return Ok(None);
    };
    Ok(Some(Entry {
        file: path.to_path_buf(),
        kind,
        covers: bundle.covers,
        imports: bundle.imports,
        reads: bundle.files,
    }))
}

/// The flow files and the files of tests of a folder, or the one file. A module that another
/// file of the folder imports is not one of them, though it may call `never(...)`.
pub fn entries(target: &Path) -> Result<Vec<Entry>> {
    if !target.is_dir() {
        let Some(found) = entry(target)? else {
            bail!(
                "'{}' is not a flow file nor a file of tests: it has no `flow`, `never`, \
                 `scenario`, `regression` or `test` at the top",
                target.display()
            );
        };
        return Ok(vec![found]);
    }
    let mut all = Vec::new();
    for file in ts_files(target)? {
        if let Some(found) = entry(&file)? {
            all.push(found);
        }
    }
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let imported: BTreeSet<PathBuf> = all
        .iter()
        .flat_map(|e| e.reads.iter().rev().skip(1).cloned())
        .collect();
    all.retain(|e| !imported.contains(&canon(&e.file)));
    Ok(all)
}

fn redact(path: &str) -> String {
    anabasis_core::redact::redact_text(path)
}

/// `validate --covers`.
pub fn report(target: &Path) -> Result<Report> {
    if !target.exists() {
        bail!("--covers '{}' is not accessible", target.display());
    }
    let files = entries(target)?;
    let all: BTreeSet<&String> = files.iter().flat_map(|e| &e.covers).collect();
    let covers = all.into_iter().map(|p| redact(p)).collect();
    let files = files
        .into_iter()
        .map(|mut e| {
            e.covers = e.covers.iter().map(|p| redact(p)).collect();
            e
        })
        .collect();
    Ok(Report {
        target: target.to_path_buf(),
        files,
        covers,
    })
}
