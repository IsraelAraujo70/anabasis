//! MySQL (`database.kind: mysql`): its address, the session anabasis opens, and how a row becomes
//! JSON. Cloning a clean database for each run is in `lifecycle/mysql.rs`.
//!
//! A `mysql://` address is what tells the two databases apart after the configuration was read.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mysql::consts::{CapabilityFlags, ColumnType};
use mysql::prelude::Queryable;
use mysql::{Column, Conn, OptsBuilder, Params, Row, Value as Sql};
use serde_json::{Map, Value};

pub use anabasis_core::mysql_url::{NEEDS_ADMIN, NotAReading, is_mysql, parse_url, url_of};

/// The character set of a column that holds bytes and not text.
const BINARY: u16 = 63;

/// Longest wait for a table lock (MyISAM, `LOCK TABLES`, `ALTER TABLE`), which by default is a
/// year. InnoDB gives up on a row after this many seconds too.
const LOCK_WAIT_S: u32 = 50;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// What is said of a connection that stays after a KILL, until the server starts again.
pub const KEPT_CONNECTION: &str = "MySQL 5.7 has this defect";

/// Opens a connection that says and reads the same on every server:
///
/// - text comes and goes in `utf8mb4`, whatever the character set of each column;
/// - a value that does not fit is an error, and not a truncated value;
/// - `0000-00-00` can be read, compared and written.
pub fn connect(url: &str, timeout: Option<Duration>) -> Result<Conn> {
    let opts = OptsBuilder::from_opts(parse_url(url)?)
        // The socket that the server names may be of another server, on this machine.
        .prefer_socket(false)
        .tcp_connect_timeout(Some(CONNECT_TIMEOUT))
        .read_timeout(timeout)
        // An UPDATE says how many rows it found, as in Postgres, and not how many it changed.
        .additional_capabilities(CapabilityFlags::CLIENT_FOUND_ROWS);
    // Without its type, so that it is never taken for a mistake of the spec.
    let failed = |e: mysql::Error| anyhow!("failed to connect to the MySQL database: {e}");
    let mut conn = Conn::new(opts).map_err(failed)?;
    let (version, mode): (String, String) = conn
        .query_first("SELECT @@version, @@SESSION.sql_mode")
        .map_err(failed)?
        .unwrap_or_default();
    if version.contains("MariaDB") {
        bail!(
            "the server is MariaDB ({version}), which anabasis does not support: use MySQL 5.7 or later"
        );
    }
    if conn.server_version() < (5, 7, 0) {
        bail!("the server is MySQL {version}, and anabasis needs 5.7 or later");
    }
    let mode = mode
        .split(',')
        .filter(|m| {
            !m.is_empty() && !["NO_ZERO_DATE", "NO_ZERO_IN_DATE", "TRADITIONAL"].contains(m)
        })
        .chain(["STRICT_ALL_TABLES"])
        .collect::<Vec<_>>()
        .join(",");
    conn.query_drop("SET NAMES utf8mb4").map_err(failed)?;
    conn.query_drop(format!(
        "SET SESSION sql_mode = '{mode}', SESSION lock_wait_timeout = {LOCK_WAIT_S}"
    ))
    .map_err(failed)?;
    Ok(conn)
}

/// Runs a script of any number of statements in one transaction.
pub fn run_script(url: &str, sql: &str) -> Result<()> {
    let mut conn = connect(url, None)?;
    conn.query_drop("START TRANSACTION")?;
    match run_all(&mut conn, sql) {
        Ok(()) => Ok(conn.query_drop("COMMIT")?),
        Err(e) => Err(undo(&mut conn, e)),
    }
}

/// Every statement of `sql`. `query_drop` does not say when one after the first fails.
pub fn run_all(conn: &mut Conn, sql: &str) -> mysql::Result<()> {
    let mut result = conn.query_iter(sql)?;
    while let Some(set) = result.iter() {
        for row in set {
            row?;
        }
    }
    Ok(())
}

/// One statement that changes something, and how many rows it did.
pub fn write(
    url: &str,
    statement: &str,
    given: &[String],
    within: Option<Duration>,
) -> Result<u64> {
    let mut conn = connect(url, within)?;
    conn.query_drop("START TRANSACTION")?;
    let started = Instant::now();
    let done = (|| {
        let mut result = conn.exec_iter(statement, params(given))?;
        let rows = result.affected_rows();
        while let Some(set) = result.iter() {
            for row in set {
                row?;
            }
        }
        Ok(rows)
    })();
    match done {
        Ok(rows) => {
            conn.query_drop("COMMIT")?;
            Ok(rows)
        }
        // The error is of the socket, and the client says it in more than one way.
        Err(e)
            if !matches!(e, mysql::Error::MySqlError(_))
                && within.is_some_and(|w| started.elapsed() >= w) =>
        {
            // The server goes on with a statement whose client went away.
            let id = conn.connection_id();
            match connect(url, None)?.query_drop(format!("KILL {id}")) {
                // It ended meanwhile, and was taken back with its connection.
                Err(mysql::Error::MySqlError(e)) if e.code == 1094 => {}
                done => done.context("the statement took too long, and could not be stopped")?,
            }
            bail!(
                "the statement did not end in {} s, and was stopped",
                within.unwrap_or_default().as_secs_f32()
            )
        }
        Err(e) => Err(undo(&mut conn, e)),
    }
}

