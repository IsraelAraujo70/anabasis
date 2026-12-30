//! Discovery, tag filtering, listing, and total pre-validation for `anabasis run <DIR>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::ProjectConfig;
use crate::lifecycle::Workbench;
use crate::markdown::md_prose;
use crate::redact;
use crate::spec::ReproductionSpec;
use crate::tla_check::glob_match;

use super::SuiteOptions;

/// One discovered and pre-validated reproduction spec ready to run in a suite.
#[derive(Debug, Clone)]
pub struct LoadedSpec {
    pub id: String,
    pub file: PathBuf,
    pub spec: ReproductionSpec,
}

/// One valid spec entry emitted by `anabasis run <DIR> --list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuiteListEntry {
    pub id: String,
    pub title: String,
    pub tags: Vec<String>,
    pub file: PathBuf,
    pub has_formal: bool,
}

/// JSON output emitted by `anabasis run <DIR> --list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuiteListOutput {
    pub dir: PathBuf,
    pub total: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags_filter: Vec<String>,
    pub specs: Vec<SuiteListEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_subdirs: Vec<PathBuf>,
}

impl SuiteListOutput {
    /// Renders a concise human-readable Markdown table of matched specs.
    pub fn render_table(&self) -> String {
        let mut out = String::from("| ID | Title | Tags | Formal |\n| --- | --- | --- | --- |\n");
        for spec in &self.specs {
            let tags_cell = if spec.tags.is_empty() {
                "—".to_string()
            } else {
                spec.tags.join(", ")
            };
            let formal_cell = if spec.has_formal { "yes" } else { "no" };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                spec.id,
                md_prose(&spec.title, 120),
                md_prose(&tags_cell, 80),
                formal_cell,
            ));
        }
        out
    }
}

/// Filters pre-validated suite specs by `tags` (OR semantics: matches if spec carries
/// any requested tag). Rejects invalid tag syntax or empty match set (exit `3`).
pub fn filter_specs_by_tags(specs: Vec<LoadedSpec>, tags: &[String]) -> Result<Vec<LoadedSpec>> {
    if tags.is_empty() {
        return Ok(specs);
    }
    for tag in tags {
        if !crate::spec::is_valid_tag(tag) {
            bail!("--tag '{tag}': invalid tag (must match ^[a-z0-9][a-z0-9_-]{{0,63}}$)");
        }
    }
    let filtered: Vec<LoadedSpec> = specs
        .into_iter()
        .filter(|loaded| loaded.spec.tags.iter().any(|t| tags.contains(t)))
        .collect();
    if filtered.is_empty() {
        bail!(
            "no reproduction specs matched --tag filter [{}]",
            tags.join(", ")
        );
    }
    Ok(filtered)
}

/// The specs with one of the tags and one of the names, which are ids of a file of tests, and how
/// many tests the file has when some were left out. A name that finds none, also because of the
/// tags, is an error: it must not turn into a green run.
pub fn choose(
    target: &Path,
    specs: Vec<LoadedSpec>,
    tags: &[String],
    names: &[String],
) -> Result<(Vec<LoadedSpec>, Option<usize>)> {
    if !names.is_empty() {
        names_need_tests(target)?;
    }
    let all = specs.len();
    let specs = filter_specs_by_tags(specs, tags)?;
    let is = |name: &String, spec: &LoadedSpec| glob_match(name, &spec.id);
    for name in names {
        if !specs.iter().any(|s| is(name, s)) {
            bail!(
                "--name '{name}' matches no test of '{}'{}. {}",
                target.display(),
                if tags.is_empty() {
                    ""
                } else {
                    " with these tags"
                },
                ids_and_names(&specs)
            );
        }
    }
    let chosen: Vec<LoadedSpec> = (specs.into_iter())
        .filter(|s| names.is_empty() || names.iter().any(|name| is(name, s)))
        .collect();
    let out_of = (chosen.len() < all && is_file_of_tests(target)).then_some(all);
    Ok((chosen, out_of))
}

/// The one spec that `pair` takes: a YAML, or a test of a file, which `--name` chooses.
pub fn load_one(
    target: &Path,
    config: &ProjectConfig,
    name: Option<&str>,
) -> Result<ReproductionSpec> {
    if !is_file_of_tests(target) {
        if name.is_some() {
            names_need_tests(target)?;
        }
        return ReproductionSpec::load_for(target, config);
    }
    let names: Vec<String> = name.map(str::to_string).into_iter().collect();
    let (mut specs, _) = choose(target, load_tests(target, config)?, &[], &names)?;
    if specs.len() > 1 {
        let many = match name {
            Some(name) => format!("--name '{name}' matches {} tests of", specs.len()),
            None => format!("there are {} tests in", specs.len()),
        };
        bail!(
            "{many} '{}', and `pair` takes one: choose it with --name. {}",
            target.display(),
            ids_and_names(&specs)
        );
    }
    let one = specs.pop().context("the file has no test")?;
    Ok(one.spec)
}

