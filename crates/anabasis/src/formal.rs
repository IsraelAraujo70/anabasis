//! Formal TLA+ verification bridge powered by the embedded `anabasis-everystate`
//! (`everystate::conform`) engine.
//!
//! Provides four building blocks for Slices 2, 5, and 6:
//! 1. **Model loading & compilation** ([`load_model`], [`validate_model`]): resolves
//!    `.tla`/`.cfg` files across search roots, merges inline `specification`,
//!    `init`/`next`, `constants`, and `invariants` overrides, and compiles the
//!    TLA+ model in-process without a JVM.
//! 2. **State projection** ([`project_observation`]): projects live `step`, `probe`,
//!    and `var` data into partial JSON observations supporting `{{var}}`
//!    interpolation, `{ from, as, default, omit_if_null, map, divide_by }`, and
//!    `everystate::conform::REST_KEY` (`"..."`), while recording `step_index` /
//!    `step_name` metadata for dual-track replay.
//! 3. **Trace conformance checking** ([`check_formal_trace`], [`write_formal_report`]):
//!    runs `everystate::conform::check_trace` inside a clean per-check arena thread,
//!    produces a redacted [`FormalReport`] ready for `formal.json`, and computes
//!    the pure [`VerdictEffect`] for `run`, `pair`, `mutant`, and `suite`.
//! 4. **Suite model coverage & minimal witnesses** ([`compute_model_coverage`]):
//!    aggregates TLA+ action coverage across conforming runs and runs a single
//!    bounded BFS from `Init` to synthesize shortest-path witnesses for every
//!    uncovered action.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
use everystate::cfg::{Config as TlaConfig, ConstDef, parse_config};
use everystate::checker::{CheckOptions, Checker, LnCheck};
use everystate::conform::{
    BehaviorStep, ConformOptions, Json as EverystateJson, REST_KEY, Report as EverystateReport,
    check_trace, to_json,
};
use everystate::eval::StateRef;
use everystate::host::{Host, HostRef};
use everystate::intern::{Fail, R, model_value, str_id};
use everystate::model::{Action, Model, build_model};
use everystate::modules::SourceResolver;
use everystate::value::{Hasher, Value as TlaValue, make_fcn_from_pairs, make_record, mk_set};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::config::FormalDefaults;
use crate::json_match;
use crate::redact;
use crate::spec::{FormalMode, FormalSpec, ObserveDefaults, ObserveSpec, is_projection_descriptor};

/// Stack size (8 MiB) for dedicated `everystate` arena worker threads so
/// recursive TLA+ operators behave consistently across Linux, macOS, and Windows.
const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Default state-space cap for uncovered-action witness BFS.
pub const DEFAULT_WITNESS_MAX_STATES: usize = 50_000;

/// Default depth cap for uncovered-action witness BFS.
pub const DEFAULT_WITNESS_MAX_DEPTH: usize = 20;

// -----------------------------------------------------------------------------
// Structured model-loading errors (mapped to `Inconclusive` by callers)
// -----------------------------------------------------------------------------

/// Classification of failures while resolving, parsing, or compiling a TLA+ spec.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FormalLoadErrorKind {
    SpecNotFound,
    CfgNotFound,
    IoError,
    CfgParseError,
    InvalidConstant,
    TlaParseError,
    TlaSemanticError,
    ModelConfigError,
    InternalError,
}

/// Structured error returned when loading or compiling a TLA+ model fails.
///
/// Callers in `run`, `pair`, `mutant`, and `suite` map load errors in `strict`
/// mode to `Inconclusive` (never `Fail` or `Pass`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FormalLoadError {
    pub kind: FormalLoadErrorKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

impl FormalLoadError {
    fn new(kind: FormalLoadErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            path: None,
            module: None,
            line: None,
        }
    }

    fn with_path(mut self, path: &Path) -> Self {
        self.path = Some(display_path(path));
        self
    }

    fn from_everystate_fail(fail: &Fail, spec_path: &Path, cfg_path: Option<&Path>) -> Self {
        match fail {
            Fail::Tla(t) => {
                let kind = match t.kind {
                    "parse" => FormalLoadErrorKind::TlaParseError,
                    "semantic" => FormalLoadErrorKind::TlaSemanticError,
                    "config" => FormalLoadErrorKind::ModelConfigError,
                    _ => FormalLoadErrorKind::InternalError,
                };
                let path = if kind == FormalLoadErrorKind::ModelConfigError {
                    cfg_path.or(Some(spec_path))
                } else {
                    Some(spec_path)
                };
                Self {
                    kind,
                    message: t.msg.clone(),
                    path: path.map(display_path),
                    module: t.module.clone(),
                    line: t.loc.map(|loc| loc[0] as usize),
                }
            }
            Fail::Check { message, .. } => Self {
                kind: FormalLoadErrorKind::InternalError,
                message: message.clone(),
                path: Some(display_path(spec_path)),
                module: None,
                line: None,
            },
            Fail::Found => Self {
                kind: FormalLoadErrorKind::InternalError,
                message: "unexpected internal everystate control-flow signal".to_string(),
                path: Some(display_path(spec_path)),
                module: None,
                line: None,
            },
        }
    }
}

impl fmt::Display for FormalLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(path) = &self.path {
            write!(f, " ({path}")?;
            if let Some(line) = self.line {
                write!(f, ":{line}")?;
            }
            write!(f, ")")?;
        }
        Ok(())
    }
}

impl std::error::Error for FormalLoadError {}

// -----------------------------------------------------------------------------
// Model resolution, configuration merge, and compilation
// -----------------------------------------------------------------------------

/// Resolved filesystem paths for a TLA+ spec, its optional `.cfg`, and module
/// search directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFormalPaths {
    pub spec_path: PathBuf,
    pub root_name: String,
    pub cfg_path: Option<PathBuf>,
    pub library_paths: Vec<PathBuf>,
}

/// Compiled `everystate::model::Model` paired with its resolved paths.
///
/// Note: `everystate::model::Model` is `!Send` and tied to the active thread's
/// `everystate::arena::run` scope. Prefer [`check_formal_trace`],
/// [`compute_model_coverage`], or [`validate_model`] unless you already manage
/// a dedicated `everystate::arena::run` thread.
pub struct LoadedModel {
    pub spec_path: PathBuf,
    pub cfg_path: Option<PathBuf>,
    pub library_paths: Vec<PathBuf>,
    pub model: Model,
}

/// Thread-safe summary of a compiled TLA+ model (returned by [`validate_model`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelSummary {
    pub spec_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    pub root_name: String,
    pub variables: Vec<String>,
    pub declared_actions: Vec<String>,
    pub invariants: Vec<String>,
}

/// Read-only filesystem host for `everystate` model compilation and conformance.
///
/// Blocks process execution, environment reading, stdout printing, and file
/// writes so embedded TLA+ evaluation stays purely side-effect-free.
struct ReadOnlyFormalHost {
    cwd: String,
}

impl ReadOnlyFormalHost {
    fn new(spec_dir: &Path) -> Self {
        let cwd = std::env::current_dir()
            .ok()
            .unwrap_or_else(|| spec_dir.to_path_buf());
        Self {
            cwd: display_path(&cwd),
        }
    }
}

impl Host for ReadOnlyFormalHost {
    fn read_file(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
        std::fs::read(path).map_err(|e| format!("{path} ({e})"))
    }

    fn write_file(&self, path: &str, _: &[u8]) -> std::result::Result<(), String> {
        Err(format!("{path} (write access is disabled in formal mode)"))
    }

    fn append_file(&self, path: &str, _: &[u8]) -> std::result::Result<(), String> {
        Err(format!("{path} (write access is disabled in formal mode)"))
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn exec(
        &self,
        _: &[String],
        _: Option<&[(String, String)]>,
    ) -> std::result::Result<(i32, String, String), String> {
        Err("process execution is disabled in formal mode".to_string())
    }

    fn print(&self, _: &str) {}

    fn now_ms(&self) -> f64 {
        0.0
    }

    fn cwd(&self) -> String {
        self.cwd.clone()
    }
}

/// Resolves `FormalSpec.spec`, optional `FormalSpec.cfg` (or `<stem>.cfg` if
/// present), and `FormalDefaults.library_paths` against `search_roots`.
pub fn resolve_formal_paths(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
) -> std::result::Result<ResolvedFormalPaths, FormalLoadError> {
    let spec_path = resolve_file_candidate(&formal.spec, search_roots, None).ok_or_else(|| {
        FormalLoadError::new(
            FormalLoadErrorKind::SpecNotFound,
            format!(
                "TLA+ spec '{}' not found in search roots [{}]",
                formal.spec,
                format_roots(search_roots)
            ),
        )
    })?;

    let root_name = spec_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            FormalLoadError::new(
                FormalLoadErrorKind::SpecNotFound,
                format!(
                    "TLA+ spec path '{}' has no valid module stem",
                    display_path(&spec_path)
                ),
            )
            .with_path(&spec_path)
        })?;

    let spec_dir = spec_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let cfg_path = match &formal.cfg {
        Some(explicit) => {
            let found = resolve_file_candidate(explicit, search_roots, Some(&spec_dir))
                .ok_or_else(|| {
                    FormalLoadError::new(
                        FormalLoadErrorKind::CfgNotFound,
                        format!(
                            "TLA+ cfg '{}' not found in search roots [{}] or spec dir '{}'",
                            explicit,
                            format_roots(search_roots),
                            display_path(&spec_dir)
                        ),
                    )
                })?;
            Some(found)
        }
        None => {
            let default_cfg = spec_dir.join(format!("{root_name}.cfg"));
            default_cfg.is_file().then_some(default_cfg)
        }
    };

    let mut library_paths = Vec::new();
    push_unique_dir(&mut library_paths, spec_dir);
    for lib in &defaults.library_paths {
        let lib_path = Path::new(lib);
        if lib_path.is_absolute() {
            if lib_path.is_dir() {
                push_unique_dir(&mut library_paths, lib_path.to_path_buf());
            }
        } else {
            for root in search_roots {
                let candidate = root.join(lib_path);
                if candidate.is_dir() {
                    push_unique_dir(&mut library_paths, candidate);
                }
            }
            if search_roots.is_empty() && lib_path.is_dir() {
                push_unique_dir(&mut library_paths, lib_path.to_path_buf());
            }
        }
    }

    Ok(ResolvedFormalPaths {
        spec_path,
        root_name,
        cfg_path,
        library_paths,
    })
}

