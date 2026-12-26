use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;

use crate::config::{DatabaseConfig, DatabaseKind};

use super::Workbench;
use super::context::SlotContext;
use super::mysql;
use super::util::{random_hex_32, short_sha};

static PG_IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,62}$").unwrap());

// -----------------------------------------------------------------------------
// Postgres template status & DDL helpers
// -----------------------------------------------------------------------------

/// State of a slot's Postgres clean template database relative to the target SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateStatus {
    /// Template exists and its `COMMENT ON DATABASE` matches the exact target SHA.
    MatchesSha,
    /// Template does not exist (or Postgres is not reachable yet).
    Missing,
    /// Template exists with a different (or empty) SHA comment.
    DifferentSha(String),
}

impl TemplateStatus {
    /// Classifies a database comment (`shobj_description`) against `sha`.
    pub fn from_comment(comment: Option<&str>, sha: &str) -> Self {
        match comment {
            None => Self::Missing,
            Some(c) if !sha.is_empty() && c == sha => Self::MatchesSha,
            Some(c) => Self::DifferentSha(c.to_string()),
        }
    }
}

/// The commit a template is stamped with. Without a `repo` there is none, and a template is good
/// for as long as this process runs.
fn stamp(ctx: &SlotContext) -> &str {
    static THIS_PROCESS: LazyLock<String> =
        LazyLock::new(|| format!("process-{}", random_hex_32()));
    match ctx.sha.as_str() {
        "" => &THIS_PROCESS,
        sha => sha,
    }
}

/// Validates an identifier (the rule is good for both databases) before interpolating into DDL statements.
pub fn validate_pg_ident(ident: &str, label: &str) -> Result<()> {
    if !PG_IDENT_RE.is_match(ident) {
        bail!(
            "{label} '{ident}' is not a safe database identifier (expected [A-Za-z_][A-Za-z0-9_]{{0,62}})"
        );
    }
    Ok(())
}

pub(super) fn escape_pg_literal(s: &str) -> String {
    s.replace('\'', "''")
}

