//! Refinement checking against hand-written TLA+ specifications of intent (#25).
//!
//! Each `[[refinements]]` entry in `anabasis.toml` binds an extracted concrete
//! entity model to a hand-written `.tla` specification via an explicit variable
//! mapping (`INSTANCE <AbstractModule> WITH ...`). This module validates the
//! config and abstract spec fail-closed, builds comparable [`RefinementSlice`]s
//! (reusable by `--changed` and `anabasis mutate`), emits the refinement TLA+
//! wrapper + `.cfg`, runs it on either `everystate` or TLC, and translates any
//! counterexample back to concrete TypeScript `file:line` steps.
//!
//! See `docs/refinement.md` for the full specification and soundness contract.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use everystate::ast::{Bound, E, InstNode, K, LetDef, ModuleNode, Node, SelK, Unit};
use everystate::intern::name_str;
use everystate::lexer::{T, lex};
use everystate::parser::parse_module;
use miette::{Report as Error, miette};

use super::model::{self, Model, Target};
use super::report::{
    self, RefinementFinding, RefinementReport, RefinementViolationKind, Step, Verdict,
};
use super::run::{self, Checker, Over, RunError, TraceState};
use super::tla;
use super::value;
use super::{Budget, MAX_REFINEMENTS, Options, Scope};
use crate::adapter::Schema;
use crate::config::RefinementConfig;
use crate::ir::{Entity, Ir, Key, KeyPart, Loc, Lock, Op, Process, Provider};

/// Standard TLA+ modules built into both TLC and `everystate` (except `Reals`
/// and `TLCExt`, which are refused).
const STANDARD_MODULES: &[&str] = &[
    "Naturals",
    "Integers",
    "Sequences",
    "FiniteSets",
    "Bags",
    "TLC",
];

/// Embedded library modules in `everystate` that have no divergent native overrides
/// of their own (or whose native overrides are checked individually below).
const EMBEDDED_LIBRARY_MODULES: &[&str] = &[
    "TLAPS",
    "NaturalsInduction",
    "WellFoundedInduction",
    "FiniteSetTheorems",
    "SequenceTheorems",
    "Relation",
    "FunctionTheorems",
    "Functions",
    "Folds",
    "FiniteSetsExt",
    "SequencesExt",
    "UndirectedGraphs",
    "Bitwise",
    "BagsExt",
    "Graphs",
    "Combinatorics",
    "DyadicRationals",
    "VectorClocks",
    "SVG",
    "IOUtils",
];

/// Modules that have native code in `everystate` or TLC Java jars and must not
/// be shadowed by a local `.tla` file next to the spec.
const NATIVE_SHADOW_MODULES: &[&str] = &[
    "Naturals",
    "Integers",
    "Sequences",
    "FiniteSets",
    "Bags",
    "TLC",
    "Reals",
    "TLCExt",
    "Functions",
    "Folds",
    "FiniteSetsExt",
    "SequencesExt",
    "UndirectedGraphs",
    "Bitwise",
    "BagsExt",
    "Graphs",
    "Combinatorics",
    "DyadicRationals",
    "VectorClocks",
    "SVG",
    "IOUtils",
    "CSV",
    "Json",
    "Statistics",
    "CBOR",
    "GraphViz",
    "AnySet",
    "TransitiveClosure",
    "_TLCTrace",
    "_JsonTrace",
    "Randomization",
];

/// Modules refused outright because `everystate` and TLC disagree or cannot
/// promise deterministic parity (`docs/tla-parity.md`).
const REFUSED_MODULES: &[&str] = &[
    "Reals",
    "TLCExt",
    "Randomization",
    "CSV",
    "Json",
    "Statistics",
    "CBOR",
    "GraphViz",
    "AnySet",
    "TransitiveClosure",
    "_TLCTrace",
    "_JsonTrace",
];

/// Operators refused unconditionally in a hand-written refinement spec.
const REFUSED_GLOBAL_OPS: &[&str] = &[
    "TLCGet",
    "TLCSet",
    "RandomElement",
    "JavaTime",
    "Print",
    "PrintT",
];

/// Operators in embedded CommunityModules that diverge from TLC, require Java
/// overrides missing in `everystate`, or perform external I/O (`docs/tla-parity.md`).
const REFUSED_LIBRARY_OPS: &[(&str, &str)] = &[
    ("Functions", "IsInjective"),
    ("Functions", "Injection"),
    ("FiniteSetsExt", "kSubset"),
    ("SequencesExt", "LongestCommonPrefix"),
    ("SequencesExt", "ReplaceFirstSubSeq"),
    ("SequencesExt", "ReplaceAllSubSeqs"),
    ("Folds", "MapThenFoldSet"),
    ("BagsExt", "FoldBag"),
    ("BagsExt", "SumBag"),
    ("BagsExt", "ProductBag"),
    ("Combinatorics", "factorial"),
    ("VectorClocks", "CausalOrder"),
    ("SVG", "SVGElemToString"),
    ("SVG", "PointOnLine"),
    ("SVG", "NodesOfDirectedMultiGraph"),
    ("SVG", "SVGSerialize"),
    ("IOUtils", "IOEnv"),
    ("IOUtils", "IOExec"),
    ("IOUtils", "IOEnvExec"),
    ("IOUtils", "IOExecTemplate"),
    ("IOUtils", "IOEnvExecTemplate"),
    ("IOUtils", "IOSerialize"),
    ("IOUtils", "IODeserialize"),
    ("IOUtils", "Serialize"),
    ("IOUtils", "Deserialize"),
];

/// Internal concrete variables/operators that a user's `mapping` must never
/// reference because they are compiler-internal or omitted from `Fingerprint` /
/// permuted by `Sym`.
const FORBIDDEN_MAPPING_NAMES: &[&str] = &[
    "step",
    "event",
    "trail",
    "active",
    "Halt",
    "UnderBudget",
    "NoEvent",
    "Report",
    "Fingerprint",
    "Sym",
    "Snap",
    "RunNo",
    "rf",
    "did",
    "Init",
    "Next",
    "Spec",
    "vars",
    "Values",
    "Followed",
    "InRange",
    "clock",
    "now",
];

/// Concrete lock/scheduling variables whose presence in `mapping` disables
/// `SYMMETRY Sym` so run-identity permutations can never affect the mapping.
const LOCK_VARS: &[&str] = &["rowLock", "adv", "atomic", "vlk"];

const REF_INIT: &str = "AnabasisRefInit";
const REF_STEP: &str = "AnabasisRefStep";
const REF_SPEC: &str = "AnabasisRefSpec";
const REF_NO_HALT: &str = "AnabasisNoHalt";
const BOUND_MARK: &str = "anabasis-bound";
const UNCOMMITTED_BOUND_MARK: &str = "anabasis-bound-uncommitted";

/// Everything one refinement check reads: the entity's concrete slice plus the
/// refinement configuration and the exact contents of the hand-written `.tla`
/// spec (and any local modules it `EXTENDS` or `INSTANCE`s).
///
/// Two equal [`RefinementSlice`]s always produce the same verdict on the same
/// checker, so `--changed` and `anabasis mutate` can skip unchanged refinements
/// soundly.
#[derive(Debug, Clone)]
pub struct RefinementSlice {
    pub config: RefinementConfig,
    entity_name: String,
    entities_covered: Vec<String>,
    fields: Vec<String>,
    spec_module: String,
    spec_files: BTreeMap<String, String>,
    resolved_vars_op: Option<String>,
    var_order: Vec<String>,
    uses_locks: bool,
    uses_uncommitted: bool,
    ir_version: u32,
    entities: Vec<Entity>,
    processes: Vec<Arc<Process>>,
    providers: Vec<Provider>,
    instances: u32,
    values: (i64, i64),
    symmetry: bool,
    budget: (u64, u64, u64),
    excluded: Option<Vec<report::Excluded>>,
    over: Option<Over>,
}

impl PartialEq for RefinementSlice {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
            && self.entity_name == other.entity_name
            && self.entities_covered == other.entities_covered
            && self.fields == other.fields
            && self.spec_module == other.spec_module
            && self.spec_files == other.spec_files
            && self.resolved_vars_op == other.resolved_vars_op
            && self.var_order == other.var_order
            && self.uses_locks == other.uses_locks
            && self.uses_uncommitted == other.uses_uncommitted
            && self.ir_version == other.ir_version
            && self.has_decimal() == other.has_decimal()
            && self.relevant_entities() == other.relevant_entities()
            && self.providers == other.providers
            && self.instances == other.instances
            && self.values == other.values
            && self.symmetry == other.symmetry
            && self.budget == other.budget
            && self.excluded == other.excluded
            && self.over == other.over
            && self.processes.len() == other.processes.len()
            && self
                .processes
                .iter()
                .zip(&other.processes)
                .all(|(a, b)| Arc::ptr_eq(a, b) || a == b)
    }
}

impl RefinementSlice {
    /// Stable slice key (`"<Entity>: refinement/<name>"`), disjoint from entity
    /// keys and user-promise keys.
    pub fn key(&self) -> String {
        format!("{}: refinement/{}", self.entity_name, self.config.name)
    }

    /// Configured refinement name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// Primary entity checked by this refinement.
    pub fn entity(&self) -> &str {
        &self.entity_name
    }

    /// All entities covered by this refinement (used by `anabasis mutate` to map
    /// entity IR slice changes to covering refinements).
    pub fn entities(&self) -> &[String] {
        &self.entities_covered
    }

    /// Whether this refinement covers `entity`.
    pub fn covers_entity(&self, entity: &str) -> bool {
        self.entities_covered.iter().any(|e| e == entity)
    }

    /// Tracked numeric/enum fields of [`Self::entity`].
    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// The TLA+ module name declared in `config.spec`.
    pub fn module(&self) -> &str {
        &self.spec_module
    }

    /// Processes kept in this refinement's concrete slice.
    pub fn processes(&self) -> &[Arc<Process>] {
        &self.processes
    }

    /// With a declared scope: processes left out of scope that could affect this
    /// refinement.
    pub fn excluded(&self) -> Option<&[report::Excluded]> {
        self.excluded.as_deref()
    }

    /// Stamps `budget` onto this slice for cache comparison.
    pub fn budgeted(mut self, budget: &Budget) -> Self {
        self.budget = (budget.seconds, budget.total, budget.states);
        self
    }

    /// Whether compiling this slice already exceeded the check budget.
    pub fn is_over(&self) -> bool {
        self.over.is_some()
    }

    fn has_decimal(&self) -> bool {
        self.entities
            .iter()
            .any(|e| e.fields.iter().any(|f| f.scale.is_some()))
    }

    /// Subset of `self.entities` that compiling this refinement slice can
    /// actually read: the primary entity, any entity named by `self.processes`,
    /// and their transitive `relations`. Comparing only these entities in
    /// `PartialEq` ensures unrelated entity metadata changes never falsely
    /// mark this refinement changed or taint unrelated mutants when over
    /// budget.
    fn relevant_entities(&self) -> Vec<&Entity> {
        let mut names = BTreeSet::new();
        names.insert(self.entity_name.clone());
        for p in &self.processes {
            if let Some(d) = &p.delivery {
                names.insert(d.entity.clone());
            }
            collect_op_entities(&p.body, &mut names);
        }
        loop {
            let mut grew = false;
            let snapshot: Vec<String> = names.iter().cloned().collect();
            for name in &snapshot {
                if let Some(e) = self.entities.iter().find(|e| e.name == *name) {
                    for rel in &e.relations {
                        grew |= names.insert(rel.entity.clone());
                    }
                }
            }
            if !grew {
                break;
            }
        }
        self.entities
            .iter()
            .filter(|e| names.contains(&e.name))
            .collect()
    }

    fn primary_entity(&self) -> &Entity {
        self.entities
            .iter()
            .find(|e| e.name == self.entity_name)
            .expect("primary refinement entity present in slice")
    }

    fn ir_ref(&self) -> model::IrRef<'_> {
        model::IrRef {
            ir: self.ir_version,
            entities: &self.entities,
            processes: model::Processes::Shared(&self.processes),
            transition_tables: &[],
            promises: &[],
            providers: &self.providers,
        }
    }
}

fn collect_op_entities(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Create { entity, .. }
            | Op::Read { entity, .. }
            | Op::ReadMany { entity, .. }
            | Op::Aggregate { entity, .. }
            | Op::Havoc { entity, .. }
            | Op::Claim { entity, .. }
            | Op::Lock {
                lock: Lock::Row { entity, .. },
                ..
            } => {
                out.insert(entity.clone());
            }
            Op::Write {
                entity, related, ..
            } => {
                out.insert(entity.clone());
                for r in related {
                    out.insert(r.entity.clone());
                }
            }
            Op::Lock {
                lock: Lock::Key { key },
                ..
            } => {
                if let Key::Known { parts, .. } = key {
                    for part in parts {
                        if let KeyPart::Row { row, .. } = part {
                            out.insert(row.clone());
                        }
                    }
                }
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                collect_op_entities(body, out);
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_op_entities(then, out);
                collect_op_entities(otherwise, out);
            }
            Op::Throw { .. } | Op::Leave { .. } | Op::Ask { .. } | Op::Call { .. } => {}
        }
    }
}