/// Loads and compiles a TLA+ model into `everystate::model::Model` on the
/// current thread.
///
/// Must be called inside `everystate::arena::run` on a dedicated worker thread
/// to avoid leaking `everystate`'s per-check allocations. For thread-safe,
/// leak-free invocations from application code, see [`check_formal_trace`],
/// [`compute_model_coverage`], and [`validate_model`].
pub fn load_model(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
) -> std::result::Result<LoadedModel, FormalLoadError> {
    let resolved = resolve_formal_paths(formal, defaults, search_roots)?;

    let mut tla_cfg = match &resolved.cfg_path {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                FormalLoadError::new(
                    FormalLoadErrorKind::IoError,
                    format!("failed to read TLA+ cfg '{}': {e}", display_path(path)),
                )
                .with_path(path)
            })?;
            parse_config(&text).map_err(|fail| {
                let mut err =
                    FormalLoadError::from_everystate_fail(&fail, &resolved.spec_path, Some(path));
                err.kind = FormalLoadErrorKind::CfgParseError;
                err.path = Some(display_path(path));
                err
            })?
        }
        None => TlaConfig::default(),
    };

    apply_inline_overrides(&mut tla_cfg, formal, &resolved.spec_path)?;

    let spec_dir = resolved
        .spec_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let host: HostRef = Rc::new(ReadOnlyFormalHost::new(spec_dir));
    let resolver = build_source_resolver(
        resolved.root_name.clone(),
        resolved.spec_path.clone(),
        resolved.library_paths.clone(),
    );

    let model = build_model(&resolved.root_name, resolver, &tla_cfg, host).map_err(|fail| {
        FormalLoadError::from_everystate_fail(
            &fail,
            &resolved.spec_path,
            resolved.cfg_path.as_deref(),
        )
    })?;

    Ok(LoadedModel {
        spec_path: resolved.spec_path,
        cfg_path: resolved.cfg_path,
        library_paths: resolved.library_paths,
        model,
    })
}

/// Compiles and validates a TLA+ model inside an isolated `everystate` arena
/// thread and returns a thread-safe [`ModelSummary`].
pub fn validate_model(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
) -> std::result::Result<ModelSummary, FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        let variables = loaded
            .model
            .vars
            .iter()
            .map(|v| v.name.to_string())
            .collect();
        let declared_actions = collect_declared_actions(&loaded.model);
        let invariants = loaded
            .model
            .invariants
            .iter()
            .map(|inv| inv.name.clone())
            .collect();
        Ok(ModelSummary {
            spec_path: display_path(&loaded.spec_path),
            cfg_path: loaded.cfg_path.as_deref().map(display_path),
            root_name: loaded.model.root_name.clone(),
            variables,
            declared_actions,
            invariants,
        })
    })
}

/// Formats a JSON constant value into canonical TLA+ constant syntax
/// (`1`, `TRUE`, `"PIX"`, `{"a", "b"}`, `[k |-> 1]`, or model-value identifiers).
pub fn format_tla_constant(value: &Value) -> std::result::Result<String, FormalLoadError> {
    format_tla_constant_inner(value, false)
}

fn format_tla_constant_inner(
    value: &Value,
    prefer_model_value: bool,
) -> std::result::Result<String, FormalLoadError> {
    match value {
        Value::Bool(true) => Ok("TRUE".to_string()),
        Value::Bool(false) => Ok("FALSE".to_string()),
        Value::Number(n) => {
            let i = json_number_as_i64(n).ok_or_else(|| {
                FormalLoadError::new(
                    FormalLoadErrorKind::InvalidConstant,
                    format!("TLA+ constant number '{n}' must be an integer fitting in i64"),
                )
            })?;
            Ok(i.to_string())
        }
        Value::String(s) => {
            if prefer_model_value && is_tla_identifier(s) {
                Ok(s.clone())
            } else {
                Ok(format_tla_string(s))
            }
        }
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(format_tla_constant_inner(item, prefer_model_value)?);
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
        Value::Object(map) => {
            if let Some(ident) = extract_model_value_wrapper(map)? {
                return Ok(ident.to_string());
            }
            if let Some(idents) = extract_model_values_wrapper(map)? {
                return Ok(format!("{{{}}}", idents.join(", ")));
            }
            if map.is_empty() {
                return Ok("<<>>".to_string());
            }
            let mut entries = Vec::with_capacity(map.len());
            for (k, v) in map {
                if !is_tla_identifier(k) {
                    return Err(FormalLoadError::new(
                        FormalLoadErrorKind::InvalidConstant,
                        format!("TLA+ record constant field '{k}' must be a valid identifier"),
                    ));
                }
                entries.push(format!("{k} |-> {}", format_tla_constant_inner(v, false)?));
            }
            Ok(format!("[{}]", entries.join(", ")))
        }
        Value::Null => Err(FormalLoadError::new(
            FormalLoadErrorKind::InvalidConstant,
            "TLA+ constant cannot be null",
        )),
    }
}

fn format_tla_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn apply_inline_overrides(
    cfg: &mut TlaConfig,
    formal: &FormalSpec,
    spec_path: &Path,
) -> std::result::Result<(), FormalLoadError> {
    if formal.specification.is_some() && (formal.init.is_some() || formal.next.is_some()) {
        return Err(FormalLoadError::new(
            FormalLoadErrorKind::ModelConfigError,
            "formal: specification cannot be combined with init/next",
        )
        .with_path(spec_path));
    }
    if formal.init.is_some() != formal.next.is_some() {
        return Err(FormalLoadError::new(
            FormalLoadErrorKind::ModelConfigError,
            "formal: init and next must either both be set or both omitted",
        )
        .with_path(spec_path));
    }
    if let Some(spec_name) = &formal.specification {
        cfg.spec = Some(spec_name.clone());
        cfg.init = None;
        cfg.next = None;
    } else if let (Some(init), Some(next)) = (&formal.init, &formal.next) {
        cfg.spec = None;
        cfg.init = Some(init.clone());
        cfg.next = Some(next.clone());
    }

    for (const_name, json_val) in &formal.constants {
        // If the base .cfg already defined this constant using model values
        // (e.g. `Txs = {t1, t2, t3}` used with `SYMMETRY Permutations(Txs)`),
        // preserve model-value typing when overridden with identifier strings.
        let existing_hint = cfg
            .constants
            .iter()
            .rev()
            .find(|c| c.name == *const_name && c.module.is_none() && c.args.is_none())
            .and_then(|c| c.value.as_ref())
            .map(constant_uses_model_values)
            .unwrap_or(false);

        let tla_val = json_to_tla_constant(const_name, json_val, existing_hint)
            .map_err(|e| e.with_path(spec_path))?;

        cfg.constants
            .retain(|c| !(c.name == *const_name && c.module.is_none() && c.args.is_none()));
        cfg.constants.push(ConstDef {
            name: const_name.clone(),
            value: Some(tla_val),
            subst: None,
            module: None,
            args: None,
        });
    }

    for inv in &formal.invariants {
        if !cfg.invariants.iter().any(|existing| existing == inv) {
            cfg.invariants.push(inv.clone());
        }
    }

    Ok(())
}

fn constant_uses_model_values(v: &TlaValue) -> bool {
    match v {
        TlaValue::Model(_) => true,
        TlaValue::Set(s) => s
            .elems()
            .map(|elems| !elems.is_empty() && elems.iter().all(|e| matches!(e, TlaValue::Model(_))))
            .unwrap_or(false),
        _ => false,
    }
}

