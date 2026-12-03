//! Per-mutant TypeScript type checking via the project's own `tsc --noEmit`,
//! running inside an isolated temporary overlay directory so the user's source
//! tree on disk is never modified.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use miette::{Report as Error, miette};
use serde_json::Value;

use crate::adapter::prisma::schema;
use crate::config::TypecheckMode;

const SKIPPED_DIRS: [&str; 6] = [
    "node_modules",
    "dist",
    "build",
    "coverage",
    ".git",
    ".turbo",
];

/// Outcome of configuring per-mutant type checking for a run.
pub(super) enum Setup {
    /// Active typechecker verified clean on the unmutated project.
    Enabled(Typechecker),
    /// Type checking disabled (either `off` or `auto` degraded with `note`).
    Disabled { note: Option<String> },
}

/// Outcome of typechecking one mutant.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CheckResult {
    /// `tsc --noEmit` exited 0 on every tsconfig covering the mutated file.
    Pass,
    /// `tsc --noEmit` reported a TypeScript diagnostic (`error TS...`) ->
    /// `Status::Invalid`.
    TypeError(String),
    /// Running `tsc` itself failed (spawn error, OOM/signal, crash without TS
    /// diagnostics, or mutated file outside checked tsconfigs) ->
    /// `Status::Unknown`.
    ToolError(String),
}

struct CheckedProject {
    tsconfig: PathBuf,
    /// Canonicalized overlay file paths that `tsc --listFilesOnly` reported
    /// for this tsconfig.
    files: BTreeSet<PathBuf>,
}

/// Temporary overlay + resolved `tsc` binary for a single `anabasis mutate` run.
/// Removed automatically on drop; the user's project tree is never written to.
pub(super) struct Typechecker {
    tsc: PathBuf,
    overlay_root: PathBuf,
    canonical_overlay_root: PathBuf,
    project_dir: PathBuf,
    projects: Vec<CheckedProject>,
}

impl Drop for Typechecker {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.overlay_root);
    }
}

/// Configures per-mutant `tsc` type checking according to `mode`.
///
/// - `Off`: disabled with no note.
/// - `On`: requires `tsconfig.json`, `tsc` (local `node_modules/.bin/tsc`
///   walking up ancestors, else `tsc` on `PATH`), at least one checked project
///   file, and a clean `tsc --noEmit` on the unmutated project; returns an
///   error (exit 2) otherwise.
/// - `Auto`: enables type checking when all of the above succeed, else skips
///   with a note explaining why.
pub(super) fn setup(project_root: &Path, mode: TypecheckMode) -> Result<Setup, Error> {
    if mode == TypecheckMode::Off {
        return Ok(Setup::Disabled { note: None });
    }
    let root = project_root
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", project_root.display()))?;

    let tsconfig = root.join("tsconfig.json");
    if !tsconfig.is_file() {
        return fail_or_skip(
            mode,
            format!("no tsconfig.json in {}", root.display()),
            "no tsconfig.json in the project root".into(),
        );
    }

    let Some(tsc) = discover_tsc(&root) else {
        return fail_or_skip(
            mode,
            format!(
                "cannot find `tsc` in node_modules/.bin (walking up from {}) or on PATH",
                root.display()
            ),
            "`tsc` not found in node_modules/.bin or on PATH".into(),
        );
    };

    let mut tc = match Typechecker::new(&root, tsc) {
        Ok(tc) => tc,
        Err(why) => return fail_or_skip(mode, why.clone(), why),
    };

    // Resolve each checked tsconfig's file list (`--listFilesOnly`) and verify
    // the unmutated project compiles cleanly before checking any mutant.
    let mut total_overlay_files = 0usize;
    for proj in &mut tc.projects {
        match list_project_files(
            &tc.tsc,
            &tc.project_dir,
            &proj.tsconfig,
            &tc.canonical_overlay_root,
        ) {
            Ok(files) => {
                total_overlay_files += files.len();
                proj.files = files;
            }
            Err(why) => {
                return fail_or_skip(
                    mode,
                    format!("cannot inspect tsconfig {}: {why}", proj.tsconfig.display()),
                    format!("cannot inspect tsconfig: {why}"),
                );
            }
        }
        match run_tsc_on(&tc.tsc, &tc.project_dir, &proj.tsconfig) {
            CheckResult::Pass => {}
            CheckResult::TypeError(diag) => {
                return fail_or_skip(
                    mode,
                    format!(
                        "the unmutated project fails tsc --noEmit ({diag}); fix type errors before running with --typecheck"
                    ),
                    format!("the unmutated project fails tsc --noEmit ({diag})"),
                );
            }
            CheckResult::ToolError(err) => {
                return fail_or_skip(mode, err.clone(), err);
            }
        }
    }

    if total_overlay_files == 0 {
        return fail_or_skip(
            mode,
            "tsconfig.json includes no project TypeScript files (empty program); check `include`, `files`, or `references`"
                .into(),
            "tsconfig.json includes no project TypeScript files".into(),
        );
    }

    Ok(Setup::Enabled(tc))
}