fn quote_libpq_value(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    if !s.is_empty() && s.chars().all(plain) {
        s.to_string()
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

/// The DSN of `database.port` and the names beside it. They are quoted: a space in one of them would
/// begin another option, such as `hostaddr`.
pub(crate) fn postgres_dsn(db: &DatabaseConfig, port: u16) -> Result<String> {
    let dbname = db
        .database
        .as_deref()
        .ok_or_else(|| anyhow!("database requires url or database name"))?;
    let mut dsn = format!(
        "host={} port={port} dbname={} connect_timeout=5",
        db.host,
        quote_libpq_value(dbname)
    );
    if let Some(role) = &db.role {
        dsn.push_str(&format!(
            " user={} password={}",
            quote_libpq_value(&role.name),
            quote_libpq_value(&role.password)
        ));
    }
    Ok(dsn)
}

pub(super) fn override_pg_dbname(conn: &str, dbname: &str) -> String {
    if let Some((prefix, rest)) = conn.split_once("://") {
        let (before_query, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let authority = match before_query.split_once('/') {
            Some((auth, _)) => auth,
            None => before_query,
        };
        return match query {
            Some(q) => format!("{prefix}://{authority}/{dbname}?{q}"),
            None => format!("{prefix}://{authority}/{dbname}"),
        };
    }

    let mut replaced = false;
    let mut parts = Vec::new();
    for tok in conn.split_whitespace() {
        if tok.starts_with("dbname=") {
            parts.push(format!("dbname={dbname}"));
            replaced = true;
        } else {
            parts.push(tok.to_string());
        }
    }
    if !replaced {
        parts.push(format!("dbname={dbname}"));
    }
    parts.join(" ")
}

impl Workbench {
    // -------------------------------------------------------------------------
    // Postgres template DB & unprivileged role management
    // -------------------------------------------------------------------------

    /// Queries the current Postgres template database status for `ctx`.
    pub fn template_status(&self, ctx: &SlotContext) -> Result<TemplateStatus> {
        let Some(db) = &self.config.database else {
            return Ok(TemplateStatus::Missing);
        };
        let Some(template_name) = &db.template else {
            return Ok(TemplateStatus::Missing);
        };
        validate_pg_ident(template_name, "database.template")?;
        let Some(admin_url) = ctx.database_admin_url(&self.config)? else {
            return Ok(TemplateStatus::Missing);
        };
        if db.kind == DatabaseKind::Mysql {
            let Ok(mut admin) = mysql::admin(&admin_url) else {
                return Ok(TemplateStatus::Missing);
            };
            return mysql::template_status(&mut admin, template_name, stamp(ctx));
        }

        let Ok(mut admin) = postgres::Client::connect(&admin_url, postgres::NoTls) else {
            return Ok(TemplateStatus::Missing);
        };
        let row = admin.query_opt(
            "SELECT coalesce(shobj_description(oid, 'pg_database'), '') FROM pg_database WHERE datname = $1",
            &[template_name],
        )?;
        let comment: Option<String> = row.map(|r| r.get(0));
        Ok(TemplateStatus::from_comment(comment.as_deref(), stamp(ctx)))
    }

    /// Ensures the clean Postgres template DB exists and matches `ctx.sha`.
    ///
    /// When `allow_create` is `false` (used by mutant runs — Lesson U4), a missing or
    /// mismatched template fails immediately without touching infrastructure.
    pub fn ensure_template(
        &self,
        ctx: &SlotContext,
        required_services: &[String],
        allow_create: bool,
    ) -> Result<Option<String>> {
        let Some(db) = &self.config.database else {
            return Ok(None);
        };
        let Some(template_name) = &db.template else {
            return Ok(None);
        };
        validate_pg_ident(template_name, "database.template")?;
        let dbname = db
            .database
            .as_deref()
            .ok_or_else(|| anyhow!("database.template requires database.database"))?;
        validate_pg_ident(dbname, "database.database")?;
        validate_pg_ident(&db.schema, "database.schema")?;

        let status = self.template_status(ctx)?;
        if status == TemplateStatus::MatchesSha {
            return Ok(None);
        }
        if !allow_create {
            bail!(
                "database template '{template_name}' on slot {} is not at SHA {} ({status:?}); refusing to recreate template (allow_create = false)",
                ctx.slot,
                short_sha(&ctx.sha)
            );
        }

        // Rebuild slot infrastructure cleanly before taking a fresh template snapshot.
        if let Some(teardown) = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.teardown.as_ref())
        {
            self.run_plain_hook("teardown", teardown, ctx)?;
        }

        let custom_template_hook = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.template.as_ref());

        if let Some(tpl_hook) = custom_template_hook {
            self.run_plain_hook("template", tpl_hook, ctx)?;
        } else {
            let empty_env_file =
                self.write_slot_env_file(ctx.slot, &BTreeMap::new(), &BTreeMap::new())?;
            let tpl_extra = BTreeMap::from([
                ("services".to_string(), required_services.join(" ")),
                ("env_file".to_string(), empty_env_file.display().to_string()),
            ]);
            if let Some(up_hook) = self.config.lifecycle.as_ref().and_then(|l| l.up.as_ref()) {
                self.run_hook(
                    "up",
                    up_hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &tpl_extra,
                    &[],
                )?;
            }
            if let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref()) {
                self.run_plain_hook("down", down_hook, ctx)?;
            }
        }

        let admin_url = ctx.database_admin_url(&self.config)?.ok_or_else(|| {
            anyhow!("database.template requires database.admin_url or database.port")
        })?;
        let created = format!(
            "database template '{template_name}' created for {} (was {status:?})",
            short_sha(&ctx.sha)
        );
        if db.kind == DatabaseKind::Mysql {
            let mut admin = mysql::admin(&admin_url)?;
            let from = custom_template_hook.is_none().then_some(dbname);
            mysql::make_template(&mut admin, from, template_name, stamp(ctx))?;
            mysql::grant_role(&mut admin, db, dbname)?;
            return Ok(Some(created));
        }
        let mut admin = postgres::Client::connect(&admin_url, postgres::NoTls)
            .context("failed to connect to Postgres admin database to build template")?;

        if db.role.is_some() {
            ensure_unprivileged_role(&mut admin, db)?;
            let db_admin_url = ctx
                .database_admin_url_for_db(&self.config, dbname)?
                .context("no address for the admin of the database")?;
            let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls)
                .with_context(|| {
                    format!("failed to connect to database '{dbname}' for role grants")
                })?;
            grant_role_on_database(&mut db_admin, db)?;
            let _ = db_admin.close();
        }

        if custom_template_hook.is_none() {
            // Ensure no lingering sessions remain attached to the source database
            // before taking the template snapshot (`CREATE DATABASE ... TEMPLATE`).
            terminate_db_backends(&mut admin, dbname)?;
            admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {template_name} WITH (FORCE)"
            ))?;
            admin.batch_execute(&format!(
                "CREATE DATABASE {template_name} TEMPLATE {dbname}"
            ))?;
        }
        admin.batch_execute(&format!(
            "COMMENT ON DATABASE {template_name} IS '{}'",
            escape_pg_literal(stamp(ctx))
        ))?;

        Ok(Some(created))
    }

    /// Drops the slot's database, when [`Self::clone_from_template`] will make it again. Until
    /// then a service that is still running can neither read what the run before left there nor
    /// write to what the next one gets.
    pub(super) fn drop_cloned_database(&self, ctx: &SlotContext) -> Result<()> {
        let Some(db) = &self.config.database else {
            return Ok(());
        };
        let (Some(template), Some(dbname)) = (&db.template, &db.database) else {
            return Ok(());
        };
        validate_pg_ident(dbname, "database.database")?;
        let admin_url = ctx.database_admin_url(&self.config)?.ok_or_else(|| {
            anyhow!("database.template requires database.admin_url or database.port")
        })?;
        if db.kind == DatabaseKind::Mysql {
            let to = mysql::Place::of(db, dbname);
            return mysql::empty_clone(&mut mysql::admin(&admin_url)?, template, to);
        }
        postgres::Client::connect(&admin_url, postgres::NoTls)
            .context("failed to connect to Postgres admin database to drop the last clone")?
            .batch_execute(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))?;
        Ok(())
    }

    /// Recreates the slot's target Postgres database from its clean template DB and
    /// guarantees the unprivileged role has schema/table/sequence grants.
    pub fn clone_from_template(&self, ctx: &SlotContext) -> Result<Option<String>> {
        let Some(db) = &self.config.database else {
            return Ok(None);
        };
        let Some(template_name) = &db.template else {
            return Ok(None);
        };
        validate_pg_ident(template_name, "database.template")?;
        let dbname = db
            .database
            .as_deref()
            .ok_or_else(|| anyhow!("database.template requires database.database"))?;
        validate_pg_ident(dbname, "database.database")?;

        let status = self.template_status(ctx)?;
        if status != TemplateStatus::MatchesSha {
            bail!(
                "database template '{template_name}' on slot {} is not at SHA {} ({status:?})",
                ctx.slot,
                short_sha(&ctx.sha)
            );
        }

        let admin_url = ctx.database_admin_url(&self.config)?.ok_or_else(|| {
            anyhow!("database.template requires database.admin_url or database.port")
        })?;
        let cloned = format!(
            "{dbname} cloned from {template_name} ({})",
            short_sha(&ctx.sha)
        );
        if db.kind == DatabaseKind::Mysql {
            let mut admin = mysql::admin(&admin_url)?;
            mysql::clone_template(&mut admin, template_name, mysql::Place::of(db, dbname))?;
            mysql::grant_role(&mut admin, db, dbname)?;
            return Ok(Some(cloned));
        }
        let mut admin = postgres::Client::connect(&admin_url, postgres::NoTls)
            .context("failed to connect to Postgres admin database for template clone")?;

        if db.role.is_some() {
            ensure_unprivileged_role(&mut admin, db)?;
        }

        // Separate batch_execute calls: DROP DATABASE / CREATE DATABASE cannot run inside
        // an implicit multi-statement transaction block.
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))?;
        admin.batch_execute(&format!(
            "CREATE DATABASE {dbname} TEMPLATE {template_name}"
        ))?;

        if db.role.is_some() {
            let db_admin_url = ctx
                .database_admin_url_for_db(&self.config, dbname)?
                .context("no address for the admin of the database")?;
            let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls)
                .with_context(|| {
                    format!("failed to connect to cloned database '{dbname}' for role grants")
                })?;
            grant_role_on_database(&mut db_admin, db)?;
        }

        Ok(Some(cloned))
    }
}

