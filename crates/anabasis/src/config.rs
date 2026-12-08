//! `anabasis.toml`: what the schema and the code do not say on their own.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Project source loading options (e.g. monorepo path exclusions).
    #[serde(default)]
    pub project: ProjectConfig,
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
    /// External packages whose injected dependencies are trusted not to write
    /// to tracked database tables under contract assumptions H1–H3.
    #[serde(default)]
    pub trust: TrustConfig,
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
    /// Extra named-imported method decorators (e.g. `"StripeWebhookHandler"`,
    /// `"OnEvent"`, `"Interval"`) whose decorated methods are extracted as
    /// concurrent `message` entry points in addition to the framework's
    /// built-in ones (#59).
    #[serde(default, deserialize_with = "deserialize_decorators")]
    pub decorators: Vec<String>,
}

fn deserialize_decorators<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(deserializer)?;
    let mut seen = BTreeSet::new();
    for name in &raw {
        validate_decorator_name(name).map_err(serde::de::Error::custom)?;
        if !seen.insert(name.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "duplicate decorator \"{name}\" in [entry_points].decorators"
            )));
        }
    }
    Ok(raw)
}

fn validate_decorator_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("[entry_points].decorators must not contain an empty decorator name".into());
    }
    if let Some(stripped) = name.strip_prefix('@') {
        return if stripped.is_empty() {
            Err("[entry_points].decorators entry \"@\" is not a valid decorator identifier".into())
        } else {
            Err(format!(
                "[entry_points].decorators entry \"{name}\" must not start with '@'; write \"{stripped}\" without '@'"
            ))
        };
    }
    if name.chars().any(char::is_whitespace) {
        return Err(format!(
            "[entry_points].decorators entry \"{name}\" must not contain whitespace"
        ));
    }
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic());
    let valid_rest = chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric());
    if !valid_start || !valid_rest {
        return Err(format!(
            "[entry_points].decorators entry \"{name}\" must be a plain decorator identifier (no '@', parentheses, or member access)"
        ));
    }
    Ok(())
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

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Glob patterns (relative to the project root, `/` separators, supporting
    /// `*`, `**`, and `?`) of TypeScript source files to exclude from project
    /// loading (for example, sibling apps or test helpers in a monorepo).
    /// Imports from included files into excluded paths are treated as external.
    #[serde(default, deserialize_with = "deserialize_excludes")]
    pub exclude: Vec<String>,
}

fn deserialize_excludes<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(deserializer)?;
    let mut seen = BTreeSet::new();
    for pat in &raw {
        if pat.is_empty() {
            return Err(serde::de::Error::custom(
                "[project].exclude must not contain an empty pattern",
            ));
        }
        if pat.starts_with('/') || pat.contains('\\') {
            return Err(serde::de::Error::custom(format!(
                "[project].exclude pattern \"{pat}\" must be a relative path using '/' separators"
            )));
        }
        if pat.split('/').any(|seg| seg == "..") {
            return Err(serde::de::Error::custom(format!(
                "[project].exclude pattern \"{pat}\" must not contain '..' segments"
            )));
        }
        if !seen.insert(pat.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "duplicate pattern \"{pat}\" in [project].exclude"
            )));
        }
    }
    Ok(raw)
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustConfig {
    /// External npm packages (e.g. `"ioredis"`, `"@nestjs/microservices"`)
    /// whose injected types are trusted not to write to tracked database tables
    /// when the DI graph does not bind their token to a project class or
    /// database-reaching provider.
    #[serde(default, deserialize_with = "deserialize_trust_packages")]
    pub packages: Vec<String>,
}

/// Secondary database drivers and query builders whose imports bypass the
/// configured data-access adapter (contract assumption H1). Importing any of
/// these in a loaded file emits `not covered`, and listing them in
/// `[trust].packages` is rejected as a configuration error.
pub const SECONDARY_DB_DRIVERS: &[&str] = &[
    "pg",
    "pg-native",
    "pg-pool",
    "pg-promise",
    "postgres",
    "knex",
    "typeorm",
    "kysely",
    "drizzle-orm",
    "pg-boss",
    "sequelize",
    "slonik",
    "mikro-orm",
    "objection",
    "mysql",
    "mysql2",
    "mariadb",
    "mssql",
    "better-sqlite3",
    "sqlite3",
    "mongodb",
    "mongoose",
    "tedious",
    "oracledb",
    "@neondatabase/serverless",
    "@vercel/postgres",
    "@planetscale/database",
    "@libsql/client",
    "@supabase/supabase-js",
];

/// Scoped namespaces whose packages are all secondary database drivers.
const SECONDARY_DB_DRIVER_SCOPES: &[&str] = &["@mikro-orm/", "@databases/"];

/// Whether module specifier `spec` matches package `pkg` (exact or subpath).
pub fn package_matches(spec: &str, pkg: &str) -> bool {
    spec == pkg
        || spec
            .strip_prefix(pkg)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `spec` imports a known secondary database driver (exact or subpath).
pub fn is_secondary_db_driver(spec: &str) -> bool {
    SECONDARY_DB_DRIVER_SCOPES
        .iter()
        .any(|&scope| spec.starts_with(scope))
        || SECONDARY_DB_DRIVERS
            .iter()
            .any(|&drv| package_matches(spec, drv))
}

fn is_prisma_package(spec: &str) -> bool {
    package_matches(spec, "prisma") || spec.starts_with("@prisma/")
}

fn deserialize_trust_packages<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(deserializer)?;
    let mut seen = BTreeSet::new();
    for pkg in &raw {
        validate_trust_package(pkg).map_err(serde::de::Error::custom)?;
        if !seen.insert(pkg.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "duplicate package \"{pkg}\" in [trust].packages"
            )));
        }
    }
    Ok(raw)
}