fn json_to_tla_constant(
    const_name: &str,
    value: &Value,
    prefer_model_value: bool,
) -> std::result::Result<TlaValue, FormalLoadError> {
    match value {
        Value::Bool(b) => Ok(TlaValue::Bool(*b)),
        Value::Number(n) => {
            let i = json_number_as_i64(n).ok_or_else(|| {
                FormalLoadError::new(
                    FormalLoadErrorKind::InvalidConstant,
                    format!(
                        "constant '{const_name}': number '{n}' must be an integer fitting in i64"
                    ),
                )
            })?;
            Ok(TlaValue::Int(i))
        }
        Value::String(s) => {
            if prefer_model_value && is_tla_identifier(s) {
                Ok(TlaValue::Model(model_value(s)))
            } else {
                Ok(TlaValue::Str(str_id(s)))
            }
        }
        Value::Array(items) => {
            let mut elems = Vec::with_capacity(items.len());
            for item in items {
                elems.push(json_to_tla_constant(const_name, item, prefer_model_value)?);
            }
            mk_set(elems).map_err(|fail| {
                FormalLoadError::new(
                    FormalLoadErrorKind::InvalidConstant,
                    format!(
                        "constant '{const_name}': failed to construct TLA+ set: {:?}",
                        fail
                    ),
                )
            })
        }
        Value::Object(map) => {
            if let Some(ident) = extract_model_value_wrapper(map)? {
                return Ok(TlaValue::Model(model_value(ident)));
            }
            if let Some(idents) = extract_model_values_wrapper(map)? {
                let elems = idents
                    .into_iter()
                    .map(|id| TlaValue::Model(model_value(id)))
                    .collect();
                return mk_set(elems).map_err(|fail| {
                    FormalLoadError::new(
                        FormalLoadErrorKind::InvalidConstant,
                        format!(
                            "constant '{const_name}': failed to construct TLA+ model-value set: {:?}",
                            fail
                        ),
                    )
                });
            }
            if map.is_empty() {
                return make_fcn_from_pairs(Vec::new()).map_err(|fail| {
                    FormalLoadError::new(
                        FormalLoadErrorKind::InvalidConstant,
                        format!(
                            "constant '{const_name}': failed to construct empty TLA+ function: {:?}",
                            fail
                        ),
                    )
                });
            }
            let mut names = Vec::with_capacity(map.len());
            let mut vals = Vec::with_capacity(map.len());
            for (k, v) in map {
                names.push(str_id(k));
                vals.push(json_to_tla_constant(const_name, v, false)?);
            }
            Ok(make_record(&names, vals))
        }
        Value::Null => Err(FormalLoadError::new(
            FormalLoadErrorKind::InvalidConstant,
            format!("constant '{const_name}': TLA+ constants cannot be null"),
        )),
    }
}

fn extract_model_value_wrapper(
    map: &Map<String, Value>,
) -> std::result::Result<Option<&str>, FormalLoadError> {
    if map.len() != 1 {
        return Ok(None);
    }
    let Some((key, val)) = map.iter().next() else {
        return Ok(None);
    };
    if key != "$model" && key != "model_value" {
        return Ok(None);
    }
    let Some(ident) = val.as_str() else {
        return Err(FormalLoadError::new(
            FormalLoadErrorKind::InvalidConstant,
            format!("'{key}' wrapper expects a string identifier"),
        ));
    };
    if !is_tla_identifier(ident) {
        return Err(FormalLoadError::new(
            FormalLoadErrorKind::InvalidConstant,
            format!("model value '{ident}' is not a valid TLA+ identifier"),
        ));
    }
    Ok(Some(ident))
}

fn extract_model_values_wrapper(
    map: &Map<String, Value>,
) -> std::result::Result<Option<Vec<&str>>, FormalLoadError> {
    if map.len() != 1 {
        return Ok(None);
    }
    let Some((key, val)) = map.iter().next() else {
        return Ok(None);
    };
    if key != "$model_values" && key != "model_values" {
        return Ok(None);
    }
    let Some(items) = val.as_array() else {
        return Err(FormalLoadError::new(
            FormalLoadErrorKind::InvalidConstant,
            format!("'{key}' wrapper expects an array of identifier strings"),
        ));
    };
    let mut idents = Vec::with_capacity(items.len());
    for item in items {
        let Some(ident) = item.as_str() else {
            return Err(FormalLoadError::new(
                FormalLoadErrorKind::InvalidConstant,
                format!("'{key}' elements must be identifier strings"),
            ));
        };
        if !is_tla_identifier(ident) {
            return Err(FormalLoadError::new(
                FormalLoadErrorKind::InvalidConstant,
                format!("model value '{ident}' is not a valid TLA+ identifier"),
            ));
        }
        idents.push(ident);
    }
    Ok(Some(idents))
}

fn is_tla_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && s != "TRUE"
        && s != "FALSE"
}

fn build_source_resolver(
    root_name: String,
    spec_path: PathBuf,
    library_paths: Vec<PathBuf>,
) -> SourceResolver {
    Box::new(move |module_name: &str| {
        if module_name == root_name
            && let Ok(text) = std::fs::read_to_string(&spec_path)
        {
            return Some(text);
        }
        let file_name = format!("{module_name}.tla");
        for dir in &library_paths {
            let candidate = dir.join(&file_name);
            if candidate.is_file()
                && let Ok(text) = std::fs::read_to_string(&candidate)
            {
                return Some(text);
            }
        }
        everystate::bundled::BUNDLED
            .iter()
            .find(|(name, _)| *name == module_name)
            .map(|(_, src)| (*src).to_string())
    })
}

fn resolve_file_candidate(
    raw: &str,
    search_roots: &[PathBuf],
    fallback_dir: Option<&Path>,
) -> Option<PathBuf> {
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return rel.is_file().then(|| normalize_path(rel));
    }
    for root in search_roots {
        let candidate = root.join(rel);
        if candidate.is_file() {
            return Some(normalize_path(&candidate));
        }
    }
    if let Some(dir) = fallback_dir {
        let candidate = dir.join(rel);
        if candidate.is_file() {
            return Some(normalize_path(&candidate));
        }
    }
    if search_roots.is_empty() && rel.is_file() {
        return Some(normalize_path(rel));
    }
    None
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    let norm = normalize_path(&dir);
    if !dirs.iter().any(|existing| existing == &norm) {
        dirs.push(norm);
    }
}

fn display_path(path: &Path) -> String {
    let rendered = path.to_string_lossy();
    if cfg!(windows) {
        rendered.replace('\\', "/")
    } else {
        rendered.into_owned()
    }
}

fn format_roots(roots: &[PathBuf]) -> String {
    if roots.is_empty() {
        return "<cwd>".to_string();
    }
    roots
        .iter()
        .map(|p| display_path(p))
        .collect::<Vec<_>>()
        .join(", ")
}

// -----------------------------------------------------------------------------
// State projection engine (Section 5.2 of docs/v2-contract.md)
// -----------------------------------------------------------------------------

/// Observed runtime inputs fed into [`project_observation`].
#[derive(Debug, Clone)]
pub struct ProjectionContext<'a> {
    /// Current step's structured output (HTTP JSON body, SQL row array, Redis object, etc.).
    pub step_output: Option<&'a Value>,
    /// Results of all read-only probes executed for this observation (`probe.<name>`).
    pub probe_outputs: &'a BTreeMap<String, Value>,
    /// Saved reproduction variables (`var.<name>` and `{{var}}` interpolation).
    pub vars: &'a BTreeMap<String, String>,
    /// 1-based step index in the reproduction spec (`None` for `formal.initial`).
    pub step_index: Option<usize>,
    /// Step name in the reproduction spec (`None` or `"initial"` for `formal.initial`).
    pub step_name: Option<&'a str>,
}

/// One projected formal observation ready to feed into `everystate::conform`
/// and linked back to the concrete reproduction step for dual-track replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectedObservation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub state: BTreeMap<String, Value>,
    /// 1-based concrete step index (`None` for `formal.initial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    /// Concrete step name (`None` for `formal.initial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
}

impl ProjectedObservation {
    /// Builds the clean observation JSON object consumed by
    /// `everystate::conform::read_observations`.
    pub fn to_trace_value(&self) -> Value {
        let mut obj = Map::new();
        if let Some(action) = &self.action {
            obj.insert("action".to_string(), Value::String(action.clone()));
        }
        if let Some(params) = &self.params {
            obj.insert("params".to_string(), params.clone());
        }
        if !self.state.is_empty() || self.action.is_none() {
            let state_obj: Map<String, Value> = self
                .state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            obj.insert("state".to_string(), Value::Object(state_obj));
        }
        Value::Object(obj)
    }

    /// Serializes this observation to one single-line JSON string ready for
    /// `everystate::conform::read_observations`.
    pub fn to_jsonl_line(&self) -> Result<String> {
        serde_json::to_string(&self.to_trace_value())
            .context("failed to serialize projected observation to JSON")
    }
}

/// Serializes a sequence of projected observations into JSON Lines (`\n`-delimited).
pub fn serialize_trace_jsonl(observations: &[ProjectedObservation]) -> Result<String> {
    let mut lines = Vec::with_capacity(observations.len());
    for obs in observations {
        lines.push(obs.to_jsonl_line()?);
    }
    Ok(lines.join("\n"))
}