fn fail_or_skip(mode: TypecheckMode, on_msg: String, auto_msg: String) -> Result<Setup, Error> {
    match mode {
        TypecheckMode::On => Err(miette!("--typecheck: {on_msg}")),
        TypecheckMode::Auto => Ok(Setup::Disabled {
            note: Some(format!(
                "per-mutant typecheck skipped (--typecheck=auto): {auto_msg}"
            )),
        }),
        TypecheckMode::Off => unreachable!(),
    }
}

impl Typechecker {
    fn new(project_root: &Path, tsc: PathBuf) -> Result<Self, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let overlay_root = env::temp_dir().join(format!(
            "anabasis-tsc-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&overlay_root);
        fs::create_dir_all(&overlay_root).map_err(|e| {
            format!(
                "cannot create temporary typecheck directory {}: {e}",
                overlay_root.display()
            )
        })?;
        let canonical_overlay_root = overlay_root
            .canonicalize()
            .unwrap_or_else(|_| overlay_root.clone());

        let mut cleanup = CleanupOnErr(Some(overlay_root.clone()));

        // Mirror ancestor `node_modules` directories so hoisted packages
        // (pnpm/yarn/npm workspaces) resolve the same way as in `project_root`.
        let mut ancestor_nms: Vec<PathBuf> = project_root
            .ancestors()
            .skip(1)
            .map(|a| a.join("node_modules"))
            .filter(|nm| nm.exists())
            .collect();
        ancestor_nms.reverse();

        let mut cur = overlay_root.clone();
        for nm in ancestor_nms {
            symlink_dir_or_file(&nm, &cur.join("node_modules"))?;
            cur = cur.join("p");
            fs::create_dir_all(&cur).map_err(|e| {
                format!("cannot create overlay subdirectory {}: {e}", cur.display())
            })?;
        }
        let project_dir = cur;
        let own_nm = project_root.join("node_modules");
        if own_nm.exists() {
            symlink_dir_or_file(&own_nm, &project_dir.join("node_modules"))?;
        }

        // Prisma generated client directories never import mutated application
        // code; symlinking them avoids copying large generated trees.
        // (`check_mutant` enforces `canonical_overlay_root` so symlinked dirs
        // can never be written through.)
        let symlinked_dirs = prisma_generated_dirs(project_root);
        let mut visited_dirs = BTreeSet::new();
        visited_dirs.insert(project_root.to_path_buf());
        mirror_project(
            project_root,
            project_root,
            &project_dir,
            &symlinked_dirs,
            &mut visited_dirs,
        )?;

        // Determine which tsconfig(s) to check. A solution-style root
        // (`"files": []` + `"references"`) checks 0 files under `tsc -p`;
        // expand its in-project references to the leaf tsconfigs instead.
        let checked_rel_configs = collect_checked_tsconfigs(project_root)?;
        let mut projects = Vec::with_capacity(checked_rel_configs.len());
        for rel_cfg in checked_rel_configs {
            let src_cfg = project_root.join(&rel_cfg);
            let dst_cfg = project_dir.join(&rel_cfg);
            let raw = fs::read_to_string(&src_cfg)
                .map_err(|e| format!("cannot read {}: {e}", src_cfg.display()))?;
            let cfg_dir = src_cfg.parent().unwrap_or(project_root);
            let rewritten = rewrite_tsconfig(&raw, cfg_dir, project_root, true)
                .map_err(|why| format!("cannot parse {} as JSONC: {why}", rel_cfg.display()))?;
            fs::write(&dst_cfg, rewritten)
                .map_err(|e| format!("cannot write {}: {e}", dst_cfg.display()))?;
            projects.push(CheckedProject {
                tsconfig: dst_cfg,
                files: BTreeSet::new(),
            });
        }

        cleanup.0 = None;
        Ok(Typechecker {
            tsc,
            overlay_root,
            canonical_overlay_root,
            project_dir,
            projects,
        })
    }

    /// Runs `tsc --noEmit` with `rel_file` temporarily replaced by
    /// `mutated_source` inside the overlay, always restoring `original_source`
    /// afterward. Refuses to write unless the canonical target lies strictly
    /// inside `canonical_overlay_root`, so the user's source tree on disk can
    /// never be touched even via directory or file symlinks.
    pub(super) fn check_mutant(
        &self,
        rel_file: &str,
        original_source: &str,
        mutated_source: &str,
    ) -> CheckResult {
        let Some(rel) = safe_relative_path(rel_file) else {
            return CheckResult::ToolError(format!(
                "tsc: mutant path `{rel_file}` is not a safe relative path"
            ));
        };
        let target = self.project_dir.join(&rel);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return CheckResult::ToolError(format!(
                    "tsc: overlay target `{rel_file}` is not a regular file"
                ));
            }
            Err(e) => {
                return CheckResult::ToolError(format!(
                    "tsc: cannot inspect overlay file `{rel_file}`: {e}"
                ));
            }
        }
        let canonical_target = match fs::canonicalize(&target) {
            Ok(p) => p,
            Err(e) => {
                return CheckResult::ToolError(format!(
                    "tsc: cannot resolve overlay file `{rel_file}`: {e}"
                ));
            }
        };
        if !canonical_target.starts_with(&self.canonical_overlay_root) {
            return CheckResult::ToolError(format!(
                "tsc: refusing to write `{rel_file}` outside temporary overlay"
            ));
        }

