//! `checks.yaml`: the list of TLA+ model checks `anabasis check --manifest` runs,
//! plus selection (name, tag, folder) and the deterministic `--shard K/N` split.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::Model;
use crate::flow;

/// What a check must find for the manifest entry to count as met.
/// Written `expect: pass` or `expect: { violates: <Invariant> }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// The model holds: no invariant, property or assertion is violated.
    Pass,
    /// The model must be violated, by this invariant (or property) and no other:
    /// a model that stops catching the bug it was written for has regressed.
    Violates(String),
}

impl<'de> Deserialize<'de> for Expect {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Violates {
            violates: String,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Word(String),
            Violates(Violates),
        }
        match Raw::deserialize(de)? {
            Raw::Word(w) if w == "pass" => Ok(Expect::Pass),
            Raw::Word(w) => Err(serde::de::Error::custom(format!(
                "expect must be `pass` or `{{ violates: <Invariant> }}`, not `{w}`"
            ))),
            Raw::Violates(v) => Ok(Expect::Violates(v.violates)),
        }
    }
}

impl Expect {
    pub fn label(&self) -> String {
        match self {
            Expect::Pass => "pass".to_string(),
            Expect::Violates(name) => format!("violates {name}"),
        }
    }
}

/// Limits and options that entries inherit when they do not set their own.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    /// Wall-clock seconds one check may take.
    pub timeout_s: Option<u64>,
    /// Distinct states one check may reach.
    pub max_states: Option<u64>,
    /// Report a deadlock as a violation (default `false`).
    pub deadlock: Option<bool>,
    /// The most workers one check may use (default: its share of `--workers`).
    pub workers: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    /// The `.tla` file, or a flow file (`.ts`), relative to the manifest.
    pub spec: PathBuf,
    /// The `.cfg` file, relative to the manifest (default: `<spec>.cfg` next to the spec).
    pub cfg: Option<PathBuf>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Required for a `.tla`. A flow file says itself what must happen.
    pub expect: Option<Expect>,
    pub timeout_s: Option<u64>,
    pub max_states: Option<u64>,
    pub deadlock: Option<bool>,
    pub workers: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    #[serde(default)]
    pub defaults: Defaults,
    pub checks: Vec<Entry>,
}

/// One check, with paths resolved and limits merged.
#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub spec: PathBuf,
    pub cfg: PathBuf,
    /// The spec and configuration as the manifest names them (what reports show).
    pub spec_label: String,
    pub cfg_label: String,
    /// Folder of the spec, relative to the manifest (`.` for the manifest's own).
    pub dir: String,
    pub tags: Vec<String>,
    pub expect: Expect,
    pub timeout: Option<Duration>,
    pub max_states: Option<u64>,
    pub deadlock: bool,
    pub workers: Option<usize>,
    /// Where the model comes from.
    pub model: Model,
}

/// Which checks of the manifest to run.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Exact names, or patterns with `*` (any run of characters).
    pub names: Vec<String>,
    /// Keep checks with any of these tags.
    pub tags: Vec<String>,
    /// Drop checks with any of these tags.
    pub exclude_tags: Vec<String>,
    /// Keep checks whose spec sits in one of these folders (relative to the manifest).
    pub dirs: Vec<String>,
    pub shard: Option<Shard>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Shard {
    pub k: usize,
    pub n: usize,
}