enum ProjectedField {
    Value(Value),
    Omit,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProjectionType {
    #[default]
    Raw,
    Int,
    Bool,
    String,
    Set,
    List,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionDescriptor {
    from: String,
    #[serde(rename = "as", default)]
    as_type: ProjectionType,
    #[serde(default, deserialize_with = "deserialize_present_json")]
    default: Option<Value>,
    #[serde(default)]
    omit_if_null: bool,
    #[serde(default)]
    map: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    divide_by: Option<i64>,
}

fn deserialize_present_json<'de, D>(deserializer: D) -> std::result::Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Projects an [`ObserveSpec`] against concrete runtime outputs into a
/// [`ProjectedObservation`] ready for `everystate::conform`.
///
/// Callers with a [`FormalSpec::observe_defaults`] block should either resolve
/// `obs` first via [`ObserveSpec::resolve_with_defaults`] or call
/// [`project_observation_with_defaults`].
pub fn project_observation(
    obs: &ObserveSpec,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedObservation> {
    let action = obs
        .action
        .as_deref()
        .map(|a| json_match::interpolate(a, ctx.vars))
        .transpose()
        .context("observe.action interpolation failed")?;

    let params = match &obs.params {
        Some(p) => match project_value(p, ctx).context("observe.params projection failed")? {
            ProjectedField::Value(v) => {
                if !matches!(v, Value::Array(_) | Value::Object(_)) {
                    bail!("observe.params must project to a JSON array or object");
                }
                Some(v)
            }
            ProjectedField::Omit => {
                bail!("observe.params cannot be omitted via omit_if_null");
            }
        },
        None => None,
    };

    let mut state = BTreeMap::new();
    for (var_name, expr) in &obs.state {
        match project_value(expr, ctx)
            .with_context(|| format!("observe.state.{var_name} projection failed"))?
        {
            ProjectedField::Value(v) => {
                if v.is_null() {
                    bail!(
                        "observe.state.{var_name} projected to null (everystate never matches null; use 'default' or 'omit_if_null: true')"
                    );
                }
                state.insert(var_name.clone(), v);
            }
            ProjectedField::Omit => {}
        }
    }

    Ok(ProjectedObservation {
        action,
        params,
        state,
        step_index: ctx.step_index,
        step_name: ctx.step_name.map(str::to_string),
    })
}

/// Resolves `obs` against optional [`ObserveDefaults`] and projects the
/// resulting observation into a [`ProjectedObservation`].
pub fn project_observation_with_defaults(
    obs: &ObserveSpec,
    defaults: Option<&ObserveDefaults>,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedObservation> {
    let resolved = obs.resolve_with_defaults(defaults);
    project_observation(&resolved, ctx)
}

fn project_value(expr: &Value, ctx: &ProjectionContext<'_>) -> Result<ProjectedField> {
    match expr {
        Value::Null => bail!(
            "null literal is not allowed in formal state projection (everystate never matches null)"
        ),
        Value::Bool(_) | Value::Number(_) => Ok(ProjectedField::Value(expr.clone())),
        Value::String(s) => Ok(ProjectedField::Value(Value::String(
            json_match::interpolate(s, ctx.vars)?,
        ))),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                match project_value(item, ctx).with_context(|| format!("array element [{idx}]"))? {
                    ProjectedField::Value(v) => out.push(v),
                    ProjectedField::Omit => {
                        bail!("array element [{idx}] cannot be omitted via omit_if_null");
                    }
                }
            }
            Ok(ProjectedField::Value(Value::Array(out)))
        }
        Value::Object(map) => {
            if is_projection_descriptor(map) {
                let desc: ProjectionDescriptor = serde_json::from_value(Value::Object(map.clone()))
                    .context("invalid projection descriptor")?;
                return evaluate_descriptor(&desc, ctx);
            }

            let mut out = Map::new();
            for (k, v) in map {
                if k == REST_KEY {
                    out.insert(REST_KEY.to_string(), v.clone());
                    continue;
                }
                let key = json_match::interpolate(k, ctx.vars)
                    .with_context(|| format!("object key '{k}'"))?;
                match project_value(v, ctx).with_context(|| format!("field '{key}'"))? {
                    ProjectedField::Value(pv) => {
                        out.insert(key, pv);
                    }
                    ProjectedField::Omit => {}
                }
            }
            Ok(ProjectedField::Value(Value::Object(out)))
        }
    }
}

fn evaluate_descriptor(
    desc: &ProjectionDescriptor,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedField> {
    let from = json_match::interpolate(&desc.from, ctx.vars)
        .with_context(|| format!("invalid placeholder in from '{}'", desc.from))?;

    let raw = resolve_from_source(&from, ctx)?;
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return handle_null_or_missing(&from, desc, ctx.vars);
    };

    let val = if let Some(table) = &desc.map {
        apply_map_table(val, table, ctx.vars)?
    } else {
        val
    };

    if val.is_null() {
        return handle_null_or_missing(&from, desc, ctx.vars);
    }

    let val = coerce_value(val, desc.as_type)
        .with_context(|| format!("from '{from}' coercion failed"))?;

    let val = if let Some(divisor) = desc.divide_by {
        apply_divide_by(val, divisor)
            .with_context(|| format!("from '{from}' divide_by {divisor} failed"))?
    } else {
        val
    };

    Ok(ProjectedField::Value(val))
}

fn handle_null_or_missing(
    from: &str,
    desc: &ProjectionDescriptor,
    vars: &BTreeMap<String, String>,
) -> Result<ProjectedField> {
    if desc.omit_if_null {
        return Ok(ProjectedField::Omit);
    }
    if let Some(default_val) = &desc.default {
        if default_val.is_null() {
            bail!("from '{from}': default value cannot be null (use omit_if_null: true instead)");
        }
        return Ok(ProjectedField::Value(json_match::interpolate_json(
            default_val,
            vars,
        )?));
    }
    bail!("from '{from}' resolved to null or missing; set 'default' or 'omit_if_null: true'");
}

fn resolve_from_source(from: &str, ctx: &ProjectionContext<'_>) -> Result<Option<Value>> {
    if let Some(rest) = from.strip_prefix("probe.") {
        let (probe_name, path) = match rest.split_once('.') {
            Some((name, path)) => (name, path),
            None => (rest, ""),
        };
        if probe_name.is_empty() {
            bail!("from '{from}': missing probe name after 'probe.'");
        }
        let probe_val = ctx.probe_outputs.get(probe_name).ok_or_else(|| {
            anyhow!("from '{from}': probe '{probe_name}' was not executed or has no output")
        })?;
        return Ok(json_match::lookup(probe_val, path).cloned());
    }

    if from == "step" {
        return Ok(ctx.step_output.cloned());
    }
    if let Some(path) = from.strip_prefix("step.") {
        return Ok(ctx
            .step_output
            .and_then(|out| json_match::lookup(out, path))
            .cloned());
    }

    if let Some(var_name) = from.strip_prefix("var.") {
        if var_name.is_empty() {
            bail!("from '{from}': missing variable name after 'var.'");
        }
        return Ok(ctx.vars.get(var_name).map(|s| Value::String(s.clone())));
    }

    bail!("from '{from}': source must start with 'probe.<name>', 'step', or 'var.<name>'");
}

fn apply_map_table(
    val: Value,
    table: &BTreeMap<String, Value>,
    vars: &BTreeMap<String, String>,
) -> Result<Value> {
    let key = scalar_map_key(&val);
    if let Some(mapped) = table.get(&key) {
        return json_match::interpolate_json(mapped, vars);
    }
    if let Value::Array(items) = val {
        let mut mapped_items = Vec::with_capacity(items.len());
        for item in items {
            let item_key = scalar_map_key(&item);
            if let Some(mapped) = table.get(&item_key) {
                mapped_items.push(json_match::interpolate_json(mapped, vars)?);
            } else {
                mapped_items.push(item);
            }
        }
        return Ok(Value::Array(mapped_items));
    }
    Ok(val)
}

fn scalar_map_key(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn coerce_value(val: Value, target: ProjectionType) -> Result<Value> {
    match target {
        ProjectionType::Raw => Ok(val),
        ProjectionType::Int => Ok(Value::Number(parse_int_value(&val)?.into())),
        ProjectionType::Bool => Ok(Value::Bool(parse_bool_value(&val)?)),
        ProjectionType::String => match val {
            Value::String(s) => Ok(Value::String(s)),
            Value::Number(n) => Ok(Value::String(n.to_string())),
            Value::Bool(b) => Ok(Value::String(b.to_string())),
            other => bail!("cannot coerce {other} to string"),
        },
        ProjectionType::Set => {
            let Value::Array(items) = val else {
                bail!("expected JSON array for 'as: set', got {val}");
            };
            let mut deduped: BTreeMap<String, Value> = BTreeMap::new();
            for item in items {
                if item.is_null() {
                    bail!("'as: set' array cannot contain null");
                }
                let canonical = serde_json::to_string(&item)?;
                deduped.entry(canonical).or_insert(item);
            }
            Ok(Value::Array(deduped.into_values().collect()))
        }
        ProjectionType::List => {
            let Value::Array(items) = val else {
                bail!("expected JSON array for 'as: list', got {val}");
            };
            if items.iter().any(Value::is_null) {
                bail!("'as: list' array cannot contain null");
            }
            Ok(Value::Array(items))
        }
    }
}

fn parse_int_value(val: &Value) -> Result<i64> {
    match val {
        Value::Number(n) => json_number_as_i64(n)
            .ok_or_else(|| anyhow!("number '{n}' is not an exact integer fitting in i64")),
        Value::String(s) => parse_int_string(s)
            .ok_or_else(|| anyhow!("string '{s}' cannot be parsed as an integer")),
        other => bail!("expected integer or numeric string, got {other}"),
    }
}

fn parse_int_string(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if let Ok(i) = trimmed.parse::<i64>() {
        return Some(i);
    }
    // Support SQL NUMERIC/DECIMAL strings with zero fractional digits such as "500.00".
    let (whole, frac) = trimmed.split_once('.')?;
    if !frac.is_empty() && frac.bytes().all(|b| b == b'0') {
        whole.parse::<i64>().ok()
    } else {
        None
    }
}

fn parse_bool_value(val: &Value) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match json_number_as_i64(n) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!("cannot coerce number '{n}' to bool (expected 0 or 1)"),
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "1" => Ok(true),
            "false" | "f" | "0" => Ok(false),
            _ => bail!("cannot coerce string '{s}' to bool"),
        },
        other => bail!("cannot coerce {other} to bool"),
    }
}

fn apply_divide_by(val: Value, divisor: i64) -> Result<Value> {
    if divisor == 0 {
        bail!("divide_by cannot be 0");
    }
    let n = parse_int_value(&val)?;
    let quotient = n
        .checked_div(divisor)
        .ok_or_else(|| anyhow!("integer overflow dividing {n} by {divisor}"))?;
    let rem = n
        .checked_rem(divisor)
        .ok_or_else(|| anyhow!("integer overflow taking remainder of {n} by {divisor}"))?;
    if rem == 0 {
        Ok(Value::Number(quotient.into()))
    } else {
        // Emit the exact non-integral float rather than silently truncating, so
        // `everystate::conform` reports a mismatch instead of masking cent-level bugs.
        let exact = (n as f64) / (divisor as f64);
        let num = Number::from_f64(exact)
            .ok_or_else(|| anyhow!("division {n}/{divisor} produced a non-finite number"))?;
        Ok(Value::Number(num))
    }
}