        let matching: Vec<&Path> = self
            .projects
            .iter()
            .filter(|p| p.files.contains(&canonical_target))
            .map(|p| p.tsconfig.as_path())
            .collect();
        if matching.is_empty() {
            return CheckResult::ToolError(format!(
                "tsc: `{rel_file}` is not included in any checked tsconfig.json"
            ));
        }

        if let Err(e) = fs::write(&canonical_target, mutated_source) {
            return CheckResult::ToolError(format!(
                "tsc: cannot write mutated overlay file `{rel_file}`: {e}"
            ));
        }
        let _restore = RestoreGuard {
            path: &canonical_target,
            original: original_source,
        };
        for tsconfig in matching {
            match run_tsc_on(&self.tsc, &self.project_dir, tsconfig) {
                CheckResult::Pass => {}
                other => return other,
            }
        }
        CheckResult::Pass
    }
}

fn list_project_files(
    tsc: &Path,
    cwd: &Path,
    tsconfig: &Path,
    canonical_overlay_root: &Path,
) -> Result<BTreeSet<PathBuf>, String> {
    let output = Command::new(tsc)
        .args([
            "--noEmit",
            "--incremental",
            "false",
            "--pretty",
            "false",
            "--listFilesOnly",
            "-p",
        ])
        .arg(tsconfig)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run {}: {e}", tsc.display()))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let diag = find_ts_error_line(&stdout)
            .or_else(|| find_ts_error_line(&stderr))
            .or_else(|| first_nonempty_line(&stderr))
            .or_else(|| first_nonempty_line(&stdout))
            .unwrap_or_else(|| format!("exited with status {}", output.status));
        return Err(format!("tsc --listFilesOnly failed: {diag}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files = BTreeSet::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let path = Path::new(line);
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        if let Ok(canon) = fs::canonicalize(&joined)
            && canon.starts_with(canonical_overlay_root)
        {
            files.insert(canon);
        }
    }
    Ok(files)
}

fn run_tsc_on(tsc: &Path, cwd: &Path, tsconfig: &Path) -> CheckResult {
    let output = match Command::new(tsc)
        .args([
            "--noEmit",
            "--incremental",
            "false",
            "--pretty",
            "false",
            "-p",
        ])
        .arg(tsconfig)
        .current_dir(cwd)
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            return CheckResult::ToolError(format!("failed to run {}: {e}", tsc.display()));
        }
    };
    if output.status.success() {
        return CheckResult::Pass;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Only classify as a mutant TypeError when `tsc` exited normally with an
    // actual TypeScript diagnostic (`error TS...`). Signals (OOM/SIGKILL),
    // wrapper failures (exit 127), or crashes without TS diagnostics become
    // `ToolError` (`Status::Unknown`), never `Status::Invalid`.
    if output.status.code().is_some()
        && let Some(diag) = find_ts_error_line(&stdout).or_else(|| find_ts_error_line(&stderr))
    {
        return CheckResult::TypeError(format!("tsc: {diag}"));
    }
    let detail = first_nonempty_line(&stderr)
        .or_else(|| first_nonempty_line(&stdout))
        .unwrap_or_else(|| format!("exited with status {}", output.status));
    CheckResult::ToolError(format!("tsc failed without type diagnostics: {detail}"))
}