/// Metadata extracted and validated from a hand-written `.tla` specification.
#[derive(Debug, Clone)]
struct ValidatedSpec {
    module: String,
    files: BTreeMap<String, String>,
    vars: Vec<String>,
    resolved_vars_op: Option<String>,
    uses_locks: bool,
    uses_uncommitted: bool,
}

/// Returns every field name referenced as `row.<f>`, `cvals.<f>`, `vals.<f>`,
/// or bracket form `row["<f>"]`, `cvals["<f>"]`, `vals["<f>"]` in `mapping`.
fn referenced_fields(mapping: &BTreeMap<String, String>) -> Vec<String> {
    let mut found = BTreeSet::new();
    for expr in mapping.values() {
        let Ok(toks) = lex(expr, "mapping", false) else {
            continue;
        };
        for w in toks.windows(3) {
            if w[0].t == T::Id
                && matches!(w[0].v.as_ref(), "row" | "cvals" | "vals")
                && w[1].t == T::Op
                && w[1].v.as_ref() == "."
                && w[2].t == T::Id
            {
                found.insert(w[2].v.to_string());
            }
        }
        for w in toks.windows(4) {
            if w[0].t == T::Id
                && matches!(w[0].v.as_ref(), "row" | "cvals" | "vals")
                && w[1].t == T::Op
                && w[1].v.as_ref() == "["
                && w[2].t == T::Str
                && w[3].t == T::Op
                && w[3].v.as_ref() == "]"
            {
                found.insert(w[2].v.to_string());
            }
        }
    }
    found.into_iter().collect()
}

/// Returns every field from `candidate_fields` referenced as `row.<f>`,
/// `cvals.<f>`, `vals.<f>` (or bracket form `row["<f>"]`, etc.) in any
/// `mapping` expression (lexed as TLA+ tokens so comments and string literals
/// are ignored).
pub fn inferred_fields(
    mapping: &BTreeMap<String, String>,
    candidate_fields: &[String],
) -> Vec<String> {
    if candidate_fields.is_empty() {
        return Vec::new();
    }
    let candidates: BTreeSet<&str> = candidate_fields.iter().map(String::as_str).collect();
    referenced_fields(mapping)
        .into_iter()
        .filter(|f| candidates.contains(f.as_str()))
        .collect()
}

/// Computes the combined tracked fields (explicit `config.fields` plus schema
/// fields referenced in `config.mapping`) for one refinement entry.
pub fn tracked_fields_for(
    config: &RefinementConfig,
    schema: &Schema,
) -> Result<(String, Vec<String>), Error> {
    let entity_name = config
        .target_entity()
        .map_err(|why| miette!("anabasis.toml: refinement `{}`: {why}", config.name))?;
    let Some(model) = schema.model(entity_name) else {
        let names: Vec<&str> = schema.models.iter().map(|m| m.name.as_str()).collect();
        return Err(miette!(
            "anabasis.toml: refinement `{}`: `{entity_name}` is not a model in prisma/schema.prisma (models: {})",
            config.name,
            names.join(", ")
        ));
    };
    let status_field = model
        .field("status")
        .filter(|f| schema.enum_def(&f.ty).is_some())
        .map(|f| f.name.as_str());
    let trackable: Vec<String> = model
        .fields
        .iter()
        .filter(|f| {
            !f.list
                && status_field != Some(f.name.as_str())
                && (f.ty == "Int" || f.scale.is_some() || schema.enum_def(&f.ty).is_some())
        })
        .map(|f| f.name.clone())
        .collect();
    let trackable_set: BTreeSet<&str> = trackable.iter().map(String::as_str).collect();

    let mut out = BTreeSet::new();
    for field in &config.fields {
        if status_field == Some(field.as_str()) {
            continue;
        }
        if !trackable_set.contains(field.as_str()) {
            let exists = model.field(field).is_some();
            if exists {
                return Err(miette!(
                    "anabasis.toml: refinement `{}`: field `{entity_name}.{field}` cannot be tracked (only `Int`, `Decimal`, and non-list `enum` fields are supported)",
                    config.name
                ));
            }
            return Err(miette!(
                "anabasis.toml: refinement `{}`: `{field}` is not a field of `{entity_name}` (trackable fields: {})",
                config.name,
                if trackable.is_empty() {
                    "none".into()
                } else {
                    trackable.join(", ")
                }
            ));
        }
        out.insert(field.clone());
    }
    for field in referenced_fields(&config.mapping) {
        if status_field == Some(field.as_str()) {
            continue;
        }
        if !trackable_set.contains(field.as_str()) {
            if model.field(&field).is_some() {
                return Err(miette!(
                    "anabasis.toml: refinement `{}`: `mapping` references field `{entity_name}.{field}`, which cannot be tracked (only `Int`, `Decimal`, and non-list `enum` fields are supported)",
                    config.name
                ));
            }
            return Err(miette!(
                "anabasis.toml: refinement `{}`: `mapping` references unknown field `{field}` on `{entity_name}` (trackable fields: {})",
                config.name,
                if trackable.is_empty() {
                    "none".into()
                } else {
                    trackable.join(", ")
                }
            ));
        }
        out.insert(field);
    }
    if status_field.is_none() && out.is_empty() {
        return Err(miette!(
            "anabasis.toml: refinement `{}`: `{entity_name}` has no `status` enum and no tracked `fields` (declare `fields = [...]` or reference `row.<field>` / `cvals.<field>` in `mapping`)",
            config.name
        ));
    }
    Ok((entity_name.to_owned(), out.into_iter().collect()))
}

/// Validates every `[[refinements]]` entry in `anabasis.toml` against the
/// Prisma schema and the hand-written `.tla` files on disk.
pub fn validate_configs(
    configs: &[RefinementConfig],
    project_root: &Path,
    schema: &Schema,
) -> Result<(), Error> {
    let mut seen_names = BTreeSet::new();
    let mut seen_idents = BTreeSet::new();
    for cfg in configs {
        validate_basic_config(cfg, &mut seen_names, &mut seen_idents)?;
        let _ = tracked_fields_for(cfg, schema)?;
        let _ = inspect_spec(cfg, project_root)?;
    }
    Ok(())
}

fn validate_basic_config(
    cfg: &RefinementConfig,
    seen_names: &mut BTreeSet<String>,
    seen_idents: &mut BTreeSet<String>,
) -> Result<(), Error> {
    if cfg.name.trim().is_empty() {
        return Err(miette!(
            "anabasis.toml: `[[refinements]]` entry has an empty `name`"
        ));
    }
    if !seen_names.insert(cfg.name.clone()) {
        return Err(miette!(
            "anabasis.toml: duplicate refinement name `{}`",
            cfg.name
        ));
    }
    let ident = tla::ident_of(&cfg.name);
    if ident.is_empty() {
        return Err(miette!(
            "anabasis.toml: refinement `{}`: name has no valid identifier characters",
            cfg.name
        ));
    }
    if !seen_idents.insert(ident.clone()) {
        return Err(miette!(
            "anabasis.toml: refinement `{}` collides with another refinement after TLA+ identifier sanitization (`{ident}`)",
            cfg.name
        ));
    }
    if cfg.spec.trim().is_empty() {
        return Err(miette!(
            "anabasis.toml: refinement `{}`: `spec` path must not be empty",
            cfg.name
        ));
    }
    if cfg.spec_op.is_some() && (cfg.init.is_some() || cfg.next.is_some() || cfg.vars.is_some()) {
        return Err(miette!(
            "anabasis.toml: refinement `{}`: `spec_op` cannot be combined with `init`, `next`, or `vars`",
            cfg.name
        ));
    }
    for (field, opt) in [
        ("init", &cfg.init),
        ("next", &cfg.next),
        ("vars", &cfg.vars),
        ("spec_op", &cfg.spec_op),
    ] {
        if let Some(val) = opt
            && !is_tla_ident(val)
        {
            return Err(miette!(
                "anabasis.toml: refinement `{}`: `{field} = {:?}` is not a valid TLA+ operator name",
                cfg.name,
                val
            ));
        }
    }
    for (label, list) in [
        ("invariants", &cfg.invariants),
        ("properties", &cfg.properties),
    ] {
        let mut seen = BTreeSet::new();
        for name in list {
            if !is_tla_ident(name) {
                return Err(miette!(
                    "anabasis.toml: refinement `{}`: `{label}` contains invalid TLA+ operator name {:?}",
                    cfg.name,
                    name
                ));
            }
            if !seen.insert(name.as_str()) {
                return Err(miette!(
                    "anabasis.toml: refinement `{}`: duplicate `{name}` in `{label}`",
                    cfg.name
                ));
            }
        }
    }
    for (k, v) in &cfg.mapping {
        if !is_tla_ident(k) {
            return Err(miette!(
                "anabasis.toml: refinement `{}`: mapping key `{k}` is not a valid TLA+ variable name",
                cfg.name
            ));
        }
        if v.trim().is_empty() {
            return Err(miette!(
                "anabasis.toml: refinement `{}`: mapping for `{k}` must not be empty",
                cfg.name
            ));
        }
    }
    for (k, v) in &cfg.constants {
        if !is_tla_ident(k) {
            return Err(miette!(
                "anabasis.toml: refinement `{}`: constant key `{k}` is not a valid TLA+ identifier",
                cfg.name
            ));
        }
        if v.trim().is_empty() {
            return Err(miette!(
                "anabasis.toml: refinement `{}`: constant `{k}` must not be empty",
                cfg.name
            ));
        }
    }
    Ok(())
}