fn json_number_as_i64(n: &Number) -> Option<i64> {
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 {
        Some(f as i64)
    } else {
        None
    }
}

// -----------------------------------------------------------------------------
// Trace conformance checker (`check_formal_trace` -> `FormalReport` / `formal.json`)
// -----------------------------------------------------------------------------

/// Conformance status emitted by `everystate::conform::check_trace`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FormalStatus {
    #[serde(rename = "conforms")]
    Conforms,
    #[serde(rename = "mismatch")]
    Mismatch,
    #[serde(rename = "invariant")]
    Invariant,
    #[serde(rename = "limit")]
    Limit,
    #[serde(rename = "trace-error")]
    TraceError,
    #[serde(rename = "assumption")]
    Assumption,
    #[serde(rename = "error")]
    Error,
}

impl FormalStatus {
    fn from_everystate(status: &str) -> Self {
        match status {
            "conforms" => Self::Conforms,
            "mismatch" => Self::Mismatch,
            "invariant" => Self::Invariant,
            "limit" => Self::Limit,
            "trace-error" => Self::TraceError,
            "assumption" => Self::Assumption,
            _ => Self::Error,
        }
    }
}

/// Pure impact of a formal check result on the enclosing run/pair/mutant verdict.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerdictEffect {
    Pass,
    Fail,
    Inconclusive,
    Advisory,
}

/// Computes the verdict impact for a given `(mode, status)` pair.
pub fn verdict_effect_for(mode: FormalMode, status: FormalStatus) -> VerdictEffect {
    if mode == FormalMode::Advisory {
        return VerdictEffect::Advisory;
    }
    match status {
        FormalStatus::Conforms => VerdictEffect::Pass,
        FormalStatus::Mismatch | FormalStatus::Invariant => VerdictEffect::Fail,
        FormalStatus::Limit
        | FormalStatus::TraceError
        | FormalStatus::Assumption
        | FormalStatus::Error => VerdictEffect::Inconclusive,
    }
}

/// One state in the witness behavior reconstructed by `everystate::conform`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalBehaviorStep {
    /// 1-based position in the behavior witness.
    pub index: usize,
    /// TLA+ action operator name (`None` for the initial state or stuttering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Full instantiated action label with parameters (e.g. `"OpenAndDebit(t1)"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    /// `true` when matched via stuttering (unchanged state, no action taken).
    pub stutter: bool,
    /// 1-based observation index matched by this state (`None` for hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_index: Option<usize>,
    /// 1-based concrete reproduction step index (`None` for initial/hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    /// Concrete reproduction step name (`None` for initial/hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    /// Full TLA+ state projected to JSON via `everystate::conform::to_json`.
    pub state: BTreeMap<String, Value>,
}

/// Single variable discrepancy inside [`FormalNearest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalDiff {
    pub var: String,
    pub observed: Value,
    pub expected: Value,
}

/// Closest allowed spec step near a failing observation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalNearest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub differs: Vec<FormalDiff>,
}

/// Spec transition enabled at the failure frontier.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalEnabled {
    pub action: String,
    pub produces: BTreeMap<String, Value>,
    pub matches_state: bool,
}

/// Failure/limit/invariant diagnostics attached to [`FormalReport`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormalDiagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_observation_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_observation: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nearest: Vec<FormalNearest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled: Vec<FormalEnabled>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub enabled_more: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Complete formal verification report serialized to `formal.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalReport {
    pub spec_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    pub mode: FormalMode,
    pub status: FormalStatus,
    pub verdict_effect: VerdictEffect,
    pub message: String,
    pub observations: usize,
    pub matched: usize,
    pub candidates: usize,
    pub declared_actions: Vec<String>,
    pub covered_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavior: Vec<FormalBehaviorStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<FormalDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_jsonl: Vec<String>,
}

impl FormalReport {
    /// Pure helper returning this report's impact on the run verdict.
    pub fn verdict_effect(&self) -> VerdictEffect {
        verdict_effect_for(self.mode, self.status)
    }

    /// Builds a [`FormalReport`] representing a model-loading/compilation error.
    pub fn from_load_error(
        spec_path: impl Into<String>,
        mode: FormalMode,
        err: &FormalLoadError,
    ) -> Self {
        let status = FormalStatus::Error;
        Self {
            spec_path: spec_path.into(),
            cfg_path: None,
            mode,
            status,
            verdict_effect: verdict_effect_for(mode, status),
            message: err.to_string(),
            observations: 0,
            matched: 0,
            candidates: 0,
            declared_actions: Vec::new(),
            covered_actions: Vec::new(),
            behavior: Vec::new(),
            diagnostics: None,
            trace_jsonl: Vec::new(),
        }
    }

    /// Returns a copy of this report with all external strings and dynamic JSON
    /// values passed through the single-exit [`crate::redact`] pipeline.
    pub fn redacted(&self, secrets: &[String]) -> Self {
        Self {
            spec_path: redact::text(&self.spec_path, secrets),
            cfg_path: self.cfg_path.as_deref().map(|p| redact::text(p, secrets)),
            mode: self.mode,
            status: self.status,
            verdict_effect: self.verdict_effect,
            message: redact::text(&self.message, secrets),
            observations: self.observations,
            matched: self.matched,
            candidates: self.candidates,
            declared_actions: self
                .declared_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            covered_actions: self
                .covered_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            behavior: self
                .behavior
                .iter()
                .map(|step| FormalBehaviorStep {
                    index: step.index,
                    action: step.action.as_deref().map(|a| redact::text(a, secrets)),
                    action_label: step
                        .action_label
                        .as_deref()
                        .map(|a| redact::text(a, secrets)),
                    stutter: step.stutter,
                    observation_index: step.observation_index,
                    step_index: step.step_index,
                    step_name: step.step_name.as_deref().map(|n| redact::text(n, secrets)),
                    state: redact_state_map(&step.state, secrets),
                })
                .collect(),
            diagnostics: self.diagnostics.as_ref().map(|diag| FormalDiagnostics {
                failed_observation_index: diag.failed_observation_index,
                failed_observation: diag
                    .failed_observation
                    .as_ref()
                    .map(|v| redact::value(v, secrets)),
                step_index: diag.step_index,
                step_name: diag.step_name.as_deref().map(|n| redact::text(n, secrets)),
                invariant_name: diag
                    .invariant_name
                    .as_deref()
                    .map(|n| redact::text(n, secrets)),
                before: diag
                    .before
                    .iter()
                    .map(|m| redact_state_map(m, secrets))
                    .collect(),
                nearest: diag
                    .nearest
                    .iter()
                    .map(|n| FormalNearest {
                        action: n.action.as_deref().map(|a| redact::text(a, secrets)),
                        differs: n
                            .differs
                            .iter()
                            .map(|d| FormalDiff {
                                var: redact::text(&d.var, secrets),
                                observed: redact::value(&d.observed, secrets),
                                expected: redact::value(&d.expected, secrets),
                            })
                            .collect(),
                    })
                    .collect(),
                enabled: diag
                    .enabled
                    .iter()
                    .map(|e| FormalEnabled {
                        action: redact::text(&e.action, secrets),
                        produces: redact_state_map(&e.produces, secrets),
                        matches_state: e.matches_state,
                    })
                    .collect(),
                enabled_more: diag.enabled_more,
                hints: diag
                    .hints
                    .iter()
                    .map(|h| redact::text(h, secrets))
                    .collect(),
                notes: diag
                    .notes
                    .iter()
                    .map(|n| redact::text(n, secrets))
                    .collect(),
            }),
            trace_jsonl: self
                .trace_jsonl
                .iter()
                .map(|line| redact_jsonl_line(line, secrets))
                .collect(),
        }
    }
}

fn redact_state_map(map: &BTreeMap<String, Value>, secrets: &[String]) -> BTreeMap<String, Value> {
    let as_obj: Map<String, Value> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    match redact::value(&Value::Object(as_obj), secrets) {
        Value::Object(redacted) => redacted.into_iter().collect(),
        _ => BTreeMap::new(),
    }
}

fn redact_jsonl_line(line: &str, secrets: &[String]) -> String {
    match serde_json::from_str::<Value>(line) {
        Ok(v) => serde_json::to_string(&redact::value(&v, secrets))
            .unwrap_or_else(|_| redact::text(line, secrets)),
        Err(_) => redact::text(line, secrets),
    }
}

/// Computes the effective [`ConformOptions`] by merging `FormalSpec` overrides
/// on top of `FormalDefaults`. Always enables `behavior: true`.
pub fn effective_conform_options(formal: &FormalSpec, defaults: &FormalDefaults) -> ConformOptions {
    ConformOptions {
        hidden: formal.hidden.unwrap_or(defaults.default_hidden),
        stutter: formal.stutter.unwrap_or(defaults.default_stutter),
        limit: formal.limit.unwrap_or(defaults.default_limit),
        behavior: true,
        constraints: formal.constraints.unwrap_or(true),
    }
}

/// Checks `observations` against an already-loaded [`LoadedModel`] on the
/// current thread.
pub fn check_formal_trace_on_model(
    loaded: &LoadedModel,
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    observations: &[ProjectedObservation],
) -> Result<FormalReport> {
    let trace_lines: Vec<String> = observations
        .iter()
        .map(ProjectedObservation::to_jsonl_line)
        .collect::<Result<_>>()?;
    let jsonl = trace_lines.join("\n");
    let opts = effective_conform_options(formal, defaults);
    let raw_report = check_trace(&loaded.model, &jsonl, &opts);
    Ok(build_formal_report(
        loaded,
        formal.mode,
        observations,
        trace_lines,
        &raw_report,
    ))
}