/// Collects the relative path(s) of the `tsconfig*.json` files to typecheck.
/// For a normal root `tsconfig.json`, returns `["tsconfig.json"]`. For a
/// solution-style root (`"files": []` with `"references"`), recursively
/// expands in-project references to leaf tsconfigs (refusing references that
/// escape `project_root` or cycles).
fn collect_checked_tsconfigs(project_root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut visited = BTreeSet::new();
    let mut leaves = Vec::new();
    collect_tsconfig_rec(
        project_root,
        Path::new("tsconfig.json"),
        &mut visited,
        &mut leaves,
    )?;
    if leaves.is_empty() {
        return Err(
            "solution-style tsconfig.json has no resolvable in-project referenced tsconfig".into(),
        );
    }
    Ok(leaves)
}

fn collect_tsconfig_rec(
    project_root: &Path,
    rel_cfg: &Path,
    visited: &mut BTreeSet<PathBuf>,
    leaves: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let abs = project_root.join(rel_cfg);
    let canon =
        fs::canonicalize(&abs).map_err(|e| format!("cannot open {}: {e}", rel_cfg.display()))?;
    if !canon.starts_with(project_root) {
        return Err(format!(
            "referenced tsconfig `{}` escapes the project root",
            rel_cfg.display()
        ));
    }
    if !visited.insert(canon.clone()) {
        return Ok(());
    }
    let raw = fs::read_to_string(&canon)
        .map_err(|e| format!("cannot read {}: {e}", rel_cfg.display()))?;
    let cleaned = strip_jsonc(&raw);
    let val: Value = serde_json::from_str(&cleaned)
        .map_err(|e| format!("cannot parse {} as JSONC: {e}", rel_cfg.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("{}: expected a JSON object", rel_cfg.display()))?;

    let empty_files = obj
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let refs = obj.get("references").and_then(Value::as_array);
    if empty_files
        && let Some(refs) = refs
        && !refs.is_empty()
    {
        let cfg_dir = canon.parent().unwrap_or(project_root);
        for item in refs {
            let Some(p) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let target = resolve_tsconfig_ref(cfg_dir, p);
            let target_canon = fs::canonicalize(&target).map_err(|e| {
                format!(
                    "{}: cannot resolve reference `{p}` ({}): {e}",
                    rel_cfg.display(),
                    target.display()
                )
            })?;
            let Ok(child_rel) = target_canon.strip_prefix(project_root) else {
                return Err(format!(
                    "{}: reference `{p}` points outside the project root",
                    rel_cfg.display()
                ));
            };
            collect_tsconfig_rec(project_root, child_rel, visited, leaves)?;
        }
        return Ok(());
    }

    leaves.push(rel_cfg.to_path_buf());
    Ok(())
}

fn resolve_tsconfig_ref(base_dir: &Path, reference: &str) -> PathBuf {
    let candidate = normalize_path(&base_dir.join(reference));
    if candidate.is_dir() {
        candidate.join("tsconfig.json")
    } else if candidate.is_file() {
        candidate
    } else {
        let with_json = append_json_ext(&candidate);
        if with_json.is_file() {
            with_json
        } else {
            candidate.join("tsconfig.json")
        }
    }
}

struct CleanupOnErr(Option<PathBuf>);
impl Drop for CleanupOnErr {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

struct RestoreGuard<'a> {
    path: &'a Path,
    original: &'a str,
}

impl Drop for RestoreGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.path, self.original);
    }
}

