//! Instant repository onboarding (`anabasis setup`): auto-detects project
//! stack, writes a tailored `anabasis.yaml` and `specs/health.yaml`, ensures
//! `.anabasis/` is ignored in `.gitignore`, installs the Anabasis coding-agent
//! `SKILL.md` into `.agents/skills/anabasis/` and/or `.claude/skills/anabasis/`,
//! and optionally merges the native MCP server entry into `.mcp.json`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::ProjectConfig;

/// Target directory policy for installing the embedded Anabasis coding-agent skill.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AgentsTarget {
    /// Install into `.claude/skills/anabasis/SKILL.md` if `.claude/` exists and `.agents/` does
    /// not; both if both exist; otherwise `.agents/skills/anabasis/SKILL.md`.
    #[default]
    Auto,
    /// Always install into `.agents/skills/anabasis/SKILL.md`.
    Agents,
    /// Always install into `.claude/skills/anabasis/SKILL.md`.
    Claude,
    /// Install into both `.agents/skills/anabasis/SKILL.md` and `.claude/skills/anabasis/SKILL.md`.
    Both,
    /// Skip skill installation.
    None,
}

/// Options controlling [`setup_project`].
#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub dir: PathBuf,
    pub agents: AgentsTarget,
    pub mcp: bool,
    pub level: u8,
    pub force: bool,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("."),
            agents: AgentsTarget::Auto,
            mcp: false,
            level: 1,
            force: false,
        }
    }
}

/// Repository paths detected by `anabasis setup`, expressed as relative POSIX
/// paths under the project root (or clean defaults when the repo is new).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetectedLayout {
    pub config_path: String,
    pub specs_dir: String,
    pub example_spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_maps_dir: Option<String>,
    pub example_action_map: String,
    pub mutants_dir: String,
    pub formal_dir: String,
    pub example_tla: String,
}

impl Default for DetectedLayout {
    fn default() -> Self {
        Self {
            config_path: "anabasis.yaml".to_string(),
            specs_dir: "specs".to_string(),
            example_spec: "specs/health.yaml".to_string(),
            action_maps_dir: None,
            example_action_map: "action-map.yaml".to_string(),
            mutants_dir: "mutants".to_string(),
            formal_dir: "formal".to_string(),
            example_tla: "formal/Model.tla".to_string(),
        }
    }
}

impl DetectedLayout {
    /// Safely inspects `dir` for existing Anabasis config, specs, action maps,
    /// mutants, and TLA+ models without leaving `dir` or following symlinks.
    pub fn detect(dir: &Path) -> Self {
        detect_layout_details(dir).layout
    }
}

/// Structured JSON summary emitted by `anabasis setup`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetupSummary {
    pub dir: PathBuf,
    pub level: u8,
    pub config_path: PathBuf,
    pub spec_path: PathBuf,
    pub skills_written: Vec<PathBuf>,
    pub mcp_config_path: Option<PathBuf>,
    pub detected_stack: Vec<String>,
    pub detected_layout: DetectedLayout,
    pub gitignore_updated: bool,
}

/// Embedded default high-signal `SKILL.md` installed for coding agents when no
/// custom repository layout is detected.
pub const ANABASIS_SKILL_MD: &str = r#"---
name: anabasis
description: Black-box backend verification, TLA+ trace conformance, formal mutation testing, model-guided fuzzing, and tamper-evident Proof-Carrying PR bundles with Anabasis v2.
---

# Anabasis v2 Verification Skill

Use Anabasis v2 to verify backend services with executable YAML reproduction specs, embedded TLA+ trace conformance, formal mutation scoring, model-guided concurrency fuzzing, and tamper-evident PR proof bundles.

## Detected Repository Layout

- **Config:** `anabasis.yaml`
- **Specs:** `specs/` (example: `specs/health.yaml`)
- **Action maps:** `action-map.yaml`
- **Mutants:** `mutants/`
- **TLA+ models:** `formal/` (example: `formal/Model.tla`)

## Proof-Carrying PR Workflow

1. **Check environment (read-only):**
   `anabasis doctor`
2. **Validate config, specs, and TLA+ models (offline, no services started):**
   `anabasis validate specs/`
3. **Run single spec or full suite with TLA+ action coverage:**
   `anabasis run specs/health.yaml --out .anabasis/evidence/run`
   `anabasis suite specs/ --out .anabasis/evidence/suite`
4. **Prove bugfixes with before/after pairs (2x each side):**
   `anabasis pair specs/health.yaml --before <bug-sha> --after <fix-sha>`
5. **Prove specs and TLA+ models kill real mutations:**
   `anabasis mutant specs/health.yaml --mutant mutants/<patch.diff>`
   `anabasis mutant-suite specs/ --mutants mutants/ --out .anabasis/evidence/mutant-suite`
6. **Synthesize missing specs or fuzz concurrency with automatic shrinking:**
   `anabasis synthesize --spec formal/Model.tla --map action-map.yaml --out specs/synth.yaml`
   `anabasis explore --spec formal/Model.tla --map action-map.yaml --out .anabasis/evidence/explore`
7. **Compile and verify the tamper-evident PR proof bundle + dual-track replay:**
   `anabasis pr-proof --suite .anabasis/evidence/suite/suite.json --out .anabasis/evidence/pr-proof`
   `anabasis pr-proof --verify .anabasis/evidence/pr-proof/pr-proof.json`
   Inspect `replay.html` (dual-track: concrete HTTP/DB/Redis steps synchronized with formal TLA+ states) and `pr-proof.md`.
8. **Clean up managed services and slots:**
   `anabasis down`

## Anabasis v2.2 Authoring & Tooling Tips

- **Keep formal specs DRY with `formal.observe_defaults`:** Declare shared `probes` and `state` projections once under `formal.observe_defaults` (in specs and action maps) so `formal.initial` and step `observe:` blocks only declare overrides; `anabasis synthesize` and `anabasis explore` preserve `observe_defaults` and emit compact specs automatically.
- **Observe every step (`formal.hidden` is `0`):** To let an internal action go unobserved, set `hidden: N` and name it in `formal.hidden_actions`. Never list an action a request, job or webhook performs: the checker would infer it and hide a real bug. On `http_concurrent` steps, name the action of each request in `observe.burst`.
- **Native MCP server (`anabasis mcp`):** When `.mcp.json` is configured, prefer the in-process `anabasis_*` MCP tools for structured, single-exit redacted outputs without shell parsing.

## Safety & Verification Rules

