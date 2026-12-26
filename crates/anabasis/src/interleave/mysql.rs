//! What the proxy has to do for a MySQL: the start of a connection, which packets are a command,
//! where its answer ends, and who waits for whom.
//!
//! Outside a burst every byte passes at once. The one thing that is changed is the greeting of the
//! server, which offers no TLS and no compression through the proxy, and answers in one format.

use std::collections::BTreeMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ::mysql::prelude::Queryable;
use ::mysql::{Conn, Row};
use anyhow::{Context, ensure};
use regex::Regex;

use crate::cause::Cause;
use crate::mysql_db;

use super::burst::{Stop, no_locks};
use super::proxy::{Command, Shared, connect, hold, relay, wait_for_delivery};
use super::wire::normalize_sql;

/// A packet of this length goes on in the next one.
const LONGEST_PACKET: usize = 0xff_ffff;

const COM_QUIT: u8 = 0x01;
const COM_QUERY: u8 = 0x03;
const COM_FIELD_LIST: u8 = 0x04;
const COM_PROCESS_INFO: u8 = 0x0a;
const COM_CHANGE_USER: u8 = 0x11;
const COM_STMT_PREPARE: u8 = 0x16;
const COM_STMT_EXECUTE: u8 = 0x17;
const COM_STMT_SEND_LONG_DATA: u8 = 0x18;
const COM_STMT_CLOSE: u8 = 0x19;
const COM_STMT_FETCH: u8 = 0x1c;
const COM_RESET_CONNECTION: u8 = 0x1f;

const IN_TRANSACTION: u16 = 0x0001;
const MORE_RESULTS: u16 = 0x0008;
const CURSOR_EXISTS: u16 = 0x0040;

/// What may be offered to a client: all that was there before 5.7.5, but compression and TLS. What came
/// after changes how an answer looks, and nobody needs it.
const OFFERED: u32 = 0x00ff_ffff & !(0x20 | 0x800);

const DEADLOCK: u16 = 1213;

/// One packet, with its header and with what goes on in the next ones, exactly as it came.
struct Packet(Vec<u8>);

impl Packet {
    fn read(stream: &mut impl Read) -> io::Result<Self> {
        let mut raw = Vec::new();
        loop {
            let mut header = [0; 4];
            stream.read_exact(&mut header)?;
            let len = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
            let start = raw.len() + header.len();
            raw.extend_from_slice(&header);
            raw.resize(start + len, 0);
            stream.read_exact(&mut raw[start..])?;
            if len < LONGEST_PACKET {
                return Ok(Self(raw));
            }
        }
    }

    /// A command is 0, and what a client answers while it logs in comes after that.
    fn number(&self) -> u8 {
        self.0[3]
    }

    /// Whether it goes on past what `body` gives.
    fn is_long(&self) -> bool {
        self.0.len() > 4 + LONGEST_PACKET
    }

    /// Its last piece has nothing, which is how a file ends.
    fn ends_empty(&self) -> bool {
        self.0.len() % (4 + LONGEST_PACKET) == 4
    }

    /// Its start, when it is a long one.
    fn body(&self) -> &[u8] {
        &self.0[4..self.0.len().min(4 + LONGEST_PACKET)]
    }
}

fn le_u16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?))
}

fn le_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// What follows an integer of variable length.
fn after_integer(bytes: &[u8]) -> Option<&[u8]> {
    let len = match bytes.first()? {
        0xfc => 3,
        0xfd => 4,
        0xfe => 9,
        _ => 1,
    };
    bytes.get(len..)
}

/// Takes out of the greeting what the proxy does not offer, and gives the id of the connection.
/// `None` when it is no greeting, as when the server has too many connections.
fn tame_greeting(packet: &mut Packet) -> Option<u32> {
    let body = &mut packet.0[4..];
    if body.first() != Some(&10) {
        return None;
    }
    let version_end = body.iter().position(|b| *b == 0)?;
    let id = le_u32(&body[version_end + 1..])?;
    // The id, 8 bytes of the challenge and a zero come before the lower half. One byte of
    // character set and two of status come before the upper one.
    let lower = version_end + 1 + 4 + 8 + 1;
    for (at, half) in [(lower, OFFERED), (lower + 5, OFFERED >> 16)] {
        let has = le_u16(body.get(at..)?)?;
        body[at..at + 2].copy_from_slice(&(has & half as u16).to_le_bytes());
    }
    Some(id)
}