/// Loads the TLA+ model and checks `observations` inside a fresh, isolated
/// `everystate::arena::run` worker thread.
pub fn check_formal_trace(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    observations: &[ProjectedObservation],
) -> std::result::Result<FormalReport, FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let observations = observations.to_vec();

    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        check_formal_trace_on_model(&loaded, &formal, &defaults, &observations).map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("failed to serialize formal trace: {e:#}"),
            )
            .with_path(&loaded.spec_path)
        })
    })
}

/// Redacts `report` with `secrets` and writes `formal.json` atomically
/// (`<name>.tmp` + `sync_all` + `rename`).
pub fn write_formal_report(path: &Path, report: &FormalReport, secrets: &[String]) -> Result<()> {
    let redacted = report.redacted(secrets);
    let rendered = serde_json::to_string_pretty(&redacted)
        .context("failed to serialize formal report to JSON")?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for {}",
                display_path(path)
            )
        })?;
    }

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path).with_context(|| {
        format!(
            "failed to create temp formal report at {}",
            display_path(&tmp_path)
        )
    })?;
    writeln!(tmp, "{rendered}")?;
    tmp.sync_all()?;
    drop(tmp);
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace formal report {} from {}",
            display_path(path),
            display_path(&tmp_path)
        )
    })?;
    Ok(())
}

fn build_formal_report(
    loaded: &LoadedModel,
    mode: FormalMode,
    observations: &[ProjectedObservation],
    trace_jsonl: Vec<String>,
    raw: &EverystateReport,
) -> FormalReport {
    let model = &loaded.model;
    let status = FormalStatus::from_everystate(raw.status);
    let declared_actions = collect_declared_actions(model);

    let behavior: Vec<FormalBehaviorStep> = raw
        .behavior
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .map(|(idx, step)| convert_behavior_step(idx + 1, step, model, observations))
        .collect();

    let covered_actions: Vec<String> = behavior
        .iter()
        .filter_map(|step| step.action.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let diagnostics = build_diagnostics(status, raw, observations);

    let message = if raw.message.is_empty() && status == FormalStatus::Conforms {
        format!(
            "Trace conforms to {} ({} observation(s) matched; {} candidate state(s)).",
            model.root_name, raw.matched, raw.candidates
        )
    } else {
        raw.message.clone()
    };

    FormalReport {
        spec_path: display_path(&loaded.spec_path),
        cfg_path: loaded.cfg_path.as_deref().map(display_path),
        mode,
        status,
        verdict_effect: verdict_effect_for(mode, status),
        message,
        observations: raw.observations,
        matched: raw.matched,
        candidates: raw.candidates,
        declared_actions,
        covered_actions,
        behavior,
        diagnostics,
        trace_jsonl,
    }
}

fn convert_behavior_step(
    index: usize,
    step: &BehaviorStep,
    model: &Model,
    observations: &[ProjectedObservation],
) -> FormalBehaviorStep {
    let (action, action_label) = match step.action {
        Some(ai) => {
            let act = &model.actions[ai];
            (Some(act.name.clone()), Some(format_action_label(act)))
        }
        None => (None, None),
    };
    let (observation_index, step_index, step_name) = match step.line {
        Some(line_1based) => {
            let linked = line_1based.checked_sub(1).and_then(|i| observations.get(i));
            (
                Some(line_1based),
                linked.and_then(|o| o.step_index),
                linked.and_then(|o| o.step_name.clone()),
            )
        }
        None => (None, None, None),
    };

    FormalBehaviorStep {
        index,
        action,
        action_label,
        stutter: step.stutter,
        observation_index,
        step_index,
        step_name,
        state: state_to_json_map(model, &step.state),
    }
}

fn build_diagnostics(
    status: FormalStatus,
    raw: &EverystateReport,
    observations: &[ProjectedObservation],
) -> Option<FormalDiagnostics> {
    let has_extra = raw.failed.is_some()
        || raw.name.is_some()
        || !raw.before.is_empty()
        || !raw.nearest.is_empty()
        || !raw.enabled.is_empty()
        || !raw.hints.is_empty()
        || !raw.notes.is_empty();

    if status == FormalStatus::Conforms && !has_extra {
        return None;
    }

    let (failed_observation_index, failed_observation, failed_line) = match &raw.failed {
        Some((obs_idx, line, obs_json)) => (
            Some(*obs_idx),
            Some(everystate_json_to_serde(obs_json)),
            Some(*line),
        ),
        None => {
            let line = raw.line;
            let obs_val = line
                .and_then(|l| l.checked_sub(1))
                .and_then(|i| observations.get(i))
                .map(ProjectedObservation::to_trace_value);
            (line, obs_val, line)
        }
    };

    let linked = failed_line
        .and_then(|l| l.checked_sub(1))
        .and_then(|i| observations.get(i));

    let before = raw.before.iter().map(|pairs| pairs_to_map(pairs)).collect();

    let nearest = raw
        .nearest
        .iter()
        .map(|n| FormalNearest {
            action: n.action.clone(),
            differs: n
                .differs
                .iter()
                .map(|d| FormalDiff {
                    var: d.var.clone(),
                    observed: everystate_json_to_serde(&d.observed),
                    expected: everystate_json_to_serde(&d.expected),
                })
                .collect(),
        })
        .collect();

    let enabled = raw
        .enabled
        .iter()
        .map(|e| FormalEnabled {
            action: e.action.clone(),
            produces: pairs_to_map(&e.produces),
            matches_state: e.matches_state,
        })
        .collect();

    Some(FormalDiagnostics {
        failed_observation_index,
        failed_observation,
        step_index: linked.and_then(|o| o.step_index),
        step_name: linked.and_then(|o| o.step_name.clone()),
        invariant_name: raw.name.clone(),
        before,
        nearest,
        enabled,
        enabled_more: raw.enabled_more,
        hints: raw.hints.clone(),
        notes: raw.notes.clone(),
    })
}

fn pairs_to_map(pairs: &[(String, EverystateJson)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.clone(), everystate_json_to_serde(v)))
        .collect()
}

fn state_to_json_map(model: &Model, state: &StateRef) -> BTreeMap<String, Value> {
    model
        .vars
        .iter()
        .enumerate()
        .map(|(i, var)| {
            let val = state.get(i);
            (
                var.name.to_string(),
                everystate_json_to_serde(&to_json(&val)),
            )
        })
        .collect()
}

fn everystate_json_to_serde(j: &EverystateJson) -> Value {
    match j {
        EverystateJson::Null => Value::Null,
        EverystateJson::Bool(b) => Value::Bool(*b),
        EverystateJson::Int(i) => Value::Number((*i).into()),
        EverystateJson::Num(f) => Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        EverystateJson::Str(s) => Value::String(s.clone()),
        EverystateJson::Arr(items) => {
            Value::Array(items.iter().map(everystate_json_to_serde).collect())
        }
        EverystateJson::Obj(entries) => {
            let mut map = Map::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), everystate_json_to_serde(v));
            }
            Value::Object(map)
        }
    }
}

fn collect_declared_actions(model: &Model) -> Vec<String> {
    model
        .actions
        .iter()
        .map(|a| a.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn format_action_label(action: &Action) -> String {
    format!("{}{}", action.name, action.params)
}

// -----------------------------------------------------------------------------
// Suite model coverage & minimal witnesses (`compute_model_coverage`)
// -----------------------------------------------------------------------------

/// Exploration limits for uncovered-action witness synthesis.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WitnessBudget {
    /// Maximum distinct states queued during BFS.
    pub max_states: usize,
    /// Maximum transition depth from `Init` during BFS.
    pub max_depth: usize,
    /// Whether to enforce `CONSTRAINT` / `ACTION_CONSTRAINT` from `.cfg`.
    pub respect_constraints: bool,
}

impl Default for WitnessBudget {
    fn default() -> Self {
        Self {
            max_states: DEFAULT_WITNESS_MAX_STATES,
            max_depth: DEFAULT_WITNESS_MAX_DEPTH,
            respect_constraints: true,
        }
    }
}

/// One reproduction's formal report input to [`compute_model_coverage`].
#[derive(Debug, Clone)]
pub struct SuiteFormalRun {
    pub spec_id: String,
    pub report: FormalReport,
}

/// Aggregated coverage stats for one TLA+ action covered by at least one run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoveredAction {
    pub action: String,
    pub executions: usize,
    pub spec_ids: Vec<String>,
}

/// Outcome of the bounded BFS witness search for an uncovered TLA+ action.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WitnessStatus {
    Found,
    Unreachable,
    UnreachableWithinBudget,
}

/// One step in a minimal `Init -> ... -> UncoveredAction` witness path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WitnessStep {
    /// `None` for the initial state (`Init`), `Some(action_name)` for transitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Full instantiated action label with parameters (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    /// Full TLA+ state projected via `everystate::conform::to_json`.
    pub state: BTreeMap<String, Value>,
}

/// Coverage gap entry for a TLA+ action not exercised by any conforming run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UncoveredAction {
    pub action: String,
    pub status: WitnessStatus,
    /// `true` when BFS hit `max_states` or `max_depth` before finding this action.
    pub unreachable_within_budget: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Vec<WitnessStep>>,
    pub states_explored: usize,
}