- **Loopback-only by default:** target `127.0.0.1`, `localhost`, or `[::1]` only; never point verification specs at production endpoints.
- **Respect `env_guard`:** keep `dead_proxy: http://127.0.0.1:9` and synthetic prefixes (`qa-`, `verify-`, `test-`) enabled so outbound network leaks fail fast.
- **Single-exit redaction:** all evidence and MCP outputs scrub secret keys and JWTs as `<redacted>` / `<redacted-jwt>`. Never echo raw secrets or bypass redaction audits.
- **Standard exit codes:**
  - `0` — pass / valid / verified / mutant killed
  - `1` — behavioral failure / surviving mutant / flaky / tampered proof / unhealthy doctor
  - `2` — inconclusive / environment error
  - `3` — invalid input / CLI or config error / refused mutant
- **Never fabricate results:** always run the Anabasis CLI or MCP tools (`anabasis_*`) and report actual verdicts, exit codes, and artifact paths.
"#;

/// Renders the Anabasis coding-agent `SKILL.md` tailored to the repository's
/// detected paths (or clean defaults when the repository is new).
pub fn render_skill_md(layout: &DetectedLayout) -> String {
    let config_path = &layout.config_path;
    let specs_dir = &layout.specs_dir;
    let example_spec = &layout.example_spec;
    let example_action_map = &layout.example_action_map;
    let mutants_dir = &layout.mutants_dir;
    let formal_dir = &layout.formal_dir;
    let example_tla = &layout.example_tla;
    let synth_out = format!("{specs_dir}/synth.yaml");
    let action_maps_line = match &layout.action_maps_dir {
        Some(dir) => format!("`{dir}/` (example: `{example_action_map}`)"),
        None => format!("`{example_action_map}`"),
    };
    let cli = if config_path == "anabasis.yaml" {
        "anabasis".to_string()
    } else {
        format!("anabasis --config {config_path}")
    };

    format!(
        r#"---
name: anabasis
description: Black-box backend verification, TLA+ trace conformance, formal mutation testing, model-guided fuzzing, and tamper-evident Proof-Carrying PR bundles with Anabasis v2.
---

# Anabasis v2 Verification Skill

Use Anabasis v2 to verify backend services with executable YAML reproduction specs, embedded TLA+ trace conformance, formal mutation scoring, model-guided concurrency fuzzing, and tamper-evident PR proof bundles.

## Detected Repository Layout

- **Config:** `{config_path}`
- **Specs:** `{specs_dir}/` (example: `{example_spec}`)
- **Action maps:** {action_maps_line}
- **Mutants:** `{mutants_dir}/`
- **TLA+ models:** `{formal_dir}/` (example: `{example_tla}`)

## Proof-Carrying PR Workflow

1. **Check environment (read-only):**
   `{cli} doctor`
2. **Validate config, specs, and TLA+ models (offline, no services started):**
   `{cli} validate {specs_dir}/`
3. **Run single spec or full suite with TLA+ action coverage:**
   `{cli} run {example_spec} --out .anabasis/evidence/run`
   `{cli} suite {specs_dir}/ --out .anabasis/evidence/suite`
4. **Prove bugfixes with before/after pairs (2x each side):**
   `{cli} pair {example_spec} --before <bug-sha> --after <fix-sha>`
5. **Prove specs and TLA+ models kill real mutations:**
   `{cli} mutant {example_spec} --mutant {mutants_dir}/<patch.diff>`
   `{cli} mutant-suite {specs_dir}/ --mutants {mutants_dir}/ --out .anabasis/evidence/mutant-suite`
6. **Synthesize missing specs or fuzz concurrency with automatic shrinking:**
   `{cli} synthesize --spec {example_tla} --map {example_action_map} --out {synth_out}`
   `{cli} explore --spec {example_tla} --map {example_action_map} --out .anabasis/evidence/explore`
7. **Compile and verify the tamper-evident PR proof bundle + dual-track replay:**
   `{cli} pr-proof --suite .anabasis/evidence/suite/suite.json --out .anabasis/evidence/pr-proof`
   `{cli} pr-proof --verify .anabasis/evidence/pr-proof/pr-proof.json`
   Inspect `replay.html` (dual-track: concrete HTTP/DB/Redis steps synchronized with formal TLA+ states) and `pr-proof.md`.
8. **Clean up managed services and slots:**
   `{cli} down`

## Anabasis v2.2 Authoring & Tooling Tips

- **Keep formal specs DRY with `formal.observe_defaults`:** Declare shared `probes` and `state` projections once under `formal.observe_defaults` (in specs and action maps) so `formal.initial` and step `observe:` blocks only declare overrides; `anabasis synthesize` and `anabasis explore` preserve `observe_defaults` and emit compact specs automatically.
- **Observe every step (`formal.hidden` is `0`):** To let an internal action go unobserved, set `hidden: N` and name it in `formal.hidden_actions`. Never list an action a request, job or webhook performs: the checker would infer it and hide a real bug. On `http_concurrent` steps, name the action of each request in `observe.burst`.
- **Native MCP server (`anabasis mcp`):** When `.mcp.json` is configured, prefer the in-process `anabasis_*` MCP tools for structured, single-exit redacted outputs without shell parsing.

## Safety & Verification Rules

- **Loopback-only by default:** target `127.0.0.1`, `localhost`, or `[::1]` only; never point verification specs at production endpoints.
- **Respect `env_guard`:** keep `dead_proxy: http://127.0.0.1:9` and synthetic prefixes (`qa-`, `verify-`, `test-`) enabled so outbound network leaks fail fast.
- **Single-exit redaction:** all evidence and MCP outputs scrub secret keys and JWTs as `<redacted>` / `<redacted-jwt>`. Never echo raw secrets or bypass redaction audits.
- **Standard exit codes:**
  - `0` — pass / valid / verified / mutant killed
  - `1` — behavioral failure / surviving mutant / flaky / tampered proof / unhealthy doctor
  - `2` — inconclusive / environment error
  - `3` — invalid input / CLI or config error / refused mutant
- **Never fabricate results:** always run the Anabasis CLI or MCP tools (`anabasis_*`) and report actual verdicts, exit codes, and artifact paths.
"#
    )
}

const STARTER_HEALTH_SPEC: &str = r#"id: health-check
title: Service responds 200 on GET /health
source: starter
requires:
  services: [api]
steps:
  - type: http
    name: check-health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#;

const CONFIG_FILE_CANDIDATES: &[&str] = &["anabasis.yaml", "anabasis.yml"];
const SPECS_DIR_CANDIDATES: &[&str] = &[
    "qa/anabasis/specs",
    "anabasis/formal",
    "anabasis/specs",
    "specs",
];
const ACTION_MAPS_DIR_CANDIDATES: &[&str] = &[
    "qa/anabasis/action-maps",
    "anabasis/action-maps",
    "action-maps",
];
const ACTION_MAP_FILE_CANDIDATES: &[&str] = &["action-map.yaml", "action_map.yaml"];
const MUTANTS_DIR_CANDIDATES: &[&str] = &["qa/anabasis/mutants", "anabasis/mutants", "mutants"];
const FORMAL_TLA_MAX_DEPTH: usize = 2;