/// An error, for a client the proxy cannot connect.
fn error_packet(message: &str) -> Vec<u8> {
    let mut body = vec![0xff];
    body.extend_from_slice(&2003u16.to_le_bytes());
    body.extend_from_slice(b"#08S01");
    body.extend_from_slice(message.as_bytes());
    let mut raw = (body.len() as u32).to_le_bytes()[..3].to_vec();
    raw.push(0);
    raw.extend_from_slice(&body);
    raw
}

/// What the answer of a command looks like.
#[derive(Debug, Default, PartialEq, Eq)]
enum Expected {
    /// The exchange that ends in an OK.
    #[default]
    Login,
    /// One packet.
    One,
    /// An OK, or columns and rows, and maybe more of them.
    Results,
    /// Only rows, or only columns.
    Rows,
    /// The number of a statement, and the columns it takes and gives.
    Prepared(String),
}

/// What both directions of a connection know.
#[derive(Default)]
struct Talk {
    expected: Expected,
    /// SQL of each prepared statement.
    statements: BTreeMap<u32, String>,
    /// The client is sending the file of a `LOAD DATA LOCAL`, up to an empty packet.
    sends_file: bool,
}

fn lock(talk: &Mutex<Talk>) -> MutexGuard<'_, Talk> {
    talk.lock().unwrap_or_else(|e| e.into_inner())
}

/// Brings a client and the database together, and carries what they say.
pub(super) fn serve(mut client: TcpStream, shared: &Arc<Shared>) -> io::Result<()> {
    client.set_nodelay(true)?;
    let database = match connect(&shared.upstream) {
        Ok(database) => database,
        Err(e) => {
            let (host, port) = &shared.upstream;
            let why = format!("anabasis proxy: cannot connect to MySQL at {host}:{port}: {e}");
            client.write_all(&error_packet(&why))?;
            return Err(e);
        }
    };
    let mut greeting = Packet::read(&mut &database)?;
    let id_there = tame_greeting(&mut greeting);
    client.write_all(&greeting.0)?;
    let Some(id_there) = id_there else {
        return Ok(());
    };
    let talk = Arc::new(Mutex::new(Talk::default()));
    let answers = Arc::clone(&talk);
    relay(
        client,
        database,
        shared,
        move |id, client, database, shared| forward_commands(id, client, database, shared, &talk),
        move |id, database, client, shared| {
            shared.update_conn(id, |c| c.pid = Some(id_there as i32));
            forward_answers(id, database, client, shared, &answers)
        },
    )
}

/// Client to database.
fn forward_commands(
    id: u64,
    client: &TcpStream,
    mut database: &TcpStream,
    shared: &Shared,
    talk: &Mutex<Talk>,
) -> io::Result<()> {
    let mut from = BufReader::with_capacity(64 * 1024, client);
    let mut greeted = false;
    loop {
        let packet = Packet::read(&mut from).inspect_err(|_| {
            if !greeted {
                // It left after hearing there is no TLS.
                shared.update(|state| state.tls_refused = true);
            }
        })?;
        greeted = true;
        let sends_file = {
            let mut talk = lock(talk);
            let sends = talk.sends_file;
            talk.sends_file &= !packet.ends_empty();
            sends
        };
        let code = packet.body().first().copied();
        let (Some(code), false) = (code, sends_file || packet.number() != 0) else {
            database.write_all(&packet.0)?;
            continue;
        };
        let rest = &packet.body()[1..];
        if matches!(code, COM_QUIT | COM_STMT_SEND_LONG_DATA | COM_STMT_CLOSE) {
            // They have no answer.
            if let (COM_STMT_CLOSE, Some(statement)) = (code, le_u32(rest)) {
                lock(talk).statements.remove(&statement);
            }
            database.write_all(&packet.0)?;
            if code == COM_QUIT {
                return Ok(());
            }
            continue;
        }
        let in_transaction = shared.wait_ready(id);
        let (mut command, mut expected) = {
            let talk = lock(talk);
            command_of(code, rest, &talk.statements, in_transaction)
        };
        if packet.is_long() {
            // What comes after the start was not looked at.
            command.neutral = false;
            if let Expected::Prepared(sql) = &mut expected {
                *sql = "a statement too long to look at".to_string();
            }
        }
        if first_words(&command.sql).starts_with("KILL") {
            shared.disturb("the service cancelled a command");
        }
        hold(id, &command, shared);
        lock(talk).expected = expected;
        shared.sent(id, true, true);
        database.write_all(&packet.0)?;
    }
}