/// Suite-level TLA+ action coverage report with minimal witnesses for gaps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCoverageReport {
    pub spec_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    pub total_actions: usize,
    pub covered_actions: Vec<CoveredAction>,
    pub uncovered_actions: Vec<UncoveredAction>,
    pub coverage_pct: f64,
    pub budget: WitnessBudget,
    pub states_explored: usize,
}

impl ModelCoverageReport {
    /// Returns a redacted copy safe to write into `suite.json` / `suite.md`.
    pub fn redacted(&self, secrets: &[String]) -> Self {
        Self {
            spec_path: redact::text(&self.spec_path, secrets),
            cfg_path: self.cfg_path.as_deref().map(|p| redact::text(p, secrets)),
            total_actions: self.total_actions,
            covered_actions: self
                .covered_actions
                .iter()
                .map(|c| CoveredAction {
                    action: redact::text(&c.action, secrets),
                    executions: c.executions,
                    spec_ids: c
                        .spec_ids
                        .iter()
                        .map(|id| redact::text(id, secrets))
                        .collect(),
                })
                .collect(),
            uncovered_actions: self
                .uncovered_actions
                .iter()
                .map(|u| UncoveredAction {
                    action: redact::text(&u.action, secrets),
                    status: u.status,
                    unreachable_within_budget: u.unreachable_within_budget,
                    witness: u.witness.as_ref().map(|steps| {
                        steps
                            .iter()
                            .map(|s| WitnessStep {
                                action: s.action.as_deref().map(|a| redact::text(a, secrets)),
                                action_label: s
                                    .action_label
                                    .as_deref()
                                    .map(|a| redact::text(a, secrets)),
                                state: redact_state_map(&s.state, secrets),
                            })
                            .collect()
                    }),
                    states_explored: u.states_explored,
                })
                .collect(),
            coverage_pct: self.coverage_pct,
            budget: self.budget,
            states_explored: self.states_explored,
        }
    }
}

/// Computes TLA+ action coverage and synthesizes minimal witnesses on an
/// already-loaded [`LoadedModel`].
pub fn compute_model_coverage_on_model(
    loaded: &LoadedModel,
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> Result<ModelCoverageReport> {
    let model = &loaded.model;
    let declared_actions = collect_declared_actions(model);
    let declared_set: BTreeSet<&str> = declared_actions.iter().map(String::as_str).collect();

    let mut counts: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    for run in runs {
        // Only conforming runs contribute to model coverage (Section 5.3).
        if run.report.status != FormalStatus::Conforms {
            continue;
        }
        for step in &run.report.behavior {
            if let Some(action) = &step.action
                && declared_set.contains(action.as_str())
            {
                let entry = counts.entry(action.clone()).or_default();
                entry.0 += 1;
                entry.1.insert(run.spec_id.clone());
            }
        }
    }

    let mut covered_actions = Vec::new();
    let mut uncovered_names = BTreeSet::new();
    for action in &declared_actions {
        if let Some((executions, spec_ids)) = counts.remove(action) {
            covered_actions.push(CoveredAction {
                action: action.clone(),
                executions,
                spec_ids: spec_ids.into_iter().collect(),
            });
        } else {
            uncovered_names.insert(action.clone());
        }
    }

    let search = if uncovered_names.is_empty() {
        WitnessSearchResult::default()
    } else {
        search_minimal_witnesses(model, &uncovered_names, budget)?
    };

    let uncovered_actions = uncovered_names
        .into_iter()
        .map(|action| match search.witnesses.get(&action) {
            Some(found) => UncoveredAction {
                action,
                status: WitnessStatus::Found,
                unreachable_within_budget: false,
                witness: Some(found.steps.clone()),
                states_explored: found.states_explored,
            },
            None => {
                let status = if search.hit_budget {
                    WitnessStatus::UnreachableWithinBudget
                } else {
                    WitnessStatus::Unreachable
                };
                UncoveredAction {
                    action,
                    status,
                    unreachable_within_budget: search.hit_budget,
                    witness: None,
                    states_explored: search.states_explored,
                }
            }
        })
        .collect();

    let total_actions = declared_actions.len();
    let coverage_pct = if total_actions == 0 {
        100.0
    } else {
        (covered_actions.len() as f64 / total_actions as f64) * 100.0
    };

    Ok(ModelCoverageReport {
        spec_path: display_path(&loaded.spec_path),
        cfg_path: loaded.cfg_path.as_deref().map(display_path),
        total_actions,
        covered_actions,
        uncovered_actions,
        coverage_pct,
        budget,
        states_explored: search.states_explored,
    })
}

/// Loads the TLA+ model in an isolated `everystate::arena::run` thread,
/// aggregates action coverage across `runs`, and finds shortest-path witnesses
/// for every uncovered action within `budget`.
pub fn compute_model_coverage(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> std::result::Result<ModelCoverageReport, FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let runs = runs.to_vec();

    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        compute_model_coverage_on_model(&loaded, &runs, budget).map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("witness search failed: {e:#}"),
            )
            .with_path(&loaded.spec_path)
        })
    })
}

struct FoundWitness {
    steps: Vec<WitnessStep>,
    states_explored: usize,
}

#[derive(Default)]
struct WitnessSearchResult {
    witnesses: BTreeMap<String, FoundWitness>,
    states_explored: usize,
    hit_budget: bool,
}

struct BfsNode {
    state: StateRef,
    parent: Option<usize>,
    action_idx: Option<usize>,
    depth: usize,
}