fn is_tla_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parses and validates the hand-written `.tla` spec (and any local modules it
/// `EXTENDS` or `INSTANCE`s) on a fresh thread so `everystate`'s thread-local
/// string table stays untouched.
fn inspect_spec(cfg: &RefinementConfig, project_root: &Path) -> Result<ValidatedSpec, Error> {
    let cfg = cfg.clone();
    let root = project_root.to_path_buf();
    std::thread::scope(|s| {
        s.spawn(move || everystate::arena::run(|| inspect_spec_inner(&cfg, &root)))
            .join()
            .expect("refinement spec validation thread panicked")
    })
}

fn inspect_spec_inner(cfg: &RefinementConfig, project_root: &Path) -> Result<ValidatedSpec, Error> {
    let canon_root = project_root.canonicalize().map_err(|e| {
        miette!(
            "anabasis.toml: refinement `{}`: cannot resolve project root `{}`: {e}",
            cfg.name,
            project_root.display()
        )
    })?;
    let spec_path = resolve_spec_path(&canon_root, &cfg.spec, &cfg.name)?;
    let spec_dir = spec_path.parent().ok_or_else(|| {
        miette!(
            "refinement `{}`: invalid spec path `{}`",
            cfg.name,
            cfg.spec
        )
    })?;
    let expected_stem = spec_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            miette!(
                "refinement `{}`: spec path `{}` has no valid filename",
                cfg.name,
                cfg.spec
            )
        })?
        .to_owned();
    if spec_path.extension().and_then(|e| e.to_str()) != Some("tla") {
        return Err(miette!(
            "refinement `{}`: `{}` must be a `.tla` file",
            cfg.name,
            cfg.spec
        ));
    }

    // Load root spec and every local transitive EXTENDS/INSTANCE module.
    let mut loaded_files: BTreeMap<String, String> = BTreeMap::new();
    let mut parsed_modules: BTreeMap<String, ModuleNode> = BTreeMap::new();
    let mut extended_library_modules: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<(String, PathBuf)> = VecDeque::new();
    queue.push_back((expected_stem.clone(), spec_path.clone()));

    while let Some((mod_name, path)) = queue.pop_front() {
        let file_name = format!("{mod_name}.tla");
        if loaded_files.contains_key(&file_name) {
            continue;
        }
        if mod_name.starts_with("Anabasis_") {
            return Err(miette!(
                "refinement `{}`: module name `{mod_name}` is reserved for generated anabasis modules",
                cfg.name
            ));
        }
        if NATIVE_SHADOW_MODULES.contains(&mod_name.as_str()) {
            return Err(miette!(
                "refinement `{}`: local module `{file_name}` shadows built-in/native TLA+ module `{mod_name}`",
                cfg.name
            ));
        }
        let text = fs::read_to_string(&path).map_err(|e| {
            miette!(
                "refinement `{}`: cannot read `{}`: {e}",
                cfg.name,
                path.display()
            )
        })?;
        let module = parse_module(&text, &mod_name).map_err(|e| {
            miette!(
                "refinement `{}`: parse error in `{}`: {}",
                cfg.name,
                path.display(),
                run::setup_error(&e)
            )
        })?;
        let declared = name_str(module.name).to_string();
        if declared != mod_name {
            return Err(miette!(
                "refinement `{}`: `{}` declares `MODULE {declared}` instead of `MODULE {mod_name}`",
                cfg.name,
                path.display()
            ));
        }
        if module.units.iter().any(|u| matches!(u, Unit::Module(_))) {
            return Err(miette!(
                "refinement `{}`: `{}` contains a nested or secondary module, which is unsupported",
                cfg.name,
                path.display()
            ));
        }

        // Check every EXTENDS and INSTANCE reference.
        let mut refs: Vec<String> = module
            .extends
            .iter()
            .map(|n| name_str(*n).to_string())
            .collect();
        collect_instance_modules(&module.units, &mut refs);
        for dep in refs {
            if REFUSED_MODULES.contains(&dep.as_str()) {
                return Err(miette!(
                    "refinement `{}`: `{}` uses unsupported TLA+ module `{dep}`",
                    cfg.name,
                    cfg.spec
                ));
            }
            let local_dep = spec_dir.join(format!("{dep}.tla"));
            if local_dep.exists() {
                let canon_dep = local_dep.canonicalize().map_err(|e| {
                    miette!(
                        "refinement `{}`: cannot resolve local module `{}`: {e}",
                        cfg.name,
                        local_dep.display()
                    )
                })?;
                if !canon_dep.starts_with(&canon_root) {
                    return Err(miette!(
                        "refinement `{}`: local module `{dep}.tla` resolves outside the project root",
                        cfg.name
                    ));
                }
                if NATIVE_SHADOW_MODULES.contains(&dep.as_str()) {
                    return Err(miette!(
                        "refinement `{}`: local file `{}` shadows built-in/native TLA+ module `{dep}`",
                        cfg.name,
                        local_dep.display()
                    ));
                }
                queue.push_back((dep, canon_dep));
            } else if STANDARD_MODULES.contains(&dep.as_str()) {
                // Built-in standard module.
            } else if EMBEDDED_LIBRARY_MODULES.contains(&dep.as_str()) {
                extended_library_modules.insert(dep);
            } else {
                return Err(miette!(
                    "refinement `{}`: `{}` references unknown module `{dep}` (not found at `{}`)",
                    cfg.name,
                    cfg.spec,
                    local_dep.display()
                ));
            }
        }
        loaded_files.insert(file_name, text);
        parsed_modules.insert(mod_name, module);
    }

    // Expand `extended_library_modules` transitively across bundled library
    // modules (e.g., `SequencesExt` -> `FiniteSetsExt`, `Folds`, `Functions`)
    // so calling a refused operator from a transitively extended bundled
    // module cannot bypass `REFUSED_LIBRARY_OPS`.
    let extended_library_modules = expand_bundled_library_modules(&extended_library_modules);

    // Collect VARIABLES, CONSTANTS, exported 0-arity operators, and THEOREMs
    // reachable through EXTENDS from the root module.
    let mut abs_vars: Vec<String> = Vec::new();
    let mut abs_vars_seen: BTreeSet<String> = BTreeSet::new();
    let mut abs_consts: BTreeMap<String, usize> = BTreeMap::new();
    let mut exported_ops: BTreeMap<String, usize> = BTreeMap::new();
    let mut local_ops: BTreeSet<String> = BTreeSet::new();
    let mut theorems: BTreeSet<String> = BTreeSet::new();
    let mut visited_extends: BTreeSet<String> = BTreeSet::new();
    collect_extended_interface(
        &expected_stem,
        true,
        &parsed_modules,
        &mut visited_extends,
        &mut abs_vars,
        &mut abs_vars_seen,
        &mut abs_consts,
        &mut exported_ops,
        &mut local_ops,
        &mut theorems,
    );

    // Check every parsed local module for unsupported/divergent TLA+ constructs.
    for (mod_name, module) in &parsed_modules {
        check_unsupported_module(
            cfg,
            mod_name,
            module,
            &parsed_modules,
            &extended_library_modules,
        )?;
    }

    // Exact 1-to-1 check on abstract VARIABLES vs `mapping`.
    for v in &abs_vars {
        if !cfg.mapping.contains_key(v) {
            return Err(miette!(
                "refinement `{}`: abstract variable `{v}` declared in `{}` is not mapped in `mapping`",
                cfg.name,
                cfg.spec
            ));
        }
    }
    for k in cfg.mapping.keys() {
        if !abs_vars_seen.contains(k) {
            return Err(miette!(
                "refinement `{}`: `mapping` names `{k}`, which is not a `VARIABLE` of `{}` (declared variables: {})",
                cfg.name,
                cfg.spec,
                if abs_vars.is_empty() {
                    "none".into()
                } else {
                    abs_vars.join(", ")
                }
            ));
        }
    }
    if abs_vars.is_empty() {
        return Err(miette!(
            "refinement `{}`: `{}` declares no `VARIABLES` to map",
            cfg.name,
            cfg.spec
        ));
    }

    // Exact 1-to-1 check on abstract CONSTANTS vs `constants` (rejecting
    // higher-order operator constants).
    for (c, &arity) in &abs_consts {
        if arity > 0 {
            return Err(miette!(
                "refinement `{}`: higher-order CONSTANT `{c}` (arity {arity}) in `{}` is not supported",
                cfg.name,
                cfg.spec
            ));
        }
        if !cfg.constants.contains_key(c) {
            return Err(miette!(
                "refinement `{}`: abstract constant `{c}` declared in `{}` is missing from `constants`",
                cfg.name,
                cfg.spec
            ));
        }
    }
    for k in cfg.constants.keys() {
        if !abs_consts.contains_key(k) {
            return Err(miette!(
                "refinement `{}`: `constants` names `{k}`, which is not a `CONSTANT` of `{}`",
                cfg.name,
                cfg.spec
            ));
        }
    }

    // Validate required operator obligations in the abstract spec.
    let check_op = |role: &str, op: &str| -> Result<(), Error> {
        if theorems.contains(op) {
            return Err(miette!(
                "refinement `{}`: `{role} = \"{op}\"` names a THEOREM in `{}` (only operator definitions are valid)",
                cfg.name,
                cfg.spec
            ));
        }
        match exported_ops.get(op) {
            Some(&0) => Ok(()),
            Some(&arity) => Err(miette!(
                "refinement `{}`: `{role} = \"{op}\"` in `{}` takes {arity} parameter(s), expected 0",
                cfg.name,
                cfg.spec
            )),
            None if local_ops.contains(op) => Err(miette!(
                "refinement `{}`: `{role} = \"{op}\"` is declared `LOCAL` in `{}` and cannot be checked via `INSTANCE`",
                cfg.name,
                cfg.spec
            )),
            None => Err(miette!(
                "refinement `{}`: operator `{op}` (for `{role}`) is not defined in `{}`",
                cfg.name,
                cfg.spec
            )),
        }
    };

    let resolved_vars_op = if let Some(spec_op) = &cfg.spec_op {
        check_op("spec_op", spec_op)?;
        None
    } else {
        let init_name = cfg.init.as_deref().unwrap_or("Init");
        let next_name = cfg.next.as_deref().unwrap_or("Next");
        check_op("init", init_name)?;
        check_op("next", next_name)?;
        match &cfg.vars {
            Some(v) => {
                check_op("vars", v)?;
                Some(v.clone())
            }
            None => {
                if exported_ops.get("vars") == Some(&0) && !theorems.contains("vars") {
                    Some("vars".into())
                } else {
                    None
                }
            }
        }
    };
    for inv in &cfg.invariants {
        check_op("invariants", inv)?;
    }
    for prop in &cfg.properties {
        check_op("properties", prop)?;
    }

    // Parse and validate every mapping and constant expression as TLA+.
    let mut uses_locks = false;
    let mut uses_uncommitted = false;
    for (var, expr) in &cfg.mapping {
        let (locks, uncommitted) = validate_expr(cfg, &format!("mapping.{var}"), expr, false)?;
        uses_locks |= locks;
        uses_uncommitted |= uncommitted;
    }
    for (c, expr) in &cfg.constants {
        validate_expr(cfg, &format!("constants.{c}"), expr, true)?;
    }

    Ok(ValidatedSpec {
        module: expected_stem,
        files: loaded_files,
        vars: abs_vars,
        resolved_vars_op,
        uses_locks,
        uses_uncommitted,
    })
}

fn resolve_spec_path(canon_root: &Path, spec: &str, name: &str) -> Result<PathBuf, Error> {
    let p = Path::new(spec);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(miette!(
            "anabasis.toml: refinement `{name}`: `spec` path `{spec}` must stay inside the project root (no absolute paths or `..`)"
        ));
    }
    let full = canon_root.join(p);
    if !full.is_file() {
        return Err(miette!(
            "anabasis.toml: refinement `{name}`: spec file `{spec}` not found at `{}`",
            full.display()
        ));
    }
    let canon_full = full.canonicalize().map_err(|e| {
        miette!("anabasis.toml: refinement `{name}`: cannot resolve spec file `{spec}`: {e}")
    })?;
    if !canon_full.starts_with(canon_root) {
        return Err(miette!(
            "anabasis.toml: refinement `{name}`: spec file `{spec}` resolves outside the project root"
        ));
    }
    Ok(canon_full)
}