/// What a command does, and what its answer looks like.
fn command_of(
    code: u8,
    rest: &[u8],
    statements: &BTreeMap<u32, String>,
    in_transaction: bool,
) -> (Command, Expected) {
    let runs = |sql: String| Command {
        neutral: is_neutral(&sql, in_transaction),
        ends_transaction: ends_transaction(&sql, in_transaction),
        sql,
    };
    let nothing = |neutral: bool| Command {
        neutral,
        ends_transaction: !neutral,
        sql: String::new(),
    };
    let text = |bytes: &[u8]| normalize_sql(&String::from_utf8_lossy(bytes));
    match code {
        COM_QUERY => (runs(text(rest)), Expected::Results),
        COM_STMT_EXECUTE => {
            let sql = le_u32(rest).and_then(|id| statements.get(&id));
            let sql = sql.map_or("a statement prepared before", String::as_str);
            (runs(sql.to_string()), Expected::Results)
        }
        COM_STMT_PREPARE => (nothing(true), Expected::Prepared(text(rest))),
        COM_STMT_FETCH | COM_FIELD_LIST => (nothing(true), Expected::Rows),
        COM_PROCESS_INFO => (nothing(true), Expected::Results),
        // They take back what the transaction did.
        COM_CHANGE_USER => (nothing(!in_transaction), Expected::Login),
        COM_RESET_CONNECTION => (nothing(!in_transaction), Expected::One),
        _ => (nothing(true), Expected::One),
    }
}

/// A command without the comments before it.
fn without_comments(sql: &str) -> &str {
    let mut sql = sql.trim_start();
    while let Some(comment) = sql.strip_prefix("/*").filter(|c| !c.starts_with('!')) {
        sql = comment
            .split_once("*/")
            .map_or("", |(_, after)| after.trim_start());
    }
    sql
}

/// The start of a command in capitals.
fn first_words(sql: &str) -> String {
    let words = without_comments(sql).split_whitespace().take(4);
    words.collect::<Vec<_>>().join(" ").to_ascii_uppercase()
}

/// `SELECT @@a, @@session.b AS c`, which drivers ask when they connect.
static ONLY_VARIABLES: LazyLock<Regex> = LazyLock::new(|| {
    let one = r"@@[\w.]+(\s+AS\s+\w+)?";
    Regex::new(&format!(
        r"(?i)^SELECT\s+{one}(\s*,\s*{one})*(\s+LIMIT\s+1)?$"
    ))
    .expect("a valid pattern")
});

/// Whether a command reads no data, takes no lock and ends no transaction, so that it does not
/// matter when it runs. What is not known to be so is held.
fn is_neutral(sql: &str, in_transaction: bool) -> bool {
    // A subquery and a function read.
    if sql.contains([';', '(']) {
        return false;
    }
    let words = first_words(sql);
    let is = |start: &str| words.starts_with(start);
    let all = sql.to_ascii_uppercase();
    if is("BEGIN") || is("START TRANSACTION") {
        // It would commit the one that is open. The snapshot says what later commands read.
        return !in_transaction && !all.contains("SNAPSHOT");
    }
    if is("SET ") {
        // Some of these commit, and the others are for everybody.
        let others = ["PASSWORD", "GLOBAL", "PERSIST", "DEFAULT", "ROLE"];
        return !others.iter().any(|word| all.contains(word))
            && !(in_transaction && sets_autocommit(sql));
    }
    ONLY_VARIABLES.is_match(without_comments(sql))
        || is("SAVEPOINT ")
        || is("RELEASE SAVEPOINT")
        || words == "SHOW WARNINGS"
}

/// Whether a command ends a transaction, in words that say nothing of whose it is.
fn ends_transaction(sql: &str, in_transaction: bool) -> bool {
    let words = first_words(sql);
    let is = |start: &str| words.starts_with(start);
    is("COMMIT")
        || is("ROLLBACK") && !is("ROLLBACK TO") && !is("ROLLBACK WORK TO")
        || in_transaction && (is("BEGIN") || is("START TRANSACTION"))
        || in_transaction && is("SET ") && sets_autocommit(sql)
}

/// Turning it on commits. Turning it off is not told apart, which only holds a command too many.
fn sets_autocommit(sql: &str) -> bool {
    sql.to_ascii_lowercase().contains("autocommit")
}

/// Where the answer of a command stands.
#[derive(Default)]
struct Answer {
    expected: Expected,
    part: Part,
    /// What the last result said, when more of them come and one may fail.
    status: Option<u16>,
}