fn search_minimal_witnesses(
    model: &Model,
    targets: &BTreeSet<String>,
    budget: WitnessBudget,
) -> Result<WitnessSearchResult> {
    let ck = Checker::new(
        model,
        CheckOptions {
            check_deadlock: false,
            record_graph: false,
            lncheck: LnCheck::Final,
            par: None,
            store: None,
        },
    );

    if let Some(res) = ck.check_assumptions() {
        bail!(
            "TLA+ assumption failed during witness search: {}",
            res.message.unwrap_or_else(|| res.status.to_string())
        );
    }

    let nvars = model.vars.len();
    let mut nodes: Vec<BfsNode> = Vec::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut visited: HashSet<u64> = HashSet::new();
    let mut remaining = targets.clone();
    let mut found: BTreeMap<String, FoundWitness> = BTreeMap::new();
    let mut hit_budget = false;

    let init_states = ck
        .enumerate_init()
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    for state in init_states {
        if budget.respect_constraints
            && !state_passes_constraints(&ck, model, None, &state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let h = hash_state(&state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        if !visited.insert(h) {
            continue;
        }
        if nodes.len() >= budget.max_states {
            hit_budget = true;
            break;
        }
        let idx = nodes.len();
        nodes.push(BfsNode {
            state,
            parent: None,
            action_idx: None,
            depth: 0,
        });
        queue.push_back(idx);
    }

    let mut succs: Vec<StateRef> = Vec::new();
    let mut acts: Vec<u32> = Vec::new();

    while let Some(cur_idx) = queue.pop_front() {
        if remaining.is_empty() {
            break;
        }
        let cur_depth = nodes[cur_idx].depth;
        if cur_depth >= budget.max_depth {
            hit_budget = true;
            continue;
        }

        let cur_state = nodes[cur_idx].state.clone();
        succs.clear();
        acts.clear();
        ck.successors(&cur_state, &mut succs, &mut acts)
            .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

        for (succ_state, &act_raw) in succs.iter().zip(acts.iter()) {
            if budget.respect_constraints
                && !state_passes_constraints(&ck, model, Some(&cur_state), succ_state)
                    .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
            {
                continue;
            }

            let act_idx = act_raw as usize;
            let act_name = &model.actions[act_idx].name;

            // Check target match BEFORE visited-set dedup so transitions into
            // already-visited states (e.g. idempotent/self-loop actions) still
            // produce a witness.
            if remaining.remove(act_name) {
                let steps = reconstruct_witness(model, &nodes, cur_idx, act_idx, succ_state);
                found.insert(
                    act_name.clone(),
                    FoundWitness {
                        steps,
                        states_explored: nodes.len(),
                    },
                );
                if remaining.is_empty() {
                    break;
                }
            }

            let h = hash_state(succ_state, nvars)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
            if visited.insert(h) {
                if nodes.len() >= budget.max_states {
                    hit_budget = true;
                    continue;
                }
                let next_idx = nodes.len();
                nodes.push(BfsNode {
                    state: succ_state.clone(),
                    parent: Some(cur_idx),
                    action_idx: Some(act_idx),
                    depth: cur_depth + 1,
                });
                queue.push_back(next_idx);
            }
        }
    }

    Ok(WitnessSearchResult {
        witnesses: found,
        states_explored: nodes.len(),
        hit_budget,
    })
}

fn state_passes_constraints(
    ck: &Checker<'_>,
    model: &Model,
    prev: Option<&StateRef>,
    next: &StateRef,
) -> R<bool> {
    for c in &model.constraints {
        if !ck.eval_pred(c, next, None)? {
            return Ok(false);
        }
    }
    if let Some(s) = prev {
        for ac in &model.action_constraints {
            if !ck.eval_pred(ac, s, Some(next))? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn hash_state(state: &StateRef, nvars: usize) -> R<u64> {
    let mut h = Hasher::new();
    for i in 0..nvars {
        h.value(&state.get(i))?;
    }
    Ok(h.finish())
}

fn reconstruct_witness(
    model: &Model,
    nodes: &[BfsNode],
    parent_idx: usize,
    final_act_idx: usize,
    final_state: &StateRef,
) -> Vec<WitnessStep> {
    let mut chain = Vec::new();
    let mut cursor = Some(parent_idx);
    while let Some(idx) = cursor {
        let node = &nodes[idx];
        let (action, action_label) = match node.action_idx {
            Some(ai) => (
                Some(model.actions[ai].name.clone()),
                Some(format_action_label(&model.actions[ai])),
            ),
            None => (None, None),
        };
        chain.push(WitnessStep {
            action,
            action_label,
            state: state_to_json_map(model, &node.state),
        });
        cursor = node.parent;
    }
    chain.reverse();

    let act = &model.actions[final_act_idx];
    chain.push(WitnessStep {
        action: Some(act.name.clone()),
        action_label: Some(format_action_label(act)),
        state: state_to_json_map(model, final_state),
    });
    chain
}

// -----------------------------------------------------------------------------
// Dedicated per-check arena worker thread
// -----------------------------------------------------------------------------

/// Runs `f` inside `everystate::arena::run` on a fresh dedicated OS thread so
/// repeated formal checks in one process never leak allocations or hit the
/// once-per-thread arena invariant.
fn run_in_everystate_thread<T, F>(f: F) -> std::result::Result<T, FormalLoadError>
where
    T: Send + 'static,
    F: FnOnce() -> std::result::Result<T, FormalLoadError> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("anabasis-everystate".to_string())
        .stack_size(EVERYSTATE_THREAD_STACK_BYTES)
        .spawn(move || everystate::arena::run(f))
        .map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("failed to spawn everystate worker thread: {e}"),
            )
        })?;

    match handle.join() {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            Err(FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("everystate worker panicked: {detail}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn verdict_effect_matrix_matches_contract() {
        assert_eq!(
            verdict_effect_for(FormalMode::Strict, FormalStatus::Conforms),
            VerdictEffect::Pass
        );
        assert_eq!(
            verdict_effect_for(FormalMode::Strict, FormalStatus::Mismatch),
            VerdictEffect::Fail
        );
        assert_eq!(
            verdict_effect_for(FormalMode::Strict, FormalStatus::Invariant),
            VerdictEffect::Fail
        );
        for inc in [
            FormalStatus::Limit,
            FormalStatus::TraceError,
            FormalStatus::Assumption,
            FormalStatus::Error,
        ] {
            assert_eq!(
                verdict_effect_for(FormalMode::Strict, inc),
                VerdictEffect::Inconclusive
            );
        }
        for any in [
            FormalStatus::Conforms,
            FormalStatus::Mismatch,
            FormalStatus::Invariant,
            FormalStatus::Limit,
            FormalStatus::TraceError,
            FormalStatus::Assumption,
            FormalStatus::Error,
        ] {
            assert_eq!(
                verdict_effect_for(FormalMode::Advisory, any),
                VerdictEffect::Advisory
            );
        }
    }

    #[test]
    fn project_observation_supports_all_sources_coercions_and_rest_key() {
        let obs: ObserveSpec = serde_yaml::from_str(
            r#"
action: "{{act}}"
params: ["{{tx}}"]
probes: [wallet, tx]
state:
  available:
    from: probe.wallet.0.available_cents
    as: int
    divide_by: 100
  status:
    "{{tx}}":
      from: probe.tx.0.status
      map:
        PENDING_APPROVAL: PROCESSING
      default: "NONE"
    "...": 0
  boundTo:
    from: step.deviceId
    map:
      dev-uuid-1: a
    default: "NONE"
  optionalFlag:
    from: step.missingField
    omit_if_null: true
  caps:
    from: step.capabilities
    as: set
  ordered:
    from: step.capabilities
    as: list
  active:
    from: var.is_active
    as: bool
  note: "tx={{tx}}"
"#,
        )
        .unwrap();

        let step_out = json!({
            "deviceId": "dev-uuid-1",
            "capabilities": ["PERSONAL_DOCUMENT", "LIVENESS", "LIVENESS"]
        });
        let probes = BTreeMap::from([
            (
                "wallet".to_string(),
                json!([{ "available_cents": "500.00" }]),
            ),
            ("tx".to_string(), json!([{ "status": "PENDING_APPROVAL" }])),
        ]);
        let vars = BTreeMap::from([
            ("act".to_string(), "OpenAndDebit".to_string()),
            ("tx".to_string(), "t1".to_string()),
            ("is_active".to_string(), "true".to_string()),
        ]);
        let ctx = ProjectionContext {
            step_output: Some(&step_out),
            probe_outputs: &probes,
            vars: &vars,
            step_index: Some(2),
            step_name: Some("debit wallet"),
        };

        let projected = project_observation(&obs, &ctx).unwrap();
        assert_eq!(projected.action.as_deref(), Some("OpenAndDebit"));
        assert_eq!(projected.params, Some(json!(["t1"])));
        assert_eq!(projected.step_index, Some(2));
        assert_eq!(projected.step_name.as_deref(), Some("debit wallet"));
        assert_eq!(projected.state["available"], json!(5));
        assert_eq!(
            projected.state["status"],
            json!({"t1": "PROCESSING", "...": 0})
        );
        assert_eq!(projected.state["boundTo"], json!("a"));
        assert!(!projected.state.contains_key("optionalFlag"));
        assert_eq!(
            projected.state["caps"],
            json!(["LIVENESS", "PERSONAL_DOCUMENT"])
        );
        assert_eq!(
            projected.state["ordered"],
            json!(["PERSONAL_DOCUMENT", "LIVENESS", "LIVENESS"])
        );
        assert_eq!(projected.state["active"], json!(true));
        assert_eq!(projected.state["note"], json!("tx=t1"));

        let line = projected.to_jsonl_line().unwrap();
        assert!(!line.contains('\n'));
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["action"], "OpenAndDebit");
        assert_eq!(parsed["state"]["status"][REST_KEY], 0);
    }

    #[test]
    fn divide_by_preserves_fractional_mismatch_and_rejects_zero() {
        let obs_non_exact: ObserveSpec = serde_yaml::from_str(
            r#"
state:
  available:
    from: step.cents
    as: int
    divide_by: 100
"#,
        )
        .unwrap();
        let probes = BTreeMap::new();
        let vars = BTreeMap::new();
        let out = json!({"cents": 450});
        let ctx = ProjectionContext {
            step_output: Some(&out),
            probe_outputs: &probes,
            vars: &vars,
            step_index: Some(1),
            step_name: Some("s1"),
        };
        let proj = project_observation(&obs_non_exact, &ctx).unwrap();
        assert_eq!(proj.state["available"], json!(4.5));

        let obs_zero: ObserveSpec = serde_yaml::from_str(
            r#"
state:
  available:
    from: step.cents
    divide_by: 0
"#,
        )
        .unwrap();
        assert!(project_observation(&obs_zero, &ctx).is_err());
    }

    #[test]
    fn literal_record_with_from_field_is_not_misread_as_descriptor() {
        let obs: ObserveSpec = serde_yaml::from_str(
            r#"
state:
  edge:
    from: CREATED
    to: IN_PROGRESS
"#,
        )
        .unwrap();
        let probes = BTreeMap::new();
        let vars = BTreeMap::new();
        let ctx = ProjectionContext {
            step_output: None,
            probe_outputs: &probes,
            vars: &vars,
            step_index: None,
            step_name: None,
        };
        let proj = project_observation(&obs, &ctx).unwrap();
        assert_eq!(
            proj.state["edge"],
            json!({"from": "CREATED", "to": "IN_PROGRESS"})
        );
    }

    #[test]
    fn format_tla_constant_renders_scalars_sets_records_and_model_values() {
        assert_eq!(format_tla_constant(&json!(42)).unwrap(), "42");
        assert_eq!(format_tla_constant(&json!(true)).unwrap(), "TRUE");
        assert_eq!(format_tla_constant(&json!("PIX")).unwrap(), "\"PIX\"");
        assert_eq!(
            format_tla_constant(&json!(["a", "b"])).unwrap(),
            "{\"a\", \"b\"}"
        );
        assert_eq!(format_tla_constant(&json!({"$model": "t1"})).unwrap(), "t1");
        assert_eq!(
            format_tla_constant(&json!({"model_values": ["t1", "t2"]})).unwrap(),
            "{t1, t2}"
        );
        assert_eq!(
            format_tla_constant(&json!({"amount": 1, "flow": "PIX"})).unwrap(),
            "[amount |-> 1, flow |-> \"PIX\"]"
        );
        assert!(format_tla_constant(&Value::Null).is_err());
    }

    #[test]
    fn project_observation_with_defaults_merges_and_projects_cleanly() {
        let defaults: ObserveDefaults = serde_yaml::from_str(
            r#"
probes: [wallet_state]
state:
  available: { from: probe.wallet_state.available, as: int }
  status:
    t1: { from: probe.wallet_state.status.t1 }
    "...": 0
"#,
        )
        .unwrap();
        let obs: ObserveSpec = serde_yaml::from_str(
            r#"
action: Approve
params: [t1]
state:
  status:
    t1: "APPROVED"
"#,
        )
        .unwrap();
        let probes = BTreeMap::from([(
            "wallet_state".to_string(),
            json!({ "available": 6, "status": { "t1": "PROCESSING" } }),
        )]);
        let vars = BTreeMap::new();
        let ctx = ProjectionContext {
            step_output: None,
            probe_outputs: &probes,
            vars: &vars,
            step_index: Some(2),
            step_name: Some("approve-t1"),
        };
        let projected = project_observation_with_defaults(&obs, Some(&defaults), &ctx).unwrap();
        assert_eq!(projected.action.as_deref(), Some("Approve"));
        assert_eq!(projected.params, Some(json!(["t1"])));
        assert_eq!(projected.state["available"], json!(6));
        assert_eq!(
            projected.state["status"],
            json!({ "t1": "APPROVED", "...": 0 })
        );
    }
}
