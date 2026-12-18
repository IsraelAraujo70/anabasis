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
    pub gitignore_updated: bool,
}

/// Embedded high-signal `SKILL.md` installed for coding agents.
pub const ANABASIS_SKILL_MD: &str = r#"---
name: anabasis
description: Black-box backend verification, TLA+ trace conformance, formal mutation testing, model-guided fuzzing, and tamper-evident Proof-Carrying PR bundles with Anabasis v2.
---

# Anabasis v2 Verification Skill

Use Anabasis v2 to verify backend services with executable YAML reproduction specs, embedded TLA+ trace conformance, formal mutation scoring, model-guided concurrency fuzzing, and tamper-evident PR proof bundles.

## Proof-Carrying PR Workflow

1. **Check environment (read-only):**
   `anabasis doctor`
2. **Validate config, specs, and TLA+ models (offline, no services started):**
   `anabasis validate [specs/]`
3. **Run single spec or full suite with TLA+ action coverage:**
   `anabasis run specs/<spec>.yaml --out .anabasis/evidence/run`
   `anabasis suite specs/ --out .anabasis/evidence/suite`
4. **Prove bugfixes with before/after pairs (2x each side):**
   `anabasis pair specs/<spec>.yaml --before <bug-sha> --after <fix-sha>`
5. **Prove specs and TLA+ models kill real mutations:**
   `anabasis mutant specs/<spec>.yaml --mutant <patch.diff>`
   `anabasis mutant-suite specs/ --mutants mutants/ --out .anabasis/evidence/mutant-suite`
6. **Synthesize missing specs or fuzz concurrency with automatic shrinking:**
   `anabasis synthesize --spec formal/<Model>.tla --map action_map.yaml --out specs/synth.yaml`
   `anabasis explore --spec formal/<Model>.tla --map action_map.yaml --out .anabasis/evidence/explore`
7. **Compile and verify the tamper-evident PR proof bundle + dual-track replay:**
   `anabasis pr-proof --suite .anabasis/evidence/suite/suite.json --out .anabasis/evidence/pr-proof`
   `anabasis pr-proof --verify .anabasis/evidence/pr-proof/pr-proof.json`
   Inspect `replay.html` (dual-track: concrete HTTP/DB/Redis steps synchronized with formal TLA+ states) and `pr-proof.md`.
8. **Clean up managed services and slots:**
   `anabasis down`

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
}

impl DetectedRepo {
    fn detect(dir: &Path) -> Self {
        let mut info = Self {
            has_package_json: dir.join("package.json").is_file(),
            has_bun: dir.join("bun.lock").is_file() || dir.join("bun.lockb").is_file(),
            has_pnpm: dir.join("pnpm-lock.yaml").is_file(),
            has_rust: dir.join("Cargo.toml").is_file(),
            has_python: dir.join("pyproject.toml").is_file(),
            has_go: dir.join("go.mod").is_file(),
            compose_file: [
                "compose.yaml",
                "docker-compose.yml",
                "docker-compose.yaml",
                "compose.yml",
            ]
            .into_iter()
            .find(|name| dir.join(name).is_file())
            .map(String::from),
            has_prisma: dir.join("prisma").join("schema.prisma").is_file(),
            has_formal_dir: dir.join("formal").is_dir(),
            tla_files: Vec::new(),
        };

        if info.has_formal_dir
            && let Ok(entries) = std::fs::read_dir(dir.join("formal"))
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path.extension().and_then(|e| e.to_str()) == Some("tla")
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                {
                    info.tla_files.push(name.to_string());
                }
            }
            info.tla_files.sort();
        }

        info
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
    let config_yaml = render_config_yaml(opts.level, &detected, &detected_stack);

    // Self-check: generated config must always pass strict schema validation.
    ProjectConfig::parse_str(&config_yaml)
        .context("internal error: generated anabasis.yaml failed validation")?;

    let config_path = dir.join("anabasis.yaml");
    let specs_dir = dir.join("specs");
    let spec_path = specs_dir.join("health.yaml");
    let gitignore_path = dir.join(".gitignore");
    let skill_targets = resolve_skill_targets(dir, opts.agents);
    let mcp_path = opts.mcp.then(|| dir.join(".mcp.json"));

    // Pre-flight checks BEFORE mutating any files on disk so failures leave state clean.
    ensure_no_symlink_components(dir, &config_path)?;
    if !opts.force && path_exists(&config_path) {
        bail!(
            "refusing to overwrite existing '{}' (pass --force to overwrite)",
            config_path.display()
        );
    }

    let write_spec = opts.force || !path_exists(&spec_path);
    if write_spec {
        ensure_no_symlink_components(dir, &spec_path)?;
    }

    for skill_path in &skill_targets {
        ensure_no_symlink_components(dir, skill_path)?;
        if !opts.force && path_exists(skill_path) {
            bail!(
                "refusing to overwrite existing '{}' (pass --force to overwrite)",
                skill_path.display()
            );
        }
    }

    ensure_no_symlink_components(dir, &gitignore_path)?;
    let gitignore_plan = plan_gitignore_update(&gitignore_path)?;

    let mcp_rendered = match &mcp_path {
        Some(path) => {
            ensure_no_symlink_components(dir, path)?;
            Some(plan_mcp_json(path, opts.force)?)
        }
        None => None,
    };

    // Perform writes after all pre-flight checks succeed.
    std::fs::write(&config_path, &config_yaml)
        .with_context(|| format!("failed to write '{}'", config_path.display()))?;

    if write_spec {
        std::fs::create_dir_all(&specs_dir)
            .with_context(|| format!("failed to create directory '{}'", specs_dir.display()))?;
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
        std::fs::write(skill_path, ANABASIS_SKILL_MD)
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
        gitignore_updated,
    })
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
fn plan_mcp_json(path: &Path, force: bool) -> Result<String> {
    let desired_entry = json!({
        "command": "anabasis",
        "args": ["mcp"]
    });

    let mut root = if path_exists(path) {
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

    if let Some(existing) = servers.get("anabasis")
        && existing != &desired_entry
        && !force
    {
        bail!(
            "refusing to overwrite existing 'anabasis' entry in '{}' (pass --force to overwrite)",
            path.display()
        );
    }
    servers.insert("anabasis".to_string(), desired_entry);

    let rendered = serde_json::to_string_pretty(&Value::Object(root))
        .context("failed to serialize .mcp.json")?;
    Ok(format!("{rendered}\n"))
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
  default_hidden: 4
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
#   default_hidden: 4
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
  default_hidden: 4
  default_stutter: true
  default_limit: 100000
"#
    } else {
        r#"
formal:
  # library_paths: ["formal"]
  default_hidden: 4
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
    }
}