#[derive(Debug)]
struct DetectedLayoutDetails {
    layout: DetectedLayout,
    has_existing_specs: bool,
    only_starter_health_spec: bool,
    has_formal_dir: bool,
    tla_files: Vec<String>,
}

fn detect_layout_details(dir: &Path) -> DetectedLayoutDetails {
    let config_path = CONFIG_FILE_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| is_safe_file(dir, candidate))
        .unwrap_or("anabasis.yaml")
        .to_string();

    // Prioritize existing specs directories containing `.yaml` files; otherwise fall back
    // to an existing empty candidate dir, and finally default `specs`.
    let mut specs_dir = "specs".to_string();
    let mut example_spec = "specs/health.yaml".to_string();
    let mut has_existing_specs = false;
    let mut only_starter_health_spec = false;

    if let Some((found_dir, yaml_files)) = SPECS_DIR_CANDIDATES.iter().copied().find_map(|cand| {
        let files = list_safe_files_with_ext(dir, cand, "yaml");
        (!files.is_empty()).then_some((cand, files))
    }) {
        specs_dir = found_dir.to_string();
        only_starter_health_spec =
            yaml_files.len() == 1 && yaml_files[0] == format!("{found_dir}/health.yaml");
        example_spec = yaml_files[0].clone();
        has_existing_specs = true;
    } else if let Some(found_dir) = SPECS_DIR_CANDIDATES
        .iter()
        .copied()
        .find(|cand| is_safe_dir(dir, cand))
    {
        specs_dir = found_dir.to_string();
        example_spec = format!("{found_dir}/health.yaml");
    }

    // Action maps: prioritize existing candidate dirs containing `.yaml` files, then
    // existing root action-map files (`action-map.yaml`, `action_map.yaml`), then an
    // existing empty candidate dir, and finally default `action-map.yaml`.
    let mut action_maps_dir: Option<String> = None;
    let mut example_action_map = "action-map.yaml".to_string();

    if let Some((found_dir, yaml_files)) =
        ACTION_MAPS_DIR_CANDIDATES.iter().copied().find_map(|cand| {
            let files = list_safe_files_with_ext(dir, cand, "yaml");
            (!files.is_empty()).then_some((cand, files))
        })
    {
        action_maps_dir = Some(found_dir.to_string());
        example_action_map = yaml_files[0].clone();
    } else if let Some(found_file) = ACTION_MAP_FILE_CANDIDATES
        .iter()
        .copied()
        .find(|cand| is_safe_file(dir, cand))
    {
        action_maps_dir = ACTION_MAPS_DIR_CANDIDATES
            .iter()
            .copied()
            .find(|cand| is_safe_dir(dir, cand))
            .map(String::from);
        example_action_map = found_file.to_string();
    } else if let Some(found_dir) = ACTION_MAPS_DIR_CANDIDATES
        .iter()
        .copied()
        .find(|cand| is_safe_dir(dir, cand))
    {
        action_maps_dir = Some(found_dir.to_string());
    }

    // Mutants directory: prioritize candidate dir containing `.diff` patches, then any
    // existing candidate dir, and finally default `mutants`.
    let mutants_dir = MUTANTS_DIR_CANDIDATES
        .iter()
        .copied()
        .find(|cand| !list_safe_files_with_ext(dir, cand, "diff").is_empty())
        .or_else(|| {
            MUTANTS_DIR_CANDIDATES
                .iter()
                .copied()
                .find(|cand| is_safe_dir(dir, cand))
        })
        .unwrap_or("mutants")
        .to_string();

    // TLA+ formal directory and first `.tla` model up to depth 2.
    let has_formal_dir = is_safe_dir(dir, "formal");
    let tla_files = if has_formal_dir {
        list_safe_files_recursive(dir, "formal", "tla", FORMAL_TLA_MAX_DEPTH)
    } else {
        Vec::new()
    };
    let example_tla = tla_files
        .first()
        .cloned()
        .unwrap_or_else(|| "formal/Model.tla".to_string());

    DetectedLayoutDetails {
        layout: DetectedLayout {
            config_path,
            specs_dir,
            example_spec,
            action_maps_dir,
            example_action_map,
            mutants_dir,
            formal_dir: "formal".to_string(),
            example_tla,
        },
        has_existing_specs,
        only_starter_health_spec,
        has_formal_dir,
        tla_files,
    }
}

#[derive(Debug, Default)]
struct DetectedRepo {
    has_package_json: bool,
    has_bun: bool,
    has_pnpm: bool,
    has_rust: bool,
    has_python: bool,
    has_go: bool,
    compose_file: Option<String>,
    has_prisma: bool,
    has_formal_dir: bool,
    tla_files: Vec<String>,
    layout: DetectedLayout,
    has_existing_specs: bool,
    only_starter_health_spec: bool,
}

impl DetectedRepo {
    fn detect(dir: &Path) -> Self {
        let layout_details = detect_layout_details(dir);
        Self {
            has_package_json: is_safe_file(dir, "package.json"),
            has_bun: is_safe_file(dir, "bun.lock") || is_safe_file(dir, "bun.lockb"),
            has_pnpm: is_safe_file(dir, "pnpm-lock.yaml"),
            has_rust: is_safe_file(dir, "Cargo.toml"),
            has_python: is_safe_file(dir, "pyproject.toml"),
            has_go: is_safe_file(dir, "go.mod"),
            compose_file: [
                "compose.yaml",
                "docker-compose.yml",
                "docker-compose.yaml",
                "compose.yml",
            ]
            .into_iter()
            .find(|name| is_safe_file(dir, name))
            .map(String::from),
            has_prisma: is_safe_file(dir, "prisma/schema.prisma"),
            has_formal_dir: layout_details.has_formal_dir,
            tla_files: layout_details.tla_files,
            layout: layout_details.layout,
            has_existing_specs: layout_details.has_existing_specs,
            only_starter_health_spec: layout_details.only_starter_health_spec,
        }
    }