/// Takes back what was done before `error`, and says so when some of it cannot be.
fn undo(conn: &mut Conn, error: mysql::Error) -> anyhow::Error {
    let error = anyhow::Error::from(error);
    // The only thing a ROLLBACK warns of (1196).
    match conn.query_drop("ROLLBACK") {
        Ok(()) if conn.warnings() > 0 => error.context(
            "some of what it wrote stays in the database, in a table without transactions (MyISAM)",
        ),
        _ => error,
    }
}

/// The rows of one query, as a JSON array.
pub fn query(url: &str, sql: &str, given: &[String]) -> Result<Value> {
    let mut conn = connect(url, None)?;
    // Also for what a function called by the query does, and for tables without transactions.
    conn.query_drop("SET SESSION TRANSACTION READ ONLY")?;
    Ok(Value::Array(read(&mut conn, sql, given)?))
}

/// A statement that finds at most one row, the name of that row in the answer, and the ids it
/// takes as `?`.
#[derive(Debug, Clone, Copy)]
pub struct Reading<'a> {
    pub name: &'a str,
    pub query: &'a str,
    pub ids: &'a [String],
}

/// The row of each of these, or null, all of the same moment when the tables have transactions.
pub fn query_each(url: &str, selects: &[Reading<'_>]) -> Result<Value> {
    let mut conn = connect(url, None)?;
    conn.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")?;
    let mut all = Map::new();
    for select in selects {
        let mut rows = read(&mut conn, select.query, select.ids)?;
        if rows.len() > 1 {
            return Err(anyhow!(NotAReading(format!(
                "{} rows came where one was expected, from: {}",
                rows.len(),
                select.query
            ))));
        }
        all.insert(select.name.to_string(), rows.pop().unwrap_or(Value::Null));
    }
    Ok(Value::Array(vec![Value::Object(all)]))
}

/// What a query begins with.
const QUERIES: [&str; 9] = [
    "SELECT", "WITH", "(", "SHOW", "TABLE", "VALUES", "EXPLAIN", "DESCRIBE", "DESC",
];

fn read(conn: &mut Conn, sql: &str, given: &[String]) -> Result<Vec<Value>> {
    // The session only reads, but a procedure may begin a transaction that writes, and `SET GLOBAL`
    // or `KILL` need none.
    let word = crate::spec::first_mysql_word(sql).to_uppercase();
    if !QUERIES.contains(&word.as_str()) {
        bail!(NotAReading(format!(
            "it begins with `{word}`, and only a query can be read ({}): what writes goes in `sql_write`",
            QUERIES.join(", ")
        )));
    }
    let mut result = conn.exec_iter(sql, params(given))?;
    let Some(rows) = result.iter() else {
        return Ok(Vec::new());
    };
    let columns: Vec<Column> = rows.columns().as_ref().to_vec();
    if columns.is_empty() {
        // An error that came late is worth more than the lack of rows.
        for row in rows {
            row?;
        }
        bail!(NotAReading(
            "it is not a query: it gives no rows back, not even zero".into()
        ));
    }
    for (i, c) in columns.iter().enumerate() {
        if columns[..i].iter().any(|b| b.name_ref() == c.name_ref()) {
            bail!(NotAReading(format!(
                "two columns are called '{}', and only one of them could be read: name one with AS",
                c.name_str()
            )));
        }
    }
    let mut out = Vec::new();
    for row in rows {
        out.push(json_of(&columns, row?)?);
    }
    Ok(out)
}

fn params(given: &[String]) -> Params {
    match given {
        [] => Params::Empty,
        all => Params::Positional(all.iter().map(|t| Sql::from(t.as_str())).collect()),
    }
}

fn json_of(columns: &[Column], row: Row) -> Result<Value> {
    let mut out = Map::new();
    for (column, value) in columns.iter().zip(row.unwrap()) {
        let name = column.name_str().into_owned();
        let value = cell(column, value).with_context(|| format!("column '{name}'"))?;
        out.insert(name, value);
    }
    Ok(Value::Object(out))
}

/// One value, without losing any of it. A number that JSON cannot hold exactly is a text.
fn cell(column: &Column, value: Sql) -> Result<Value> {
    use ColumnType::*;
    let kind = column.column_type();
    let bytes = match value {
        Sql::NULL => return Ok(Value::Null),
        Sql::Int(n) => return Ok(n.into()),
        Sql::UInt(n) => return Ok(n.into()),
        // By way of its text, which is the shortest that means the same: 0.1, not 0.10000000149.
        Sql::Float(n) => return Ok(float(n.to_string().parse()?)),
        Sql::Double(n) => return Ok(float(n)),
        Sql::Date(year, month, day, h, m, s, micro) => {
            let mut text = format!("{year:04}-{month:02}-{day:02}");
            if kind != MYSQL_TYPE_DATE {
                let _ = write!(text, " {h:02}:{m:02}:{s:02}");
                push_fraction(&mut text, micro, column.decimals());
            }
            return Ok(text.into());
        }
        Sql::Time(negative, days, h, m, s, micro) => {
            let hours = days * 24 + u32::from(h);
            let sign = if negative { "-" } else { "" };
            let mut text = format!("{sign}{hours:02}:{m:02}:{s:02}");
            push_fraction(&mut text, micro, column.decimals());
            return Ok(text.into());
        }
        Sql::Bytes(bytes) => bytes,
    };
    Ok(match kind {
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => {
            let text = String::from_utf8(bytes)?;
            // `sum` and `count` of whole numbers are decimals to MySQL.
            match text.parse::<i64>() {
                Ok(n) => n.into(),
                Err(_) => text.into(),
            }
        }
        MYSQL_TYPE_BIT => {
            let bits = bytes.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
            bits.into()
        }
        MYSQL_TYPE_JSON => serde_json::from_slice(&bytes)?,
        _ if kind == MYSQL_TYPE_GEOMETRY || column.character_set() == BINARY => {
            let mut hex = String::from("0x");
            for b in bytes {
                let _ = write!(hex, "{b:02X}");
            }
            hex.into()
        }
        _ => String::from_utf8(bytes)?.into(),
    })
}

/// 3.0 is 3, as in the JSON that Postgres makes.
fn float(n: f64) -> Value {
    match n.fract() == 0.0 && n.abs() < 9e15 {
        true => (n as i64).into(),
        false => n.into(),
    }
}

/// As many digits as the column has, as every client of MySQL shows it.
fn push_fraction(text: &mut String, micro: u32, digits: u8) {
    let digits = match digits {
        0 if micro == 0 => return,
        1..=6 => usize::from(digits),
        // The type does not say how many.
        _ if micro == 0 => return,
        _ => 6,
    };
    let _ = write!(text, ".{}", &format!("{micro:06}")[..digits]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_that_takes_too_long_is_stopped_in_the_server_too() {
        let Some((admin, _alone)) = crate::live_env::require_mysql_admin_url("mysql_db") else {
            return;
        };
        let url = format!("{}/mysql", admin.trim_end_matches('/'));
        let mark = format!("too-long-{}", std::process::id());
        let slow = format!("DO SLEEP(20), '{mark}'");
        let started = std::time::Instant::now();
        let why = write(&url, &slow, &[], Some(Duration::from_secs(1))).unwrap_err();
        assert!(why.to_string().contains("was stopped"), "{why:#}");
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(500));
        let running: Option<u64> = connect(&url, None)
            .unwrap()
            .exec_first(
                "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                 WHERE INFO LIKE ? AND ID <> CONNECTION_ID()",
                (format!("%{mark}%"),),
            )
            .unwrap();
        assert_eq!(running, Some(0));
    }

    #[test]
    fn a_value_keeps_all_its_digits() {
        let of = |kind, decimals: u8, charset: u16, value| {
            let column = Column::new(kind)
                .with_decimals(decimals)
                .with_character_set(charset);
            cell(&column, value).unwrap().to_string()
        };
        let text = |s: &str| Sql::Bytes(s.as_bytes().to_vec());
        use ColumnType::*;
        let money = "99999999999999.99";
        assert_eq!(
            of(MYSQL_TYPE_NEWDECIMAL, 2, 63, text(money)),
            format!("\"{money}\"")
        );
        assert_eq!(of(MYSQL_TYPE_NEWDECIMAL, 2, 63, text("10.10")), "\"10.10\"");
        assert_eq!(of(MYSQL_TYPE_NEWDECIMAL, 0, 63, text("7")), "7");
        assert_eq!(of(MYSQL_TYPE_FLOAT, 31, 63, Sql::Float(0.1)), "0.1");
        assert_eq!(of(MYSQL_TYPE_DOUBLE, 31, 63, Sql::Double(3.0)), "3");
        assert_eq!(of(MYSQL_TYPE_BIT, 0, 63, Sql::Bytes(vec![1, 2])), "258");
        assert_eq!(
            of(MYSQL_TYPE_BLOB, 0, 63, Sql::Bytes(vec![0, 255])),
            "\"0x00FF\""
        );
        assert_eq!(of(MYSQL_TYPE_BLOB, 0, 45, text("é")), "\"é\"");
        let zero = Sql::Date(0, 0, 0, 0, 0, 0, 0);
        assert_eq!(of(MYSQL_TYPE_DATE, 0, 63, zero.clone()), "\"0000-00-00\"");
        assert_eq!(
            of(MYSQL_TYPE_DATETIME, 0, 63, zero),
            "\"0000-00-00 00:00:00\""
        );
        let at = Sql::Date(2024, 2, 29, 1, 2, 3, 120_000);
        assert_eq!(
            of(MYSQL_TYPE_TIMESTAMP, 3, 63, at),
            "\"2024-02-29 01:02:03.120\""
        );
        let long = Sql::Time(true, 34, 22, 59, 59, 0);
        assert_eq!(of(MYSQL_TYPE_TIME, 0, 63, long), "\"-838:59:59\"");
    }
}