fn terminate_db_backends(admin: &mut postgres::Client, dbname: &str) -> Result<()> {
    validate_pg_ident(dbname, "database.database")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = admin.execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
            &[&dbname],
        )?;
        let active: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
                &[&dbname],
            )?
            .get(0);
        if active == 0 || Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn ensure_unprivileged_role(admin: &mut postgres::Client, db: &DatabaseConfig) -> Result<()> {
    let Some(role) = &db.role else {
        return Ok(());
    };
    validate_pg_ident(&role.name, "database.role.name")?;
    let name = &role.name;
    let pw = escape_pg_literal(&role.password);
    let sql = format!(
        "DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{name}') THEN
    CREATE ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
      PASSWORD '{pw}';
  ELSE
    ALTER ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
      PASSWORD '{pw}';
  END IF;
END $$"
    );
    admin
        .batch_execute(&sql)
        .with_context(|| format!("failed to provision unprivileged Postgres role '{name}'"))
}

fn grant_role_on_database(db_admin: &mut postgres::Client, db: &DatabaseConfig) -> Result<()> {
    let Some(role) = &db.role else {
        return Ok(());
    };
    validate_pg_ident(&role.name, "database.role.name")?;
    validate_pg_ident(&db.schema, "database.schema")?;
    let name = &role.name;
    let schema = &db.schema;
    let sql = format!(
        "GRANT USAGE ON SCHEMA {schema} TO {name};
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {name};
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schema} TO {name};
ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {name};
ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
  GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {name};"
    );
    db_admin
        .batch_execute(&sql)
        .with_context(|| format!("failed to grant schema '{schema}' permissions to role '{name}'"))
}