impl Shard {
    pub fn parse(raw: &str) -> Result<Shard> {
        let invalid = || anyhow::anyhow!("invalid --shard '{raw}': expected K/N with 1 <= K <= N");
        let (k, n) = raw.split_once('/').ok_or_else(invalid)?;
        let (k, n): (usize, usize) = (
            k.trim().parse().map_err(|_| invalid())?,
            n.trim().parse().map_err(|_| invalid())?,
        );
        if n == 0 || k == 0 || k > n {
            return Err(invalid());
        }
        Ok(Shard { k, n })
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `*` matches any run of characters (including none); everything else is literal.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text.ends_with(last) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(at) => rest = &rest[at + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Folder of `spec` relative to the manifest folder, with `/` separators.
fn relative_dir(spec: &Path) -> String {
    let dir = spec.parent().unwrap_or(Path::new(""));
    let parts: Vec<String> = dir
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => Some("..".to_string()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

impl Manifest {
    /// Reads and validates `path`; every check's paths are resolved against its folder.
    pub fn load(path: &Path) -> Result<(Manifest, Vec<Check>)> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read manifest '{}'", path.display()))?;
        let manifest: Manifest = serde_yaml::from_str(&text)
            .with_context(|| format!("invalid manifest '{}'", path.display()))?;
        let base = path.parent().unwrap_or(Path::new(""));
        let checks = manifest.resolve(base)?;
        Ok((manifest, checks))
    }

    fn resolve(&self, base: &Path) -> Result<Vec<Check>> {
        if self.version != 1 {
            bail!("unsupported manifest version {} (expected 1)", self.version);
        }
        if self.checks.is_empty() {
            bail!("manifest has no checks");
        }
        let mut seen = BTreeSet::new();
        let mut out = Vec::with_capacity(self.checks.len());
        for entry in &self.checks {
            if !valid_name(&entry.name) {
                bail!(
                    "invalid check name '{}': use 1-128 characters from [A-Za-z0-9._-]",
                    entry.name
                );
            }
            if !seen.insert(entry.name.clone()) {
                bail!("duplicate check name '{}'", entry.name);
            }
            if let Some(Expect::Violates(inv)) = &entry.expect
                && !valid_ident(inv)
            {
                bail!(
                    "check '{}': expect.violates '{inv}' is not a TLA+ identifier",
                    entry.name
                );
            }
            for tag in &entry.tags {
                if !valid_name(tag) {
                    bail!("check '{}': invalid tag '{tag}'", entry.name);
                }
            }
            let timeout_s = entry.timeout_s.or(self.defaults.timeout_s);
            if timeout_s == Some(0) {
                bail!("check '{}': timeout_s must be at least 1", entry.name);
            }
            let max_states = entry.max_states.or(self.defaults.max_states);
            if max_states == Some(0) {
                bail!("check '{}': max_states must be at least 1", entry.name);
            }
            let workers = entry.workers.or(self.defaults.workers);
            if workers == Some(0) {
                bail!("check '{}': workers must be at least 1", entry.name);
            }
            let check = Check {
                name: entry.name.clone(),
                spec_label: entry.spec.to_string_lossy().into_owned(),
                cfg_label: String::new(),
                dir: relative_dir(&entry.spec),
                spec: base.join(&entry.spec),
                cfg: PathBuf::new(),
                tags: entry.tags.clone(),
                expect: Expect::Pass,
                timeout: timeout_s.map(Duration::from_secs),
                max_states,
                deadlock: false,
                workers,
                model: Model::Files,
            };
            if flow::is_flow(&entry.spec) {
                for (field, given) in [
                    ("expect", entry.expect.is_some()),
                    ("cfg", entry.cfg.is_some()),
                    ("deadlock", entry.deadlock.is_some()),
                ] {
                    if given {
                        bail!(
                            "check '{}': `{field}` is not for a flow file, which says itself what \
                             must happen",
                            entry.name
                        );
                    }
                }
                for c in check.of_flow() {
                    if c.name != entry.name && !seen.insert(c.name.clone()) {
                        bail!("duplicate check name '{}'", c.name);
                    }
                    out.push(c);
                }
                continue;
            }
            if entry.spec.extension().and_then(|e| e.to_str()) != Some("tla") {
                bail!(
                    "check '{}': spec '{}' is not a .tla file nor a flow file (.ts)",
                    entry.name,
                    entry.spec.display()
                );
            }
            let Some(expect) = entry.expect.clone() else {
                bail!("check '{}': `expect` is missing", entry.name);
            };
            let cfg = entry
                .cfg
                .clone()
                .unwrap_or_else(|| entry.spec.with_extension("cfg"));
            out.push(Check {
                cfg_label: cfg.to_string_lossy().into_owned(),
                cfg: base.join(cfg),
                expect,
                deadlock: entry.deadlock.or(self.defaults.deadlock).unwrap_or(false),
                ..check
            });
        }
        Ok(out)
    }
}

impl Check {
    /// The checks of the flow file in `spec`: the design, with this name, and
    /// each mutant, with its own after it. A file that cannot be read is one
    /// check, which says why.
    pub(super) fn of_flow(self) -> Vec<Check> {
        let read = flow::FlowFile::load(&self.spec, &self.spec_label)
            .and_then(|file| file.write_model().map(|()| Arc::new(file)));
        let file = match read {
            Ok(file) => file,
            Err(e) => {
                let model = Model::Unreadable(format!("{e:#}"));
                return vec![Check { model, ..self }];
            }
        };
        self.of_file(&file)
    }

    /// The checks of a flow file that was read.
    pub(super) fn of_file(self, file: &Arc<flow::FlowFile>) -> Vec<Check> {
        (0..file.checks())
            .map(|c| Check {
                name: match file.check_name(c) {
                    Some(mutant) => format!("{}.{mutant}", self.name),
                    None => self.name.clone(),
                },
                cfg_label: file.cfg_path(c).to_string_lossy().into_owned(),
                spec: file.tla_path(c),
                cfg: file.cfg_path(c),
                expect: match file.must_break(c) {
                    Some(rule) => Expect::Violates(rule.to_string()),
                    None => Expect::Pass,
                },
                max_states: self.max_states.or(file.limits().states),
                model: Model::Flow(file.clone(), c),
                ..self.clone()
            })
            .collect()
    }
}

/// Applies the selectors, then the shard. A selector that matches nothing is an
/// error (a typo must not turn into a green run).
pub fn select(checks: Vec<Check>, sel: &Selection) -> Result<Vec<Check>> {
    for pattern in &sel.names {
        if !checks.iter().any(|c| glob_match(pattern, &c.name)) {
            bail!("--name '{pattern}' matches no check in the manifest");
        }
    }
    for tag in &sel.tags {
        if !checks.iter().any(|c| c.tags.contains(tag)) {
            bail!("--tag '{tag}' matches no check in the manifest");
        }
    }
    let dirs: Vec<String> = sel
        .dirs
        .iter()
        .map(|d| d.trim_end_matches('/').trim_start_matches("./").to_string())
        .map(|d| if d.is_empty() { ".".into() } else { d })
        .collect();
    for dir in &dirs {
        if !checks.iter().any(|c| &c.dir == dir) {
            bail!("--dir '{dir}' matches no check in the manifest");
        }
    }
    let kept: Vec<Check> = checks
        .into_iter()
        .filter(|c| sel.names.is_empty() || sel.names.iter().any(|p| glob_match(p, &c.name)))
        .filter(|c| sel.tags.is_empty() || sel.tags.iter().any(|t| c.tags.contains(t)))
        .filter(|c| !sel.exclude_tags.iter().any(|t| c.tags.contains(t)))
        .filter(|c| dirs.is_empty() || dirs.contains(&c.dir))
        .collect();
    if kept.is_empty() {
        bail!("the selection matches no check");
    }
    Ok(match sel.shard {
        Some(shard) => apply_shard(kept, shard),
        None => kept,
    })
}

/// Deterministic split: entries that expect `pass` (the whole state space) are
/// dealt round-robin in manifest order, then the entries that expect a
/// violation (short runs) continue the same rotation, so every shard gets a
/// similar mix of slow and fast checks and a similar count, without weights.
fn apply_shard(checks: Vec<Check>, shard: Shard) -> Vec<Check> {
    let passes = checks.iter().filter(|c| c.expect == Expect::Pass).count();
    let (mut pass_i, mut viol_i) = (0usize, passes);
    checks
        .into_iter()
        .filter(|c| {
            let idx = if c.expect == Expect::Pass {
                pass_i += 1;
                pass_i - 1
            } else {
                viol_i += 1;
                viol_i - 1
            };
            idx % shard.n == shard.k - 1
        })
        .collect()
}