#[derive(Default)]
enum Part {
    /// Its first packet, or the first one of another result.
    #[default]
    Head,
    Columns,
    Rows,
    /// So many packets more, whatever they say.
    Left(usize),
}

/// What a packet of the database says.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    More,
    /// The client has to send a file.
    SendFile,
    Prepared(u32),
    /// The command is over, and whether a transaction is open, when the packet tells.
    Ended(Option<bool>),
    Failed(u16),
}

impl Answer {
    fn read(&mut self, body: &[u8]) -> Said {
        let first = body.first().copied().unwrap_or_default();
        // Nothing else begins like this.
        if first == 0xff {
            return Said::Failed(body.get(1..).and_then(le_u16).unwrap_or_default());
        }
        let end_of_rows = (first == 0xfe && body.len() < 9)
            .then(|| body.get(3..).and_then(le_u16).unwrap_or_default());
        match (&mut self.part, &self.expected) {
            (Part::Left(left), _) => {
                *left -= 1;
                return match left {
                    0 => Said::Ended(None),
                    _ => Said::More,
                };
            }
            (Part::Head, Expected::Login) => {
                return match first {
                    0 => ended(ok_status(body)),
                    _ => Said::More,
                };
            }
            (Part::Head, Expected::One) => return ended(ok_status(body).or(end_of_rows)),
            (Part::Head, Expected::Prepared(_)) => {
                let count = |at: usize| match body.get(at..).and_then(le_u16) {
                    None | Some(0) => 0,
                    // They end with a packet too.
                    Some(n) => usize::from(n) + 1,
                };
                self.part = Part::Left(count(5) + count(7));
                return Said::Prepared(body.get(1..).and_then(le_u32).unwrap_or_default());
            }
            (Part::Head, Expected::Results) => {
                match first {
                    0 => return self.result_ended(ok_status(body).unwrap_or_default()),
                    0xfb => return Said::SendFile,
                    _ => self.part = Part::Columns,
                }
                return Said::More;
            }
            (Part::Head, Expected::Rows) | (Part::Columns | Part::Rows, _) => {}
        }
        match (&self.part, end_of_rows) {
            (_, None) => Said::More,
            (Part::Columns, Some(status)) if status & CURSOR_EXISTS == 0 => {
                self.part = Part::Rows;
                Said::More
            }
            (_, Some(status)) => self.result_ended(status),
        }
    }

    fn result_ended(&mut self, status: u16) -> Said {
        self.status = Some(status);
        if status & MORE_RESULTS == 0 {
            return ended(Some(status));
        }
        self.part = Part::Head;
        Said::More
    }
}

fn ended(status: Option<u16>) -> Said {
    Said::Ended(status.map(is_in_transaction))
}

fn is_in_transaction(status: u16) -> bool {
    status & IN_TRANSACTION != 0
}

/// The status in an OK, after the rows it changed and the last id.
fn ok_status(body: &[u8]) -> Option<u16> {
    let rest = body.strip_prefix(&[0])?;
    after_integer(rest).and_then(after_integer).and_then(le_u16)
}

/// Database to client.
fn forward_answers(
    id: u64,
    database: &TcpStream,
    client: &TcpStream,
    shared: &Shared,
    talk: &Mutex<Talk>,
) -> io::Result<()> {
    let mut from = BufReader::with_capacity(64 * 1024, database);
    let mut to = BufWriter::with_capacity(64 * 1024, client);
    let mut answer = Some(Answer::default());
    loop {
        let packet = Packet::read(&mut from)?;
        wait_for_delivery(id, shared);
        let current = answer.get_or_insert_with(|| Answer {
            expected: std::mem::take(&mut lock(talk).expected),
            ..Answer::default()
        });
        let logs_in = current.expected == Expected::Login;
        let mut said = current.read(packet.body());
        match said {
            Said::SendFile => lock(talk).sends_file = true,
            Said::Prepared(statement) => {
                if let Expected::Prepared(sql) = &mut current.expected {
                    let sql = std::mem::take(sql);
                    lock(talk).statements.insert(statement, sql);
                }
                if matches!(current.part, Part::Left(0)) {
                    said = Said::Ended(None);
                }
            }
            _ => {}
        }
        to.write_all(&packet.0)?;
        let in_transaction = match said {
            Said::Ended(in_transaction) => {
                if logs_in {
                    shared.update(|state| state.tls_refused = false);
                }
                Some(in_transaction)
            }
            Said::Failed(code) => {
                if let Some(what) = waited_too_long(code) {
                    shared.disturb(what);
                }
                // Any other error leaves the transaction as it was.
                Some(match code {
                    DEADLOCK => Some(false),
                    _ => current.status.map(is_in_transaction),
                })
            }
            _ => None,
        };
        if let Some(in_transaction) = in_transaction {
            answer = None;
            shared.answered(id);
            let before = || shared.in_transaction(id);
            shared.ready(id, in_transaction.unwrap_or_else(before));
        }
        if from.buffer().is_empty() || answer.is_none() {
            to.flush()?;
        }
    }
}