    fn stack_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        if self.has_package_json {
            labels.push("node".to_string());
        }
        if self.has_bun {
            labels.push("bun".to_string());
        }
        if self.has_pnpm {
            labels.push("pnpm".to_string());
        }
        if self.has_rust {
            labels.push("rust".to_string());
        }
        if self.has_python {
            labels.push("python".to_string());
        }
        if self.has_go {
            labels.push("go".to_string());
        }
        if self.compose_file.is_some() {
            labels.push("docker-compose".to_string());
        }
        if self.has_prisma {
            labels.push("prisma".to_string());
        }
        if !self.tla_files.is_empty() {
            labels.push("tla+".to_string());
        } else if self.has_formal_dir {
            labels.push("formal".to_string());
        }
        labels
    }

    fn default_dev_port(&self) -> u16 {
        if self.has_package_json || self.has_bun || self.has_pnpm {
            3000
        } else if self.has_python {
            8000
        } else if self.has_go || self.has_rust {
            8080
        } else {
            3000
        }
    }

    fn suggested_start_cmd(&self) -> &'static str {
        if self.has_bun {
            "bun run dev"
        } else if self.has_pnpm {
            "pnpm dev"
        } else if self.has_package_json {
            "npm run dev"
        } else if self.has_rust {
            "cargo run"
        } else if self.has_python {
            "uvicorn app.main:app --host 127.0.0.1 --port 8000"
        } else if self.has_go {
            "go run ."
        } else {
            "python3 server.py"
        }
    }

    fn suggested_prepare_cmd(&self) -> &'static str {
        if self.has_bun {
            "bun install --frozen-lockfile"
        } else if self.has_pnpm {
            "pnpm install --frozen-lockfile"
        } else if self.has_package_json {
            "npm ci"
        } else if self.has_rust {
            "cargo fetch --locked"
        } else if self.has_python {
            "uv sync --frozen"
        } else if self.has_go {
            "go mod download"
        } else {
            "echo 'TODO: install dependencies in {{worktree}}'"
        }
    }
}

/// Runs repository auto-detection and sets up Anabasis config, starter spec,
/// `.gitignore`, coding-agent skills, and optional `.mcp.json`.
pub fn setup_project(opts: &SetupOptions) -> Result<SetupSummary> {
    if !matches!(opts.level, 1 | 2) {
        bail!("--level must be 1 or 2, got {}", opts.level);
    }

    let dir = &opts.dir;
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "setup target '{}' must be a non-symlink directory",
                dir.display()
            );
        }
    } else {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory '{}'", dir.display()))?;
    }

    let detected = DetectedRepo::detect(dir);
    let detected_stack = detected.stack_labels();
    let detected_layout = detected.layout.clone();
    let config_yaml = render_config_yaml(opts.level, &detected, &detected_stack);
    let skill_md = render_skill_md(&detected_layout);

    // Self-check: generated config must always pass strict schema validation.
    ProjectConfig::parse_str(&config_yaml)
        .context("internal error: generated anabasis.yaml failed validation")?;

    let config_path = dir.join(&detected_layout.config_path);
    let spec_path = dir.join(&detected_layout.example_spec);
    let gitignore_path = dir.join(".gitignore");
    let skill_targets = resolve_skill_targets(dir, opts.agents);
    let mcp_path = opts.mcp.then(|| dir.join(".mcp.json"));

    // Pre-flight checks BEFORE mutating any files on disk so failures leave state clean.
    ensure_no_symlink_components(dir, &config_path)?;
    let config_exists = path_exists(&config_path);

    let mut missing_skills = false;
    for skill_path in &skill_targets {
        ensure_no_symlink_components(dir, skill_path)?;
        if path_exists(skill_path) {
            if !opts.force {
                bail!(
                    "refusing to overwrite existing '{}' (pass --force to overwrite)",
                    skill_path.display()
                );
            }
        } else {
            missing_skills = true;
        }
    }

    ensure_no_symlink_components(dir, &gitignore_path)?;
    let gitignore_plan = plan_gitignore_update(&gitignore_path)?;

    let (mcp_rendered, mcp_changed) = match &mcp_path {
        Some(path) => {
            ensure_no_symlink_components(dir, path)?;
            let (rendered, changed) = plan_mcp_json(path, opts.force)?;
            (Some(rendered), changed)
        }
        None => (None, false),
    };

    // When `anabasis.yaml` already exists and `--force` is not passed, preserve it if the
    // caller is installing missing agent skills or adding the MCP entry (e.g.
    // `anabasis setup --agents claude` in an already-configured repo). Otherwise refuse.
    let write_config = if !config_exists || opts.force {
        true
    } else if missing_skills || mcp_changed {
        false
    } else {
        bail!(
            "refusing to overwrite existing '{}' (pass --force to overwrite)",
            config_path.display()
        );
    };

    // Only write the starter health spec when initializing config and no real specs exist
    // (or when `--force` refreshes a repo whose only spec is the starter `health.yaml`).
    let write_spec = write_config
        && (!detected.has_existing_specs || (opts.force && detected.only_starter_health_spec))
        && (opts.force || !path_exists(&spec_path));
    if write_spec {
        ensure_no_symlink_components(dir, &spec_path)?;
    }

    // Perform writes after all pre-flight checks succeed.
    if write_config {
        std::fs::write(&config_path, &config_yaml)
            .with_context(|| format!("failed to write '{}'", config_path.display()))?;
    }

    if write_spec {
        if let Some(parent) = spec_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
        }
        std::fs::write(&spec_path, STARTER_HEALTH_SPEC)
            .with_context(|| format!("failed to write '{}'", spec_path.display()))?;
    }

    let gitignore_updated = if let Some(new_contents) = gitignore_plan {
        std::fs::write(&gitignore_path, new_contents)
            .with_context(|| format!("failed to write '{}'", gitignore_path.display()))?;
        true
    } else {
        false
    };

    for skill_path in &skill_targets {
        if let Some(parent) = skill_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
        }
        std::fs::write(skill_path, &skill_md)
            .with_context(|| format!("failed to write '{}'", skill_path.display()))?;
    }

    if let (Some(path), Some(rendered)) = (&mcp_path, &mcp_rendered) {
        std::fs::write(path, rendered)
            .with_context(|| format!("failed to write '{}'", path.display()))?;
    }

    Ok(SetupSummary {
        dir: dir.to_path_buf(),
        level: opts.level,
        config_path,
        spec_path,
        skills_written: skill_targets,
        mcp_config_path: mcp_path,
        detected_stack,
        detected_layout,
        gitignore_updated,
    })
}

/// Resolves a relative POSIX path under `root`, rejecting empty/parent components
/// and any symlink along the path so detection can never escape `root`.
fn resolve_safe_path(root: &Path, rel: &str) -> Option<(PathBuf, std::fs::Metadata)> {
    let mut cur = root.to_path_buf();
    let mut last_meta = None;
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        last_meta = Some(meta);
    }
    Some((cur, last_meta?))
}