fn collect_instance_modules(units: &[Unit], out: &mut Vec<String>) {
    fn walk_expr(node: &Node, out: &mut Vec<String>) {
        match &node.e {
            E::Let { defs, body } => {
                for d in *defs {
                    match d {
                        LetDef::Def(def) => walk_expr(&def.body, out),
                        LetDef::Inst(inst) => {
                            out.push(name_str(inst.module).to_string());
                            for (_, e) in &inst.substs {
                                walk_expr(e, out);
                            }
                        }
                    }
                }
                walk_expr(body, out);
            }
            E::App { args, .. } | E::Op(_, args) => {
                for a in args {
                    walk_expr(a, out);
                }
            }
            E::Case { arms, other } => {
                for (g, v) in arms {
                    walk_expr(g, out);
                    walk_expr(v, out);
                }
                if let Some(o) = other {
                    walk_expr(o, out);
                }
            }
            E::Quant { bounds, body, .. }
            | E::SetMap { bounds, e: body }
            | E::FnDef { bounds, body, .. } => {
                for b in bounds {
                    if let Some(s) = &b.set {
                        walk_expr(s, out);
                    }
                }
                walk_expr(body, out);
            }
            E::Choose { bound, body } | E::SetFilter { bound, pred: body } => {
                if let Some(s) = &bound.set {
                    walk_expr(s, out);
                }
                walk_expr(body, out);
            }
            E::Rec(fs, _) | E::RecSet(fs) => {
                for (_, v) in fs {
                    walk_expr(v, out);
                }
            }
            E::Except { base, updates } => {
                walk_expr(base, out);
                for (path, v) in updates {
                    for p in path {
                        walk_expr(p, out);
                    }
                    walk_expr(v, out);
                }
            }
            E::FnApp { f, args } => {
                walk_expr(f, out);
                for a in args {
                    walk_expr(a, out);
                }
            }
            E::Dot { e, .. } | E::Lambda { body: e, .. } | E::TQuant { body: e, .. } => {
                walk_expr(e, out);
            }
            E::AssumeProve(items, body) => {
                for it in items {
                    match it {
                        everystate::ast::AssumeItem::New(_, Some(s)) => walk_expr(s, out),
                        everystate::ast::AssumeItem::Expr(e) => walk_expr(e, out),
                        _ => {}
                    }
                }
                walk_expr(body, out);
            }
            E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef => {}
        }
    }

    for u in units {
        match u {
            Unit::Instance(InstNode { module, substs, .. }) => {
                out.push(name_str(*module).to_string());
                for (_, e) in substs {
                    walk_expr(e, out);
                }
            }
            Unit::Def(d) => walk_expr(&d.body, out),
            Unit::Assume { e, .. } => walk_expr(e, out),
            Unit::Variables(_)
            | Unit::Constants(_)
            | Unit::Recursive(_)
            | Unit::Theorem { .. }
            | Unit::Use(_)
            | Unit::Module(_) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_extended_interface(
    mod_name: &str,
    is_root: bool,
    modules: &BTreeMap<String, ModuleNode>,
    visited: &mut BTreeSet<String>,
    abs_vars: &mut Vec<String>,
    abs_vars_seen: &mut BTreeSet<String>,
    abs_consts: &mut BTreeMap<String, usize>,
    exported_ops: &mut BTreeMap<String, usize>,
    local_ops: &mut BTreeSet<String>,
    theorems: &mut BTreeSet<String>,
) {
    if !visited.insert(mod_name.to_owned()) {
        return;
    }
    let Some(m) = modules.get(mod_name) else {
        return;
    };
    for ext in &m.extends {
        let ext_name = name_str(*ext);
        collect_extended_interface(
            ext_name.as_ref(),
            false,
            modules,
            visited,
            abs_vars,
            abs_vars_seen,
            abs_consts,
            exported_ops,
            local_ops,
            theorems,
        );
    }
    for u in &m.units {
        match u {
            Unit::Variables(vs) => {
                for v in vs {
                    let s = name_str(*v).to_string();
                    if abs_vars_seen.insert(s.clone()) {
                        abs_vars.push(s);
                    }
                }
            }
            Unit::Constants(cs) => {
                for c in cs {
                    abs_consts.insert(name_str(c.name).to_string(), c.arity);
                }
            }
            Unit::Def(d) => {
                let s = name_str(d.name).to_string();
                if d.local {
                    if is_root {
                        local_ops.insert(s);
                    }
                } else {
                    exported_ops.insert(s, d.params.len());
                }
            }
            Unit::Instance(inst) if inst.name.is_none() && !inst.local => {
                // Unqualified `INSTANCE M WITH ...` exports M's non-local
                // operators (and any un-substituted VARIABLES/CONSTANTS stay
                // part of the outer interface).
                let inst_mod = name_str(inst.module).to_string();
                let mut sub_visited = BTreeSet::new();
                let mut sub_vars = Vec::new();
                let mut sub_vars_seen = BTreeSet::new();
                let mut sub_consts = BTreeMap::new();
                let mut sub_ops = BTreeMap::new();
                let mut sub_local = BTreeSet::new();
                let mut sub_theorems = BTreeSet::new();
                collect_extended_interface(
                    &inst_mod,
                    false,
                    modules,
                    &mut sub_visited,
                    &mut sub_vars,
                    &mut sub_vars_seen,
                    &mut sub_consts,
                    &mut sub_ops,
                    &mut sub_local,
                    &mut sub_theorems,
                );
                let subst_names: BTreeSet<String> = inst
                    .substs
                    .iter()
                    .map(|(n, _)| name_str(*n).to_string())
                    .collect();
                for v in sub_vars {
                    if !subst_names.contains(&v) && abs_vars_seen.insert(v.clone()) {
                        abs_vars.push(v);
                    }
                }
                for (c, arity) in sub_consts {
                    if !subst_names.contains(&c) {
                        abs_consts.entry(c).or_insert(arity);
                    }
                }
                for (op, arity) in sub_ops {
                    exported_ops.insert(op, arity);
                }
            }
            Unit::Theorem { name: Some(n), .. } => {
                theorems.insert(name_str(*n).to_string());
            }
            _ => {}
        }
    }
}

fn collect_extended_inst_aliases(
    mod_name: &str,
    is_root: bool,
    modules: &BTreeMap<String, ModuleNode>,
    visited: &mut BTreeSet<String>,
    aliases: &mut BTreeMap<String, String>,
) {
    if !visited.insert(mod_name.to_owned()) {
        return;
    }
    let Some(m) = modules.get(mod_name) else {
        return;
    };
    for ext in &m.extends {
        let ext_name = name_str(*ext);
        collect_extended_inst_aliases(ext_name.as_ref(), false, modules, visited, aliases);
    }
    for u in &m.units {
        if let Unit::Instance(inst) = u {
            if let Some(alias) = inst.name {
                if is_root || !inst.local {
                    aliases.insert(
                        name_str(alias).to_string(),
                        name_str(inst.module).to_string(),
                    );
                }
            } else if !inst.local {
                let inst_mod = name_str(inst.module);
                collect_extended_inst_aliases(inst_mod.as_ref(), false, modules, visited, aliases);
            }
        }
    }
}

fn check_unsupported_module(
    cfg: &RefinementConfig,
    mod_name: &str,
    module: &ModuleNode,
    parsed_modules: &BTreeMap<String, ModuleNode>,
    library_modules: &BTreeSet<String>,
) -> Result<(), Error> {
    // Track named INSTANCE aliases transitively through EXTENDS and unqualified
    // INSTANCE so `EXTENDS Helper` with `IO == INSTANCE IOUtils` cannot bypass
    // refused library operator checks.
    let mut inst_aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut visited = BTreeSet::new();
    collect_extended_inst_aliases(
        mod_name,
        true,
        parsed_modules,
        &mut visited,
        &mut inst_aliases,
    );
    let mut refused = Vec::new();
    for u in &module.units {
        match u {
            Unit::Def(d) => {
                scan_unsupported_expr(&d.body, library_modules, &inst_aliases, &mut refused)
            }
            Unit::Assume { .. } => {
                return Err(miette!(
                    "refinement `{}`: `{mod_name}.tla` contains an `ASSUME` statement, which TLC and everystate ignore inside `INSTANCE`; enforce constant or state assumptions in `Init` or an `invariants` operator instead",
                    cfg.name
                ));
            }
            Unit::Instance(inst) => {
                for (_, e) in &inst.substs {
                    scan_unsupported_expr(e, library_modules, &inst_aliases, &mut refused);
                }
            }
            Unit::Variables(_)
            | Unit::Constants(_)
            | Unit::Recursive(_)
            | Unit::Theorem { .. }
            | Unit::Use(_)
            | Unit::Module(_) => {}
        }
    }
    if let Some(first) = refused.first() {
        return Err(miette!(
            "refinement `{}`: `{mod_name}.tla` uses unsupported TLA+ construct `{first}`",
            cfg.name
        ));
    }
    Ok(())
}

fn scan_unsupported_expr(
    node: &Node,
    library_modules: &BTreeSet<String>,
    inst_aliases: &BTreeMap<String, String>,
    refused: &mut Vec<String>,
) {
    match &node.e {
        E::App {
            name, args, sel, ..
        } => {
            let nm_rc = name_str(*name);
            let nm: &str = nm_rc.as_ref();
            if REFUSED_GLOBAL_OPS.contains(&nm) {
                refused.push(nm.to_owned());
            }
            if let Some(sels) = sel {
                // `everystate`'s parser builds `sel` with ALL `!`-separated
                // segments (starting with the first identifier) and joins them
                // into `name` (e.g., `IO!IOExec` -> `sel = [IO, IOExec]`).
                let segs: Vec<String> = sels
                    .iter()
                    .filter_map(|s| match s.k {
                        SelK::Name(sn) => Some(name_str(sn).to_string()),
                        _ => None,
                    })
                    .collect();
                for seg in &segs {
                    if REFUSED_GLOBAL_OPS.contains(&seg.as_str()) {
                        refused.push(nm.to_owned());
                    }
                }
                for pair in segs.windows(2) {
                    let (lhs, rhs) = (pair[0].as_str(), pair[1].as_str());
                    if let Some(target_mod) = inst_aliases.get(lhs)
                        && REFUSED_LIBRARY_OPS.contains(&(target_mod.as_str(), rhs))
                    {
                        refused.push(format!("{target_mod}!{rhs}"));
                    }
                    if REFUSED_LIBRARY_OPS.contains(&(lhs, rhs)) {
                        refused.push(format!("{lhs}!{rhs}"));
                    }
                }
                if let Some(last) = segs.last() {
                    for &(lib_mod, lib_op) in REFUSED_LIBRARY_OPS {
                        if last == lib_op
                            && (library_modules.contains(lib_mod)
                                || inst_aliases.values().any(|m| m == lib_mod))
                        {
                            refused.push(format!("{lib_mod}!{lib_op}"));
                        }
                    }
                }
            } else {
                for &(lib_mod, lib_op) in REFUSED_LIBRARY_OPS {
                    if nm == lib_op && library_modules.contains(lib_mod) {
                        refused.push(format!("{lib_mod}!{lib_op}"));
                    }
                }
            }
            for a in args {
                scan_unsupported_expr(a, library_modules, inst_aliases, refused);
            }
        }
        E::Op(_, args) => {
            for a in args {
                scan_unsupported_expr(a, library_modules, inst_aliases, refused);
            }
        }
        E::Let { defs, body } => {
            let mut inner_aliases = inst_aliases.clone();
            for d in *defs {
                if let LetDef::Inst(inst) = d
                    && let Some(alias) = inst.name
                {
                    inner_aliases.insert(
                        name_str(alias).to_string(),
                        name_str(inst.module).to_string(),
                    );
                }
            }
            for d in *defs {
                match d {
                    LetDef::Def(def) => {
                        scan_unsupported_expr(&def.body, library_modules, &inner_aliases, refused);
                    }
                    LetDef::Inst(inst) => {
                        for (_, e) in &inst.substs {
                            scan_unsupported_expr(e, library_modules, &inner_aliases, refused);
                        }
                    }
                }
            }
            scan_unsupported_expr(body, library_modules, &inner_aliases, refused);
        }
        E::Case { arms, other } => {
            for (g, v) in arms {
                scan_unsupported_expr(g, library_modules, inst_aliases, refused);
                scan_unsupported_expr(v, library_modules, inst_aliases, refused);
            }
            if let Some(o) = other {
                scan_unsupported_expr(o, library_modules, inst_aliases, refused);
            }
        }
        E::Quant { bounds, body, .. }
        | E::SetMap { bounds, e: body }
        | E::FnDef { bounds, body, .. } => {
            for b in bounds {
                if let Some(s) = &b.set {
                    scan_unsupported_expr(s, library_modules, inst_aliases, refused);
                }
            }
            scan_unsupported_expr(body, library_modules, inst_aliases, refused);
        }
        E::Choose { bound, body } | E::SetFilter { bound, pred: body } => {
            if let Some(s) = &bound.set {
                scan_unsupported_expr(s, library_modules, inst_aliases, refused);
            }
            scan_unsupported_expr(body, library_modules, inst_aliases, refused);
        }
        E::Rec(fs, _) | E::RecSet(fs) => {
            for (_, v) in fs {
                scan_unsupported_expr(v, library_modules, inst_aliases, refused);
            }
        }
        E::Except { base, updates } => {
            scan_unsupported_expr(base, library_modules, inst_aliases, refused);
            for (path, v) in updates {
                for p in path {
                    scan_unsupported_expr(p, library_modules, inst_aliases, refused);
                }
                scan_unsupported_expr(v, library_modules, inst_aliases, refused);
            }
        }
        E::FnApp { f, args } => {
            scan_unsupported_expr(f, library_modules, inst_aliases, refused);
            for a in args {
                scan_unsupported_expr(a, library_modules, inst_aliases, refused);
            }
        }
        E::Dot { e, .. } | E::Lambda { body: e, .. } | E::TQuant { body: e, .. } => {
            scan_unsupported_expr(e, library_modules, inst_aliases, refused);
        }
        E::AssumeProve(items, body) => {
            for it in items {
                match it {
                    everystate::ast::AssumeItem::New(_, Some(s)) => {
                        scan_unsupported_expr(s, library_modules, inst_aliases, refused);
                    }
                    everystate::ast::AssumeItem::Expr(e) => {
                        scan_unsupported_expr(e, library_modules, inst_aliases, refused);
                    }
                    _ => {}
                }
            }
            scan_unsupported_expr(body, library_modules, inst_aliases, refused);
        }
        E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef => {}
    }
}

/// Expands a set of bundled library module names to their transitive closure
/// across `EXTENDS` and `INSTANCE` edges in `everystate::bundled::BUNDLED`.
fn expand_bundled_library_modules(initial: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = initial.clone();
    let mut queue: VecDeque<String> = initial.iter().cloned().collect();
    while let Some(lib) = queue.pop_front() {
        let Some(&(_, src)) = everystate::bundled::BUNDLED
            .iter()
            .find(|&&(name, _)| name == lib)
        else {
            continue;
        };
        let Ok(module) = parse_module(src, &lib) else {
            continue;
        };
        let mut deps: Vec<String> = module
            .extends
            .iter()
            .map(|n| name_str(*n).to_string())
            .collect();
        collect_instance_modules(&module.units, &mut deps);
        for dep in deps {
            if EMBEDDED_LIBRARY_MODULES.contains(&dep.as_str()) && out.insert(dep.clone()) {
                queue.push_back(dep);
            }
        }
    }
    out
}

/// Validates a mapping or constant TLA+ expression, returning
/// `(uses_locks, uses_uncommitted)` when it references lock/scheduling
/// variables (`rowLock`, `adv`, `atomic`, `vlk`) or uncommitted row variables
/// (`status`, `vals`).
fn validate_expr(
    cfg: &RefinementConfig,
    label: &str,
    expr: &str,
    is_constant: bool,
) -> Result<(bool, bool), Error> {
    // Lex the raw expression first to block module delimiters (`----`, `====`)
    // and unbalanced delimiters (`)`, `]`, `}`, `>>`) that could break out of
    // `(\n{expr}\n)` and inject top-level TLA+ definitions into the wrapper.
    let raw_toks = lex(expr, label, false).map_err(|e| {
        miette!(
            "refinement `{}`: invalid TLA+ syntax in `{label}`: {}",
            cfg.name,
            run::setup_error(&e)
        )
    })?;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    for tok in &raw_toks {
        if matches!(tok.t, T::Sep | T::End) {
            return Err(miette!(
                "refinement `{}`: `{label}` must be a single TLA+ expression (module delimiters `{}` are not allowed)",
                cfg.name,
                tok.v
            ));
        }
        if tok.t == T::Op {
            match tok.v.as_ref() {
                "(" => paren_depth += 1,
                ")" => paren_depth -= 1,
                "[" => bracket_depth += 1,
                "]" => bracket_depth -= 1,
                "{" => brace_depth += 1,
                "}" => brace_depth -= 1,
                "<<" => angle_depth += 1,
                ">>" => angle_depth -= 1,
                _ => {}
            }
            if paren_depth < 0 || bracket_depth < 0 || brace_depth < 0 || angle_depth < 0 {
                return Err(miette!(
                    "refinement `{}`: `{label}` has an unmatched closing delimiter `{}`",
                    cfg.name,
                    tok.v
                ));
            }
        }
    }
    if paren_depth != 0 || bracket_depth != 0 || brace_depth != 0 || angle_depth != 0 {
        return Err(miette!(
            "refinement `{}`: `{label}` has unclosed delimiters",
            cfg.name
        ));
    }

    let wrapped = format!(
        "---- MODULE AnabasisExprCheck ----\nEXTENDS Integers, Sequences, FiniteSets\nCheckExpr == (\n{expr}\n)\nAnabasisExprSentinel == TRUE\n====\n"
    );
    let module = parse_module(&wrapped, "AnabasisExprCheck").map_err(|e| {
        miette!(
            "refinement `{}`: invalid TLA+ expression in `{label}`: {}",
            cfg.name,
            run::setup_error(&e)
        )
    })?;
    if module.units.len() != 2 {
        return Err(miette!(
            "refinement `{}`: `{label}` must be a single TLA+ expression",
            cfg.name
        ));
    }
    let (Unit::Def(def), Unit::Def(sentinel)) = (&module.units[0], &module.units[1]) else {
        return Err(miette!(
            "refinement `{}`: `{label}` must be a single TLA+ expression",
            cfg.name
        ));
    };
    if name_str(def.name).as_ref() != "CheckExpr"
        || name_str(sentinel.name).as_ref() != "AnabasisExprSentinel"
    {
        return Err(miette!(
            "refinement `{}`: `{label}` must be a single TLA+ expression",
            cfg.name
        ));
    }
    let mut bad: Option<String> = None;
    let mut uses_locks = false;
    let mut uses_uncommitted = false;
    let mut bound_names: BTreeSet<String> = BTreeSet::new();
    check_mapping_ast(
        &def.body,
        is_constant,
        &mut bound_names,
        &mut uses_locks,
        &mut uses_uncommitted,
        &mut bad,
    );
    if let Some(why) = bad {
        return Err(miette!("refinement `{}`: `{label}` {why}", cfg.name));
    }
    Ok((uses_locks, uses_uncommitted))
}

fn is_internal_generated_ident(nm: &str) -> bool {
    if FORBIDDEN_MAPPING_NAMES.contains(&nm)
        || nm.starts_with("Anabasis")
        || nm.starts_with("Runs_")
        || nm.starts_with("Idle_")
    {
        return true;
    }
    // `p1`, `p2`, ... (generated per-process arrays).
    if let Some(rest) = nm.strip_prefix('p')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    // `k1_1`, `k2_1`, ... (symmetry model values for runs).
    if let Some(rest) = nm.strip_prefix('k')
        && let Some((a, b)) = rest.split_once('_')
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

fn check_mapping_ast(
    node: &Node,
    is_constant: bool,
    bound: &mut BTreeSet<String>,
    uses_locks: &mut bool,
    uses_uncommitted: &mut bool,
    bad: &mut Option<String>,
) {
    if bad.is_some() {
        return;
    }
    match &node.e {
        E::Op(k, args) => {
            if matches!(
                k,
                K::Prime
                    | K::Enabled
                    | K::Unchanged
                    | K::BoxAct
                    | K::AngleAct
                    | K::Always
                    | K::Eventually
                    | K::LeadsTo
                    | K::Guarantee
                    | K::Wf
                    | K::Sf
                    | K::Cdot
            ) {
                *bad = Some(
                    "must be a state-level expression (no priming `'`, `UNCHANGED`, `ENABLED`, or temporal operators)"
                        .into(),
                );
                return;
            }
            for a in args {
                check_mapping_ast(a, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::TQuant { .. } => {
            *bad = Some("must not contain temporal quantifiers".into());
        }
        E::App {
            name, args, sel, ..
        } => {
            if sel.is_some() {
                *bad = Some(
                    "must not use module-qualified `!` expressions in `mapping` or `constants`"
                        .into(),
                );
                return;
            }
            let nm_rc = name_str(*name);
            let nm: &str = nm_rc.as_ref();
            if !bound.contains(nm) {
                if REFUSED_GLOBAL_OPS.contains(&nm) {
                    *bad = Some(format!("must not call `{nm}`"));
                    return;
                }
                if is_internal_generated_ident(nm) {
                    *bad = Some(format!(
                        "must not reference internal generated identifier `{nm}` (use `committed`, `status`, `cvals`, `vals`, or `row`)"
                    ));
                    return;
                }
                if is_constant
                    && matches!(
                        nm,
                        "status"
                            | "committed"
                            | "vals"
                            | "cvals"
                            | "row"
                            | "born"
                            | "given"
                            | "did"
                            | "rf"
                            | "clock"
                            | "now"
                    )
                {
                    *bad = Some(format!(
                        "must be a constant expression (cannot reference concrete state variable `{nm}`)"
                    ));
                    return;
                }
                if !is_constant && matches!(nm, "status" | "vals") {
                    *uses_uncommitted = true;
                }
                if LOCK_VARS.contains(&nm) {
                    if is_constant {
                        *bad = Some(format!(
                            "must be a constant expression (cannot reference `{nm}`)"
                        ));
                        return;
                    }
                    *uses_locks = true;
                }
            }
            for a in args {
                check_mapping_ast(a, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::Let { defs, body } => {
            let mut added = Vec::new();
            for d in *defs {
                match d {
                    LetDef::Def(def) => {
                        let nm = name_str(def.name).to_string();
                        if bound.insert(nm.clone()) {
                            added.push(nm);
                        }
                        let mut param_added = Vec::new();
                        for p in &def.params {
                            let pn = name_str(p.name).to_string();
                            if bound.insert(pn.clone()) {
                                param_added.push(pn);
                            }
                        }
                        check_mapping_ast(
                            &def.body,
                            is_constant,
                            bound,
                            uses_locks,
                            uses_uncommitted,
                            bad,
                        );
                        for pn in param_added {
                            bound.remove(&pn);
                        }
                    }
                    LetDef::Inst(_) => {
                        *bad = Some("must not contain `LET INSTANCE`".into());
                        return;
                    }
                }
            }
            check_mapping_ast(body, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for nm in added {
                bound.remove(&nm);
            }
        }
        E::Case { arms, other } => {
            for (g, v) in arms {
                check_mapping_ast(g, is_constant, bound, uses_locks, uses_uncommitted, bad);
                check_mapping_ast(v, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
            if let Some(o) = other {
                check_mapping_ast(o, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::Quant { bounds, body, .. }
        | E::SetMap { bounds, e: body }
        | E::FnDef { bounds, body, .. } => {
            let mut added = Vec::new();
            for b in bounds {
                if let Some(s) = &b.set {
                    check_mapping_ast(s, is_constant, bound, uses_locks, uses_uncommitted, bad);
                }
                bind_names(b, bound, &mut added);
            }
            check_mapping_ast(body, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for nm in added {
                bound.remove(&nm);
            }
        }
        E::Choose { bound: b, body }
        | E::SetFilter {
            bound: b,
            pred: body,
        } => {
            if let Some(s) = &b.set {
                check_mapping_ast(s, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
            let mut added = Vec::new();
            bind_names(b, bound, &mut added);
            check_mapping_ast(body, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for nm in added {
                bound.remove(&nm);
            }
        }
        E::Rec(fs, _) | E::RecSet(fs) => {
            for (_, v) in fs {
                check_mapping_ast(v, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::Except { base, updates } => {
            check_mapping_ast(base, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for (path, v) in updates {
                for p in path {
                    check_mapping_ast(p, is_constant, bound, uses_locks, uses_uncommitted, bad);
                }
                check_mapping_ast(v, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::FnApp { f, args } => {
            check_mapping_ast(f, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for a in args {
                check_mapping_ast(a, is_constant, bound, uses_locks, uses_uncommitted, bad);
            }
        }
        E::Dot { e, .. } => {
            check_mapping_ast(e, is_constant, bound, uses_locks, uses_uncommitted, bad)
        }
        E::Lambda { params, body } => {
            let mut added = Vec::new();
            for p in params {
                let nm = name_str(p.name).to_string();
                if bound.insert(nm.clone()) {
                    added.push(nm);
                }
            }
            check_mapping_ast(body, is_constant, bound, uses_locks, uses_uncommitted, bad);
            for nm in added {
                bound.remove(&nm);
            }
        }
        E::AssumeProve(_, _) | E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef => {}
    }
}

fn bind_names(b: &Bound, bound: &mut BTreeSet<String>, added: &mut Vec<String>) {
    for list in [&b.names, &b.tuple].into_iter().flatten() {
        for n in list {
            let s = name_str(*n).to_string();
            if bound.insert(s.clone()) {
                added.push(s);
            }
        }
    }
}

/// Builds comparable [`RefinementSlice`]s for every entry in `configs`.
pub fn slices(
    ir: &Ir,
    project_root: &Path,
    configs: &[RefinementConfig],
    opts: &Options,
) -> Result<Vec<RefinementSlice>, Error> {
    slices_of(ir, project_root, configs, opts, &|_| true, None)
}

/// Builds [`RefinementSlice`]s only for entries whose entity passes `keep`.
pub fn slices_of(
    ir: &Ir,
    project_root: &Path,
    configs: &[RefinementConfig],
    opts: &Options,
    keep: &dyn Fn(&str) -> bool,
    budget: Option<(&Budget, Instant)>,
) -> Result<Vec<RefinementSlice>, Error> {
    let mut seen_names = BTreeSet::new();
    let mut seen_idents = BTreeSet::new();
    let mut out = Vec::new();
    let mut default_scoped: Option<(Vec<Entity>, Vec<Arc<Process>>)> = None;
    let mut entity_scoped: BTreeMap<String, (Vec<Entity>, Vec<Arc<Process>>)> = BTreeMap::new();

    for cfg in configs {
        validate_basic_config(cfg, &mut seen_names, &mut seen_idents)?;
        let entity_name = cfg
            .target_entity()
            .map_err(|why| miette!("anabasis.toml: refinement `{}`: {why}", cfg.name))?
            .to_owned();
        if !keep(&entity_name) {
            continue;
        }
        let eff_scope = opts.scope_for(&entity_name);
        let (ir_entities, shared_procs): (&[Entity], Option<&[Arc<Process>]>) =
            if eff_scope.is_empty() {
                (&ir.entities, None)
            } else if opts.entity_scopes.contains_key(&entity_name) {
                let (e, p) = entity_scoped
                    .entry(entity_name.clone())
                    .or_insert_with(|| eff_scope.apply_shared(ir));
                (e.as_slice(), Some(p.as_slice()))
            } else {
                let (e, p) = default_scoped.get_or_insert_with(|| opts.scope.apply_shared(ir));
                (e.as_slice(), Some(p.as_slice()))
            };
        let validated = inspect_spec(cfg, project_root)?;
        let Some(entity) = ir_entities.iter().find(|e| e.name == entity_name) else {
            let known: Vec<&str> = ir_entities.iter().map(|e| e.name.as_str()).collect();
            return Err(miette!(
                "refinement `{}`: entity `{entity_name}` was not extracted into the IR (extracted entities: {})",
                cfg.name,
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            ));
        };
        let ir_field_names: Vec<String> = entity.fields.iter().map(|f| f.name.clone()).collect();
        let mut fields_set: BTreeSet<String> = cfg
            .fields
            .iter()
            .filter(|f| entity.status.as_ref().is_none_or(|s| &s.field != *f))
            .cloned()
            .collect();
        for f in referenced_fields(&cfg.mapping) {
            if entity.status.as_ref().is_some_and(|s| s.field == f) {
                continue;
            }
            if !ir_field_names.contains(&f) {
                return Err(miette!(
                    "refinement `{}`: `mapping` references field `{entity_name}.{f}`, which is not tracked in the IR (tracked fields: {})",
                    cfg.name,
                    if ir_field_names.is_empty() {
                        "none".into()
                    } else {
                        ir_field_names.join(", ")
                    }
                ));
            }
            fields_set.insert(f);
        }
        // Validate every requested field is present in the IR entity.
        for f in &fields_set {
            if !ir_field_names.contains(f) {
                return Err(miette!(
                    "refinement `{}`: field `{entity_name}.{f}` is not tracked in the IR (tracked fields: {})",
                    cfg.name,
                    if ir_field_names.is_empty() {
                        "none".into()
                    } else {
                        ir_field_names.join(", ")
                    }
                ));
            }
        }
        if entity.status.is_none() && fields_set.is_empty() {
            return Err(miette!(
                "refinement `{}`: entity `{entity_name}` has neither a `status` enum nor any tracked fields",
                cfg.name
            ));
        }
        let fields: Vec<String> = fields_set.into_iter().collect();

        let bound = budget.map(|(b, end)| run::Budget {
            states: b.states,
            deadline: end.min(Instant::now() + Duration::from_secs(b.seconds)),
        });
        let processes_view = match shared_procs {
            Some(s) => model::Processes::Shared(s),
            None => model::Processes::Plain(&ir.processes),
        };
        let ir_ref = model::IrRef {
            ir: ir.ir,
            entities: ir_entities,
            processes: processes_view,
            transition_tables: &ir.transition_tables,
            promises: &ir.promises,
            providers: &ir.providers,
        };
        let target = Target::Refine {
            name: &cfg.name,
            fields: &fields,
        };
        let collapse = !(validated.uses_locks || validated.uses_uncommitted);
        let compiled = model::compile_refinement(
            ir_ref,
            entity,
            opts.instances,
            opts.values,
            target,
            false,
            collapse,
            bound,
        );
        let kept_indices: BTreeSet<usize> = match &compiled {
            Ok(m) => super::kept(m),
            Err(_) => processes_view
                .iter()
                .enumerate()
                .filter(|(_, p)| super::names(&p.body, &entity.name))
                .map(|(i, _)| i)
                .collect(),
        };
        let processes: Vec<Arc<Process>> = kept_indices
            .into_iter()
            .map(|i| match shared_procs {
                Some(s) => s[i].clone(),
                None => Arc::new(ir.processes[i].clone()),
            })
            .collect();
        let excluded = if eff_scope.is_empty() {
            None
        } else {
            Some(excluded_for_entity(ir, &entity.name, eff_scope))
        };
        let providers = super::providers_of(&ir.providers, &entity.name);

        out.push(RefinementSlice {
            config: cfg.clone(),
            entity_name: entity.name.clone(),
            entities_covered: vec![entity.name.clone()],
            fields,
            spec_module: validated.module,
            spec_files: validated.files,
            resolved_vars_op: validated.resolved_vars_op,
            var_order: validated.vars,
            uses_locks: validated.uses_locks,
            uses_uncommitted: validated.uses_uncommitted,
            ir_version: ir.ir,
            entities: ir_entities.to_vec(),
            processes,
            providers,
            instances: opts.instances,
            values: opts.values,
            symmetry: opts.symmetry,
            budget: (opts.budget.seconds, opts.budget.total, opts.budget.states),
            excluded,
            over: compiled.err(),
        });
    }
    Ok(out)
}

fn excluded_for_entity(ir: &Ir, entity: &str, scope: &Scope) -> Vec<report::Excluded> {
    ir.processes
        .iter()
        .filter(|p| !scope.admits(p) && super::names(&p.body, entity))
        .map(|p| report::Excluded {
            process: p.id.clone(),
            trigger: p.trigger.clone(),
            at: p.at.clone(),
            writes: super::writes(&p.body, entity),
        })
        .collect()
}

/// Checks every configured refinement for `ir` and returns their reports in
/// `configs` order.
pub fn check_all(
    ir: &Ir,
    project_root: &Path,
    configs: &[RefinementConfig],
    opts: &Options,
) -> Result<Vec<RefinementReport>, Error> {
    if configs.is_empty() {
        return Ok(Vec::new());
    }
    super::scope::validate_scopes(ir, &opts.scope, &opts.entity_scopes)
        .map_err(|e| miette!("{e}"))?;
    let dir = super::WorkDir::new(opts.out.as_deref())?;
    let end = Instant::now() + Duration::from_secs(opts.budget.total);
    let all = slices_of(
        ir,
        project_root,
        configs,
        opts,
        &|_| true,
        Some((&opts.budget, end)),
    )?;
    let mut reports = Vec::with_capacity(all.len());
    for slice in &all {
        let budget = run::Budget {
            states: opts.budget.states,
            deadline: end.min(Instant::now() + Duration::from_secs(opts.budget.seconds)),
        };
        let mut r = check_slice(slice, &opts.checker, &dir.path, budget)?;
        r.slice.left_out = ir.processes.len().saturating_sub(slice.processes.len());
        let eff_scope = opts.scope_for(&slice.entity_name);
        r.scope = slice.excluded.as_ref().map(|excluded| {
            let in_scope = ir.processes.iter().filter(|p| eff_scope.admits(p)).count();
            report::ScopeReport {
                in_scope,
                out_of_scope: ir.processes.len() - in_scope,
                excluded: excluded.clone(),
            }
        });
        reports.push(r);
    }
    Ok(reports)
}

/// Checks `slices` in one isolated temporary directory managed by
/// [`super::WorkDir`], respecting `budget` and the overall deadline `end`.
pub(crate) fn check_slices_isolated(
    slices: &[&RefinementSlice],
    checker: &Checker,
    budget: &Budget,
    end: Instant,
) -> Result<Vec<RefinementReport>, Error> {
    if slices.is_empty() {
        return Ok(Vec::new());
    }
    let dir = super::WorkDir::new(None)?;
    let mut reports = Vec::with_capacity(slices.len());
    for slice in slices {
        let run_budget = run::Budget {
            states: budget.states,
            deadline: end.min(Instant::now() + Duration::from_secs(budget.seconds)),
        };
        reports.push(check_slice(slice, checker, &dir.path, run_budget)?);
    }
    Ok(reports)
}

/// Checks one [`RefinementSlice`] on `checker` inside an isolated subdirectory
/// of `dir`.
pub fn check_slice(
    slice: &RefinementSlice,
    checker: &Checker,
    dir: &Path,
    budget: run::Budget,
) -> Result<RefinementReport, Error> {
    let start = Instant::now();
    let entity = slice.primary_entity();
    if let Some(over) = slice.over {
        return Ok(unbuilt_report(slice, over, start));
    }
    let target = Target::Refine {
        name: &slice.config.name,
        fields: &slice.fields,
    };
    let collapse = !(slice.uses_locks || slice.uses_uncommitted);
    let mut model = match model::compile_refinement(
        slice.ir_ref(),
        entity,
        slice.instances,
        slice.values,
        target,
        false,
        collapse,
        Some(budget),
    ) {
        Ok(m) => m,
        Err(over) => return Ok(unbuilt_report(slice, over, start)),
    };
    model.symmetry = slice.symmetry;

    let sub_dir = dir.join(format!("refine_{}", tla::ident_of(&slice.config.name)));
    if sub_dir.exists() {
        let _ = fs::remove_dir_all(&sub_dir);
    }
    fs::create_dir_all(&sub_dir).map_err(|e| miette!("{}: {e}", sub_dir.display()))?;

    let mut total_runs = 0usize;
    let mut notes = report::model_caveat_notes(&model);
    let (mut outcome, mut has_liveness) =
        run_refinement_model(slice, &model, checker, &sub_dir, budget)?;
    total_runs += 1;

    // If a field only a filter brought in (`model.sliced`) left the checked range
    // while the refinement still held, drop those sliced fields (sound
    // over-approximation) and re-check, matching user promises.
    if let CheckOutcome::Holds {
        bound_hit,
        uncommitted_bound_hit,
        ..
    } = &outcome
        && (*bound_hit || *uncommitted_bound_hit)
        && !model.sliced.is_empty()
    {
        let dropped = model.sliced.clone();
        model = match model::compile_refinement(
            slice.ir_ref(),
            entity,
            slice.instances,
            slice.values,
            target,
            true,
            collapse,
            Some(budget),
        ) {
            Ok(m) => m,
            Err(over) => return Ok(unbuilt_report(slice, over, start)),
        };
        model.symmetry = slice.symmetry;
        notes = report::model_caveat_notes(&model);
        notes.push(format!(
            "a value left the range {}..{} with {} in the model, which the refinement does not name (a filter brought it in): checked again without it, as if the filters on it were not there",
            model.values.0,
            model.values.1,
            dropped.join(", ")
        ));
        let next = run_refinement_model(slice, &model, checker, &sub_dir, budget)?;
        outcome = next.0;
        has_liveness = next.1;
        total_runs += 1;
    }

    // If an uncommitted transaction write left `Followed` while the refinement
    // still held, widen `model.follow` up to `MAX_REFINEMENTS` rounds so a
    // subsequent commit that breaks the spec cannot be hidden by `AnabasisNoHalt`.
    let mut widened = 0usize;
    while let CheckOutcome::Holds {
        uncommitted_bound_hit: true,
        ..
    } = &outcome
        && widened < MAX_REFINEMENTS
    {
        let (lo, hi) = model.follow;
        let width = hi.saturating_sub(lo).max(1);
        let to = (lo.saturating_sub(width), hi.saturating_add(width));
        model.follow = to;
        widened += 1;
        let next = run_refinement_model(slice, &model, checker, &sub_dir, budget)?;
        total_runs += 1;
        outcome = next.0;
        has_liveness = next.1;
    }

    let values = tla::refine_has_vals(&model).then_some(model.values);
    let mut report = RefinementReport {
        name: slice.config.name.clone(),
        spec: slice.config.spec.clone(),
        module: slice.spec_module.clone(),
        entity: slice.entity_name.clone(),
        verdict: Verdict::Holds,
        findings: Vec::new(),
        slice: report::slice_size_of(&model),
        instances: model.instances,
        values,
        states: 0,
        runs: total_runs,
        seconds: start.elapsed().as_secs_f64(),
        notes,
        growth: report::growth(&model),
        scope: None,
    };

    match outcome {
        CheckOutcome::Holds {
            distinct,
            bound_hit,
            uncommitted_bound_hit,
        } => {
            report.states = distinct;
            if has_liveness && (bound_hit || uncommitted_bound_hit) {
                // ACTION_CONSTRAINT drops halted transitions from the liveness
                // graph, so a temporal property cannot be declared `holds`
                // once a numeric bound is hit.
                report.verdict = Verdict::TooLarge;
                report.notes.push(format!(
                    "temporal property could not be verified completely because a value left the checked range {}..{}; widen `[check] values` in anabasis.toml",
                    model.follow.0, model.follow.1
                ));
            } else if uncommitted_bound_hit {
                report.notes.push(format!(
                    "an uncommitted value left the followed range {}..{} even after {widened} widening round(s); steps past it were not followed (widen `[check] values` in anabasis.toml to explore further)",
                    model.follow.0, model.follow.1
                ));
            } else if bound_hit {
                report.notes.push(format!(
                    "a value left the range {}..{}; steps past it were not followed (widen `[check] values` in anabasis.toml to explore further)",
                    model.follow.0, model.follow.1
                ));
            }
        }
        CheckOutcome::Over(over) => {
            report::over_budget_refinement(&mut report, over);
        }
        CheckOutcome::Violated {
            kind,
            property,
            trace,
            distinct,
        } => {
            report.verdict = Verdict::Violated;
            report.states = distinct;
            report.findings = build_findings(slice, &model, entity, kind, property, &trace);
        }
    }
    Ok(report)
}

fn unbuilt_report(slice: &RefinementSlice, over: Over, start: Instant) -> RefinementReport {
    let empty = Ir {
        ir: slice.ir_version,
        entities: slice.entities.clone(),
        processes: Vec::new(),
        transition_tables: Vec::new(),
        promises: Vec::new(),
        providers: slice.providers.clone(),
        assumptions: Vec::new(),
        uncovered: Vec::new(),
    };
    let entity = slice.primary_entity();
    let target = Target::Refine {
        name: &slice.config.name,
        fields: &slice.fields,
    };
    let model = model::compile(&empty, entity, slice.instances, slice.values, target, 1);
    let mut r = RefinementReport {
        name: slice.config.name.clone(),
        spec: slice.config.spec.clone(),
        module: slice.spec_module.clone(),
        entity: slice.entity_name.clone(),
        verdict: Verdict::TooLarge,
        findings: Vec::new(),
        slice: report::slice_size_of(&model),
        instances: slice.instances,
        values: tla::refine_has_vals(&model).then_some(model.values),
        states: 0,
        runs: 0,
        seconds: start.elapsed().as_secs_f64(),
        notes: Vec::new(),
        growth: report::growth(&model),
        scope: None,
    };
    r.slice.processes = slice.processes.len();
    report::over_budget_refinement(&mut r, over);
    r
}

fn build_findings(
    slice: &RefinementSlice,
    model: &Model,
    entity: &Entity,
    kind: RefinementViolationKind,
    property: String,
    trace: &[TraceState],
) -> Vec<RefinementFinding> {
    let mut steps = report::translate(model, trace, "-", "");
    if steps.is_empty() && !trace.is_empty() {
        let what = if model.starts_absent {
            format!("the {} row starts absent", model.entity)
        } else {
            format!("the {} row starts in its initial state", model.entity)
        };
        steps.push(Step {
            process: "(start)".into(),
            run: 0,
            at: Loc {
                file: "-".into(),
                line: 0,
                column: 0,
            },
            via: Vec::new(),
            what,
        });
    }
    // If the offending transition was the subsumed havoc step (`(0, 0)`),
    // report every distinct havoc place (matching `UserFinding::Havoc` so no
    // havoc site is hidden behind the first one).
    if let Some(last_state) = trace.last()
        && trace.len() >= 2
        && {
            let (pid, _, aid) = last_state.step();
            (pid, aid) == (0, 0)
        }
        && let Some(havoc) = &model.havoc
        && !havoc.places.is_empty()
    {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for place in &havoc.places {
            if !seen.insert(place.at.to_string()) {
                continue;
            }
            let mut rebound = steps.clone();
            if let Some(last) = rebound.last_mut() {
                last.process = place.process.clone();
                last.at = place.at.clone();
                last.via = place.via.clone();
            }
            out.push(RefinementFinding {
                kind,
                property: property.clone(),
                at: place.at.clone(),
                function: None,
                trace: rebound,
            });
        }
        if !out.is_empty() {
            return out;
        }
    }
    let at = steps
        .iter()
        .rev()
        .find(|s| s.run != 0 && s.at.line > 0)
        .map(|s| s.at.clone())
        .or_else(|| entity.status.as_ref().map(|s| s.at.clone()))
        .unwrap_or_else(|| Loc {
            file: slice.config.spec.clone(),
            line: 1,
            column: 1,
        });
    vec![RefinementFinding {
        kind,
        property,
        at,
        function: None,
        trace: steps,
    }]
}

enum CheckOutcome {
    Holds {
        distinct: u64,
        bound_hit: bool,
        uncommitted_bound_hit: bool,
    },
    Violated {
        kind: RefinementViolationKind,
        property: String,
        trace: Vec<TraceState>,
        distinct: u64,
    },
    Over(Over),
}

struct WrapperInfo {
    wrapper_name: String,
    spec_module: String,
    labels: BTreeMap<String, (RefinementViolationKind, String)>,
}

fn emit_wrapper(
    slice: &RefinementSlice,
    model: &Model,
    dir: &Path,
    budget_states: u64,
    has_liveness: bool,
) -> Result<WrapperInfo, Error> {
    let concrete = tla::module_name(model);
    let wrapper_name = format!("Anabasis_Refine_{}", tla::ident_of(&slice.config.name));
    let write = |file: &str, text: &str| -> Result<(), Error> {
        fs::write(dir.join(file), text).map_err(|e| miette!("{file}: {e}"))
    };

    // Write concrete model + budget module + hand-written spec files.
    write(
        &format!("{}.tla", tla::budget_module_name(model)),
        &tla::budget_module(model, budget_states),
    )?;
    write(
        &format!("{concrete}.tla"),
        &tla::spec(model, tla::Pass::Probe),
    )?;
    for (file, text) in &slice.spec_files {
        write(file, text)?;
    }

    // Build wrapper TLA+ module.
    let mut tla_out = String::new();
    let _ = writeln!(tla_out, "---- MODULE {wrapper_name} ----");
    let _ = writeln!(tla_out, "EXTENDS {concrete}\n");

    let has_vals = tla::refine_has_vals(model);
    if !model.has_tx {
        let _ = writeln!(tla_out, "committed == status");
        if has_vals {
            let _ = writeln!(tla_out, "cvals == vals");
        }
    }
    let mut row_fields = Vec::new();
    if !model.nums.iter().any(|f| f == "status") {
        row_fields.push("status |-> committed".to_owned());
    }
    for f in &model.nums {
        row_fields.push(format!("{f} |-> cvals.{f}"));
    }
    let _ = writeln!(tla_out, "row == [{}]\n", row_fields.join(", "));

    // INSTANCE <AbstractModule> WITH ...
    let mut substs = Vec::new();
    for (c, expr) in &slice.config.constants {
        substs.push(format!("{c} <- (\n{expr}\n)"));
    }
    for v in &slice.var_order {
        let expr = &slice.config.mapping[v];
        substs.push(format!("{v} <- (\n{expr}\n)"));
    }
    let _ = writeln!(
        tla_out,
        "AnabasisAbs == INSTANCE {} WITH\n    {}\n",
        slice.spec_module,
        substs.join(",\n    ")
    );

    let mut labels: BTreeMap<String, (RefinementViolationKind, String)> = BTreeMap::new();
    let mut cfg_props: Vec<String> = Vec::new();
    let mut cfg_invs: Vec<String> = Vec::new();

    if let Some(spec_op) = &slice.config.spec_op {
        let _ = writeln!(tla_out, "{REF_SPEC} == AnabasisAbs!{spec_op}");
        cfg_props.push(REF_SPEC.into());
        labels.insert(
            REF_SPEC.into(),
            (
                RefinementViolationKind::Property,
                format!("{}!{spec_op}", slice.spec_module),
            ),
        );
    } else {
        let init_op = slice.config.init.as_deref().unwrap_or("Init");
        let next_op = slice.config.next.as_deref().unwrap_or("Next");
        let abs_vars = match &slice.resolved_vars_op {
            Some(v) => format!("(AnabasisAbs!{v})"),
            None => {
                let elems: Vec<String> = slice
                    .var_order
                    .iter()
                    .map(|v| format!("(\n{}\n)", slice.config.mapping[v]))
                    .collect();
                format!("<<{}>>", elems.join(", "))
            }
        };
        let _ = writeln!(tla_out, "{REF_INIT} == AnabasisAbs!{init_op}");
        let _ = writeln!(
            tla_out,
            "{REF_STEP} == [][AnabasisAbs!{next_op}]_{abs_vars}"
        );
        cfg_props.push(REF_INIT.into());
        cfg_props.push(REF_STEP.into());
        labels.insert(
            REF_INIT.into(),
            (
                RefinementViolationKind::Init,
                format!("{}!{init_op}", slice.spec_module),
            ),
        );
        labels.insert(
            REF_STEP.into(),
            (
                RefinementViolationKind::Step,
                format!(
                    "[][{}!{next_op}]_{}",
                    slice.spec_module,
                    slice.resolved_vars_op.as_deref().unwrap_or("vars")
                ),
            ),
        );
    }

    for (i, inv) in slice.config.invariants.iter().enumerate() {
        let name = format!("AnabasisRefInv_{i}");
        let _ = writeln!(tla_out, "{name} == AnabasisAbs!{inv}");
        cfg_invs.push(name.clone());
        labels.insert(
            name,
            (
                RefinementViolationKind::Invariant,
                format!("{}!{inv}", slice.spec_module),
            ),
        );
    }
    for (i, prop) in slice.config.properties.iter().enumerate() {
        let name = format!("AnabasisRefProp_{i}");
        let _ = writeln!(tla_out, "{name} == AnabasisAbs!{prop}");
        cfg_props.push(name.clone());
        labels.insert(
            name,
            (
                RefinementViolationKind::Property,
                format!("{}!{prop}", slice.spec_module),
            ),
        );
    }

    if has_vals {
        if model.has_tx {
            let _ = writeln!(
                tla_out,
                "\n{REF_NO_HALT} ==\n    IF Halt \\in event'\n    THEN IF ~InRange(vals') /\\ InRange(cvals')\n         THEN ~PrintT(\"{UNCOMMITTED_BOUND_MARK}\")\n         ELSE ~PrintT(\"{BOUND_MARK}\")\n    ELSE TRUE"
            );
        } else {
            let _ = writeln!(
                tla_out,
                "\n{REF_NO_HALT} ==\n    IF Halt \\in event'\n    THEN ~PrintT(\"{BOUND_MARK}\")\n    ELSE TRUE"
            );
        }
    }
    let _ = writeln!(tla_out, "====");
    write(&format!("{wrapper_name}.tla"), &tla_out)?;

    // Build `.cfg`.
    let mut cfg_out = String::new();
    let mvals = tla::refine_model_values(model);
    if !mvals.is_empty() {
        let assigns: Vec<String> = mvals.iter().map(|v| format!("{v} = {v}")).collect();
        let _ = writeln!(cfg_out, "CONSTANTS {}", assigns.join(" "));
    }
    let _ = writeln!(cfg_out, "SPECIFICATION Spec");
    for inv in &cfg_invs {
        let _ = writeln!(cfg_out, "INVARIANT {inv}");
    }
    let _ = writeln!(cfg_out, "INVARIANT {}", tla::BUDGET);
    for prop in &cfg_props {
        let _ = writeln!(cfg_out, "PROPERTY {prop}");
    }
    if has_vals {
        let _ = writeln!(cfg_out, "ACTION_CONSTRAINT {REF_NO_HALT}");
    }
    if !has_liveness {
        let _ = writeln!(cfg_out, "VIEW Fingerprint");
        if tla::refine_has_symmetry(model) && !slice.uses_locks {
            let _ = writeln!(cfg_out, "SYMMETRY Sym");
        }
    }
    let _ = writeln!(cfg_out, "CHECK_DEADLOCK FALSE");
    write(&format!("{wrapper_name}.cfg"), &cfg_out)?;

    Ok(WrapperInfo {
        wrapper_name,
        spec_module: slice.spec_module.clone(),
        labels,
    })
}

/// Detects whether any refinement property (including `init`, `spec_op`, or
/// `properties`) introduces a genuine temporal liveness obligation (beyond
/// initial predicates, `[][A]_v` action properties, and `[]Inv` invariants) by
/// building the model in `everystate` without running a search. Returns
/// `Ok(None)` if `deadline` is exceeded.
fn probe_has_liveness(
    slice: &RefinementSlice,
    model: &Model,
    dir: &Path,
    budget_states: u64,
    deadline: Instant,
) -> Result<Option<bool>, Error> {
    if Instant::now() >= deadline {
        return Ok(None);
    }
    let info = emit_wrapper(slice, model, dir, budget_states, true)?;
    let root = info.wrapper_name;
    let (res, _) = run::on_everystate(dir, Some(deadline), move |host| {
        let cfg = host
            .read_file(&format!("{root}.cfg"))
            .map_err(|e| format!("cannot read configuration: {e}"))?;
        let cfg = everystate::cfg::parse_config(&String::from_utf8_lossy(&cfg))
            .map_err(|e| run::setup_error(&e))?;
        let resolve = everystate::cli::file_resolver(
            host.clone(),
            vec![host.cwd()],
            Rc::new(RefCell::new(Vec::new())),
        );
        let built = everystate::model::build_model(&root, resolve, &cfg, host)
            .map_err(|e| run::setup_error(&e))?;
        Ok::<bool, String>(!built.live_props.is_empty())
    })
    .map_err(|e| miette!("refinement `{}`: {e}", slice.config.name))?;
    if Instant::now() >= deadline {
        return Ok(None);
    }
    res.map(Some)
        .map_err(|e| miette!("refinement `{}`: {e}", slice.config.name))
}

fn run_refinement_model(
    slice: &RefinementSlice,
    model: &Model,
    checker: &Checker,
    dir: &Path,
    budget: run::Budget,
) -> Result<(CheckOutcome, bool), Error> {
    if Instant::now() >= budget.deadline {
        return Ok((CheckOutcome::Over(Over::Time), false));
    }
    let Some(has_liveness) = probe_has_liveness(slice, model, dir, budget.states, budget.deadline)?
    else {
        return Ok((CheckOutcome::Over(Over::Time), false));
    };
    let info = emit_wrapper(slice, model, dir, budget.states, has_liveness)?;
    let outcome = match checker {
        Checker::Everystate => run_everystate(dir, &info, budget.deadline)
            .map_err(|e| miette!("checking refinement `{}`: {e}", slice.config.name))?,
        Checker::Tlc { java, jar } => run_tlc(java, jar, dir, &info, budget.deadline)
            .map_err(|e| miette!("checking refinement `{}`: {e}", slice.config.name))?,
    };
    Ok((outcome, has_liveness))
}

struct EverystateRefResult {
    status: &'static str,
    name: Option<String>,
    message: Option<String>,
    distinct: u64,
    trace: Option<Vec<BTreeMap<String, String>>>,
}

fn run_everystate(
    dir: &Path,
    info: &WrapperInfo,
    deadline: Instant,
) -> Result<CheckOutcome, RunError> {
    let root = info.wrapper_name.clone();
    let (res, stdout) = run::on_everystate(dir, Some(deadline), move |host| {
        let setup = || {
            let cfg = host
                .read_file(&format!("{root}.cfg"))
                .map_err(|e| format!("cannot read configuration: {e}"))?;
            let cfg = everystate::cfg::parse_config(&String::from_utf8_lossy(&cfg))
                .map_err(|e| run::setup_error(&e))?;
            let resolve = everystate::cli::file_resolver(
                host.clone(),
                vec![host.cwd()],
                Rc::new(RefCell::new(Vec::new())),
            );
            everystate::model::build_model(&root, resolve, &cfg, host.clone())
                .map_err(|e| run::setup_error(&e))
        };
        let built = match setup() {
            Ok(m) => m,
            Err(msg) => {
                return EverystateRefResult {
                    status: "setup",
                    name: None,
                    message: Some(msg),
                    distinct: 0,
                    trace: None,
                };
            }
        };
        let options = everystate::checker::CheckOptions {
            check_deadlock: built.check_deadlock,
            record_graph: false,
            lncheck: everystate::checker::LnCheck::default(),
            par: None,
            store: None,
        };
        let (check_res, _) =
            everystate::liveness::model_check(&built, options, &mut everystate::checker::NoEvents);
        let trace = check_res.trace.map(|steps| {
            steps
                .iter()
                .map(|step| {
                    let mut map = BTreeMap::new();
                    for (idx, decl) in built.vars.iter().enumerate() {
                        let k = name_str(decl.name).to_string();
                        let v = everystate::value::fmt(&step.state.get(idx));
                        map.insert(k, v);
                    }
                    map
                })
                .collect()
        });
        EverystateRefResult {
            status: check_res.status,
            name: check_res.name,
            message: check_res.message,
            distinct: check_res.distinct,
            trace,
        }
    })?;

    if Instant::now() >= deadline {
        return Ok(CheckOutcome::Over(Over::Time));
    }

    let bound_hit = stdout.contains(&format!("\"{BOUND_MARK}\""));
    let uncommitted_bound_hit = stdout.contains(&format!("\"{UNCOMMITTED_BOUND_MARK}\""));

    match res.status {
        "ok" => Ok(CheckOutcome::Holds {
            distinct: res.distinct,
            bound_hit,
            uncommitted_bound_hit,
        }),
        "invariant" | "invariant-init" if res.name.as_deref() == Some(tla::BUDGET) => {
            Ok(CheckOutcome::Over(Over::States(res.distinct)))
        }
        "implied-init" | "action-property" | "invariant" | "invariant-init" | "liveness" => {
            let trace = parse_everystate_trace(res.trace.unwrap_or_default())?;
            let (kind, property) = classify_violation(res.status, res.name.as_deref(), info);
            Ok(CheckOutcome::Violated {
                kind,
                property,
                trace,
                distinct: res.distinct,
            })
        }
        other => Err(RunError(format!(
            "everystate on {}: status {other:?}{}\n{stdout}",
            info.wrapper_name,
            res.message
                .as_deref()
                .map(|m| format!("\n{m}"))
                .unwrap_or_default()
        ))),
    }
}

fn parse_everystate_trace(raw: Vec<BTreeMap<String, String>>) -> Result<Vec<TraceState>, RunError> {
    let mut out = Vec::with_capacity(raw.len());
    for state in raw {
        let mut vars = BTreeMap::new();
        for (k, text) in state {
            let (val, _) = value::parse_prefix(&text).map_err(|e| {
                RunError(format!("cannot parse trace variable `{k}` = `{text}`: {e}"))
            })?;
            vars.insert(k, val);
        }
        out.push(TraceState { vars });
    }
    Ok(out)
}

fn classify_violation(
    status: &str,
    raw_name: Option<&str>,
    info: &WrapperInfo,
) -> (RefinementViolationKind, String) {
    let default_kind = match status {
        "implied-init" => RefinementViolationKind::Init,
        "action-property" => RefinementViolationKind::Step,
        "invariant" | "invariant-init" => RefinementViolationKind::Invariant,
        _ => RefinementViolationKind::Property,
    };
    if let Some(name) = raw_name {
        if let Some((kind, label)) = info.labels.get(name) {
            let resolved_kind = match status {
                "implied-init" => RefinementViolationKind::Init,
                "action-property" => RefinementViolationKind::Step,
                "invariant" | "invariant-init" => RefinementViolationKind::Invariant,
                _ => *kind,
            };
            return (resolved_kind, label.clone());
        }
        let suffix = format!("!{name}");
        if let Some((_, label)) = info.labels.values().find(|(_, l)| l.ends_with(&suffix)) {
            return (default_kind, label.clone());
        }
        if !name.starts_with("Anabasis") {
            return (default_kind, format!("{}!{name}", info.spec_module));
        }
    }
    let fallback_label = info
        .labels
        .values()
        .find(|(k, _)| *k == default_kind)
        .map(|(_, l)| l.clone())
        .or_else(|| raw_name.map(str::to_owned))
        .unwrap_or_else(|| "refinement".into());
    (default_kind, fallback_label)
}

fn run_tlc(
    java: &Path,
    jar: &Path,
    dir: &Path,
    info: &WrapperInfo,
    deadline: Instant,
) -> Result<CheckOutcome, RunError> {
    let name = &info.wrapper_name;
    let meta = dir.join(format!("{name}.states"));
    let tmp = dir.join(format!("{name}.tmp"));
    fs::create_dir_all(&tmp).map_err(|e| RunError(format!("{}: {e}", tmp.display())))?;

    let out = run::output_until(
        Command::new(java)
            .current_dir(dir)
            .arg(format!("-Djava.io.tmpdir={}", tmp.display()))
            .arg(format!("-Xmx{}m", run::MEMORY_PER_CHECKER_MB * 3 / 4))
            .args(["-XX:+UseParallelGC", "-cp"])
            .arg(jar)
            .args([
                "tlc2.TLC",
                "-workers",
                "1",
                "-deadlock",
                "-cleanup",
                "-metadir",
            ])
            .arg(&meta)
            .arg("-config")
            .arg(format!("{name}.cfg"))
            .arg(format!("{name}.tla")),
        deadline,
    )
    .map_err(|e| RunError(format!("cannot run {}: {e}", java.display())))?;
    let _ = fs::remove_dir_all(&meta);
    let _ = fs::remove_dir_all(&tmp);
    let Some(out) = out else {
        return Ok(CheckOutcome::Over(Over::Time));
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut distinct = stdout
        .lines()
        .rev()
        .find_map(|l| {
            let (_, rest) = l.split_once(" states generated, ")?;
            rest.split(' ').next()?.parse().ok()
        })
        .or_else(|| {
            stdout.lines().rev().find_map(|l| {
                let (_, rest) = l.split_once("Finished computing initial states: ")?;
                rest.split(' ').next()?.parse().ok()
            })
        })
        .unwrap_or(0);

    let bound_hit = stdout.contains(&format!("\"{BOUND_MARK}\""));
    let uncommitted_bound_hit = stdout.contains(&format!("\"{UNCOMMITTED_BOUND_MARK}\""));

    if out.status.success() && stdout.contains("Model checking completed. No error has been found.")
    {
        return Ok(CheckOutcome::Holds {
            distinct,
            bound_hit,
            uncommitted_bound_hit,
        });
    }
    if stdout.contains(&format!("Error: Invariant {} is violated", tla::BUDGET)) {
        return Ok(CheckOutcome::Over(Over::States(distinct)));
    }

    // Parse violation kind & name from TLC's stdout.
    if let Some(rest) = stdout.split("Error: Invariant ").nth(1)
        && let Some(inv_name) = rest.split_whitespace().next()
    {
        let trace = parse_tlc_trace(&stdout)?;
        if distinct == 0 && stdout.contains("is violated by the initial state") && !trace.is_empty()
        {
            distinct = 1;
        }
        let (kind, property) = classify_violation("invariant", Some(inv_name), info);
        return Ok(CheckOutcome::Violated {
            kind,
            property,
            trace,
            distinct,
        });
    }
    if let Some(rest) = stdout.split("Error: Action property ").nth(1)
        && let Some(prop_name) = rest.split_whitespace().next()
    {
        let trace = parse_tlc_trace(&stdout)?;
        let (kind, property) = classify_violation("action-property", Some(prop_name), info);
        return Ok(CheckOutcome::Violated {
            kind,
            property,
            trace,
            distinct,
        });
    }
    if stdout.contains("Error: Property ") && stdout.contains("is violated by the initial state") {
        let prop_name = stdout
            .split("Error: Property ")
            .nth(1)
            .and_then(|r| r.split_whitespace().next());
        let trace = parse_tlc_trace(&stdout)?;
        if distinct == 0 && !trace.is_empty() {
            distinct = 1;
        }
        let (kind, property) = classify_violation("implied-init", prop_name, info);
        return Ok(CheckOutcome::Violated {
            kind,
            property,
            trace,
            distinct,
        });
    }
    if stdout.contains("Error: Temporal properties were violated.") {
        let trace = parse_tlc_trace(&stdout)?;
        if distinct == 0 && !trace.is_empty() {
            distinct = 1;
        }
        let (kind, property) = classify_violation("liveness", None, info);
        return Ok(CheckOutcome::Violated {
            kind,
            property,
            trace,
            distinct,
        });
    }

    Err(RunError(format!(
        "TLC on {name}: unexpected output\n{stdout}\n{stderr}"
    )))
}

/// Parses TLC's printed counterexample (`State 1: ...`, `State 2: ...`) into
/// [`TraceState`] records.
fn parse_tlc_trace(stdout: &str) -> Result<Vec<TraceState>, RunError> {
    let mut states: Vec<TraceState> = Vec::new();
    let mut cur_vars: Option<BTreeMap<String, String>> = None;
    let mut cur_key: Option<String> = None;

    let flush = |cur_vars: &mut Option<BTreeMap<String, String>>,
                 cur_key: &mut Option<String>,
                 states: &mut Vec<TraceState>|
     -> Result<(), RunError> {
        *cur_key = None;
        if let Some(raw) = cur_vars.take() {
            if raw.is_empty() {
                return Ok(());
            }
            let mut vars = BTreeMap::new();
            for (k, text) in raw {
                let (val, _) = value::parse_prefix(text.trim()).map_err(|e| {
                    RunError(format!(
                        "cannot parse TLC trace variable `{k}` = `{text}`: {e}"
                    ))
                })?;
                vars.insert(k, val);
            }
            states.push(TraceState { vars });
        }
        Ok(())
    };

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("is violated by the initial state:") {
            flush(&mut cur_vars, &mut cur_key, &mut states)?;
            cur_vars = Some(BTreeMap::new());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("State ")
            && rest
                .split_once(':')
                .is_some_and(|(num, _)| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
        {
            flush(&mut cur_vars, &mut cur_key, &mut states)?;
            cur_vars = Some(BTreeMap::new());
            continue;
        }
        if cur_vars.is_none() {
            continue;
        }
        if (trimmed.is_empty() && cur_vars.as_ref().is_some_and(|m| !m.is_empty()))
            || trimmed.starts_with("Finished in ")
            || trimmed.starts_with("Progress(")
            || trimmed.contains(" states generated, ")
            || trimmed.starts_with("Back to state ")
            || trimmed.starts_with("Stuttering")
            || trimmed.starts_with("The depth of the complete state graph")
        {
            flush(&mut cur_vars, &mut cur_key, &mut states)?;
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("/\\ ")
            && let Some((var, val)) = rest.split_once(" = ")
        {
            let k = var.trim().to_owned();
            if let Some(map) = &mut cur_vars {
                map.insert(k.clone(), val.to_owned());
            }
            cur_key = Some(k);
        } else if cur_key.is_none()
            && let Some((var, val)) = trimmed.split_once(" = ")
            && is_tla_ident(var.trim())
        {
            // Single-variable state printed without `/\ ` prefix.
            let k = var.trim().to_owned();
            if let Some(map) = &mut cur_vars {
                map.insert(k.clone(), val.to_owned());
            }
            cur_key = Some(k);
        } else if let Some(k) = &cur_key
            && let Some(map) = &mut cur_vars
            && let Some(existing) = map.get_mut(k)
        {
            existing.push(' ');
            existing.push_str(trimmed);
        }
    }
    flush(&mut cur_vars, &mut cur_key, &mut states)?;
    Ok(states)
}