/// Errors that a long wait can cause by itself.
fn waited_too_long(code: u16) -> Option<&'static str> {
    match code {
        1205 => Some("a lock timeout ended a command (1205)"),
        1317 => Some("a command was cancelled (1317)"),
        3024 => Some("a statement timeout ended a command (3024)"),
        1053 => Some("the database is shutting down (1053)"),
        4031 => Some("the database closed a connection for being idle too long (4031)"),
        _ => None,
    }
}

/// How long the tables of 5.7 say what they said before, when they are read again.
const OLD_ANSWER: Duration = Duration::from_millis(110);
/// How long to try before saying that somebody else reads them all the time.
const NEVER_NEW: Duration = Duration::from_secs(1);

type Waits = BTreeMap<i32, Vec<i32>>;

/// A connection of its own, which does not go through the proxy, to ask about locks.
pub(super) struct Locks {
    conn: Conn,
    old: Option<OldServer>,
}

/// What 5.7 needs. Its tables of locks say the same for as long as anybody reads them again within
/// 0.1 s: read so, a wait of a whole second does not show at all. How many wait is always of now. So
/// nobody waiting is known at once, and the tables are read when a wait begins, until they say
/// something new.
#[derive(Default)]
struct OldServer {
    /// Who waited for whom, and what the counters said then.
    known: Option<([u64; 2], Waits)>,
    read_at: Option<Instant>,
    /// Since when the tables do not say who, although somebody waits.
    old_since: Option<Instant>,
    readings: u64,
}

impl Locks {
    pub(super) fn connect(url: &str) -> anyhow::Result<Self> {
        let mut conn = mysql_db::connect(url, Some(Duration::from_secs(5)))?;
        // Without it the list of connections leaves out those of others, and says nothing.
        conn.query_drop("SHOW ENGINE INNODB STATUS")
            .context("the user of database.admin_url needs PROCESS")?;
        let is_old = conn.server_version() < (8, 0, 0);
        if is_old {
            // Its own transaction, with the words of the question, is what tells a new answer.
            conn.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
            conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
        } else {
            let watches: Option<bool> = conn.query_first("SELECT @@performance_schema")?;
            ensure!(
                watches == Some(true),
                "MySQL runs with performance_schema off, and nothing else says who waits for a lock"
            );
            waits_now(&mut conn).context(
                "the user of database.admin_url needs SELECT on performance_schema (data_lock_waits, data_locks, threads)",
            )?;
        }
        let old = is_old.then(OldServer::default);
        Ok(Self { conn, old })
    }

    /// Every connection that waits for a lock of a row, and those that keep it waiting. `None`
    /// while the server does not say how it is now.
    pub(super) fn waits(&mut self, asked: &[i32]) -> Result<Option<Waits>, Stop> {
        self.refuse_other_locks(asked)?;
        match &mut self.old {
            Some(old) => old.waits(&mut self.conn),
            None => waits_now(&mut self.conn)
                .map(Some)
                .map_err(|e| no_locks(&e)),
        }
    }

    /// A row lock is the only one whose owner both versions tell.
    fn refuse_other_locks(&mut self, asked: &[i32]) -> Result<(), Stop> {
        let ids: Vec<String> = asked.iter().map(|p| (*p as u32).to_string()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "SELECT STATE FROM information_schema.PROCESSLIST WHERE ID IN ({})",
            ids.join(", ")
        );
        let states: Vec<Row> = self.conn.query(sql).map_err(|e| no_locks(&e))?;
        let states = states
            .into_iter()
            .filter_map(|mut row| row.take::<Option<String>, _>(0).flatten());
        for state in states {
            if waits_for_other_lock(&state) {
                let why = format!(
                    "a command waits for a lock that is not of a row, and in MySQL interleave does not follow those (GET_LOCK, LOCK TABLES, ALTER TABLE): the database says '{state}'"
                );
                return Err((Cause::Spec, why));
            }
        }
        Ok(())
    }
}