fn is_safe_file(root: &Path, rel: &str) -> bool {
    resolve_safe_path(root, rel).is_some_and(|(_, meta)| meta.is_file())
}

fn is_safe_dir(root: &Path, rel: &str) -> bool {
    resolve_safe_path(root, rel).is_some_and(|(_, meta)| meta.is_dir())
}

/// Lists immediate non-symlink regular files with extension `ext` under `rel_dir`,
/// sorted lexicographically as relative POSIX paths.
fn list_safe_files_with_ext(root: &Path, rel_dir: &str, ext: &str) -> Vec<String> {
    let Some((dir_path, meta)) = resolve_safe_path(root, rel_dir) else {
        return Vec::new();
    };
    if !meta.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&dir_path) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if Path::new(name).extension().and_then(|e| e.to_str()) == Some(ext) {
            files.push(format!("{rel_dir}/{name}"));
        }
    }
    files.sort();
    files
}

/// Lists non-symlink regular files with extension `ext` recursively under `rel_dir`
/// up to `max_depth` levels (`1` = direct children only, `2` = direct children and
/// immediate subdirectories), sorted lexicographically as relative POSIX paths.
fn list_safe_files_recursive(
    root: &Path,
    rel_dir: &str,
    ext: &str,
    max_depth: usize,
) -> Vec<String> {
    let Some((dir_path, meta)) = resolve_safe_path(root, rel_dir) else {
        return Vec::new();
    };
    if !meta.is_dir() || max_depth == 0 {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_safe_files_recursive(&dir_path, rel_dir, ext, max_depth, &mut files);
    files.sort();
    files
}

fn collect_safe_files_recursive(
    dir_path: &Path,
    rel_prefix: &str,
    ext: &str,
    remaining_depth: usize,
    out: &mut Vec<String>,
) {
    if remaining_depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir_path) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let rel_path = format!("{rel_prefix}/{name}");
        if ft.is_file() {
            if Path::new(name).extension().and_then(|e| e.to_str()) == Some(ext) {
                out.push(rel_path);
            }
        } else if ft.is_dir() && remaining_depth > 1 {
            collect_safe_files_recursive(&entry.path(), &rel_path, ext, remaining_depth - 1, out);
        }
    }
}

fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through symlink '{}'", path.display());
    }
    Ok(())
}

fn ensure_no_symlink_components(base: &Path, target: &Path) -> Result<()> {
    let Ok(rel) = target.strip_prefix(base) else {
        return ensure_not_symlink(target);
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        ensure_not_symlink(&cur)?;
    }
    Ok(())
}

fn resolve_skill_targets(dir: &Path, agents: AgentsTarget) -> Vec<PathBuf> {
    let agents_skill = dir
        .join(".agents")
        .join("skills")
        .join("anabasis")
        .join("SKILL.md");
    let claude_skill = dir
        .join(".claude")
        .join("skills")
        .join("anabasis")
        .join("SKILL.md");

    match agents {
        AgentsTarget::Auto => {
            let has_claude = dir.join(".claude").is_dir();
            let has_agents = dir.join(".agents").is_dir();
            if has_claude && !has_agents {
                vec![claude_skill]
            } else if has_claude && has_agents {
                vec![agents_skill, claude_skill]
            } else {
                vec![agents_skill]
            }
        }
        AgentsTarget::Agents => vec![agents_skill],
        AgentsTarget::Claude => vec![claude_skill],
        AgentsTarget::Both => vec![agents_skill, claude_skill],
        AgentsTarget::None => Vec::new(),
    }
}

/// Plans an idempotent `.gitignore` update guaranteeing `.anabasis/` is ignored.
/// Returns `Ok(None)` when `.anabasis/` is already covered.
fn plan_gitignore_update(path: &Path) -> Result<Option<String>> {
    if !path_exists(path) {
        return Ok(Some(".anabasis/\n".to_string()));
    }
    let existing = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read '{}'", path.display()))?;
    let already_ignored = existing.lines().any(|line| {
        let trimmed = line.trim();
        matches!(
            trimmed,
            ".anabasis" | ".anabasis/" | "/.anabasis" | "/.anabasis/"
        )
    });
    if already_ignored {
        return Ok(None);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(".anabasis/\n");
    Ok(Some(updated))
}

/// Plans a safe merge of `"anabasis": { "command": "anabasis", "args": ["mcp"] }`
/// into `<dir>/.mcp.json`, preserving all existing top-level keys and `mcpServers`.
/// Returns `(rendered_json, changed)`.
fn plan_mcp_json(path: &Path, force: bool) -> Result<(String, bool)> {
    let desired_entry = json!({
        "command": "anabasis",
        "args": ["mcp"]
    });

    let existed = path_exists(path);
    let mut root = if existed {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read '{}'", path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in '{}'", path.display()))?;
        match parsed {
            Value::Object(map) => map,
            _ => bail!("'{}' must contain a JSON object", path.display()),
        }
    } else {
        Map::new()
    };

    let servers_val = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers_val.as_object_mut() else {
        bail!("'mcpServers' in '{}' must be a JSON object", path.display());
    };

    let already_matches = match servers.get("anabasis") {
        Some(existing) if existing == &desired_entry => true,
        Some(_) if !force => {
            bail!(
                "refusing to overwrite existing 'anabasis' entry in '{}' (pass --force to overwrite)",
                path.display()
            );
        }
        _ => false,
    };
    servers.insert("anabasis".to_string(), desired_entry);

    let rendered = serde_json::to_string_pretty(&Value::Object(root))
        .context("failed to serialize .mcp.json")?;
    Ok((format!("{rendered}\n"), !existed || !already_matches))
}

