//! The clean database of each run in MySQL, which has no `CREATE DATABASE ... TEMPLATE`: the
//! server copies every object of one database into another, or only the rows when the rest did not
//! change, and a table in the template says of which commit it is.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mysql::Conn;
use mysql::prelude::Queryable;

use crate::config::DatabaseConfig;
use crate::mysql_db;
use crate::redact;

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
    // Nobody replicates it, and the log costs a write to the disk for each table. It takes a
    // privilege that the user may not have.
    let _ = conn.query_drop("SET SESSION sql_log_bin = 0");
    // 8.0 answers the next AUTO_INCREMENT of a table as it was up to a day ago. 5.7 has no such
    // variable, and always answers the one of now.
    let _ = conn.query_drop("SET SESSION information_schema_stats_expiry = 0");
    Ok(conn)
}

/// A database to put back, and the role of the project, which reaches no other one.
#[derive(Clone, Copy)]
pub(super) struct Place<'a> {
    database: &'a str,
    role: Option<&'a str>,
}

impl<'a> Place<'a> {
    pub(super) fn of(db: &'a DatabaseConfig, database: &'a str) -> Self {
        let role = db.role.as_ref().map(|role| role.name.as_str());
        Self { database, role }
    }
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
        Some(from) => {
            let shape = Shape::of(conn, from)?
                .ok_or_else(|| anyhow!("there is no database '{from}' to make a template of"))?;
            let role = None;
            create_copy(
                conn,
                &shape,
                Place {
                    database: template,
                    role,
                },
            )?;
        }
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

/// Puts the database back as the template has it. When only rows changed since the last time, only
/// rows are put back, in one transaction, which is many times faster than new tables.
pub(super) fn clone_template(conn: &mut Conn, template: &str, to: Place<'_>) -> Result<()> {
    let clean = Shape::of(conn, template)?
        .ok_or_else(|| anyhow!("there is no database '{template}' to copy"))?;
    clean.check_leaves_its_name_out()?;
    // What they still hold would keep even the definitions from being read.
    close_connections(conn, to)?;
    match Shape::of(conn, to.database)? {
        Some(now) if now.is_like(&clean) => refill(conn, &now, Some(&clean), to),
        _ => create_copy(conn, &clean, to),
    }
}

/// Takes every row out of the database until [`clone_template`] fills it again, or drops it when
/// its tables are not those of the template.
pub(super) fn empty_clone(conn: &mut Conn, template: &str, to: Place<'_>) -> Result<()> {
    let clean = Shape::of(conn, template)?;
    close_connections(conn, to)?;
    match (Shape::of(conn, to.database)?, clean) {
        (Some(now), Some(clean)) if now.is_like(&clean) => refill(conn, &now, None, to),
        _ => drop_database(conn, to),
    }
}

/// Drops a database, and first closes whatever a service still has open in it.
fn drop_database(conn: &mut Conn, place: Place<'_>) -> Result<()> {
    close_connections(conn, place)?;
    let name = place.database;
    conn.query_drop(format!("DROP DATABASE IF EXISTS `{name}`"))
        .with_context(|| format!("failed to drop the database '{name}'"))
}

/// A connection that was in a database in every look since the first of these.
struct Seen {
    /// `Sleep`, `Query`, `Killed`...
    command: String,
    /// What it runs, which is nothing when it is at rest.
    statement: String,
    /// Since when it does that.
    since: Instant,
    /// It was at rest there in some look.
    rested: bool,
}

/// Closes what the services have open in a database.
///
/// Where the server says that a connection is cannot be trusted while it runs something: 5.7 says
/// that whoever reads the triggers of the server is in each database in turn, and that may be
/// another project. So a connection is closed when there is no doubt: it is of the role, which can
/// be nowhere else, or it was seen there at rest and has not left. In two looks, because the place
/// and the statement that the server tells may be of two instants. Any other has to stay there with
/// one statement for `HELD`. What is still there after `LEAVES` is an error, and not something to go
/// on with.
fn close_connections(conn: &mut Conn, place: Place<'_>) -> Result<()> {
    const HELD: Duration = Duration::from_secs(2);
    const LEAVES: Duration = Duration::from_secs(8);
    const CUT_OFF: Duration = Duration::from_millis(200);
    let own = u64::from(conn.connection_id());
    let began = Instant::now();
    let mut before: BTreeMap<u64, Seen> = BTreeMap::new();
    // Who comes later finds the database as any service that has just started does.
    let mut first: Option<BTreeSet<u64>> = None;
    loop {
        // Id, User, Host, db, Command, Time, State, Info
        let all: Vec<mysql::Row> = conn.query("SHOW FULL PROCESSLIST")?;
        let mut now = BTreeMap::new();
        for row in &all {
            let Some(id) = row.get::<u64, _>(0).filter(|id| *id != own) else {
                continue;
            };
            // It may name the database in its statements, and be in none.
            let is_role = place.role.is_some() && text(row, 1).as_deref() == place.role;
            let is_there = text(row, 3).is_some_and(|db| db.eq_ignore_ascii_case(place.database));
            if !is_role && !is_there {
                continue;
            }
            let command = text(row, 4).unwrap_or_default();
            let at_rest = command == "Sleep";
            let statement = text(row, 7).filter(|_| !at_rest).unwrap_or_default();
            let last = before.remove(&id);
            let since = (last.as_ref())
                .filter(|seen| seen.command == command && seen.statement == statement)
                .map_or_else(Instant::now, |seen| seen.since);
            let rested = last.as_ref().is_some_and(|seen| seen.rested);
            // The server counts again for each statement, also when its words are the same: one that
            // reads the triggers over and over, through a view, may seem to be always here.
            let is_one =
                matches!(row.get_opt::<i64, _>(5), Some(Ok(s)) if s >= HELD.as_secs() as i64);
            let held = since.elapsed() >= HELD && is_one && !reads_definitions(&statement);
            let is_killed = command == "Killed";
            // In 5.7 a KILL does not always end a connection. When another one comes at that instant
            // and gets the number of its socket, its thread goes on waiting there. Its client is cut
            // off and nothing of it runs, so it only matters when it was in a transaction.
            let is_cut_off = is_killed && statement.is_empty() && since.elapsed() >= CUT_OFF;
            if is_cut_off && matches!(is_in_transaction(conn, id), Ok(false)) {
                continue;
            }
            let closes = last.is_some() && !is_killed && (is_role || rested || held);
            if closes {
                match conn.query_drop(format!("KILL {id}")) {
                    // It ended by itself.
                    Err(mysql::Error::MySqlError(e)) if e.code == 1094 => {}
                    done => done.context("failed to close the connections of the services")?,
                }
            }
            let rested = rested || at_rest;
            let seen = Seen {
                command,
                statement,
                since,
                rested,
            };
            now.insert(id, seen);
        }
        let first = first.get_or_insert_with(|| now.keys().copied().collect());
        first.retain(|id| now.contains_key(id));
        let Some(id) = first.first() else {
            return Ok(());
        };
        if began.elapsed() >= LEAVES {
            let row = all.iter().find(|row| row.get(0) == Some(*id));
            let user = row.and_then(|row| text(row, 1)).unwrap_or_default();
            let database = place.database;
            if now[id].command != "Killed" || !now[id].statement.is_empty() {
                bail!(
                    "connection {id} of the user '{user}' has been in the database '{database}' for {} s and could not be closed, so it is not put back: it runs `{}`. End it, or let the service connect with database.role",
                    LEAVES.as_secs(),
                    redact::one_line(&now[id].statement)
                );
            }
            let is_kept = is_in_transaction(conn, *id).with_context(|| {
                format!(
                    "connection {id} of the user '{user}' was closed, and it is not known whether its transaction ended, so the database '{database}' is not put back"
                )
            })?;
            if is_kept {
                bail!(
                    "connection {id} of the user '{user}' was closed, and MySQL still has its transaction open, with its locks, so the database '{database}' is not put back. MySQL 5.7 has this defect, when another connection comes at the instant of the KILL, and another KILL does not help: restart MySQL"
                );
            }
        }
        before = now;
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the server still has a transaction of a connection, with its locks.
fn is_in_transaction(conn: &mut Conn, id: u64) -> Result<bool> {
    // It answers what it answered before, for as long as it is asked again within 0.1 s.
    std::thread::sleep(Duration::from_millis(150));
    let sql = "SELECT 1 FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = ?";
    Ok(conn.exec_first::<u8, _, _>(sql, (id,))?.is_some())
}

/// Whether a statement reads what the databases have, and not their rows. The server goes through
/// databases of others for it.
fn reads_definitions(sql: &str) -> bool {
    let sql = sql.trim_start().to_ascii_lowercase();
    sql.starts_with("show") || sql.contains("information_schema")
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
#[derive(PartialEq)]
struct Definition {
    what: String,
    sql: String,
    /// `sql_mode` and `collation_connection` that a trigger or a routine keeps for when it runs.
    session: Option<(String, String)>,
}

impl Definition {
    fn create(&self, conn: &mut Conn, to: &str) -> Result<()> {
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
        done.with_context(|| format!("failed to create {} in '{to}'", self.what))
    }
}

struct Table {
    name: String,
    /// Without its next AUTO_INCREMENT.
    made: Definition,
    /// With it.
    whole: Definition,
    next: u64,
    /// Those that take a value, in quotes.
    columns: String,
    /// The rows of a MERGE table are those of other tables.
    has_own_rows: bool,
}

/// Everything that a database has, but its rows.
struct Shape {
    database: String,
    /// The character set and the collation of new tables.
    text: (String, String),
    tables: Vec<Table>,
    views: Vec<Definition>,
    routines: Vec<Definition>,
    /// Their names, in the order in which they run.
    triggers: Vec<(String, Definition)>,
}

impl Shape {
    fn of(conn: &mut Conn, database: &str) -> Result<Option<Self>> {
        let text_of: Option<(String, String)> = conn.exec_first(
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
             FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            (database,),
        )?;
        let Some(text_of) = text_of else {
            return Ok(None);
        };
        refuse_events(conn, database)?;
        // The definitions name their own database only when another one is in use.
        conn.query_drop(format!("USE `{database}`"))?;

        let mut columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // By name, because `*` leaves out the invisible ones, and without the generated ones.
        let every: Vec<(String, String)> = conn.exec(
            "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND COALESCE(GENERATION_EXPRESSION, '') = '' \
             ORDER BY 1, ORDINAL_POSITION",
            (database,),
        )?;
        for (table, column) in every {
            columns.entry(table).or_default().push(quoted(&column));
        }
        let mut shape = Self {
            database: database.to_string(),
            text: text_of,
            tables: Vec::new(),
            views: Vec::new(),
            routines: Vec::new(),
            triggers: Vec::new(),
        };
        let all: Vec<(String, String, Option<String>)> = conn.exec(
            "SELECT TABLE_NAME, TABLE_TYPE, ENGINE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME <> ? ORDER BY 1",
            (database, STAMP),
        )?;
        for (name, kind, engine) in all {
            let row = show(conn, "TABLE", database, &name)?;
            let sql = text(&row, 1).with_context(|| format!("no definition of '{name}'"))?;
            if kind == "VIEW" {
                shape.views.push(Definition {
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
            let whole = Definition {
                what: format!("the table '{name}'"),
                sql: sql.clone(),
                session: None,
            };
            let (sql, next) = without_next(sql);
            shape.tables.push(Table {
                made: Definition {
                    what: format!("the table '{name}'"),
                    sql,
                    session: None,
                },
                whole,
                next,
                columns: columns.remove(&name).unwrap_or_default().join(", "),
                has_own_rows: !engine.eq_ignore_ascii_case("MRG_MYISAM"),
                name,
            });
        }
        let all: Vec<(String, String)> = conn.exec(
            "SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES \
             WHERE ROUTINE_SCHEMA = ? ORDER BY 1, 2",
            (database,),
        )?;
        for (kind, name) in all {
            let routine = program(conn, &kind, database, &name)?;
            shape.routines.push(routine);
        }
        let all: Vec<String> = conn.exec(
            "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? \
             ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
            (database,),
        )?;
        for name in all {
            let trigger = program(conn, "TRIGGER", database, &name)?;
            shape.triggers.push((name, trigger));
        }
        Ok(Some(shape))
    }

    /// Whether only rows, and the next ids, may be different.
    fn is_like(&self, other: &Self) -> bool {
        self.text == other.text
            && (self.tables.iter().map(|t| &t.made)).eq(other.tables.iter().map(|t| &t.made))
            && self.views == other.views
            && self.routines == other.routines
            && self.triggers == other.triggers
    }

    /// What is copied from a template may not name it, or a run would read and change the template.
    fn check_leaves_its_name_out(&self) -> Result<()> {
        let name = format!("{}.", self.database.to_lowercase());
        let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let names_it = |d: &&Definition| {
            let sql = d.sql.replace('`', "").to_lowercase();
            (sql.match_indices(&name)).any(|(at, _)| !sql[..at].ends_with(is_word))
        };
        let tables = self.tables.iter().map(|t| &t.made);
        let mut all = (tables.chain(&self.views))
            .chain(&self.routines)
            .chain(self.triggers.iter().map(|(_, d)| d));
        if let Some(it) = all.find(names_it) {
            bail!(
                "{} names the template itself (`{name}`), so a run would leave its own database: take the name of the database out of its definition",
                it.what
            );
        }
        Ok(())
    }

    /// The rows of each table come from `from`.
    fn copy_rows(&self, conn: &mut Conn, from: &str, to: &str) -> Result<()> {
        for table in self.tables.iter().filter(|t| t.has_own_rows) {
            let (name, columns) = (quoted(&table.name), &table.columns);
            conn.query_drop(format!(
                "INSERT INTO `{to}`.{name} ({columns}) SELECT {columns} FROM `{from}`.{name}"
            ))
            .with_context(|| format!("failed to copy the rows of {} to '{to}'", table.made.what))?;
        }
        Ok(())
    }
}

/// Takes `AUTO_INCREMENT=50` out of the options of a table, which are in the last line that
/// begins with `)`.
fn without_next(mut sql: String) -> (String, u64) {
    const NEXT: &str = " AUTO_INCREMENT=";
    let options = sql.rfind("\n) ").unwrap_or(sql.len());
    // Before any comment, which may say anything.
    let end = (sql[options..].find('\'')).map_or(sql.len(), |at| options + at);
    let Some(at) = sql[options..end].find(NEXT).map(|at| options + at) else {
        return (sql, 1);
    };
    let digits = at + NEXT.len();
    let len = (sql[digits..].bytes())
        .take_while(u8::is_ascii_digit)
        .count();
    let next = sql[digits..digits + len].parse().unwrap_or(1);
    sql.replace_range(at..digits + len, "");
    (sql, next)
}

/// Drops `to` and makes it again with everything that `from` has.
fn create_copy(conn: &mut Conn, from: &Shape, place: Place<'_>) -> Result<()> {
    drop_database(conn, place)?;
    let to = place.database;
    let (charset, collation) = &from.text;
    conn.query_drop(format!(
        "CREATE DATABASE `{to}` CHARACTER SET {charset} COLLATE {collation}"
    ))?;
    conn.query_drop(format!("USE `{to}`"))?;
    for table in &from.tables {
        table.whole.create(conn, to)?;
    }
    conn.query_drop("START TRANSACTION")?;
    from.copy_rows(conn, &from.database, to)?;
    conn.query_drop("COMMIT")?;
    for routine in &from.routines {
        routine.create(conn, to)?;
    }
    // A view may read another one that comes later.
    let mut views: Vec<&Definition> = from.views.iter().collect();
    while !views.is_empty() {
        let before = views.len();
        let mut why = None;
        views.retain(|view| match view.create(conn, to) {
            Ok(()) => false,
            Err(e) => {
                why = Some(e);
                true
            }
        });
        if let Some(why) = why.filter(|_| views.len() == before) {
            return Err(why);
        }
    }
    // After the rows, so that they do not run for each one.
    for (_, trigger) in &from.triggers {
        trigger.create(conn, to)?;
    }
    Ok(())
}

/// Takes the rows of `now` out and puts those of `clean` in. To a service that is still there it
/// happens at once, except in the tables without transactions.
fn refill(conn: &mut Conn, now: &Shape, clean: Option<&Shape>, place: Place<'_>) -> Result<()> {
    close_connections(conn, place)?;
    let to = place.database;
    conn.query_drop(format!("USE `{to}`"))?;
    // They would run for each row.
    for (name, _) in &now.triggers {
        conn.query_drop(format!("DROP TRIGGER {}", quoted(name)))?;
    }
    conn.query_drop("START TRANSACTION")?;
    for table in now.tables.iter().filter(|t| t.has_own_rows) {
        conn.query_drop(format!("DELETE FROM `{to}`.{}", quoted(&table.name)))
            .with_context(|| format!("failed to empty {}", table.made.what))?;
    }
    if let Some(clean) = clean {
        clean.copy_rows(conn, &clean.database, to)?;
    }
    conn.query_drop("COMMIT")?;
    if let Some(clean) = clean {
        // Asked now, because a service may have come back and taken some.
        let all: Vec<(String, Option<u64>)> = conn.exec(
            "SELECT TABLE_NAME, AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
            (to,),
        )?;
        let next: BTreeMap<String, Option<u64>> = all.into_iter().collect();
        for table in &clean.tables {
            if next.get(&table.name).copied().flatten().unwrap_or(1) != table.next {
                conn.query_drop(format!(
                    "ALTER TABLE `{to}`.{} AUTO_INCREMENT = {}",
                    quoted(&table.name),
                    table.next
                ))?;
            }
        }
    }
    for (_, trigger) in &now.triggers {
        trigger.create(conn, to)?;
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
            // One that was created in a script keeps the `;` after it, and its copy does not.
            sql: sql.trim_end_matches([';', ' ', '\n']).to_string(),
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
    let own: Option<String> = conn.query_first("SELECT CURRENT_USER()")?;
    if own.is_some_and(|own| {
        own.rsplit_once('@')
            .is_some_and(|(name, _)| name == role.name)
    }) {
        bail!("database.role is the user of database.admin_url: give the role a user of its own");
    }
    let user = format!("'{}'@'%'", role.name);
    // In a GRANT, the `_` of a name is any character, so `shop_1` would be `shopA1` too. With
    // `partial_revokes` (8.0) it is only itself, and a `\\` would be of the name.
    let literal: Option<(String, String)> =
        conn.query_first("SHOW VARIABLES LIKE 'partial_revokes'")?;
    let only = match literal {
        Some((_, on)) if on == "ON" => database.to_string(),
        _ => database.replace('_', "\\_"),
    };
    let password = role.password.replace('\\', "\\\\").replace('\'', "\\'");
    for sql in [
        format!("CREATE USER IF NOT EXISTS {user} IDENTIFIED BY '{password}'"),
        format!("ALTER USER {user} IDENTIFIED BY '{password}'"),
        // Also what it had in other databases, such as that of another project.
        format!("REVOKE ALL PRIVILEGES, GRANT OPTION FROM {user}"),
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE, EXECUTE, CREATE TEMPORARY TABLES ON `{only}`.* TO {user}"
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

#[cfg(test)]
mod tests {
    use super::*;

    fn at(database: &str) -> Place<'_> {
        let role = None;
        Place { database, role }
    }

    /// What a service that is kept between runs can see while the next one is prepared.
    #[test]
    fn a_kept_service_finds_no_row_until_the_next_run() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let name = format!("t{}_kept", std::process::id());
        let clean = format!("{name}_clean");
        let mut conn = admin(&url).unwrap();
        mysql_db::run_all(
            &mut conn,
            &format!(
                "DROP DATABASE IF EXISTS {name}; DROP DATABASE IF EXISTS {clean}; \
                 CREATE DATABASE {clean}; USE {clean}; \
                 CREATE TABLE outbox (id INT AUTO_INCREMENT PRIMARY KEY) ENGINE=InnoDB; \
                 CREATE TABLE seen (id INT) ENGINE=MyISAM; \
                 CREATE TRIGGER t AFTER DELETE ON outbox FOR EACH ROW INSERT INTO seen VALUES (1); \
                 INSERT INTO outbox VALUES (1), (2)"
            ),
        )
        .unwrap();
        let count = |conn: &mut Conn| -> (u64, u64) {
            let of =
                format!("(SELECT COUNT(*) FROM {name}.outbox), (SELECT COUNT(*) FROM {name}.seen)");
            conn.query_first(format!("SELECT {of}")).unwrap().unwrap()
        };
        clone_template(&mut conn, &clean, at(&name)).unwrap();
        assert_eq!(count(&mut conn), (2, 0));
        conn.query_drop(format!("INSERT INTO {name}.outbox VALUES (3)"))
            .unwrap();
        empty_clone(&mut conn, &clean, at(&name)).unwrap();
        assert_eq!(count(&mut conn), (0, 0));
        // What it writes meanwhile is not of the next run.
        conn.query_drop(format!("INSERT INTO {name}.outbox VALUES (9)"))
            .unwrap();
        clone_template(&mut conn, &clean, at(&name)).unwrap();
        assert_eq!(count(&mut conn), (2, 0));
        // Its tables are not those of the template any more.
        conn.query_drop(format!("ALTER TABLE {name}.outbox ADD a INT"))
            .unwrap();
        empty_clone(&mut conn, &clean, at(&name)).unwrap();
        assert!(Shape::of(&mut conn, &name).unwrap().is_none());
        mysql_db::run_all(&mut conn, &format!("DROP DATABASE {clean}")).unwrap();
    }

    /// To read the triggers of the server, 5.7 goes through every database, and says that the
    /// connection is in each one meanwhile. A view, a procedure or a function hides what it reads.
    #[test]
    fn only_who_is_in_the_database_is_closed() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let name = format!("t{}_closed", std::process::id());
        let mut conn = admin(&url).unwrap();
        let mut sql = format!(
            "CREATE DATABASE {name}_other; USE {name}_other; \
             CREATE VIEW v AS SELECT COUNT(*) AS n FROM information_schema.TRIGGERS; \
             CREATE PROCEDURE p() SELECT COUNT(*) FROM information_schema.TRIGGERS; \
             CREATE FUNCTION f() RETURNS INT READS SQL DATA \
               RETURN (SELECT COUNT(*) FROM information_schema.TRIGGERS); \
             CREATE DATABASE {name}; USE {name};"
        );
        for i in 0..20 {
            sql += &format!(
                "CREATE TABLE a{i} (id INT); \
                 CREATE TRIGGER t{i} AFTER INSERT ON a{i} FOR EACH ROW SET @a = 1;"
            );
        }
        mysql_db::run_all(&mut conn, &sql).unwrap();
        let service = || {
            let mut service = mysql_db::connect(&url, None).unwrap();
            service.query_drop(format!("USE {name}")).unwrap();
            service
        };
        let done = std::sync::atomic::AtomicBool::new(false);
        let is_done = || done.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|scope| {
            let reads = [
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS",
                "SELECT COUNT(*) FROM information_schema.TRIGGERS t \
                 JOIN information_schema.TABLES a ON a.TABLE_NAME = t.EVENT_OBJECT_TABLE",
                "SELECT n FROM v",
                "CALL p()",
                "SELECT f()",
            ];
            let elsewhere = reads.map(|sql| {
                let (url, name, is_done) = (&url, &name, &is_done);
                scope.spawn(move || {
                    let mut other = mysql_db::connect(url, None).unwrap();
                    other.query_drop(format!("USE {name}_other")).unwrap();
                    while !is_done() {
                        mysql_db::run_all(&mut other, sql).map_err(|e| format!("{sql}: {e}"))?;
                    }
                    Ok::<_, String>(())
                })
            });
            for _ in 0..100 {
                let mut idle = service();
                let mut holds = service();
                mysql_db::run_all(&mut holds, "START TRANSACTION; INSERT INTO a0 VALUES (1)")
                    .unwrap();
                close_connections(&mut conn, at(&name)).unwrap();
                for service in [&mut idle, &mut holds] {
                    assert!(service.query_drop("INSERT INTO a0 VALUES (1)").is_err());
                }
            }
            // One that never stops, with another statement each time.
            let mut stream = service();
            let stream = scope.spawn(move || {
                for i in 0.. {
                    stream.query_drop(format!("DO SLEEP(0.01), {i}"))?;
                }
                Ok::<_, mysql::Error>(())
            });
            std::thread::sleep(Duration::from_millis(50));
            close_connections(&mut conn, at(&name)).unwrap();
            assert!(stream.join().unwrap().is_err());
            // In the middle of a statement, once it is sure that it stays.
            let mut slow = service();
            let slow = scope.spawn(move || slow.query_drop("DO SLEEP(30)"));
            std::thread::sleep(Duration::from_millis(100));
            let started = Instant::now();
            close_connections(&mut conn, at(&name)).unwrap();
            assert!(slow.join().unwrap().is_err());
            assert!(started.elapsed() < Duration::from_secs(5));
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            for other in elsewhere {
                other.join().unwrap().expect("it was never in the database");
            }
        });
        let left: Option<u64> = conn
            .query_first(format!("SELECT COUNT(*) FROM {name}.a0"))
            .unwrap();
        assert_eq!(left, Some(0));
        let drop = format!("DROP DATABASE {name}; DROP DATABASE {name}_other");
        mysql_db::run_all(&mut conn, &drop).unwrap();
    }

    #[test]
    fn a_database_is_not_put_back_with_someone_at_work_in_it() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let name = format!("t{}_work", std::process::id());
        let mut conn = admin(&url).unwrap();
        let sql = format!("CREATE DATABASE {name}; CREATE TABLE {name}.a (id INT)");
        mysql_db::run_all(&mut conn, &sql).unwrap();
        let mut busy = mysql_db::connect(&url, None).unwrap();
        busy.query_drop(format!("USE {name}")).unwrap();
        let id = busy.connection_id();
        // It may be of anyone, so it is not closed.
        let reads = "SELECT SLEEP(20) FROM information_schema.SCHEMATA LIMIT 1";
        let busy = std::thread::spawn(move || busy.query_drop(reads));
        std::thread::sleep(Duration::from_millis(200));
        let why = close_connections(&mut conn, at(&name)).unwrap_err();
        let why = why.to_string();
        assert!(
            why.contains(&format!("connection {id} of the user 'root'")),
            "{why}"
        );
        assert!(why.contains("SELECT SLEEP(20)"), "{why}");
        conn.query_drop(format!("KILL {id}")).unwrap();
        assert!(busy.join().unwrap().is_err());
        mysql_db::run_all(&mut conn, &format!("DROP DATABASE {name}")).unwrap();
    }

    /// A database of one table with a row, its clone, and a connection that does not wait long.
    fn cloned(url: &str, test: &str) -> (Conn, String, String) {
        let name = format!("t{}_{test}", std::process::id());
        let clean = format!("{name}_clean");
        let mut conn = admin(url).unwrap();
        let sql = format!(
            "CREATE DATABASE {clean}; CREATE TABLE {clean}.a (id INT) ENGINE=InnoDB; \
             INSERT INTO {clean}.a VALUES (7); \
             SET SESSION innodb_lock_wait_timeout = 1, SESSION lock_wait_timeout = 1"
        );
        mysql_db::run_all(&mut conn, &sql).unwrap();
        clone_template(&mut conn, &clean, at(&name)).unwrap();
        (conn, name, clean)
    }

    /// With another column the tables are made again, and without it only rows are put back.
    fn change_the_table(conn: &mut Conn, name: &str) {
        let sql = format!("ALTER TABLE {name}.a ADD b INT");
        conn.query_drop(sql).unwrap();
    }

    fn rows(conn: &mut Conn, name: &str) -> Vec<Option<i64>> {
        conn.query(format!("SELECT * FROM {name}.a")).unwrap()
    }

    #[test]
    fn a_lock_that_someone_still_has_is_an_error() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        for (test, all_again) in [("lock_rows", false), ("lock_all", true)] {
            let (mut conn, name, clean) = cloned(&url, test);
            if all_again {
                change_the_table(&mut conn, &name);
            }
            // It is in no database, so nothing tells that it uses this one.
            let mut holder = mysql_db::connect(&url, None).unwrap();
            let write = format!("START TRANSACTION; UPDATE {name}.a SET id = 8");
            mysql_db::run_all(&mut holder, &write).unwrap();
            let why = clone_template(&mut conn, &clean, at(&name)).unwrap_err();
            assert!(format!("{why:#}").contains("Lock wait timeout"), "{why:#}");
            holder.query_drop("ROLLBACK").unwrap();
            // As the next run does.
            let mut conn = admin(&url).unwrap();
            clone_template(&mut conn, &clean, at(&name)).unwrap();
            assert_eq!(rows(&mut conn, &name), [Some(7)]);
            let drop = format!("DROP DATABASE {name}; DROP DATABASE {clean}");
            mysql_db::run_all(&mut conn, &drop).unwrap();
        }
    }

    /// What it wrote is taken back after the KILL, and its locks last until then, whatever the
    /// server shows of it meanwhile.
    #[test]
    fn a_killed_connection_with_a_lock_never_leaves_a_wrong_database() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        for (test, all_again) in [("undo_rows", false), ("undo_all", true)] {
            let (mut conn, name, clean) = cloned(&url, test);
            if all_again {
                change_the_table(&mut conn, &name);
            }
            let columns = if all_again { "id, b" } else { "id" };
            // Enough of them to take longer than the wait for a lock, on any machine.
            let still_had_it = (18..=21).any(|doubled| {
                let mut holder = mysql_db::connect(&url, None).unwrap();
                let id = holder.connection_id();
                let more = format!("INSERT INTO a ({columns}) SELECT {columns} FROM a;");
                let write = format!("USE {name}; START TRANSACTION; {}", more.repeat(doubled));
                mysql_db::run_all(&mut holder, &write).unwrap();
                conn.query_drop(format!("KILL {id}")).unwrap();
                std::thread::sleep(Duration::from_millis(250));
                let shown = conn
                    .query::<mysql::Row, _>("SHOW FULL PROCESSLIST")
                    .unwrap()
                    .into_iter()
                    .find(|row| row.get(0) == Some(u64::from(id)))
                    .map(|row| [4, 6, 7].map(|i| text(&row, i)));
                let put_back = clone_template(&mut conn, &clean, at(&name));
                match &put_back {
                    Ok(()) => assert_eq!(rows(&mut conn, &name), [Some(7)]),
                    Err(e) => {
                        let why = format!("{e:#}");
                        assert!(why.contains("Lock wait timeout"), "{why}");
                        conn = admin(&url).unwrap();
                        // Until it has taken everything back.
                        while clone_template(&mut conn, &clean, at(&name)).is_err() {
                            conn = admin(&url).unwrap();
                        }
                        assert_eq!(rows(&mut conn, &name), [Some(7)]);
                    }
                }
                println!("{test}: 2^{doubled} rows, shown as {shown:?}, {put_back:?}");
                let wait =
                    "SET SESSION innodb_lock_wait_timeout = 1, SESSION lock_wait_timeout = 1";
                conn.query_drop(wait).unwrap();
                if all_again {
                    change_the_table(&mut conn, &name);
                }
                put_back.is_err()
            });
            assert!(still_had_it, "{test}: it never took long enough");
            let drop = format!("DROP DATABASE {name}; DROP DATABASE {clean}");
            mysql_db::run_all(&mut conn, &drop).unwrap();
        }
    }

    #[test]
    fn the_server_says_whether_a_transaction_ended() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let (mut conn, name, clean) = cloned(&url, "trx");
        let mut holder = mysql_db::connect(&url, None).unwrap();
        let id = u64::from(holder.connection_id());
        let write = format!("START TRANSACTION; UPDATE {name}.a SET id = 8");
        mysql_db::run_all(&mut holder, &write).unwrap();
        for _ in 0..3 {
            assert!(is_in_transaction(&mut conn, id).unwrap());
        }
        // Not to know that its locks are gone is not the same as knowing that they are.
        let user = format!("CREATE USER '{name}'@'%' IDENTIFIED BY 'verify-no'");
        conn.query_drop(user).unwrap();
        let (_, server) = url.rsplit_once('@').unwrap();
        let limited = format!("mysql://{name}:verify-no@{server}");
        let mut limited = mysql_db::connect(&limited, None).unwrap();
        let why = is_in_transaction(&mut limited, id).unwrap_err();
        assert!(why.to_string().contains("PROCESS"), "{why}");
        assert!(is_in_transaction(&mut conn, id).unwrap());
        holder.query_drop("ROLLBACK").unwrap();
        assert!(!is_in_transaction(&mut conn, id).unwrap());
        let drop = format!("DROP USER '{name}'@'%'; DROP DATABASE {name}; DROP DATABASE {clean}");
        mysql_db::run_all(&mut conn, &drop).unwrap();
    }

    /// The role reaches nothing else, so it is closed wherever the server says that it is.
    #[test]
    fn whoever_is_of_the_role_is_closed() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let name = format!("t{}_roles", std::process::id());
        let port = mysql_db::parse_url(&url).unwrap().get_tcp_port();
        let db: DatabaseConfig = serde_yaml::from_str(&format!(
            "{{ kind: mysql, port: {port}, database: {name}, role: {{ name: {name}, password: verify-r }} }}"
        ))
        .unwrap();
        let mut conn = admin(&url).unwrap();
        let sql = format!("CREATE DATABASE {name}; CREATE TABLE {name}.a (id INT)");
        mysql_db::run_all(&mut conn, &sql).unwrap();
        grant_role(&mut conn, &db, &name).unwrap();
        let role_url = mysql_db::url_of(&db, port).unwrap();
        let (nowhere, _) = role_url.rsplit_once('/').unwrap();
        let started = Instant::now();
        let services = [
            "SELECT 1",
            "DO SLEEP(30)",
            "SELECT SLEEP(30) FROM information_schema.SCHEMATA LIMIT 1",
        ]
        .map(|sql| {
            let mut service = mysql_db::connect(nowhere, None).unwrap();
            std::thread::spawn(move || {
                let _ = service.query_drop(sql);
                std::thread::sleep(Duration::from_secs(2));
                service.query_drop("SELECT 1").is_err()
            })
        });
        std::thread::sleep(Duration::from_millis(200));
        close_connections(&mut conn, Place::of(&db, &name)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        for service in services {
            assert!(service.join().unwrap());
        }
        let drop = format!("DROP DATABASE {name}; DROP USER '{name}'@'%'");
        mysql_db::run_all(&mut conn, &drop).unwrap();
    }

    #[test]
    fn the_role_does_not_reach_a_database_with_almost_the_same_name() {
        let Some((url, _alone)) = crate::live_env::require_mysql_admin_url("lifecycle::mysql")
        else {
            return;
        };
        let pid = std::process::id();
        let (own, other) = (format!("t{pid}_own"), format!("t{pid}Xown"));
        let user = format!("t{pid}_reader");
        let mut conn = admin(&url).unwrap();
        for name in [&own, &other] {
            let sql = format!("CREATE DATABASE {name}; CREATE TABLE {name}.a (id INT)");
            mysql_db::run_all(&mut conn, &sql).unwrap();
        }
        let port = mysql_db::parse_url(&url).unwrap().get_tcp_port();
        let db: DatabaseConfig = serde_yaml::from_str(&format!(
            "{{ kind: mysql, port: {port}, database: {own}, role: {{ name: {user}, password: verify-r }} }}"
        ))
        .unwrap();
        let role_url = mysql_db::url_of(&db, port).unwrap();
        let has_partial = conn.server_version() >= (8, 0, 16);
        let modes = if has_partial {
            &["OFF", "ON"][..]
        } else {
            &["-"]
        };
        for mode in modes {
            if has_partial {
                let set = format!("SET GLOBAL partial_revokes = {mode}");
                conn.query_drop(set).unwrap();
            }
            grant_role(&mut conn, &db, &own).unwrap();
            let read =
                |name: &str| mysql_db::query(&role_url, &format!("SELECT id FROM {name}.a"), &[]);
            let (mine, not_mine) = (read(&own), read(&other));
            mysql_db::run_all(&mut conn, &format!("DROP USER '{user}'@'%'")).unwrap();
            if has_partial {
                conn.query_drop("SET GLOBAL partial_revokes = OFF").unwrap();
            }
            mine.unwrap_or_else(|e| panic!("{mode}: {e:#}"));
            let why = format!("{:#}", not_mine.expect_err(mode));
            assert!(why.contains("denied"), "{mode}: {why}");
        }
        let drop = format!("DROP DATABASE {own}; DROP DATABASE {other}");
        mysql_db::run_all(&mut conn, &drop).unwrap();
    }

    #[test]
    fn the_next_id_is_taken_out_of_the_options_of_the_table() {
        let of = |sql: &str| without_next(sql.to_string());
        let column = "CREATE TABLE `t` (\n  `a` int COMMENT ' AUTO_INCREMENT=7'";
        let made = format!("{column}\n) ENGINE=InnoDB AUTO_INCREMENT=50 DEFAULT CHARSET=latin1");
        let without = format!("{column}\n) ENGINE=InnoDB DEFAULT CHARSET=latin1");
        assert_eq!(of(&made), (without.clone(), 50));
        assert_eq!(of(&without), (without, 1));
        let said = "CREATE TABLE `t` (\n  `a` int\n) ENGINE=InnoDB COMMENT=' AUTO_INCREMENT=9'";
        assert_eq!(of(said), (said.to_string(), 1));
    }
}