/// Discovers `tsc`: first `node_modules/.bin/tsc` walking up from
/// `project_root`, then `tsc` on `PATH`.
pub(super) fn discover_tsc(project_root: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["tsc.cmd", "tsc.exe", "tsc"]
    } else {
        &["tsc"]
    };
    for anc in project_root.ancestors() {
        let bin = anc.join("node_modules").join(".bin");
        for name in names {
            let candidate = bin.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn prisma_generated_dirs(project_root: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let schema_path = project_root.join("prisma/schema.prisma");
    let Ok(text) = fs::read_to_string(&schema_path) else {
        return out;
    };
    let Ok(parsed) = schema::parse(&text) else {
        return out;
    };
    let Some(prisma_dir) = schema_path.parent() else {
        return out;
    };
    for rel in parsed.generator_outputs {
        let joined = normalize_path(&prisma_dir.join(rel));
        if joined.is_dir() && joined.starts_with(project_root) && joined != project_root {
            out.insert(joined);
        }
    }
    out
}

fn mirror_project(
    project_root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    symlinked_dirs: &BTreeSet<PathBuf>,
    visited_dirs: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(src_dir).map_err(|e| format!("cannot read {}: {e}", src_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", src_dir.display()))?;
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && SKIPPED_DIRS.contains(&s)
        {
            continue;
        }
        let src = entry.path();
        let dst = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src)
            .map_err(|e| format!("cannot inspect {}: {e}", src.display()))?;
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::canonicalize(&src) {
                if target.is_file() {
                    // Always copy symlinked files (inside or outside the
                    // project) so mutating them in the overlay never writes
                    // through to the real file and never fails the regular-file
                    // check.
                    copy_file_or_tsconfig(&target, src_dir, &name, project_root, &dst)?;
                } else if target.is_dir() && target.starts_with(project_root) {
                    // Mirror in-project directory symlinks by copying (with
                    // cycle detection) so no in-project source directory is
                    // ever a symlink back to the user's tree.
                    if visited_dirs.insert(target.clone()) {
                        fs::create_dir_all(&dst)
                            .map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
                        mirror_project(project_root, &target, &dst, symlinked_dirs, visited_dirs)?;
                        visited_dirs.remove(&target);
                    }
                } else if target.is_dir() {
                    symlink_dir_or_file(&target, &dst)?;
                }
            }
            continue;
        }
        if meta.is_dir() {
            let norm = normalize_path(&src);
            if symlinked_dirs.contains(&norm) {
                symlink_dir_or_file(&src, &dst)?;
            } else {
                let canon = fs::canonicalize(&src).unwrap_or_else(|_| norm.clone());
                if visited_dirs.insert(canon.clone()) {
                    fs::create_dir_all(&dst)
                        .map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
                    mirror_project(project_root, &src, &dst, symlinked_dirs, visited_dirs)?;
                    visited_dirs.remove(&canon);
                }
            }
        } else if meta.is_file() {
            copy_file_or_tsconfig(&src, src_dir, &name, project_root, &dst)?;
        }
    }
    Ok(())
}

fn copy_file_or_tsconfig(
    src: &Path,
    src_dir: &Path,
    name: &std::ffi::OsStr,
    project_root: &Path,
    dst: &Path,
) -> Result<(), String> {
    let is_tsconfig = name
        .to_str()
        .is_some_and(|s| s.starts_with("tsconfig") && s.ends_with(".json"));
    if is_tsconfig {
        let raw =
            fs::read_to_string(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
        let content = rewrite_tsconfig(&raw, src_dir, project_root, false).unwrap_or(raw);
        fs::write(dst, content).map_err(|e| format!("cannot write {}: {e}", dst.display()))?;
    } else {
        fs::copy(src, dst)
            .map_err(|e| format!("cannot copy {} to {}: {e}", src.display(), dst.display()))?;
    }
    Ok(())
}

fn symlink_dir_or_file(src: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
            .map_err(|e| format!("cannot symlink {} -> {}: {e}", dst.display(), src.display()))
    }
    #[cfg(windows)]
    {
        let res = if src.is_dir() {
            std::os::windows::fs::symlink_dir(src, dst)
        } else {
            std::os::windows::fs::symlink_file(src, dst)
        };
        res.map_err(|e| format!("cannot symlink {} -> {}: {e}", dst.display(), src.display()))
    }
}

fn safe_relative_path(rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    if path.as_os_str().is_empty() {
        return None;
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn append_json_ext(path: &Path) -> PathBuf {
    let mut s: OsString = path.as_os_str().to_os_string();
    s.push(".json");
    PathBuf::from(s)
}

/// Rewrites a `tsconfig*.json` for the overlay directory:
/// - resolves relative paths escaping `project_root` (`../...`) in `extends`,
///   `include`, `exclude`, `files`, `references[].path`, and
///   `compilerOptions.{baseUrl,paths,rootDirs,typeRoots}` to absolute paths
///   (leaving in-project relative paths and package specifiers untouched so
///   they resolve inside the overlay);
/// - when `force_no_emit` is true (root / checked leaf tsconfigs), forces
///   `noEmit: true`, `incremental: false`, `composite: false`, and removes
///   `tsBuildInfoFile` so `tsc` never writes artifacts outside the overlay.
fn rewrite_tsconfig(
    raw: &str,
    config_dir: &Path,
    project_root: &Path,
    force_no_emit: bool,
) -> Result<String, String> {
    let cleaned = strip_jsonc(raw);
    let mut val: Value = serde_json::from_str(&cleaned).map_err(|e| e.to_string())?;
    let obj = val
        .as_object_mut()
        .ok_or_else(|| "expected a JSON object".to_owned())?;

    if let Some(extends) = obj.get_mut("extends") {
        match extends {
            Value::String(s) => {
                if let Some(rewritten) = rewrite_extends_entry(s, config_dir, project_root) {
                    *s = rewritten;
                }
            }
            Value::Array(items) => {
                for item in items {
                    if let Value::String(s) = item
                        && let Some(rewritten) = rewrite_extends_entry(s, config_dir, project_root)
                    {
                        *s = rewritten;
                    }
                }
            }
            _ => {}
        }
    }

    for key in ["include", "exclude", "files"] {
        if let Some(Value::Array(items)) = obj.get_mut(key) {
            for item in items {
                if let Value::String(s) = item
                    && let Some(rewritten) = rewrite_escaping_rel(s, config_dir, project_root)
                {
                    *s = rewritten;
                }
            }
        }
    }

    if let Some(Value::Array(refs)) = obj.get_mut("references") {
        for item in refs {
            if let Some(Value::String(s)) = item.get_mut("path")
                && let Some(rewritten) = rewrite_escaping_rel(s, config_dir, project_root)
            {
                *s = rewritten;
            }
        }
    }

    // Read original `baseUrl` (before validation) to know the base for `paths`.
    let paths_base = match obj
        .get("compilerOptions")
        .and_then(|co| co.get("baseUrl"))
        .and_then(Value::as_str)
    {
        Some(b) => {
            if !b.starts_with("${configDir}") {
                let norm = normalize_path(&config_dir.join(b));
                if !norm.starts_with(project_root) {
                    return Err(format!(
                        "compilerOptions.baseUrl `{b}` escapes the project root; per-mutant overlay cannot safely isolate imports from unmutated files on disk"
                    ));
                }
                norm
            } else {
                config_dir.to_path_buf()
            }
        }
        None => config_dir.to_path_buf(),
    };

    if let Some(Value::Object(co)) = obj.get_mut("compilerOptions") {
        for key in ["rootDirs", "typeRoots"] {
            if let Some(Value::Array(items)) = co.get_mut(key) {
                for item in items {
                    if let Value::String(s) = item
                        && let Some(rewritten) = rewrite_escaping_rel(s, config_dir, project_root)
                    {
                        *s = rewritten;
                    }
                }
            }
        }
        if let Some(Value::Object(paths_map)) = co.get_mut("paths") {
            for targets in paths_map.values_mut() {
                if let Value::Array(items) = targets {
                    for item in items {
                        if let Value::String(s) = item
                            && let Some(rewritten) =
                                rewrite_escaping_rel(s, &paths_base, project_root)
                        {
                            *s = rewritten;
                        }
                    }
                }
            }
        }
    }

    if force_no_emit {
        let co = obj
            .entry("compilerOptions")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(map) = co.as_object_mut() {
            map.insert("noEmit".into(), Value::Bool(true));
            map.insert("incremental".into(), Value::Bool(false));
            map.insert("composite".into(), Value::Bool(false));
            map.remove("tsBuildInfoFile");
        }
    }

    serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
}

fn rewrite_extends_entry(ext: &str, config_dir: &Path, project_root: &Path) -> Option<String> {
    if !(ext.starts_with("./") || ext.starts_with("../") || ext == "." || ext == "..") {
        return None;
    }
    let candidate = normalize_path(&config_dir.join(ext));
    let with_json = append_json_ext(&candidate);
    let resolved = if candidate.is_file() {
        candidate
    } else if with_json.is_file() {
        with_json
    } else if candidate.is_dir() && candidate.join("tsconfig.json").is_file() {
        candidate.join("tsconfig.json")
    } else {
        candidate
    };
    let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
    if canonical.starts_with(project_root) {
        None
    } else {
        Some(canonical.to_string_lossy().into_owned())
    }
}

/// Rewrites a relative path/glob entry only if its normalized path escapes
/// `project_root` (e.g. `../shared/src/*`, `./../shared/src/*`, or
/// `src/../../types`). Preserves in-project paths, `${configDir}` templates,
/// and already-absolute paths.
fn rewrite_escaping_rel(entry: &str, base_dir: &Path, project_root: &Path) -> Option<String> {
    if Path::new(entry).is_absolute() || entry.starts_with("${configDir}") {
        return None;
    }
    let norm = normalize_path(&base_dir.join(entry));
    if norm.starts_with(project_root) {
        return None;
    }
    Some(norm.to_string_lossy().into_owned())
}

/// Strips a leading UTF-8 BOM, `//` and `/* */` comments, and trailing commas
/// from JSONC while preserving string literals intact.
fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let b = bytes[i];
            if b == b'\\' && i + 1 < bytes.len() {
                no_comments.push('\\');
                i += 1;
                if let Some(esc) = input[i..].chars().next() {
                    no_comments.push(esc);
                    i += esc.len_utf8();
                }
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = input[i..].chars().next().expect("char");
            no_comments.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
        } else {
            let ch = input[i..].chars().next().expect("char");
            no_comments.push(ch);
            i += ch.len_utf8();
        }
    }

    // Second pass: remove trailing commas before `}` or `]` outside strings.
    let bytes = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let b = bytes[i];
            if b == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                i += 1;
                if let Some(esc) = no_comments[i..].chars().next() {
                    out.push(esc);
                    i += esc.len_utf8();
                }
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = no_comments[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if bytes[i] == b',' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
                i += 1;
            } else {
                out.push(',');
                i += 1;
            }
        } else {
            let ch = no_comments[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn find_ts_error_line(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|l| l.contains("error TS"))
        .map(str::to_owned)
}

fn first_nonempty_line(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_handles_bom_comments_urls_and_trailing_commas() {
        let raw = "\u{FEFF}{\n\
            // line comment\n\
            \"extends\": \"../../../tsconfig.json\", /* block comment */\n\
            \"compilerOptions\": {\n\
                \"strict\": true,\n\
                \"url\": \"https://example.com//not-a-comment/*ok*/\",\n\
            },\n\
            \"include\": [\"src\",],\n\
        }";
        let cleaned = strip_jsonc(raw);
        let val: Value = serde_json::from_str(&cleaned).expect("valid json");
        assert_eq!(val["extends"], "../../../tsconfig.json");
        assert_eq!(val["compilerOptions"]["strict"], true);
        assert_eq!(
            val["compilerOptions"]["url"],
            "https://example.com//not-a-comment/*ok*/"
        );
        assert_eq!(val["include"][0], "src");
    }

    #[test]
    fn rewrite_tsconfig_resolves_extensionless_dotted_extends_and_escaping_paths() {
        let base = env::temp_dir().join(format!("anabasis-tc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("packages/app");
        fs::create_dir_all(&root).expect("create dirs");
        // Both `tsconfig.json` and `tsconfig.base.json` exist at the workspace root;
        // `"../../tsconfig.base"` MUST resolve to `tsconfig.base.json`, not `tsconfig.json`!
        fs::write(base.join("tsconfig.json"), "{}").expect("write root");
        fs::write(base.join("tsconfig.base.json"), "{}").expect("write base");
        fs::write(root.join("tsconfig.local.json"), "{}").expect("write local");
        let root = root.canonicalize().expect("canon root");
        let base_canon = base.canonicalize().expect("canon workspace");
        let base_cfg = base_canon.join("tsconfig.base.json");

        let raw = "\u{FEFF}{\n\
            \"extends\": [\"../../tsconfig.base\", \"./tsconfig.local.json\", \"@tsconfig/node20/tsconfig.json\"],\n\
            \"compilerOptions\": {\n\
                \"composite\": true,\n\
                \"tsBuildInfoFile\": \"../outside.tsbuildinfo\",\n\
                \"typeRoots\": [\"../../types\", \"./types\"],\n\
                \"paths\": { \"@shared/*\": [\"../shared/src/*\"], \"@local/*\": [\"./src/*\"] }\n\
            },\n\
            \"include\": [\"src\", \"../shared/src\"]\n\
        }";
        let rewritten = rewrite_tsconfig(raw, &root, &root, true).expect("rewrite");
        let val: Value = serde_json::from_str(&rewritten).expect("json");
        assert_eq!(val["extends"][0], base_cfg.to_string_lossy().as_ref());
        assert_eq!(val["extends"][1], "./tsconfig.local.json");
        assert_eq!(val["extends"][2], "@tsconfig/node20/tsconfig.json");
        assert_eq!(
            val["compilerOptions"]["typeRoots"][0],
            base_canon.join("types").to_string_lossy().as_ref()
        );
        assert_eq!(val["compilerOptions"]["typeRoots"][1], "./types");
        assert_eq!(
            val["compilerOptions"]["paths"]["@shared/*"][0],
            base_canon
                .join("packages/shared/src/*")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(val["compilerOptions"]["paths"]["@local/*"][0], "./src/*");
        assert_eq!(val["include"][0], "src");
        assert_eq!(
            val["include"][1],
            base_canon
                .join("packages/shared/src")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(val["compilerOptions"]["noEmit"], true);
        assert_eq!(val["compilerOptions"]["incremental"], false);
        assert_eq!(val["compilerOptions"]["composite"], false);
        assert!(val["compilerOptions"].get("tsBuildInfoFile").is_none());

        // Unparseable JSONC returns Err rather than silently falling back.
        assert!(rewrite_tsconfig("{ broken json", &root, &root, true).is_err());

        // Escaping `baseUrl` is rejected so tsc never reads unmutated files on disk.
        assert!(
            rewrite_tsconfig(
                r#"{ "compilerOptions": { "baseUrl": ".." } }"#,
                &root,
                &root,
                true
            )
            .is_err()
        );
        assert!(
            rewrite_tsconfig(
                r#"{ "compilerOptions": { "baseUrl": "./.." } }"#,
                &root,
                &root,
                true
            )
            .is_err()
        );

        // Indirect escaping relative paths (`./../...`, `src/../../...`) are also rewritten,
        // while `${configDir}` templates stay untouched.
        let indirect = rewrite_tsconfig(
            r#"{
                "compilerOptions": {
                    "paths": {
                        "@a/*": ["./../shared/src/*"],
                        "@b/*": ["src/../../shared/src/*"],
                        "@c/*": ["${configDir}/src/*"]
                    }
                }
            }"#,
            &root,
            &root,
            true,
        )
        .expect("indirect rewrite");
        let iv: Value = serde_json::from_str(&indirect).expect("json");
        let expected_shared = base_canon
            .join("packages/shared/src/*")
            .to_string_lossy()
            .into_owned();
        assert_eq!(iv["compilerOptions"]["paths"]["@a/*"][0], expected_shared);
        assert_eq!(iv["compilerOptions"]["paths"]["@b/*"][0], expected_shared);
        assert_eq!(
            iv["compilerOptions"]["paths"]["@c/*"][0],
            "${configDir}/src/*"
        );

        // Unterminated block comment ending in multi-byte UTF-8 must never panic.
        let unterminated = strip_jsonc("/* café");
        assert!(unterminated.is_empty());
        assert!(rewrite_tsconfig("{ /* café", &root, &root, true).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe_relative_path_rejects_traversal_and_absolute_paths() {
        assert_eq!(
            safe_relative_path("src/orders/orders.service.ts"),
            Some(PathBuf::from("src/orders/orders.service.ts"))
        );
        assert_eq!(safe_relative_path("../escape.ts"), None);
        assert_eq!(safe_relative_path("/etc/passwd"), None);
        assert_eq!(safe_relative_path(""), None);
    }
}
