//! `anabasis.toml`: what the schema and the code do not say on their own.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Per entity (Prisma model name).
    #[serde(default)]
    pub entities: BTreeMap<String, EntityConfig>,
    #[serde(default)]
    pub transactions: TransactionConfig,
    #[serde(default)]
    pub check: CheckConfig,
    /// The entry points the check is about.
    #[serde(default)]
    pub scope: crate::check::Scope,
    /// How the entry points are found.
    #[serde(default)]
    pub entry_points: EntryPointsConfig,
    /// Options for `anabasis mutate`.
    #[serde(default)]
    pub mutate: MutateConfig,
    /// Hand-written TLA+ specifications that extracted entity models must
    /// refine (`docs/refinement.md`, #25).
    #[serde(default)]
    pub refinements: Vec<RefinementConfig>,
}

/// One `[[refinements]]` entry in `anabasis.toml` linking an extracted entity
/// model to a hand-written `.tla` specification of intent (#25).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefinementConfig {
    /// Unique name for this refinement check.
    pub name: String,
    /// Path to the hand-written `.tla` specification, relative to the project root.
    pub spec: String,
    /// Entity (Prisma model name) to extract and check against `spec`.
    #[serde(default)]
    pub entity: Option<String>,
    /// Alternative list spelling (`entities = ["Order"]`). Must name exactly
    /// one entity; multi-entity joint concrete models are not yet supported.
    #[serde(default)]
    pub entities: Vec<String>,
    /// Optional numeric (`Int`, `Decimal`) or non-status `enum` fields of the
    /// entity to extract and track in addition to any fields referenced via
    /// `row.<f>`, `cvals.<f>`, or `vals.<f>` in `mapping`.
    #[serde(default)]
    pub fields: Vec<String>,
    /// Exact mapping from every abstract `VARIABLE` of `spec` to a state-level
    /// concrete TLA+ expression over the extracted model.
    #[serde(default)]
    pub mapping: BTreeMap<String, String>,
    /// Substitutions for every abstract `CONSTANT` of `spec`.
    #[serde(default)]
    pub constants: BTreeMap<String, String>,
    /// Abstract initial-state operator name (default `"Init"` when `spec_op` is unset).
    #[serde(default)]
    pub init: Option<String>,
    /// Abstract next-state action name (default `"Next"` when `spec_op` is unset).
    #[serde(default)]
    pub next: Option<String>,
    /// Abstract variables tuple operator name (default `"vars"` when defined in
    /// `spec`, else the tuple of all mapped abstract variables).
    #[serde(default)]
    pub vars: Option<String>,
    /// Abstract temporal specification operator name (e.g. `"Spec"`), mutually
    /// exclusive with `init`, `next`, and `vars`.
    #[serde(default)]
    pub spec_op: Option<String>,
    /// Named abstract state invariants checked on every reachable state.
    #[serde(default)]
    pub invariants: Vec<String>,
    /// Named abstract action or temporal properties checked via `PROPERTY`.
    #[serde(default)]
    pub properties: Vec<String>,
}

impl RefinementConfig {
    /// Returns the single target entity configured by `entity` or `entities`,
    /// failing closed when neither is given, both are given, or more than one
    /// entity is listed.
    pub fn target_entity(&self) -> Result<&str, String> {
        match (&self.entity, self.entities.as_slice()) {
            (Some(e), []) => {
                let e = e.trim();
                if e.is_empty() {
                    Err("`entity` must not be empty".into())
                } else {
                    Ok(e)
                }
            }
            (None, [e]) => {
                let e = e.trim();
                if e.is_empty() {
                    Err("`entities` must not contain an empty entity name".into())
                } else {
                    Ok(e)
                }
            }
            (Some(_), [..]) => Err("set either `entity` or `entities`, not both".into()),
            (None, []) => Err("missing `entity` (the Prisma model to check)".into()),
            (None, many) => Err(format!(
                "`entities` lists {} entities ({}): joint multi-entity refinement models are not yet supported; specify one entity per `[[refinements]]` entry",
                many.len(),
                many.join(", ")
            )),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutateConfig {
    /// Minimum overall mutation score percentage (`0` to `100`) required to
    /// pass. When omitted, every mutant must be killed (current default).
    pub min_score: Option<f64>,
    /// Whether to run the project's `tsc --noEmit` on each mutant (`off`,
    /// `auto`, or `on`). Defaults to `off`.
    pub typecheck: Option<TypecheckMode>,
}

/// Whether `anabasis mutate` typechecks each mutant with the project's `tsc`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypecheckMode {
    /// Do not run `tsc` (default).
    #[default]
    Off,
    /// Run `tsc` when `tsconfig.json` and `tsc` are available and the
    /// unmutated project typechecks; otherwise skip with a note.
    Auto,
    /// Require `tsc` and a clean unmutated `tsconfig.json`; fail with exit 2
    /// if unavailable or if the unmutated project has type errors.
    On,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryPointsConfig {
    #[serde(default)]
    pub mode: EntryPointMode,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryPointMode {
    /// The framework adapter (NestJS) decides.
    #[default]
    Framework,
    /// Every exported function or method of an exported class that reaches
    /// the database, besides what the framework layer recognizes
    /// (`crate::adapter::Framework`).
    Generic,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckConfig {
    /// Concurrent runs of each process in the model (default 2).
    pub instances: Option<u32>,
    /// The range of integers user promises' models use, both ends included
    /// (default `[-2, 2]`).
    pub values: Option<[i64; 2]>,
    /// Rows of the entity in the model of a promise over two rows
    /// (default 2).
    pub rows: Option<u32>,
    /// Let the checker treat the runs of a process, and the rows of a
    /// model, as interchangeable (default true).
    pub symmetry: Option<bool>,
    /// How far each model may go before it is stopped and reported as too
    /// large.
    #[serde(default)]
    pub budget: BudgetConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    /// Wall time of one model, all its checker runs together, in seconds.
    pub seconds: Option<u64>,
    /// Wall time of the whole check, in seconds.
    pub total: Option<u64>,
    /// Distinct states of one checker run.
    pub states: Option<u64>,
    /// The exit code of `check` when a model is over its budget and no
    /// promise is violated (default 3).
    pub exit: Option<u8>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityConfig {
    /// Statuses no transition may leave.
    #[serde(default)]
    pub terminal: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransactionConfig {
    /// Functions that run their callback inside `prisma.$transaction`, by
    /// name (`runTransaction`) or as `Class.method`.
    #[serde(default)]
    pub wrappers: Vec<String>,
    /// Injected clients, by type name (`Db`), that send each call to the
    /// transaction a wrapper keeps in async-local storage, and to the plain
    /// client outside one. A wrapper whose callback takes no client is
    /// ambient: calls through these clients inside it join its transaction.
    #[serde(default)]
    pub ambient: Vec<String>,
}

pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
    toml::from_str(text)
}
