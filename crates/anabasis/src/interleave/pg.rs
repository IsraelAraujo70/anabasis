//! What the proxy has to do for a Postgres: the start of a connection, which messages are a command,
//! where its answer ends, and who waits for whom.
//!
//! Outside a burst every byte passes at once. Nothing in a message is ever changed, so
//! authentication, prepared statements, `COPY` and notifications work as without the proxy.

use std::collections::BTreeMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use super::proxy::{Command, Shared, connect, hold, relay, wait_for_delivery};
use super::wire::{self, Message};

/// Brings a client and the database together, and carries what they say.
pub(super) fn serve(mut client: TcpStream, shared: &Arc<Shared>) -> io::Result<()> {
    client.set_nodelay(true)?;
    // A client that never speaks would keep the proxy from closing.
    client.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut refused_tls = false;
    let startup = loop {
        match wire::read_startup(&mut client) {
            Ok((wire::SSL_REQUEST, _)) => {
                refused_tls = true;
                client.write_all(b"N")?;
            }
            Ok((wire::GSSENC_REQUEST, _)) => client.write_all(b"N")?,
            Ok((wire::CANCEL_REQUEST, packet)) => {
                shared.disturb("the service cancelled a command");
                // The database closes the connection once it has read the request.
                let mut database = connect(&shared.upstream)?;
                database.write_all(&packet)?;
                let _ = database.read(&mut [0; 1]);
                return Ok(());
            }
            Ok((_, packet)) => break packet,
            Err(e) => {
                // It left after hearing there is no TLS, or it started with a TLS handshake.
                if refused_tls || e.kind() == io::ErrorKind::Other {
                    shared.update(|state| state.tls_refused = true);
                }
                return Err(e);
            }
        }
    };
    let database = match connect(&shared.upstream) {
        Ok(database) => database,
        Err(e) => {
            let (host, port) = &shared.upstream;
            let message =
                format!("anabasis proxy: cannot connect to Postgres at {host}:{port}: {e}");
            client.write_all(&wire::fatal_error(&message))?;
            return Err(e);
        }
    };
    client.set_read_timeout(None)?;
    (&database).write_all(&startup)?;
    relay(client, database, shared, forward_commands, forward_answers)
}

/// Client to database. The unit that is held is everything up to the message that makes the
/// database answer: one simple query, or one extended batch with its `Sync` or `Flush`.
fn forward_commands(
    id: u64,
    client: &TcpStream,
    database: &TcpStream,
    shared: &Shared,
) -> io::Result<()> {
    let mut from = BufReader::with_capacity(64 * 1024, client);
    let mut to = BufWriter::with_capacity(64 * 1024, database);
    let mut statements: BTreeMap<String, String> = BTreeMap::new();
    let mut batch: Vec<Message> = Vec::new();
    loop {
        let message = wire::read_message(&mut from)?;
        match message.kind {
            // Password and SASL answers, `COPY` data, and the goodbye.
            b'p' | b'd' | b'c' | b'f' | b'X' => {
                let goodbye = message.kind == b'X';
                to.write_all(&message.raw)?;
                if message.kind != b'd' || from.buffer().is_empty() {
                    to.flush()?;
                }
                if goodbye {
                    return Ok(());
                }
                continue;
            }
            _ => batch.push(message),
        }
        let last = batch.last().map_or(0, |m| m.kind);
        if !matches!(last, b'Q' | b'F' | b'S' | b'H') {
            continue;
        }
        let command = command_of(batch_sql(&batch, &mut statements));
        hold(id, &command, shared);
        // After a `Flush` there is no `ReadyForQuery`. Drivers use it to describe a statement
        // before they run it.
        let ends = last != b'H';
        shared.sent(id, ends, ends || !command.neutral);
        for message in batch.drain(..) {
            to.write_all(&message.raw)?;
        }
        to.flush()?;
    }
}

fn command_of(sql: String) -> Command {
    Command {
        neutral: wire::is_neutral(&sql),
        ends_transaction: wire::ends_transaction(&sql),
        sql,
    }
}

/// The SQL a batch runs, looking up the statements that were prepared before.
fn batch_sql(batch: &[Message], statements: &mut BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in batch {
        match message.kind {
            b'Q' => parts.push(wire::query_text(message.body())),
            b'F' => parts.push("function call".to_string()),
            b'P' => {
                let (name, sql) = wire::parse_text(message.body());
                statements.insert(name, sql);
            }
            b'B' => {
                let name = wire::bind_statement(message.body());
                parts.push(statements.get(&name).cloned().unwrap_or_default());
            }
            _ => {}
        }
    }
    let parts: Vec<String> = parts.iter().map(|p| wire::normalize_sql(p)).collect();
    parts.join("; ")
}

/// Database to client.
fn forward_answers(
    id: u64,
    database: &TcpStream,
    client: &TcpStream,
    shared: &Shared,
) -> io::Result<()> {
    let mut from = BufReader::with_capacity(64 * 1024, database);
    let mut to = BufWriter::with_capacity(64 * 1024, client);
    loop {
        let message = wire::read_message(&mut from)?;
        // Notices, notifications and parameter changes come at any time.
        let answers = !matches!(message.kind, b'N' | b'A' | b'S');
        if answers {
            wait_for_delivery(id, shared);
        }
        match message.kind {
            b'K' => shared.update_conn(id, |c| c.pid = wire::backend_pid(message.body())),
            b'E' => {
                let (code, routine) = wire::error_fields(message.body());
                if let Some(what) = timeout_error(&code, &routine) {
                    shared.disturb(what);
                }
            }
            // While `COPY` reads from the client, the database ignores the `Sync` of the batch.
            b'G' => shared.update_conn(id, |c| c.pending = 0),
            _ => {}
        }
        if matches!(message.kind, b'C' | b'E' | b's') {
            shared.answered(id);
        }
        to.write_all(&message.raw)?;
        if message.kind == b'Z' {
            shared.ready(id, message.body() != b"I");
        }
        if from.buffer().is_empty() || message.kind == b'Z' {
            to.flush()?;
        }
    }
}

/// Errors that a long wait can cause by itself. `NOWAIT` also answers 55P03, but not from there.
fn timeout_error(code: &str, routine: &str) -> Option<&'static str> {
    match (code, routine) {
        ("57014", _) => Some("the database cancelled a command (57014, a statement timeout?)"),
        ("55P03", "ProcessInterrupts") => Some("a lock timeout ended a command (55P03)"),
        ("25P03" | "25P04" | "57P05", _) => {
            Some("the database closed a connection for being idle too long")
        }
        ("57P01", _) => Some("the database closed a connection (57P01)"),
        _ => None,
    }
}

/// A connection of its own, which does not go through the proxy, to ask about locks.
pub(super) struct Locks(postgres::Client);

impl Locks {
    pub(super) fn connect(url: &str) -> Result<Self, postgres::Error> {
        postgres::Client::connect(url, postgres::NoTls).map(Self)
    }

    /// For each of these backends, those that keep it waiting.
    pub(super) fn blockers(
        &mut self,
        pids: &[i32],
    ) -> Result<Vec<(i32, Vec<i32>)>, postgres::Error> {
        let sql = "SELECT pid, pg_blocking_pids(pid) FROM unnest($1::int4[]) AS pid";
        let rows = self.0.query(sql, &[&pids])?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }
}