/// Who waits for whom in 8.0. The lock of a row may be told as of the connection that moved the row,
/// so the connection of a transaction is that of its lock of the table, which nobody moves.
fn waits_now(conn: &mut Conn) -> ::mysql::Result<Waits> {
    let of = |transaction: &str| {
        format!(
            "(SELECT MAX(t.PROCESSLIST_ID) FROM performance_schema.data_locks l \
              JOIN performance_schema.threads t ON t.THREAD_ID = l.THREAD_ID \
              WHERE l.ENGINE_TRANSACTION_ID = {transaction} AND l.LOCK_TYPE = 'TABLE')"
        )
    };
    let rows: Vec<(Option<u64>, Option<u64>)> = conn.query(format!(
        "SELECT {}, {} FROM performance_schema.data_lock_waits w",
        of("w.REQUESTING_ENGINE_TRANSACTION_ID"),
        of("w.BLOCKING_ENGINE_TRANSACTION_ID"),
    ))?;
    // One that ended meanwhile, or that was prepared by a connection that left.
    let known = |(waiting, blocking): (Option<u64>, Option<u64>)| Some((waiting?, blocking?));
    Ok(by_waiting(rows.into_iter().filter_map(known)))
}

impl OldServer {
    fn waits(&mut self, conn: &mut Conn) -> Result<Option<Waits>, Stop> {
        let sql = "SHOW GLOBAL STATUS WHERE Variable_name IN \
                   ('Innodb_row_lock_current_waits', 'Innodb_row_lock_waits')";
        let counters: BTreeMap<String, u64> = (conn.query(sql).map_err(|e| no_locks(&e))?)
            .into_iter()
            .collect();
        let count = |name: &str| counters.get(name).copied();
        let now = count("Innodb_row_lock_current_waits").zip(count("Innodb_row_lock_waits"));
        let (waiting, begun) = now.ok_or_else(|| no_locks(&"the server does not count them"))?;
        if waiting == 0 {
            self.known = None;
            self.old_since = None;
            return Ok(Some(Waits::new()));
        }
        // While the same ones wait, those that keep them waiting may be fewer, so it is asked again.
        let same = [waiting, begun];
        if self.read_at.is_none_or(|at| at.elapsed() >= OLD_ANSWER) {
            match self.read_tables(conn)? {
                Some(waits) if !waits.is_empty() => {
                    self.known = Some((same, waits));
                    self.old_since = None;
                }
                _ => {
                    self.old_since.get_or_insert_with(Instant::now);
                }
            }
        }
        if self.old_since.is_some_and(|at| at.elapsed() >= NEVER_NEW) {
            let why = "MySQL 5.7 says that somebody waits for a lock, and not who has it, as when another program reads INNODB_TRX all the time";
            return Err((Cause::Environment, why.to_string()));
        }
        let known = self.known.as_ref().filter(|(then, _)| *then == same);
        Ok(known.map(|(_, waits)| waits.clone()))
    }

    /// Who waits for whom. `None` when it may be an answer from before.
    fn read_tables(&mut self, conn: &mut Conn) -> Result<Option<Waits>, Stop> {
        self.readings += 1;
        let mark = format!("reading-{}-", self.readings);
        // The mark is looked for first. When it is there the server has just read everything again,
        // and what follows is of the same moment.
        let sql = format!(
            "SELECT /* {mark} */ 0, 0 FROM information_schema.INNODB_TRX \
             WHERE trx_mysql_thread_id = CONNECTION_ID() AND trx_query LIKE '%{mark}%' \
             UNION ALL SELECT r.trx_mysql_thread_id, b.trx_mysql_thread_id \
             FROM information_schema.INNODB_LOCK_WAITS w \
             JOIN information_schema.INNODB_TRX r ON r.trx_id = w.requesting_trx_id \
             JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id"
        );
        let answered = conn.query(sql);
        self.read_at = Some(Instant::now());
        let mut rows: Vec<(u64, u64)> = answered.map_err(|e| no_locks(&e))?;
        let with_mark = rows.len();
        rows.retain(|row| *row != (0, 0));
        Ok((rows.len() < with_mark).then(|| by_waiting(rows)))
    }
}

fn waits_for_other_lock(state: &str) -> bool {
    state == "User lock"
        || state.starts_with("Waiting for")
            && ["lock", "flush"].iter().any(|end| state.ends_with(end))
}