pub fn is_file_of_tests(target: &Path) -> bool {
    target.is_file() && crate::flow::api_test::is_api_test(target)
}

fn names_need_tests(target: &Path) -> Result<()> {
    if !is_file_of_tests(target) {
        bail!(
            "'name' needs a file of tests (.ts), and '{}' is not one",
            target.display()
        );
    }
    Ok(())
}

/// Each id next to the name that its test has in the file, which is what people copy.
fn ids_and_names(specs: &[LoadedSpec]) -> String {
    let lines = (specs.iter()).map(|s| format!("\n  {}  ({})", s.id, s.spec.title));
    format!(
        "--name takes the id, and `*` matches any text:{}",
        lines.collect::<String>()
    )
}

/// Discovers, validates, and optionally filters specs in `dir` without executing anything.
pub fn list_suite_specs(
    workbench: &Workbench,
    dir: &Path,
    tags: &[String],
    names: &[String],
) -> Result<SuiteListOutput> {
    let (all_specs, skipped_subdirs) = discover_and_validate_specs(dir, &workbench.config)?;
    let (matched, _) = choose(dir, all_specs, tags, names)?;
    let specs: Vec<SuiteListEntry> = matched
        .into_iter()
        .map(|item| SuiteListEntry {
            id: redact::text(&item.id, &[]),
            title: redact::text(&item.spec.title, &[]),
            tags: item.spec.tags,
            file: item.file,
            has_formal: item.spec.formal.is_some(),
        })
        .collect();
    Ok(SuiteListOutput {
        dir: dir.to_path_buf(),
        total: specs.len(),
        tags_filter: tags.to_vec(),
        specs,
        skipped_subdirs,
    })
}

/// Discovers and validates **every** `*.yaml` reproduction spec in `dir` (non-recursive,
/// sorted alphabetically by filename) before running anything.
///
/// Refuses the entire suite if:
/// - `dir` does not exist or is not a directory;
/// - `dir` contains no `*.yaml` files;
/// - any `.yml` file exists in `dir`;
/// - any broken symlink or symlink pointing outside `dir` exists in `dir`;
/// - any `*.yaml` entry is not a regular file;
/// - any spec fails parsing or `validate_against_config`;
/// - two specs declare the same `id`.
pub fn discover_and_validate_specs(
    dir: &Path,
    config: &ProjectConfig,
) -> Result<(Vec<LoadedSpec>, Vec<PathBuf>)> {
    if is_file_of_tests(dir) {
        return Ok((load_tests(dir, config)?, Vec::new()));
    }
    let dir_meta = std::fs::metadata(dir)
        .with_context(|| format!("suite directory '{}' is not accessible", dir.display()))?;
    if !dir_meta.is_dir() {
        bail!("suite path '{}' is not a directory", dir.display());
    }
    let dir_canon = dir
        .canonicalize()
        .with_context(|| format!("failed to canonicalize suite directory '{}'", dir.display()))?;

    let entries = sorted_dir_entries(dir)?;
    let mut errors = Vec::new();
    let mut yaml_files = Vec::new();
    // Files of tests in folders inside, with the start of the id of their tests.
    let mut nested: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut skipped_subdirs = Vec::new();

    for path in entries {
        let sym_meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: cannot inspect entry ({e})", path.display()));
                continue;
            }
        };

        if sym_meta.file_type().is_symlink() {
            match path.canonicalize() {
                Err(_) => {
                    errors.push(format!(
                        "{}: broken symlink in suite directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(real) if !real.starts_with(&dir_canon) => {
                    errors.push(format!(
                        "{}: symlink points outside suite directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(_) => {}
            }
        }

        let ext = path.extension().and_then(|x| x.to_str());
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("yml")) {
            errors.push(format!(
                "{}: extension must be .yaml (found .{})",
                path.display(),
                ext.unwrap_or("yml")
            ));
            continue;
        }

        if ext == Some("yaml") || crate::flow::api_test::is_api_test(&path) {
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(format!("{}: unreadable spec file ({e})", path.display()));
                    continue;
                }
            };
            if !meta.is_file() {
                errors.push(format!(
                    "{}: is not a readable regular file",
                    path.display()
                ));
                continue;
            }
            yaml_files.push(path);
            continue;
        }

        // Detect direct subdirectories that contain `*.yaml` specs so the report can warn
        // the reader that they were skipped (YAML suites are non-recursive).
        if !sym_meta.file_type().is_symlink() && sym_meta.is_dir() {
            match subdir_has_yaml(&path) {
                Ok(true) => skipped_subdirs.push(path.clone()),
                Ok(false) => {}
                Err(e) => {
                    errors.push(format!(
                        "{}: failed to inspect subdirectory ({e:#})",
                        path.display()
                    ));
                }
            }
            // Files of tests (.ts) are found in the folders inside, at any depth.
            let left_out = path.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with('.') || n == "node_modules"
            });
            if !left_out {
                match nested_tests(dir, &dir_canon, &path) {
                    Ok(found) => nested.extend(found),
                    Err(e) => errors.push(format!("{e:#}")),
                }
            }
        }
    }

    if yaml_files.is_empty() && nested.is_empty() && errors.is_empty() {
        bail!(
            "no reproduction specs (*.yaml) found in '{}'",
            dir.display()
        );
    }

    let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut loaded = Vec::with_capacity(yaml_files.len() + nested.len());
    yaml_files.extend(nested.keys().cloned());
    for file in yaml_files {
        let specs = match crate::flow::is_flow(&file) {
            true => load_tests_as(&file, config, nested.get(&file)),
            false => ReproductionSpec::load_for(&file, config).map(|spec| {
                vec![LoadedSpec {
                    id: spec.id.clone(),
                    file: file.clone(),
                    spec,
                }]
            }),
        };
        match specs {
            Ok(specs) => {
                for spec in specs {
                    if let Some(prev) = by_id.insert(spec.id.clone(), file.clone()) {
                        errors.push(format!(
                            "duplicate spec id '{}' in {} and {}",
                            spec.id,
                            prev.display(),
                            file.display()
                        ));
                    } else {
                        loaded.push(spec);
                    }
                }
            }
            Err(err) => {
                errors.push(format!("{}: {err:#}", file.display()));
            }
        }
    }

    if !errors.is_empty() {
        bail!("suite refused before execution:\n- {}", errors.join("\n- "));
    }

    Ok((loaded, skipped_subdirs))
}