fn validate_trust_package(pkg: &str) -> Result<(), String> {
    if pkg.is_empty() {
        return Err("[trust].packages must not contain an empty package name".into());
    }
    if pkg.chars().any(char::is_whitespace) {
        return Err(format!(
            "[trust].packages entry \"{pkg}\" must not contain whitespace"
        ));
    }
    if pkg.starts_with('.') || pkg.starts_with('/') || pkg.contains('\\') || pkg.ends_with('/') {
        return Err(format!(
            "[trust].packages entry \"{pkg}\" must be an external package name, not a path"
        ));
    }
    if pkg.contains('*')
        || pkg.contains(':')
        || pkg
            .split('/')
            .any(|s| s.is_empty() || s == ".." || s == ".")
    {
        return Err(format!(
            "[trust].packages entry \"{pkg}\" is not a valid package name"
        ));
    }
    if let Some(rest) = pkg.strip_prefix('@') {
        let mut parts = rest.split('/');
        let scope = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        if scope.is_empty() || name.is_empty() {
            return Err(format!(
                "[trust].packages scoped entry \"{pkg}\" must be in `@scope/name` form"
            ));
        }
    }
    if is_secondary_db_driver(pkg) {
        return Err(format!(
            "[trust].packages must not trust database driver \"{pkg}\" (violates soundness assumption H1)"
        ));
    }
    if is_prisma_package(pkg) {
        return Err(format!(
            "[trust].packages must not trust data-access package \"{pkg}\""
        ));
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityConfig {
    /// Statuses no transition may leave.
    #[serde(default)]
    pub terminal: Vec<String>,
    /// Optional per-entity scope overriding the global `[scope]` for this
    /// entity's models (#230).
    #[serde(default)]
    pub scope: Option<crate::check::Scope>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_points_decorators_validates_entries() {
        let empty = parse("[entry_points]\ndecorators = []\n").expect("empty list ok");
        assert!(empty.entry_points.decorators.is_empty());

        let valid = parse(
            "[entry_points]\ndecorators = [\"StripeWebhookHandler\", \"OnEvent\", \"$Custom_1\"]\n",
        )
        .expect("valid names ok");
        assert_eq!(
            valid.entry_points.decorators,
            vec!["StripeWebhookHandler", "OnEvent", "$Custom_1"]
        );

        for (bad, expected_substr) in [
            ("", "empty decorator name"),
            ("@", "not a valid decorator identifier"),
            ("@OnEvent", "must not start with '@'"),
            ("On Event", "must not contain whitespace"),
            (" OnEvent", "must not contain whitespace"),
            ("OnEvent\t", "must not contain whitespace"),
            ("123Handler", "plain decorator identifier"),
            ("Stripe.WebhookHandler", "plain decorator identifier"),
            ("OnEvent()", "plain decorator identifier"),
            ("my-decorator", "plain decorator identifier"),
        ] {
            let toml = format!("[entry_points]\ndecorators = [\"{bad}\"]\n");
            let err = parse(&toml).expect_err(&format!("must reject {bad:?}"));
            assert!(
                err.message().contains(expected_substr),
                "bad={bad:?}: expected `{expected_substr}` in `{}`",
                err.message()
            );
        }

        let dup = parse("[entry_points]\ndecorators = [\"OnEvent\", \"OnEvent\"]\n")
            .expect_err("duplicate must fail");
        assert!(
            dup.message().contains("duplicate decorator \"OnEvent\""),
            "{}",
            dup.message()
        );

        let unknown = parse("[entry_points]\ndecorator = [\"OnEvent\"]\n")
            .expect_err("unknown field must fail");
        assert!(
            unknown.message().contains("unknown field"),
            "{}",
            unknown.message()
        );
    }

    #[test]
    fn trust_packages_validates_entries_and_rejects_db_drivers() {
        let ok = parse("[trust]\npackages = [\"ioredis\", \"@nestjs/microservices\"]\n")
            .expect("valid trust config");
        assert_eq!(ok.trust.packages, vec!["ioredis", "@nestjs/microservices"]);

        for (bad, needle) in [
            ("", "empty package name"),
            ("ioredis extra", "whitespace"),
            ("./local", "not a path"),
            ("../local", "not a path"),
            ("/abs/pkg", "not a path"),
            ("ioredis/*", "not a valid package name"),
            ("node:fs", "not a valid package name"),
            ("@scope", "@scope/name"),
            ("pg", "database driver"),
            ("pg-boss", "database driver"),
            ("knex", "database driver"),
            ("typeorm", "database driver"),
            ("kysely", "database driver"),
            ("drizzle-orm", "database driver"),
            ("drizzle-orm/node-postgres", "database driver"),
            ("sequelize", "database driver"),
            ("@mikro-orm/postgresql", "database driver"),
            ("@mikro-orm/knex", "database driver"),
            ("@databases/pg", "database driver"),
            ("mssql", "database driver"),
            ("mariadb", "database driver"),
            ("objection", "database driver"),
            ("prisma", "data-access package"),
            ("@prisma/client", "data-access package"),
            ("@prisma/adapter-pg", "data-access package"),
        ] {
            let toml = format!("[trust]\npackages = [\"{bad}\"]\n");
            let err = parse(&toml).expect_err(&format!("must reject {bad:?}"));
            assert!(
                err.message().contains(needle),
                "bad={bad:?}: expected `{needle}` in `{}`",
                err.message()
            );
        }

        let dup = parse("[trust]\npackages = [\"ioredis\", \"ioredis\"]\n")
            .expect_err("duplicate must fail");
        assert!(dup.message().contains("duplicate package \"ioredis\""));
    }
}