fn by_waiting(rows: impl IntoIterator<Item = (u64, u64)>) -> Waits {
    let mut waits = Waits::new();
    for (waiting, blocking) in rows {
        waits
            .entry(waiting as i32)
            .or_default()
            .push(blocking as i32);
    }
    waits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_that_touch_no_data_are_neutral() {
        for sql in [
            "BEGIN",
            "/* app:shop */ start transaction read write",
            "SET NAMES utf8mb4",
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "SET @a = 1, @b = 'x'",
            "SET autocommit=1",
            "SAVEPOINT a",
            "SELECT @@max_allowed_packet,@@wait_timeout",
            "/* driver */ SELECT  @@session.auto_increment_increment AS a, @@version LIMIT 1",
        ] {
            assert!(is_neutral(sql, false), "{sql}");
        }
        for sql in [
            "COMMIT",
            "SELECT 1",
            "BEGIN; UPDATE t SET a = 1",
            "START TRANSACTION WITH CONSISTENT SNAPSHOT",
            "SET @a = (SELECT n FROM t)",
            "SET @a = next_number()",
            "SET PASSWORD = 'x'",
            "/*!40101 SET NAMES utf8 */",
            "CREATE TABLE t (a INT)",
            "TRUNCATE t",
            "SHOW TABLES",
            "SETTLE",
            "SELECT @@version, n FROM t",
            "SELECT @@version, n FROM`t` FOR UPDATE",
            "SELECT @@version, 1 UNION TABLE t",
            "START TRANSACTION READ ONLY, WITH CONSISTENT SNAPSHOT",
            "SET @@GLOBAL.max_connections = 10",
            "SHOW VARIABLES WHERE Value = (SELECT n FROM t)",
        ] {
            assert!(!is_neutral(sql, false), "{sql}");
        }
    }

    /// They commit the transaction that is open.
    #[test]
    fn a_command_that_commits_is_held() {
        for sql in ["BEGIN", "START TRANSACTION", "set autocommit = 1"] {
            assert!(!is_neutral(sql, true), "{sql}");
            assert!(ends_transaction(sql, true), "{sql}");
            assert!(!ends_transaction(sql, false), "{sql}");
        }
        assert!(ends_transaction("ROLLBACK", true));
        assert!(!ends_transaction("ROLLBACK TO SAVEPOINT a", true));
        let statements = BTreeMap::new();
        for code in [COM_RESET_CONNECTION, COM_CHANGE_USER] {
            assert!(command_of(code, &[], &statements, false).0.neutral);
            assert!(!command_of(code, &[], &statements, true).0.neutral);
        }
    }

    fn greeting(capabilities: u32) -> Packet {
        let mut body = vec![10];
        body.extend_from_slice(b"5.7.44\0");
        body.extend_from_slice(&77u32.to_le_bytes());
        body.extend_from_slice(b"12345678\0");
        body.extend_from_slice(&(capabilities as u16).to_le_bytes());
        body.extend_from_slice(&[33, 2, 0]);
        body.extend_from_slice(&((capabilities >> 16) as u16).to_le_bytes());
        body.extend_from_slice(b"\x15rest");
        let mut raw = vec![body.len() as u8, 0, 0, 0];
        raw.extend_from_slice(&body);
        Packet(raw)
    }

    #[test]
    fn the_greeting_only_loses_what_the_proxy_does_not_offer() {
        let mut packet = greeting(u32::MAX);
        assert_eq!(tame_greeting(&mut packet), Some(77));
        assert_eq!(packet.0, greeting(OFFERED).0);
        let mut error = Packet(error_packet("Too many connections"));
        assert_eq!(tame_greeting(&mut error), None);
    }

    /// Reads the packets of an answer, and gives what the last one says and how many came.
    fn read(expected: Expected, packets: &[&[u8]]) -> (Said, usize) {
        let mut answer = Answer {
            expected,
            ..Answer::default()
        };
        let mut last = Said::More;
        for (i, packet) in packets.iter().enumerate() {
            last = answer.read(packet);
            if matches!(last, Said::Ended(_) | Said::Failed(_)) {
                return (last, i + 1);
            }
        }
        (last, packets.len())
    }

    const OK: &[u8] = &[0, 1, 0, 2, 0, 0, 0];
    const OK_IN_TRANSACTION: &[u8] = &[0, 0xfc, 0, 1, 0, 3, 0, 0, 0];
    const OK_AND_MORE: &[u8] = &[0, 0, 0, 10, 0, 0, 0];
    const COLUMN: &[u8] = b"\x03def...";
    const EOF: &[u8] = &[0xfe, 0, 0, 2, 0];
    const EOF_IN_TRANSACTION: &[u8] = &[0xfe, 0, 0, 3, 0];
    const EOF_AND_MORE: &[u8] = &[0xfe, 0, 0, 10, 0];
    const EOF_WITH_CURSOR: &[u8] = &[0xfe, 0, 0, 0x42, 0];
    const ERROR: &[u8] = &[0xff, 0xbd, 0x04, b'#'];

    #[test]
    fn an_answer_ends_where_it_ends() {
        use Expected::*;
        let row: &[u8] = &[0, 0, 7];
        let ended = |t: bool| Said::Ended(Some(t));
        for (expected, packets, said) in [
            (Results, vec![OK], ended(false)),
            (Results, vec![OK_IN_TRANSACTION], ended(true)),
            (Results, vec![ERROR], Said::Failed(1213)),
            // A row of a prepared statement begins as an OK does.
            (
                Results,
                vec![&[1], COLUMN, EOF, row, row, EOF_IN_TRANSACTION],
                ended(true),
            ),
            (
                Results,
                vec![&[1], COLUMN, EOF, row, ERROR],
                Said::Failed(1213),
            ),
            (
                Results,
                vec![&[1], COLUMN, EOF, row, EOF_AND_MORE, OK_AND_MORE, OK],
                ended(false),
            ),
            (Results, vec![&[1], COLUMN, EOF_WITH_CURSOR], ended(false)),
            (Rows, vec![row, row, EOF], ended(false)),
            (Rows, vec![EOF], ended(false)),
            (One, vec![OK], ended(false)),
            (One, vec![b"Uptime: 7"], Said::Ended(None)),
            (
                Login,
                vec![&[0xfe, b'x'], &[1, 4], &[1, b'-'], OK],
                ended(false),
            ),
        ] {
            let all = packets.len();
            assert_eq!(read(expected, &packets), (said, all), "{packets:?}");
        }
        // 2 columns that it gives and 1 that it takes, and the end of both.
        let head: &[u8] = &[0, 9, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0];
        let packets = [head, COLUMN, EOF, COLUMN, COLUMN, EOF];
        assert_eq!(
            read(Prepared(String::new()), &packets),
            (Said::Ended(None), 6)
        );
        assert_eq!(
            read(Prepared(String::new()), &packets[..1]),
            (Said::Prepared(9), 1)
        );
    }

    /// What came before the error says whether a transaction is open.
    #[test]
    fn an_error_after_a_result_keeps_what_it_said() {
        let mut answer = Answer {
            expected: Expected::Results,
            ..Answer::default()
        };
        let and_more: &[u8] = &[0, 0, 0, 9, 0, 0, 0];
        assert_eq!(answer.read(and_more), Said::More);
        assert_eq!(answer.read(&[0xff, 0x1e, 0x04]), Said::Failed(1054));
        assert_eq!(answer.status.map(is_in_transaction), Some(true));
    }

    #[test]
    fn a_long_packet_is_read_whole() {
        let mut raw = vec![0xff, 0xff, 0xff, 0];
        raw.resize(4 + LONGEST_PACKET, b'a');
        raw.extend_from_slice(&[1, 0, 0, 1, b'b']);
        let len = raw.len();
        raw.extend_from_slice(&[1, 0, 0, 0, b'c']);
        let mut from = raw.as_slice();
        let long = Packet::read(&mut from).unwrap();
        assert_eq!(
            (long.0.len(), long.is_long(), long.ends_empty()),
            (len, true, false)
        );
        assert_eq!(Packet::read(&mut from).unwrap().body(), b"c");
        // The end of a file, by itself and right after a piece that is full.
        raw.truncate(4 + LONGEST_PACKET);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        assert!(Packet::read(&mut raw.as_slice()).unwrap().ends_empty());
        assert!(
            Packet::read(&mut [0, 0, 0, 5].as_slice())
                .unwrap()
                .ends_empty()
        );
    }

    #[test]
    fn a_wait_for_anything_but_a_row_is_told_apart() {
        for state in [
            "User lock",
            "Waiting for table metadata lock",
            "Waiting for table level lock",
            "Waiting for global read lock",
            "Waiting for table flush",
        ] {
            assert!(waits_for_other_lock(state), "{state}");
        }
        for state in [
            "updating",
            "statistics",
            "User sleep",
            "Waiting for handler commit",
            "",
        ] {
            assert!(!waits_for_other_lock(state), "{state}");
        }
    }
}
