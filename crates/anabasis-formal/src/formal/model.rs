use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use everystate::cfg::{Config as TlaConfig, ConstDef, parse_config};
use everystate::host::{Host, HostRef};
use everystate::intern::{Fail, model_value, str_id};
use everystate::model::{Model, build_model};
use everystate::modules::SourceResolver;
use everystate::value::{Value as TlaValue, make_fcn_from_pairs, make_record, mk_set};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use anabasis_core::config::FormalDefaults;
use anabasis_core::spec::{FormalSpec, ReproductionSpec};

use super::action_names::ActionNames;
use super::conformance::collect_declared_actions;
use super::params::{NamedAction, params_problems};
use super::projection::json_number_as_i64;
use super::run_in_everystate_thread;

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
    HiddenActions,
    /// An observation that does not say the parameters of its action, or says ones it cannot have.
    ObservedParams,
    InternalError,
}

/// Structured error returned when loading or compiling a TLA+ model fails.
///
/// Callers in `run`, `pair`, and `mutant` map load errors in `strict`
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
    pub(super) fn new(kind: FormalLoadErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            path: None,
            module: None,
            line: None,
        }
    }

    pub(super) fn with_path(mut self, path: &Path) -> Self {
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
    /// Names of `declared_actions` that do not stand for one action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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
    formal
        .check_hidden_actions(defaults.default_hidden)
        .map_err(|e| FormalLoadError::new(FormalLoadErrorKind::HiddenActions, e.to_string()))?;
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

    if !formal.hidden_actions.is_empty() {
        let names = ActionNames::of(&model);
        let mut listed = formal.hidden_actions.iter();
        if let Some(why) = listed.find_map(|name| names.refusal(name)) {
            return Err(FormalLoadError::new(
                FormalLoadErrorKind::HiddenActions,
                format!("formal.hidden_actions ('internal' in an action map): {why}"),
            )
            .with_path(&resolved.spec_path));
        }
    }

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
    validate_with(formal, defaults, search_roots, Vec::new())
}

/// As [`validate_model`], for the model of `spec`, whose observations have to name the parameters of
/// their actions. `None` when the spec has no `formal`.
pub fn validate_spec_model(
    spec: &ReproductionSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
) -> Option<std::result::Result<ModelSummary, FormalLoadError>> {
    let formal = spec.formal.as_ref()?;
    let observed = spec.steps.iter().filter_map(|s| Some((s, s.observe()?)));
    let mut named: Vec<NamedAction> = observed
        .flat_map(|(step, observe)| {
            NamedAction::written(&format!("step '{}'", step.name()), observe)
        })
        .collect();
    let initial = formal.initial.iter();
    named.extend(initial.flat_map(|o| NamedAction::written("formal.initial", o)));
    Some(validate_with(formal, defaults, search_roots, named))
}

fn validate_with(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    named: Vec<NamedAction>,
) -> std::result::Result<ModelSummary, FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        refuse_params(&loaded, params_problems(&loaded.model, &named))?;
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
            warnings: ActionNames::of(&loaded.model).warnings(),
        })
    })
}

/// The error for `problems` with the parameters that observations name, if there are any.
pub(super) fn refuse_params(
    loaded: &LoadedModel,
    problems: Vec<String>,
) -> std::result::Result<(), FormalLoadError> {
    if problems.is_empty() {
        return Ok(());
    }
    let error = FormalLoadError::new(FormalLoadErrorKind::ObservedParams, problems.join("\n  "));
    Err(error.with_path(&loaded.spec_path))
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

/// The files of `formal.priority_models` that no search root has, as one message each. A mark on a
/// model that is not there is refused: left alone, it would rank nothing and say nothing.
pub fn priority_model_problems(defaults: &FormalDefaults, search_roots: &[PathBuf]) -> Vec<String> {
    defaults
        .priority_models
        .iter()
        .filter(|m| resolve_file_candidate(m.trim(), search_roots, None).is_none())
        .map(|m| {
            format!(
                "formal.priority_models '{m}' is not a TLA+ spec found in [{}]",
                format_roots(search_roots)
            )
        })
        .collect()
}

/// Where `formal.priority_models` are in `search_roots`, canonical, so they can be told from the
/// specs of a suite whatever way each is written.
pub fn priority_model_files(defaults: &FormalDefaults, search_roots: &[PathBuf]) -> Vec<PathBuf> {
    defaults
        .priority_models
        .iter()
        .filter_map(|m| resolve_file_candidate(m.trim(), search_roots, None))
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect()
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

pub fn normalize_path(path: &Path) -> PathBuf {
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

pub fn display_path(path: &Path) -> String {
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