/// Each `test(...)` of a file is a spec of its own.
fn load_tests(file: &Path, config: &ProjectConfig) -> Result<Vec<LoadedSpec>> {
    load_tests_as(file, config, None)
}

/// [`load_tests`], with the ids that start with `stem` instead of the name of the file.
fn load_tests_as(
    file: &Path,
    config: &ProjectConfig,
    stem: Option<&String>,
) -> Result<Vec<LoadedSpec>> {
    let specs = match stem {
        Some(stem) => crate::flow::api_test::load_as(file, config, stem)?.specs,
        None => crate::flow::api_test::load(file, config)?,
    };
    let specs = specs.into_iter().map(|spec| LoadedSpec {
        id: spec.id.clone(),
        file: file.to_path_buf(),
        spec,
    });
    Ok(specs.collect())
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let ctx = || format!("failed to read directory '{}'", dir.display());
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(ctx)? {
        paths.push(entry.with_context(ctx)?.path());
    }
    paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(paths)
}

fn subdir_has_yaml(subdir: &Path) -> Result<bool> {
    for entry in sorted_dir_entries(subdir)? {
        if entry.extension().is_some_and(|e| e == "yaml") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The files of tests inside `subdir`, at any depth, each with the start of the ids of its tests:
/// the folders that lead to it and its name, joined by `.` (`auth/login.ts` is `auth.login`).
/// A `.ts` that is not a file of tests is a module of one, or is none of the suite. A link may lead
/// anywhere in the suite, and only a file of tests that leads out of it is an error.
fn nested_tests(dir: &Path, dir_canon: &Path, subdir: &Path) -> Result<BTreeMap<PathBuf, String>> {
    let mut found = BTreeMap::new();
    for file in crate::flow::covers::ts_files_listed(subdir)? {
        if !crate::flow::api_test::is_api_test(&file) {
            continue;
        }
        match file.canonicalize() {
            Ok(real) if real.starts_with(dir_canon) => {}
            _ => bail!("{}: link points outside suite directory", file.display()),
        }
        let relative = file.strip_prefix(dir).unwrap_or(&file).with_extension("");
        let parts: Vec<_> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        found.insert(file, parts.join("."));
    }
    Ok(found)
}

/// Validates `--parallel` and `--sha` against the [`Workbench`] configuration before running.
pub fn validate_suite_params(workbench: &Workbench, opts: &SuiteOptions<'_>) -> Result<()> {
    if opts.parallel == 0 {
        bail!("--parallel must be at least 1");
    }
    if let Some(sha_ref) = opts.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis run --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
        );
    }
    if opts.parallel > 1 && workbench.config.slots.is_none() && workbench.config.lifecycle.is_none()
    {
        bail!(
            "--parallel {} requires Level 2 configuration with 'slots' or 'lifecycle' configured (Level 1 runs sequentially with --parallel 1)",
            opts.parallel
        );
    }
    if opts.parallel > workbench.slots {
        bail!(
            "--parallel ({}) cannot exceed available slots ({}); pass --slots or increase slots.default",
            opts.parallel,
            workbench.slots
        );
    }
    Ok(())
}
