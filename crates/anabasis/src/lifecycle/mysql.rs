//! The clean database of each run in MySQL, which has no `CREATE DATABASE ... TEMPLATE`: the
//! server copies every object of one database into another, and a table in the template says of
//! which commit it is.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mysql::Conn;
use mysql::prelude::Queryable;

use crate::config::DatabaseConfig;
use crate::mysql_db;

use super::database::{TemplateStatus, validate_pg_ident};

/// The table of the template that holds the commit it was made from. It is not copied.
const STAMP: &str = "anabasis_template";

/// The definitions of an old database may have what the mode of a new server refuses.
const COPY_MODE: &str = "NO_AUTO_VALUE_ON_ZERO";

/// A connection for what follows, which is all about definitions.
pub(super) fn admin(url: &str) -> Result<Conn> {
    let mut conn = mysql_db::connect(url, None)?;
    conn.query_drop(format!(
        "SET SESSION sql_mode = '{COPY_MODE}', SESSION foreign_key_checks = 0, \
         SESSION unique_checks = 0, SESSION time_zone = '+00:00'"
    ))?;
    Ok(conn)
}

pub(super) fn template_status(
    conn: &mut Conn,
    template: &str,
    stamp: &str,
) -> Result<TemplateStatus> {
    let there: Option<u8> = conn.exec_first(
        "SELECT 1 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
        (template,),
    )?;
    if there.is_none() {
        return Ok(TemplateStatus::Missing);
    }
    let stamped: Option<u8> = conn.exec_first(
        "SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
        (template, STAMP),
    )?;
    let found: Option<String> = match stamped {
        Some(_) => conn.query_first(format!("SELECT sha FROM `{template}`.`{STAMP}`"))?,
        None => None,
    };
    Ok(TemplateStatus::from_comment(
        Some(found.as_deref().unwrap_or_default()),
        stamp,
    ))
}

/// Makes the template from the database that the migrations left (`from`), or takes the one that
/// `lifecycle.template` made, and stamps it. The stamp comes last, so half a copy has none.
pub(super) fn make_template(
    conn: &mut Conn,
    from: Option<&str>,
    template: &str,
    stamp: &str,
) -> Result<()> {
    match from {
        Some(from) => copy_database(conn, from, template, false)?,
        None if template_status(conn, template, stamp)? == TemplateStatus::Missing => {
            bail!("lifecycle.template did not create the database '{template}'")
        }
        None => {}
    }
    refuse_events(conn, template)?;
    conn.query_drop(format!("DROP TABLE IF EXISTS `{template}`.`{STAMP}`"))?;
    conn.query_drop(format!(
        "CREATE TABLE `{template}`.`{STAMP}` (sha VARCHAR(255) NOT NULL PRIMARY KEY)"
    ))?;
    conn.exec_drop(
        format!("INSERT INTO `{template}`.`{STAMP}` (sha) VALUES (?)"),
        (stamp,),
    )?;
    Ok(())
}

/// Puts the database back as the template has it.
pub(super) fn clone_template(conn: &mut Conn, template: &str, database: &str) -> Result<()> {
    copy_database(conn, template, database, true)
}

/// Drops a database, and first closes whatever a service still has open in it.
pub(super) fn drop_database(conn: &mut Conn, name: &str) -> Result<()> {
    close_connections(conn, name)?;
    conn.query_drop(format!("DROP DATABASE IF EXISTS `{name}`"))
        .with_context(|| format!("failed to drop the database '{name}'"))
}