fn render_config_yaml(level: u8, detected: &DetectedRepo, stack_labels: &[String]) -> String {
    let stack_header = if stack_labels.is_empty() {
        "# Generated by `anabasis setup`\n".to_string()
    } else {
        format!(
            "# Generated by `anabasis setup` (detected: {})\n",
            stack_labels.join(", ")
        )
    };

    if level == 2 {
        return render_level2_config_yaml(&stack_header, detected);
    }

    let port = detected.default_dev_port();
    let start_cmd = detected.suggested_start_cmd();

    let mut out = String::new();
    out.push_str(&stack_header);
    out.push_str(&format!(
        r#"version: 2

services:
  api:
    url: http://127.0.0.1:{port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 30

# Optional: let Anabasis start and stop a local process instead of `url`:
#   api:
#     start: "{start_cmd}"
#     port: {port}
#     healthcheck:
#       path: /health
#       status: 200
#       timeout_s: 30
"#
    ));

    if let Some(compose_file) = &detected.compose_file {
        out.push_str(&format!(
            r#"
# Detected Docker Compose file (`{compose_file}`):
# compose:
#   file: {compose_file}
#   down_volumes: true
"#
        ));
    }

    if detected.has_prisma {
        out.push_str(
            r#"
# Detected Prisma schema (`prisma/schema.prisma`):
# database:
#   kind: postgres
#   url: postgres://app:app@127.0.0.1:5432/app_test
# reset: "npx prisma migrate reset --force --skip-seed"
"#,
        );
    } else {
        out.push_str(
            r#"
# Optional: Postgres, Redis, and reset command:
# database:
#   kind: postgres
#   url: postgres://app:app@127.0.0.1:5432/app_test
#
# redis:
#   url: redis://127.0.0.1:6379
#
# reset: "psql $DATABASE_URL -c 'TRUNCATE items RESTART IDENTITY CASCADE'"
"#,
        );
    }

    if detected.has_formal_dir {
        out.push_str(
            r#"
formal:
  library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
"#,
        );
    } else {
        out.push_str(
            r#"
# Optional: TLA+ formal conformance defaults:
# formal:
#   library_paths: ["formal"]
#   default_hidden: 0
#   default_stutter: true
#   default_limit: 100000
"#,
        );
    }

    out
}