fn close_connections(conn: &mut Conn, name: &str) -> Result<()> {
    let own = conn.connection_id();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        // Id, User, Host, db, ...
        let all: Vec<mysql::Row> = conn.query("SHOW PROCESSLIST")?;
        let open: Vec<u64> = (all.iter())
            .filter(|row| {
                let db: Option<String> = row.get::<Option<String>, _>(3).flatten();
                db.is_some_and(|db| db.eq_ignore_ascii_case(name))
            })
            .filter_map(|row| row.get::<u64, _>(0))
            .filter(|id| *id != u64::from(own))
            .collect();
        if open.is_empty() || Instant::now() >= until {
            return Ok(());
        }
        for id in open {
            match conn.query_drop(format!("KILL {id}")) {
                // It ended by itself.
                Err(mysql::Error::MySqlError(e)) if e.code == 1094 => {}
                done => done.context("failed to close the connections of the services")?,
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An event changes the data when the clock says, also those of the template.
fn refuse_events(conn: &mut Conn, database: &str) -> Result<()> {
    let events: Vec<String> = conn.exec(
        "SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ? ORDER BY 1",
        (database,),
    )?;
    if !events.is_empty() {
        bail!(
            "the database '{database}' has scheduled events ({}), which would change its data in \
             the middle of a run: end the migrations, or lifecycle.template, with DROP EVENT",
            events.join(", ")
        );
    }
    Ok(())
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Something to create, and what it is, for an error.
struct Definition {
    what: String,
    sql: String,
    /// `sql_mode` and `collation_connection` that a trigger or a routine keeps for when it runs.
    session: Option<(String, String)>,
}

impl Definition {
    fn create(&self, conn: &mut Conn) -> mysql::Result<()> {
        if let Some((mode, collation)) = &self.session {
            conn.exec_drop(
                "SET SESSION sql_mode = ?, SESSION collation_connection = ?",
                (mode, collation),
            )?;
        }
        let done = conn.query_drop(&self.sql);
        if self.session.is_some() {
            conn.query_drop(format!(
                "SET NAMES utf8mb4, SESSION sql_mode = '{COPY_MODE}'"
            ))?;
        }
        done
    }

    fn failed(&self, e: mysql::Error, to: &str) -> anyhow::Error {
        anyhow::Error::from(e).context(format!("failed to create {} in '{to}'", self.what))
    }
}

/// Drops `to` and makes it again with everything that `from` has: tables with their rows and
/// their next AUTO_INCREMENT, foreign keys, views, triggers, procedures and functions.
///
/// What is copied from a template may not name it, or a run would read and change the template.
fn copy_database(conn: &mut Conn, from: &str, to: &str, is_template: bool) -> Result<()> {
    let of: Option<(String, String)> = conn.exec_first(
        "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
         FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
        (from,),
    )?;
    let (charset, collation) =
        of.ok_or_else(|| anyhow!("there is no database '{from}' to copy"))?;
    refuse_events(conn, from)?;

    // The definitions name their own database only when another one is in use.
    conn.query_drop(format!("USE `{from}`"))?;
    let mut tables = Vec::new();
    let mut views = Vec::new();
    let all: Vec<(String, String, Option<String>)> = conn.exec(
        "SELECT TABLE_NAME, TABLE_TYPE, ENGINE FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME <> ? ORDER BY 1",
        (from, STAMP),
    )?;
    for (name, kind, engine) in all {
        let row = show(conn, "TABLE", from, &name)?;
        let sql = text(&row, 1).with_context(|| format!("no definition of '{name}'"))?;
        if kind == "VIEW" {
            views.push(Definition {
                what: format!("the view '{name}'"),
                sql,
                session: None,
            });
            continue;
        }
        let engine = engine.unwrap_or_default();
        if engine.eq_ignore_ascii_case("FEDERATED") {
            bail!(
                "the table '{name}' is FEDERATED: its rows are in another server, so a copy would not be isolated"
            );
        }
        let table = Definition {
            what: format!("the table '{name}'"),
            sql,
            session: None,
        };
        // The rows of a MERGE table are those of other tables.
        tables.push((name, table, !engine.eq_ignore_ascii_case("MRG_MYISAM")));
    }
    let mut columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // By name, because `*` leaves out the invisible ones, and without the generated ones.
    let every: Vec<(String, String)> = conn.exec(
        "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND COALESCE(GENERATION_EXPRESSION, '') = '' ORDER BY 1, ORDINAL_POSITION",
        (from,),
    )?;
    for (table, column) in every {
        columns.entry(table).or_default().push(quoted(&column));
    }

    let mut routines = Vec::new();
    let all: Vec<(String, String)> = conn.exec(
        "SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES \
         WHERE ROUTINE_SCHEMA = ? ORDER BY 1, 2",
        (from,),
    )?;
    for (kind, name) in all {
        routines.push(program(conn, &kind, from, &name)?);
    }
    let mut triggers = Vec::new();
    let all: Vec<String> = conn.exec(
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? \
         ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
        (from,),
    )?;
    for name in all {
        triggers.push(program(conn, "TRIGGER", from, &name)?);
    }

    let names_it = |sql: &str| {
        let sql = sql.replace('`', "").to_lowercase();
        let name = format!("{}.", from.to_lowercase());
        let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        (sql.match_indices(&name)).any(|(at, _)| !sql[..at].ends_with(is_word))
    };
    let tables_of = tables.iter().map(|(_, table, _)| table);
    let mut all = (tables_of.chain(&views).chain(&routines)).chain(&triggers);
    if let Some(it) = all.find(|d| is_template && names_it(&d.sql)) {
        bail!(
            "{} names the template itself (`{from}.`), so a run would leave its own database: take the name of the database out of its definition",
            it.what
        );
    }

    drop_database(conn, to)?;
    conn.query_drop(format!(
        "CREATE DATABASE `{to}` CHARACTER SET {charset} COLLATE {collation}"
    ))?;
    conn.query_drop(format!("USE `{to}`"))?;
    for (_, table, _) in &tables {
        table.create(conn).map_err(|e| table.failed(e, to))?;
    }
    for (name, table, _) in tables.iter().filter(|(.., has_rows)| *has_rows) {
        let columns = columns.get(name).map(|c| c.join(", ")).unwrap_or_default();
        let name = quoted(name);
        conn.query_drop(format!(
            "INSERT INTO `{to}`.{name} ({columns}) SELECT {columns} FROM `{from}`.{name}"
        ))
        .with_context(|| format!("failed to copy the rows of {} to '{to}'", table.what))?;
    }
    for routine in &routines {
        routine.create(conn).map_err(|e| routine.failed(e, to))?;
    }
    // A view may read another one that comes later.
    while !views.is_empty() {
        let before = views.len();
        let mut why = None;
        views.retain(|view| match view.create(conn) {
            Ok(()) => false,
            Err(e) => {
                why = Some(view.failed(e, to));
                true
            }
        });
        if let Some(why) = why.filter(|_| views.len() == before) {
            return Err(why);
        }
    }
    // After the rows, so that they do not run for each one.
    for trigger in &triggers {
        trigger.create(conn).map_err(|e| trigger.failed(e, to))?;
    }
    Ok(())
}

fn show(conn: &mut Conn, kind: &str, database: &str, name: &str) -> Result<mysql::Row> {
    let sql = format!("SHOW CREATE {kind} `{database}`.{}", quoted(name));
    let row = conn.query_first(sql)?;
    row.with_context(|| format!("no definition of '{name}'"))
}

fn text(row: &mysql::Row, i: usize) -> Option<String> {
    row.get::<Option<String>, _>(i).flatten()
}

/// The definition of a trigger, a procedure or a function.
fn program(conn: &mut Conn, kind: &str, database: &str, name: &str) -> Result<Definition> {
    let row = show(conn, kind, database, name)?;
    let what = format!("the {} '{name}'", kind.to_lowercase());
    // Name, sql_mode, definition, character_set_client, collation_connection, ...
    match (text(&row, 1), text(&row, 2), text(&row, 4)) {
        (Some(mode), Some(sql), Some(collation)) => Ok(Definition {
            what,
            sql,
            session: Some((mode, collation)),
        }),
        _ => bail!("the user of database.admin_url may not see the definition of {what}"),
    }
}

/// Gives the role only what a test needs in the database, and nothing in the whole server.
pub(super) fn grant_role(conn: &mut Conn, db: &DatabaseConfig, database: &str) -> Result<()> {
    let Some(role) = &db.role else {
        return Ok(());
    };
    validate_pg_ident(&role.name, "database.role.name")?;
    let user = format!("'{}'@'%'", role.name);
    let password = role.password.replace('\\', "\\\\").replace('\'', "\\'");
    for sql in [
        format!("CREATE USER IF NOT EXISTS {user} IDENTIFIED BY '{password}'"),
        format!("ALTER USER {user} IDENTIFIED BY '{password}'"),
        format!("REVOKE ALL PRIVILEGES ON *.* FROM {user}"),
        format!("REVOKE GRANT OPTION ON *.* FROM {user}"),
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE, EXECUTE, CREATE TEMPORARY TABLES ON `{database}`.* TO {user}"
        ),
    ] {
        conn.query_drop(sql).with_context(|| {
            format!(
                "failed to provision the unprivileged MySQL user '{}'",
                role.name
            )
        })?;
    }
    Ok(())
}