fn render_level2_config_yaml(stack_header: &str, detected: &DetectedRepo) -> String {
    let prepare_cmd = detected.suggested_prepare_cmd();
    let copy_hint = if detected.has_package_json || detected.has_bun || detected.has_pnpm {
        "  # copy_from_clean: [\"node_modules\"]\n"
    } else {
        ""
    };
    let compose_hint = match &detected.compose_file {
        Some(file) => format!(
            "\n# Detected Docker Compose file (`{file}`):\n# compose:\n#   file: {file}\n#   down_volumes: true\n"
        ),
        None => String::new(),
    };
    let formal_block = if detected.has_formal_dir {
        r#"
formal:
  library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
"#
    } else {
        r#"
formal:
  # library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
"#
    };

    format!(
        r#"{stack_header}version: 2

repo: .
workdir: .anabasis

services:
  api:
    port: 18080
    log_file: .anabasis/logs/api.log
    pid_file: .anabasis/api.pid
    healthcheck:
      path: /health
      status: 200
      timeout_s: 60
{compose_hint}
database:
  kind: postgres
  port: 55432
  database: app_verify
  template: app_verify_clean
  admin_url: "host=127.0.0.1 port={{{{database.port}}}} user=postgres password=postgres dbname=postgres connect_timeout=5"
  role:
    name: app_verify_repro
    password: verify-repro-password

redis:
  port: 56379
  flush_on_reset: true

env_guard:
  dead_proxy: http://127.0.0.1:9
  synthetic_prefixes: [qa-, verify-, test-]

slots:
  default: 2
  max: 4
  port_offset:
    base: 2000
    step: 100
  env:
    ANABASIS_WORKTREE: "{{{{worktree}}}}"
    API_PORT: "{{{{services.api.port}}}}"
    PG_PORT: "{{{{database.port}}}}"
    REDIS_PORT: "{{{{redis.port}}}}"

lifecycle:
  prepare: "{prepare_cmd}"
  up: "echo 'TODO: start {{{{services}}}} using {{{{env_file}}}}'"
  down: "echo 'TODO: stop services for slot {{{{slot}}}}'"
  teardown: "echo 'TODO: remove slot {{{{slot}}}} containers and volumes'"

mutant:
  allow_paths: ["src/"]
{copy_hint}{formal_block}"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_stacks_and_enables_formal_library_paths_when_formal_dir_exists() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(tmp.path().join("bun.lock"), "").unwrap();
        std::fs::write(tmp.path().join("compose.yaml"), "services: {}\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("prisma")).unwrap();
        std::fs::write(tmp.path().join("prisma/schema.prisma"), "").unwrap();
        std::fs::create_dir_all(tmp.path().join("formal")).unwrap();
        std::fs::write(
            tmp.path().join("formal/Wallet.tla"),
            "---- MODULE Wallet ----\n====\n",
        )
        .unwrap();

        let summary = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::Both,
            mcp: true,
            level: 1,
            force: false,
        })
        .unwrap();

        assert!(summary.detected_stack.contains(&"node".to_string()));
        assert!(summary.detected_stack.contains(&"bun".to_string()));
        assert!(
            summary
                .detected_stack
                .contains(&"docker-compose".to_string())
        );
        assert!(summary.detected_stack.contains(&"prisma".to_string()));
        assert!(summary.detected_stack.contains(&"tla+".to_string()));
        assert!(summary.gitignore_updated);
        assert_eq!(summary.skills_written.len(), 2);
        assert!(summary.mcp_config_path.as_ref().unwrap().is_file());

        let cfg = ProjectConfig::load(&summary.config_path).unwrap();
        assert_eq!(cfg.formal.library_paths, vec!["formal".to_string()]);
    }

    #[test]
    fn agents_auto_respects_existing_claude_and_agents_dirs() {
        // Clean dir -> .agents only
        let clean = tempfile::tempdir().unwrap();
        let s1 = setup_project(&SetupOptions {
            dir: clean.path().to_path_buf(),
            agents: AgentsTarget::Auto,
            ..SetupOptions::default()
        })
        .unwrap();
        assert_eq!(
            s1.skills_written,
            vec![clean.path().join(".agents/skills/anabasis/SKILL.md")]
        );

        // Only .claude/ exists -> .claude only
        let claude_only = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(claude_only.path().join(".claude")).unwrap();
        let s2 = setup_project(&SetupOptions {
            dir: claude_only.path().to_path_buf(),
            agents: AgentsTarget::Auto,
            ..SetupOptions::default()
        })
        .unwrap();
        assert_eq!(
            s2.skills_written,
            vec![claude_only.path().join(".claude/skills/anabasis/SKILL.md")]
        );

        // Both exist -> installs in both
        let both = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(both.path().join(".claude")).unwrap();
        std::fs::create_dir_all(both.path().join(".agents")).unwrap();
        let s3 = setup_project(&SetupOptions {
            dir: both.path().to_path_buf(),
            agents: AgentsTarget::Auto,
            ..SetupOptions::default()
        })
        .unwrap();
        assert_eq!(s3.skills_written.len(), 2);
        assert!(
            both.path()
                .join(".agents/skills/anabasis/SKILL.md")
                .is_file()
        );
        assert!(
            both.path()
                .join(".claude/skills/anabasis/SKILL.md")
                .is_file()
        );

        // None -> writes zero skill files
        let none = tempfile::tempdir().unwrap();
        let s4 = setup_project(&SetupOptions {
            dir: none.path().to_path_buf(),
            agents: AgentsTarget::None,
            ..SetupOptions::default()
        })
        .unwrap();
        assert!(s4.skills_written.is_empty());
    }

    #[test]
    fn mcp_merge_preserves_existing_servers_and_refuses_conflict_without_force() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".mcp.json"),
            r#"{
  "mcpServers": {
    "other": { "command": "other-mcp", "args": ["--stdio"] }
  },
  "customKey": true
}
"#,
        )
        .unwrap();

        let summary = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::None,
            mcp: true,
            level: 1,
            force: false,
        })
        .unwrap();
        let mcp_val: Value = serde_json::from_str(
            &std::fs::read_to_string(summary.mcp_config_path.unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(mcp_val["customKey"], true);
        assert_eq!(mcp_val["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(mcp_val["mcpServers"]["anabasis"]["command"], "anabasis");
        assert_eq!(mcp_val["mcpServers"]["anabasis"]["args"], json!(["mcp"]));

        // Mutate anabasis entry to a conflicting value and remove anabasis.yaml so only MCP conflicts.
        std::fs::remove_file(tmp.path().join("anabasis.yaml")).unwrap();
        std::fs::write(
            tmp.path().join(".mcp.json"),
            r#"{"mcpServers":{"anabasis":{"command":"custom-bin","args":[]}}}"#,
        )
        .unwrap();

        let err = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::None,
            mcp: true,
            level: 1,
            force: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("--force"), "{err:#}");
        // Pre-flight check must have prevented writing anabasis.yaml!
        assert!(!tmp.path().join("anabasis.yaml").exists());

        // With --force it succeeds and overwrites.
        setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::None,
            mcp: true,
            level: 1,
            force: true,
        })
        .unwrap();
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(updated["mcpServers"]["anabasis"]["command"], "anabasis");
    }

    #[test]
    fn gitignore_is_idempotent_and_preserves_existing_lines() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "node_modules/").unwrap();

        let s1 = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::None,
            ..SetupOptions::default()
        })
        .unwrap();
        assert!(s1.gitignore_updated);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "node_modules/\n.anabasis/\n"
        );

        let s2 = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::None,
            force: true,
            ..SetupOptions::default()
        })
        .unwrap();
        assert!(!s2.gitignore_updated);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "node_modules/\n.anabasis/\n"
        );
    }

    #[test]
    fn generates_valid_level2_config_and_embedded_skill_has_yaml_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let summary = setup_project(&SetupOptions {
            dir: tmp.path().to_path_buf(),
            agents: AgentsTarget::Agents,
            mcp: false,
            level: 2,
            force: false,
        })
        .unwrap();

        let cfg = ProjectConfig::load(&summary.config_path).unwrap();
        assert!(cfg.is_level2());
        assert!(summary.detected_stack.contains(&"rust".to_string()));

        assert!(ANABASIS_SKILL_MD.starts_with("---\nname: anabasis\n"));
        assert!(ANABASIS_SKILL_MD.contains("anabasis pr-proof"));
        assert!(ANABASIS_SKILL_MD.contains("<redacted>"));
        assert_eq!(
            render_skill_md(&DetectedLayout::default()),
            ANABASIS_SKILL_MD
        );
    }

    #[test]
    fn detects_moneria_api_style_layout_and_preserves_existing_config() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let existing_cfg =
            "version: 2\nservices:\n  public-api:\n    url: http://127.0.0.1:18080\n";
        std::fs::write(root.join("anabasis.yaml"), existing_cfg).unwrap();
        std::fs::create_dir_all(root.join("qa/anabasis/specs")).unwrap();
        std::fs::write(
            root.join("qa/anabasis/specs/z-late.yaml"),
            "id: z-late\ntitle: Late\nsteps: []\n",
        )
        .unwrap();
        std::fs::write(
            root.join("qa/anabasis/specs/formal-cash-out.yaml"),
            "id: formal-cash-out\ntitle: Cash out\nsteps: []\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("qa/anabasis/action-maps")).unwrap();
        std::fs::write(
            root.join("qa/anabasis/action-maps/cash-out.yaml"),
            "spec: formal/cash-out/CashOut.tla\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("qa/anabasis/mutants")).unwrap();
        std::fs::write(root.join("qa/anabasis/mutants/skip-check.diff"), "").unwrap();
        std::fs::create_dir_all(root.join("formal/cash-out")).unwrap();
        std::fs::write(
            root.join("formal/cash-out/CashOut.tla"),
            "---- MODULE CashOut ----\n====\n",
        )
        .unwrap();

        let summary = setup_project(&SetupOptions {
            dir: root.to_path_buf(),
            agents: AgentsTarget::Claude,
            mcp: false,
            level: 1,
            force: false,
        })
        .unwrap();

        // Existing anabasis.yaml must NOT be overwritten and no starter specs/health.yaml created.
        assert_eq!(
            std::fs::read_to_string(root.join("anabasis.yaml")).unwrap(),
            existing_cfg
        );
        assert!(!root.join("specs/health.yaml").exists());
        assert!(summary.detected_stack.contains(&"tla+".to_string()));
        assert_eq!(
            summary.detected_layout,
            DetectedLayout {
                config_path: "anabasis.yaml".to_string(),
                specs_dir: "qa/anabasis/specs".to_string(),
                example_spec: "qa/anabasis/specs/formal-cash-out.yaml".to_string(),
                action_maps_dir: Some("qa/anabasis/action-maps".to_string()),
                example_action_map: "qa/anabasis/action-maps/cash-out.yaml".to_string(),
                mutants_dir: "qa/anabasis/mutants".to_string(),
                formal_dir: "formal".to_string(),
                example_tla: "formal/cash-out/CashOut.tla".to_string(),
            }
        );

        let skill = std::fs::read_to_string(root.join(".claude/skills/anabasis/SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: anabasis\n"));
        assert!(skill.contains("qa/anabasis/specs/"));
        assert!(skill.contains("qa/anabasis/specs/formal-cash-out.yaml"));
        assert!(skill.contains("qa/anabasis/action-maps/cash-out.yaml"));
        assert!(skill.contains("qa/anabasis/mutants/"));
        assert!(skill.contains("formal/cash-out/CashOut.tla"));
        assert!(skill.contains("formal.observe_defaults"));
        assert!(skill.contains("anabasis explore"));
        assert!(skill.contains("anabasis pr-proof"));
        assert!(skill.contains("anabasis mutant-suite"));
        assert!(skill.contains("anabasis mcp"));
        assert!(!skill.contains("action_map.yaml"));
        assert!(!skill.contains("specs/spec.yaml"));
        assert!(!skill.contains("specs/health.yaml"));
        assert!(!skill.contains("formal/Model.tla"));

        // Re-running without --force must refuse to overwrite existing SKILL.md.
        let err = setup_project(&SetupOptions {
            dir: root.to_path_buf(),
            agents: AgentsTarget::Claude,
            mcp: false,
            level: 1,
            force: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("--force"), "{err:#}");
    }

    #[test]
    fn detects_insiderxl_style_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        std::fs::create_dir_all(root.join("anabasis/formal")).unwrap();
        std::fs::write(
            root.join("anabasis/formal/auction-proxy-formal.yaml"),
            "id: auction-proxy-formal\ntitle: Auction proxy\nsteps: []\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("anabasis/action-maps")).unwrap();
        std::fs::write(
            root.join("anabasis/action-maps/auction-proxy.yaml"),
            "spec: formal/AuctionProxy.tla\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("formal")).unwrap();
        std::fs::write(
            root.join("formal/AuctionProxy.tla"),
            "---- MODULE AuctionProxy ----\n====\n",
        )
        .unwrap();

        let summary = setup_project(&SetupOptions {
            dir: root.to_path_buf(),
            agents: AgentsTarget::Both,
            mcp: false,
            level: 1,
            force: false,
        })
        .unwrap();

        assert!(!root.join("specs/health.yaml").exists());
        assert_eq!(
            summary.detected_layout,
            DetectedLayout {
                config_path: "anabasis.yaml".to_string(),
                specs_dir: "anabasis/formal".to_string(),
                example_spec: "anabasis/formal/auction-proxy-formal.yaml".to_string(),
                action_maps_dir: Some("anabasis/action-maps".to_string()),
                example_action_map: "anabasis/action-maps/auction-proxy.yaml".to_string(),
                mutants_dir: "mutants".to_string(),
                formal_dir: "formal".to_string(),
                example_tla: "formal/AuctionProxy.tla".to_string(),
            }
        );

        for rel in [
            ".agents/skills/anabasis/SKILL.md",
            ".claude/skills/anabasis/SKILL.md",
        ] {
            let skill = std::fs::read_to_string(root.join(rel)).unwrap();
            assert!(skill.contains("anabasis/formal/"));
            assert!(skill.contains("anabasis/formal/auction-proxy-formal.yaml"));
            assert!(skill.contains("anabasis/action-maps/auction-proxy.yaml"));
            assert!(skill.contains("formal/AuctionProxy.tla"));
            assert!(!skill.contains("action_map.yaml"));
            assert!(!skill.contains("specs/spec.yaml"));
            assert!(!skill.contains("formal/Model.tla"));
        }
    }

    #[test]
    fn empty_repo_uses_clean_defaults_and_respects_formal_depth_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Depth-3 TLA+ file under formal/a/b/Deep.tla must NOT be picked (max depth = 2).
        std::fs::create_dir_all(root.join("formal/a/b")).unwrap();
        std::fs::write(
            root.join("formal/a/b/Deep.tla"),
            "---- MODULE Deep ----\n====\n",
        )
        .unwrap();

        let summary = setup_project(&SetupOptions {
            dir: root.to_path_buf(),
            agents: AgentsTarget::Agents,
            mcp: false,
            level: 1,
            force: false,
        })
        .unwrap();

        assert_eq!(summary.detected_layout, DetectedLayout::default());
        assert!(root.join("specs/health.yaml").is_file());
        let skill = std::fs::read_to_string(root.join(".agents/skills/anabasis/SKILL.md")).unwrap();
        assert_eq!(skill, ANABASIS_SKILL_MD);
        assert!(skill.contains("specs/health.yaml"));
        assert!(skill.contains("action-map.yaml"));
        assert!(skill.contains("mutants/"));
        assert!(skill.contains("formal/Model.tla"));
        assert!(!skill.contains("action_map.yaml"));
        assert!(!skill.contains("specs/spec.yaml"));
        assert!(!skill.contains("Deep.tla"));
    }

    #[cfg(unix)]
    #[test]
    fn layout_detection_ignores_symlinks_escaping_repo() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("specs")).unwrap();
        std::fs::write(outside.path().join("specs/secret-spec.yaml"), "id: leak\n").unwrap();
        std::fs::create_dir_all(outside.path().join("maps")).unwrap();
        std::fs::write(outside.path().join("maps/secret-map.yaml"), "spec: x\n").unwrap();
        std::fs::create_dir_all(outside.path().join("tla")).unwrap();
        std::fs::write(
            outside.path().join("tla/SecretModel.tla"),
            "---- MODULE SecretModel ----\n====\n",
        )
        .unwrap();
        std::fs::create_dir_all(outside.path().join("mutants")).unwrap();
        std::fs::write(outside.path().join("mutants/secret.diff"), "").unwrap();

        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        std::fs::create_dir_all(root.join("qa/anabasis")).unwrap();
        symlink(outside.path().join("specs"), root.join("qa/anabasis/specs")).unwrap();
        symlink(
            outside.path().join("maps"),
            root.join("qa/anabasis/action-maps"),
        )
        .unwrap();
        symlink(
            outside.path().join("maps/secret-map.yaml"),
            root.join("action-map.yaml"),
        )
        .unwrap();
        symlink(
            outside.path().join("mutants"),
            root.join("qa/anabasis/mutants"),
        )
        .unwrap();
        // Real `formal/` containing symlinked `.tla` file and symlinked subdirectory.
        std::fs::create_dir_all(root.join("formal")).unwrap();
        symlink(
            outside.path().join("tla/SecretModel.tla"),
            root.join("formal/LeakFile.tla"),
        )
        .unwrap();
        symlink(outside.path().join("tla"), root.join("formal/leak-sub")).unwrap();

        let summary = setup_project(&SetupOptions {
            dir: root.to_path_buf(),
            agents: AgentsTarget::Agents,
            mcp: false,
            level: 1,
            force: false,
        })
        .unwrap();

        assert_eq!(summary.detected_layout, DetectedLayout::default());
        assert!(!summary.detected_stack.contains(&"tla+".to_string()));

        let skill = std::fs::read_to_string(root.join(".agents/skills/anabasis/SKILL.md")).unwrap();
        assert!(!skill.contains("secret-spec.yaml"));
        assert!(!skill.contains("secret-map.yaml"));
        assert!(!skill.contains("SecretModel.tla"));
        assert!(!skill.contains("LeakFile.tla"));
        assert!(!skill.contains("leak-sub"));
        assert!(!skill.contains("qa/anabasis/specs"));
        assert!(!skill.contains("qa/anabasis/action-maps"));
        assert!(!skill.contains("qa/anabasis/mutants"));
    }
}
