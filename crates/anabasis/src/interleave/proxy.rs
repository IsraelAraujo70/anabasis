//! The Postgres proxy: one loopback listener, two threads per connection, and the state they share
//! with the burst that schedules them.
//!
//! Outside a burst every byte passes at once. Nothing in a message is ever changed, so
//! authentication, prepared statements, `COPY` and notifications work as without the proxy.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::wire::{self, Message};

/// How long a request stays silent before a command that the service also sends by itself is taken
/// as its own, when the command came right after the request moved, on a connection of requests.
pub(super) const SILENCE_AFTER_MOVE: Duration = Duration::from_millis(30);
/// The same, when a worker is more likely: the request had been silent for a while, as when it
/// computes something, or the connection is of a worker. Shorter than what makes the burst give up
/// on a request.
pub(super) const SILENCE: Duration = Duration::from_millis(200);
/// The longest a command waits for that while its request runs, so that a cron that never stops
/// does not keep one waiting for ever.
const LONGEST_DOUBT: Duration = Duration::from_millis(500);
/// How soon after a move a request sends what it has to send, on one connection or on several.
const NEXT_COMMAND: Duration = Duration::from_millis(10);

/// A running proxy. Dropping it closes the listener and every connection.
pub struct PgProxy {
    pub(super) shared: Arc<Shared>,
    port: u16,
    accept: Option<JoinHandle<()>>,
    redirected: AtomicBool,
}

impl std::fmt::Debug for PgProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PgProxy(127.0.0.1:{} -> {})", self.port, self.database())
    }
}

pub(super) struct Shared {
    upstream: (String, u16),
    state: Mutex<State>,
    pub(super) changed: Condvar,
}

#[derive(Default)]
pub(super) struct State {
    shutdown: bool,
    next_id: u64,
    pub(super) conns: BTreeMap<u64, Conn>,
    pub(super) burst: Option<BurstState>,
    /// When something last happened on any connection.
    pub(super) last_activity: Option<Instant>,
    /// The run has sent an HTTP request to a service.
    requested: bool,
    /// Commands seen before that: what the service does by itself, in a worker or a health check.
    background_sql: BTreeSet<String>,
    /// The service was kept from the run before, so what it sends before the first request may be
    /// left over from the requests of that run. `background_sql` stays as the first run made it.
    kept: bool,
    /// A client gave up because the proxy does not offer TLS.
    pub(super) tls_refused: bool,
}

/// Whose the transaction of a connection is, or its command when it is outside one.
///
/// The words of a command do not tell: with an ORM, a cron and a request send the same ones. What
/// tells is the connection, and what the request does while the command waits here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// Nothing but `BEGIN` came so far.
    Unknown,
    /// The service's own. It is not held.
    Service,
    /// Of the request in `owner`, and held: the service never sent this by itself.
    Request,
    /// Held as of the request in `owner`, which is likely and not sure. It counts for `together`
    /// only once the request goes on after it.
    Presumed,
}

/// Where a connection stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// Connecting: the first `ReadyForQuery` has not come.
    Startup,
    Idle,
    /// A command is running in the database.
    Running,
    /// A command waits here until its request tells whether it is its own.
    Doubt,
    /// A command waits here to be released.
    Parked,
    /// The command waits in the database for a lock.
    Blocked,
    /// A command that had been blocked is answered, and the answer waits here to be delivered.
    Answered,
}

pub(super) struct Conn {
    sockets: [TcpStream; 2],
    pub(super) phase: Phase,
    pub(super) pid: Option<i32>,
    /// The request this connection works for, while a burst runs.
    pub(super) owner: Option<usize>,
    /// It has not run a command yet.
    fresh: bool,
    /// A request used it, or asked for it: it is not the connection of a worker.
    serves: bool,
    /// What the service sent on it before the first request.
    own: BTreeSet<String>,
    /// No request ever used it, and its command in `Doubt` is one it sent before the first request.
    of_worker: bool,
    in_transaction: bool,
    /// The request that was running when the transaction, or the command outside one, began.
    suspect: Option<usize>,
    /// `suspect` was not the one running, but one that had been left behind silent.
    left_behind: bool,
    /// It began within `NEXT_COMMAND` of a move of `suspect`, which may use several connections, or
    /// on one that was opened for it.
    near: bool,
    began_at: Instant,
    pub(super) whose: Whose,
    /// `ReadyForQuery` messages still to come.
    pending: usize,
    /// The database has said how the command in `Running` ended.
    answered: bool,
    /// The command in `Running` is one of the burst.
    pub(super) scheduled: bool,
    /// It was blocked, so its answer waits for its turn.
    pub(super) hold_answer: bool,
    /// Order of arrival, among the connections that wait and the releases.
    pub(super) arrival: u64,
    /// Number of its last command, when that one is presumed.
    pub(super) presumed: Option<u64>,
    /// The request going on without the presumed transaction says that it is not the request's.
    refutable: bool,
    /// The request did go on without this transaction, which is held all the same.
    aside: bool,
    pub(super) running_since: Instant,
    /// When its command began to wait in `Parked`.
    parked_at: Instant,
}

impl Conn {
    /// Works for no request: a worker or a health check.
    pub(super) fn is_background(&self) -> bool {
        self.whose == Whose::Service
    }

    /// A burst begins: a transaction that is already open is not of its requests.
    pub(super) fn belongs_to_no_request(&mut self) {
        self.suspect = None;
        self.give_to_service();
    }

    fn give_to_service(&mut self) {
        self.whose = Whose::Service;
        self.owner = None;
        self.scheduled = false;
    }
}

/// What a burst keeps in the shared state. `burst.rs` drives it.
pub(super) struct BurstState {
    /// The request whose code ran last.
    pub(super) running: Option<usize>,
    /// Launched and answered, by request (index 0 is request 1).
    pub(super) launched: Vec<bool>,
    pub(super) finished: Vec<bool>,
    /// The proxy stopped scheduling: everything passes.
    pub(super) open: bool,
    pub(super) arrivals: u64,
    pub(super) connections: BTreeSet<u64>,
    pub(super) background: Vec<String>,
    /// Something the hold itself may have caused.
    pub(super) disturbed: Option<String>,
    /// When the running request last moved: it was sent, got an answer of the database, or sent a
    /// command that is surely its own.
    moved_at: Instant,
    /// Presumed commands released since the running request took its turn, each one having come
    /// after the one before was released.
    released: Vec<u64>,
    /// `arrivals` at the last release.
    released_at: u64,
    /// Presumed commands after which the request went on, so they were its own.
    pub(super) confirmed: BTreeSet<u64>,
}

impl BurstState {
    pub(super) fn new(requests: usize) -> Self {
        Self {
            running: None,
            launched: vec![false; requests],
            finished: vec![false; requests],
            open: false,
            arrivals: 0,
            connections: BTreeSet::new(),
            background: Vec::new(),
            disturbed: None,
            moved_at: Instant::now(),
            released: Vec::new(),
            released_at: 0,
            confirmed: BTreeSet::new(),
        }
    }

    /// Request `k` is the one that runs from here on. `presumed` is the number of its command that is
    /// released, if it is only presumed, and `arrival` when it came, if it had been waiting here.
    pub(super) fn run(&mut self, k: usize, arrival: Option<u64>, presumed: Option<u64>) {
        // What had already come is not what the request did after the release before.
        if self.running != Some(k) || arrival.is_some_and(|a| a < self.released_at) {
            self.released.clear();
        }
        self.running = Some(k);
        self.released.extend(presumed);
        self.arrivals += 1;
        self.released_at = self.arrivals;
        self.moved_at = Instant::now();
    }

    /// Who a new command works for: the request whose code is running, or else one that has not
    /// come to the database, or was left behind silent. `true` when it is not the running one.
    fn sender(&self, conns: &BTreeMap<u64, Conn>) -> Option<(usize, bool)> {
        let at_database = |k: usize| {
            conns.values().any(|c| {
                // A presumed command may be of a worker.
                c.owner == Some(k)
                    && !matches!(c.phase, Phase::Idle | Phase::Doubt)
                    && c.whose != Whose::Presumed
            })
        };
        let running = self.running.filter(|k| !self.finished[k - 1]);
        let away = (1..=self.launched.len())
            .filter(|k| Some(*k) != running)
            .find(|k| self.launched[k - 1] && !self.finished[k - 1] && !at_database(*k));
        match (running, away) {
            // It waits for the database, and sent what it had to send.
            (Some(k), Some(j)) if at_database(k) && self.moved_at.elapsed() > NEXT_COMMAND => {
                Some((j, true))
            }
            (Some(k), _) => Some((k, false)),
            (None, away) => away.map(|j| (j, true)),
        }
    }
}

impl State {
    /// Request `k` did something, if it is the one that runs. What began just before may be its own
    /// too: it may use several connections at once.
    fn moved(&mut self, k: usize) {
        let Some(burst) = self.burst.as_mut().filter(|b| b.running == Some(k)) else {
            return;
        };
        burst.moved_at = Instant::now();
        for conn in self.conns.values_mut() {
            conn.near |= conn.owner == Some(k) && conn.began_at.elapsed() <= NEXT_COMMAND;
        }
    }

    /// Request `k` went on: it sent a command of its own on `on`, or was answered.
    pub(super) fn went_on(&mut self, k: usize, on: Option<u64>) {
        let Some(burst) = self.burst.as_mut().filter(|b| !b.open) else {
            return;
        };
        let mut doubtful = false;
        for (_, conn) in self.conns.iter_mut().filter(|(id, _)| Some(**id) != on) {
            if conn.owner == Some(k) && conn.phase == Phase::Parked && conn.refutable {
                // It was silent after the last release, so that is not what it waited for.
                doubtful |= conn.arrival > burst.released_at;
                conn.phase = Phase::Idle;
                conn.give_to_service();
            }
        }
        if burst.running == Some(k) {
            let released = std::mem::take(&mut burst.released);
            if !doubtful {
                burst.confirmed.extend(released);
            }
        }
        self.moved(k);
    }

    /// Whether a command of a request that was already answered has been held for longer than `limit`.
    /// It may be of another request, which then waits for it and never comes back.
    pub(super) fn left_waiting(&self, limit: Duration) -> bool {
        let answered = |k: usize| self.burst.as_ref().is_some_and(|b| b.finished[k - 1]);
        self.conns.values().any(|c| {
            c.phase == Phase::Parked
                && c.owner.is_some_and(answered)
                && c.parked_at.elapsed() > limit
        })
    }

    /// What request `k` does, seen from connection `id`, which has a command that may be its own.
    fn elsewhere(&self, k: usize, id: u64) -> Elsewhere {
        let Some(burst) = self.burst.as_ref().filter(|b| !b.finished[k - 1]) else {
            return Elsewhere::GoesOn;
        };
        // The first to come after the request moved is the likeliest. What had come before that is
        // less so, and what is sent on the connection of a worker is the last one.
        let turn = |c: &Conn| (c.of_worker, c.arrival < burst.released_at, c.arrival);
        let own_turn = self.conns.get(&id).map(turn);
        let mut waits = false;
        for (_, conn) in self.conns.iter().filter(|(other, _)| **other != id) {
            if conn.owner != Some(k) {
                continue;
            }
            match (conn.phase, conn.whose) {
                (Phase::Idle, _) => {}
                (Phase::Doubt, _) => waits |= Some(turn(conn)) < own_turn,
                (Phase::Startup, _) | (_, Whose::Unknown | Whose::Presumed) => waits = true,
                _ => return Elsewhere::GoesOn,
            }
        }
        if waits {
            Elsewhere::Waits
        } else {
            Elsewhere::Silent
        }
    }
}

enum Elsewhere {
    /// It has another command of its own, or was answered.
    GoesOn,
    /// It may be waiting for the database or for its turn, so its silence says nothing.
    Waits,
    Silent,
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn wait<'a>(
        &self,
        guard: MutexGuard<'a, State>,
        for_at_most: Duration,
    ) -> MutexGuard<'a, State> {
        let waited = self.changed.wait_timeout(guard, for_at_most);
        waited.unwrap_or_else(|e| e.into_inner()).0
    }

    /// Changes the state and wakes whoever waits for it.
    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.lock());
        self.changed.notify_all();
    }

    /// Changes one connection. What a connection of the burst does counts as activity.
    fn update_conn(&self, id: u64, change: impl FnOnce(&mut Conn)) {
        self.update(|state| {
            if let Some(conn) = state.conns.get_mut(&id) {
                change(conn);
                if !conn.is_background() {
                    state.last_activity = Some(Instant::now());
                }
            }
        });
    }
}

impl PgProxy {
    /// Listens on a free loopback port and forwards to `host:port`, which does not have to be up
    /// yet.
    pub fn start(host: &str, port: u16) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("failed to open a loopback port for the Postgres proxy")?;
        let own_port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            upstream: (host.to_string(), port),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let accept_shared = Arc::clone(&shared);
        let accept = std::thread::Builder::new()
            .name("anabasis-pg-proxy".to_string())
            .spawn(move || accept_loop(&listener, &accept_shared))
            .context("failed to start the Postgres proxy")?;
        Ok(Self {
            shared,
            port: own_port,
            accept: Some(accept),
            redirected: AtomicBool::new(false),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn database(&self) -> String {
        format!("{}:{}", self.shared.upstream.0, self.shared.upstream.1)
    }

    /// `value` with the address of the proxy, when it is a Postgres URL of the database.
    pub(super) fn redirect_url(&self, value: &str) -> Option<String> {
        let (scheme, rest) = value.split_once("://")?;
        if !scheme.contains("postgres") {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let (user, address) = match authority.rsplit_once('@') {
            Some((user, address)) => (format!("{user}@"), address),
            None => (String::new(), authority),
        };
        let (host, port) = match address.rsplit_once(':') {
            Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
            _ => (address, 5432),
        };
        let local = |host: &str| matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1");
        let (own_host, own_port) = &self.shared.upstream;
        if port != *own_port || !(host == own_host || local(host) && local(own_host)) {
            return None;
        }
        self.redirected.store(true, Ordering::Relaxed);
        Some(format!("{scheme}://{user}127.0.0.1:{}{path}", self.port))
    }

    pub(super) fn refused_tls(&self) -> bool {
        self.shared.lock().tls_refused
    }

    pub(super) fn was_redirected(&self) -> bool {
        self.redirected.load(Ordering::Relaxed)
    }

    /// The run is about to send an HTTP request. What the service did until now, it did by itself.
    pub fn request_sent(&self) {
        self.shared.lock().requested = true;
    }

    /// Another run begins with the same service, and with the database made again.
    pub fn next_run(&self) {
        let mut state = self.shared.lock();
        state.requested = false;
        state.kept = true;
        state.last_activity = None;
    }
}

impl Drop for PgProxy {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.shutdown = true;
            for conn in state.conns.values() {
                close(&conn.sockets);
            }
        }
        self.shared.changed.notify_all();
        // Wakes the accept loop, which then sees the flag.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn close(sockets: &[TcpStream]) {
    for socket in sockets {
        let _ = socket.shutdown(Shutdown::Both);
    }
}

fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        let accepted = listener.accept();
        if shared.lock().shutdown {
            break;
        }
        let Ok((client, _)) = accepted else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        workers.retain(|w| !w.is_finished());
        let conn_shared = Arc::clone(shared);
        let spawned = std::thread::Builder::new()
            .name("anabasis-pg-conn".to_string())
            .spawn(move || {
                let _ = serve(client, &conn_shared);
            });
        workers.extend(spawned);
    }
    for worker in workers {
        let _ = worker.join();
    }
}

fn serve(mut client: TcpStream, shared: &Arc<Shared>) -> io::Result<()> {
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
                shared.update(|state| {
                    if let Some(burst) = &mut state.burst {
                        burst.disturb("the service cancelled a command");
                    }
                });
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

    let mut id = 0;
    let sockets = [client.try_clone()?, database.try_clone()?];
    shared.update(|state| {
        id = state.next_id;
        state.next_id += 1;
        // The request that asked for a connection is the one that will use it.
        let sender = state.burst.as_ref().and_then(|b| b.sender(&state.conns));
        let owner = sender.map(|(k, _)| k);
        // Opening it may take longer than all the rest.
        if let Some(k) = owner {
            state.moved(k);
        }
        let conn = Conn {
            sockets,
            phase: Phase::Startup,
            pid: None,
            owner,
            fresh: true,
            // Requests are running, so one of them asked for it.
            serves: owner.is_some(),
            own: BTreeSet::new(),
            of_worker: false,
            in_transaction: false,
            suspect: owner,
            left_behind: false,
            near: false,
            began_at: Instant::now(),
            whose: Whose::Unknown,
            pending: 0,
            answered: false,
            scheduled: false,
            hold_answer: false,
            arrival: 0,
            presumed: None,
            refutable: false,
            aside: false,
            running_since: Instant::now(),
            parked_at: Instant::now(),
        };
        if state.shutdown {
            close(&conn.sockets);
        }
        state.conns.insert(id, conn);
        state.last_activity = Some(Instant::now());
    });

    let answers = {
        let (shared, client, database) = (
            Arc::clone(shared),
            client.try_clone()?,
            database.try_clone()?,
        );
        std::thread::Builder::new()
            .name("anabasis-pg-answers".to_string())
            .spawn(move || {
                let _ = forward_answers(id, &database, &client, &shared);
                close(&[client, database]);
            })?
    };
    let _ = forward_commands(id, &client, &database, shared);
    // Closing the database side at once lets a `DROP DATABASE` that follows go through.
    close(&[client, database]);
    let _ = answers.join();
    shared.update(|state| {
        if let (Some(conn), Some(burst)) = (state.conns.remove(&id), &mut state.burst)
            && conn.owner.is_some()
            && !matches!(conn.phase, Phase::Startup | Phase::Idle)
            // Some pools close a connection as soon as they read an error.
            && !conn.answered
        {
            burst.disturb("a connection closed in the middle of a command");
        }
    });
    Ok(())
}

impl BurstState {
    /// A command that is not held, for the report.
    fn passed(&mut self, sql: &str, neutral: bool) {
        if !neutral && !self.background.iter().any(|s| s == sql) {
            self.background.push(sql.to_string());
        }
    }

    pub(super) fn disturb(&mut self, what: &str) {
        self.disturbed.get_or_insert_with(|| what.to_string());
    }
}

fn connect((host, port): &(String, u16)) -> io::Result<TcpStream> {
    let mut last = io::Error::other("the host has no address");
    let addresses: Vec<SocketAddr> = (host.as_str(), *port).to_socket_addrs()?.collect();
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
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
        let sql = batch_sql(&batch, &mut statements);
        hold(id, &sql, shared);
        // After a `Flush` there is no `ReadyForQuery`. Drivers use it to describe a statement
        // before they run it.
        let ends = last != b'H';
        let runs = ends || !wire::is_neutral(&sql);
        shared.update_conn(id, |conn| {
            conn.pending += usize::from(ends);
            conn.answered = false;
            if runs && conn.phase == Phase::Idle {
                conn.phase = Phase::Running;
                conn.running_since = Instant::now();
            }
        });
        for message in batch.drain(..) {
            to.write_all(&message.raw)?;
        }
        to.flush()?;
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

/// Decides whose command this is and, in a burst, waits until it is released.
fn hold(id: u64, sql: &str, shared: &Shared) {
    let mut state = shared.lock();
    // The commands of a pipeline go one at a time.
    while state.burst.as_ref().is_some_and(|b| !b.open)
        && !state.shutdown
        && state.conns.get(&id).is_some_and(|c| c.pending > 0)
    {
        state = shared.wait(state, Duration::from_millis(50));
    }
    let neutral = wire::is_neutral(sql);
    let State {
        conns,
        burst,
        requested,
        background_sql,
        kept,
        ..
    } = &mut *state;
    let Some(burst) = burst.as_mut().filter(|b| !b.open) else {
        // Every transaction ends with the same words, so they do not tell whose it is.
        let tells = !neutral && !wire::ends_transaction(sql);
        if let Some(conn) = conns.get_mut(&id) {
            conn.fresh = false;
            conn.serves |= tells && *requested && !background_sql.contains(sql);
        }
        let by_itself = !*kept || background_sql.contains(sql);
        if tells && !*requested && by_itself {
            background_sql.insert(sql.to_string());
            if let Some(conn) = conns.get_mut(&id) {
                conn.own.insert(sql.to_string());
            }
        }
        return;
    };
    // Every transaction ends with the same words.
    let by_itself = background_sql.contains(sql) || wire::ends_transaction(sql);
    let sender = burst.sender(conns);
    let near = burst.moved_at.elapsed() <= NEXT_COMMAND;
    // The request that asked for this connection, unless it is busy on another one: a pool may
    // open several at once for the requests to come.
    let busy = |k: usize| {
        let mut conns = conns.values();
        conns.any(|c| c.owner == Some(k) && !matches!(c.phase, Phase::Idle | Phase::Startup))
    };
    let opened_by = conns
        .get(&id)
        .filter(|c| c.fresh)
        .and_then(|c| c.owner)
        .filter(|k| !burst.finished[k - 1] && !busy(*k));
    let Some(conn) = conns.get_mut(&id) else {
        return;
    };
    if !conn.in_transaction {
        let (k, left_behind) = opened_by.map(|k| (k, false)).or(sender).unzip();
        conn.suspect = k;
        conn.left_behind = left_behind.unwrap_or(false);
        conn.near = (near || opened_by.is_some()) && !conn.left_behind;
        conn.began_at = Instant::now();
        conn.owner = k;
        conn.whose = Whose::Unknown;
        conn.refutable = true;
        conn.aside = false;
    }
    conn.fresh = false;
    let Some(k) = conn.suspect else {
        conn.give_to_service();
        burst.passed(sql, neutral);
        return;
    };
    if neutral {
        conn.scheduled = conn.whose != Whose::Service;
        conn.hold_answer = false;
        return;
    }
    burst.arrivals += 1;
    conn.arrival = burst.arrivals;
    let whose = match (conn.whose, by_itself) {
        (Whose::Service, true) => Whose::Service,
        // The request went on without this transaction, and yet the service never sent this.
        (Whose::Service, false) => {
            conn.aside = true;
            Whose::Presumed
        }
        (Whose::Unknown, true) => {
            let whose;
            conn.phase = Phase::Doubt;
            conn.of_worker = !conn.serves && conn.own.contains(sql);
            (state, whose) = tell_whose(id, state, shared);
            if let Some(conn) = state.conns.get_mut(&id) {
                conn.phase = Phase::Idle;
            }
            whose
        }
        (Whose::Presumed, _) if conn.aside => Whose::Presumed,
        (Whose::Presumed, true) => Whose::Presumed,
        (Whose::Unknown, false) if conn.left_behind => {
            conn.aside = true;
            Whose::Presumed
        }
        (Whose::Request, _) | (_, false) => Whose::Request,
    };
    if whose == Whose::Request {
        state.went_on(k, Some(id));
    }
    let State { conns, burst, .. } = &mut *state;
    let (Some(conn), Some(burst)) = (conns.get_mut(&id), burst.as_mut().filter(|b| !b.open)) else {
        return;
    };
    if whose == Whose::Service {
        conn.give_to_service();
        burst.passed(sql, neutral);
        return;
    }
    conn.serves |= whose == Whose::Request;
    conn.owner = conn.suspect;
    conn.whose = whose;
    conn.scheduled = true;
    conn.hold_answer = false;
    burst.connections.insert(id);
    conn.presumed = (whose == Whose::Presumed).then_some(conn.arrival);
    conn.refutable &= by_itself && !conn.aside;
    conn.phase = Phase::Parked;
    conn.parked_at = Instant::now();
    state.last_activity = Some(Instant::now());
    shared.changed.notify_all();
    while !state.shutdown
        && state.burst.as_ref().is_some_and(|b| !b.open)
        && state
            .conns
            .get(&id)
            .is_some_and(|c| c.phase == Phase::Parked)
    {
        state = shared.wait(state, Duration::from_millis(50));
    }
    let State { conns, burst, .. } = &mut *state;
    match (conns.get_mut(&id), burst) {
        (Some(conn), _) if conn.phase == Phase::Parked => {
            conn.phase = Phase::Running;
            conn.running_since = Instant::now();
        }
        // The request went on without it.
        (Some(conn), Some(burst)) if conn.is_background() => burst.passed(sql, neutral),
        _ => {}
    }
}

/// Waits until the request in `suspect` tells whether the command of connection `id`, which the
/// service also sends by itself, is its own.
fn tell_whose<'a>(
    id: u64,
    mut state: MutexGuard<'a, State>,
    shared: &'a Shared,
) -> (MutexGuard<'a, State>, Whose) {
    let mut silent_since = Instant::now();
    let mut waited = Duration::ZERO;
    // The burst waits for this too.
    shared.changed.notify_all();
    loop {
        let suspect = state.conns.get(&id).and_then(|c| c.suspect);
        let (Some(k), false) = (suspect, state.shutdown) else {
            return (state, Whose::Service);
        };
        let what = state.elsewhere(k, id);
        let State { conns, burst, .. } = &mut *state;
        let (Some(burst), Some(conn)) = (burst.as_ref().filter(|b| !b.open), conns.get(&id)) else {
            return (state, Whose::Service);
        };
        let of_worker = conn.of_worker;
        let enough = if conn.near && !of_worker {
            SILENCE_AFTER_MOVE
        } else {
            SILENCE
        };
        match what {
            _ if waited >= LONGEST_DOUBT && of_worker => return (state, Whose::Service),
            _ if waited >= LONGEST_DOUBT => return (state, Whose::Presumed),
            Elsewhere::Waits => silent_since = Instant::now(),
            Elsewhere::Silent if silent_since.elapsed() < enough => {}
            Elsewhere::Silent => {
                let refutable = of_worker || !conn.near;
                if let Some(conn) = conns.get_mut(&id) {
                    conn.refutable = refutable;
                }
                return (state, Whose::Presumed);
            }
            Elsewhere::GoesOn if of_worker => return (state, Whose::Service),
            Elsewhere::GoesOn => {
                // It may have sent both at once.
                let aside = conn.near;
                // Or another one was left behind silent, and this is what it does next.
                let next = burst.sender(conns).filter(|(j, behind)| *behind && *j != k);
                let Some(conn) = conns.get_mut(&id) else {
                    return (state, Whose::Service);
                };
                if aside {
                    conn.aside = true;
                    return (state, Whose::Presumed);
                }
                let Some((j, _)) = next else {
                    return (state, Whose::Service);
                };
                conn.suspect = Some(j);
                conn.owner = Some(j);
                conn.left_behind = true;
                silent_since = Instant::now();
            }
        }
        let runs = burst.running == Some(k);
        let left = enough.saturating_sub(silent_since.elapsed());
        let left = left.clamp(Duration::from_millis(1), SILENCE_AFTER_MOVE);
        let since = Instant::now();
        state = shared.wait(state, left);
        if runs {
            waited += since.elapsed();
        }
    }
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
                    shared.update(|state| {
                        if let Some(burst) = &mut state.burst {
                            burst.disturb(what);
                        }
                    });
                }
            }
            // While `COPY` reads from the client, the database ignores the `Sync` of the batch.
            b'G' => shared.update_conn(id, |c| c.pending = 0),
            _ => {}
        }
        if matches!(message.kind, b'C' | b'E' | b's') {
            shared.update_conn(id, |conn| {
                conn.answered = true;
                // It was sent with a `Flush`, so this is all that comes.
                if conn.pending == 0 && conn.phase == Phase::Running {
                    conn.phase = Phase::Idle;
                }
            });
        }
        to.write_all(&message.raw)?;
        if message.kind == b'Z' {
            let in_transaction = message.body() != b"I";
            // The client must not answer before the state says the command ended.
            shared.update_conn(id, |conn| {
                conn.pending = conn.pending.saturating_sub(1);
                conn.in_transaction = in_transaction;
                if conn.pending == 0 && conn.phase != Phase::Parked {
                    conn.phase = Phase::Idle;
                    conn.scheduled = false;
                    conn.hold_answer = false;
                }
            });
            shared.update(|state| {
                let conn = state.conns.get(&id);
                // After a `BEGIN` or the ping of a pool it is not known whose the connection is.
                let owner = conn
                    .filter(|c| c.whose != Whose::Unknown)
                    .and_then(|c| c.owner);
                if let Some(k) = owner {
                    state.moved(k);
                }
            });
        }
        if from.buffer().is_empty() || message.kind == b'Z' {
            to.flush()?;
        }
    }
}

/// The answer of a command that was blocked waits for its turn, so that only one request runs in
/// the service at a time.
fn wait_for_delivery(id: u64, shared: &Shared) {
    let mut state = shared.lock();
    if !state.conns.get(&id).is_some_and(|c| c.hold_answer) {
        return;
    }
    loop {
        let free = state.shutdown || state.burst.as_ref().is_none_or(|b| b.open);
        let State { conns, burst, .. } = &mut *state;
        let Some(conn) = conns.get_mut(&id) else {
            return;
        };
        if free || !conn.hold_answer {
            conn.hold_answer = false;
            return;
        }
        if conn.phase != Phase::Answered {
            conn.phase = Phase::Answered;
            if let Some(burst) = burst {
                burst.arrivals += 1;
                conn.arrival = burst.arrivals;
            }
            state.last_activity = Some(Instant::now());
            shared.changed.notify_all();
        }
        state = shared.wait(state, Duration::from_millis(50));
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

#[cfg(test)]
mod tests {
    use super::*;

    const READY: &[u8] = b"Z\0\0\0\x05I";
    const FLUSH: &[u8] = b"H\0\0\0\x04";
    const SYNC: &[u8] = b"S\0\0\0\x04";

    /// `Parse` or `Bind` of the statement `s`.
    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut raw = vec![kind];
        raw.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        raw.extend_from_slice(body);
        raw
    }

    /// Connects through the proxy to a server that is ready at once.
    fn open(proxy: &PgProxy, server: &TcpListener) -> (TcpStream, TcpStream) {
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port())).unwrap();
        client.write_all(&[0, 0, 0, 8, 0, 3, 0, 0]).unwrap();
        let (mut database, _) = server.accept().unwrap();
        database.read_exact(&mut [0; 8]).unwrap();
        database.write_all(READY).unwrap();
        client.read_exact(&mut [0; 6]).unwrap();
        (client, database)
    }

    fn wait_until(proxy: &PgProxy, holds: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !holds(&proxy.shared.lock()) {
            assert!(Instant::now() < deadline, "it never happened");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn parked(state: &State) -> Vec<Option<usize>> {
        let parked = state.conns.values().filter(|c| c.phase == Phase::Parked);
        parked.map(|c| c.owner).collect()
    }

    fn set_running(proxy: &PgProxy, k: usize) {
        let mut state = proxy.shared.lock();
        let burst = state.burst.as_mut().unwrap();
        burst.launched[k - 1] = true;
        burst.run(k, None, None);
    }

    #[test]
    fn a_statement_described_with_a_flush_is_still_held_when_it_runs() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = PgProxy::start("127.0.0.1", server.local_addr().unwrap().port()).unwrap();
        let (mut client, mut database) = open(&proxy, &server);
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);

        let parse = message(b'P', b"s\0UPDATE t SET a = 1\0\0\0");
        client.write_all(&[&parse, FLUSH].concat()).unwrap();
        database
            .read_exact(&mut vec![0; parse.len() + FLUSH.len()])
            .unwrap();
        let bind = message(b'B', b"\0s\0\0\0\0\0\0\0");
        client.write_all(&[&bind, SYNC].concat()).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
    }

    #[test]
    fn a_connection_opened_ahead_belongs_to_the_request_that_uses_it() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = PgProxy::start("127.0.0.1", server.local_addr().unwrap().port()).unwrap();
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        let (mut first, _database) = open(&proxy, &server);
        let (mut second, _other) = open(&proxy, &server);
        let query = message(b'Q', b"SELECT a FROM t\0");
        first.write_all(&query).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        set_running(&proxy, 2);
        second.write_all(&query).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1), Some(2)]);
    }

    /// Runs `sql` to its end. `state` is what `ReadyForQuery` says: `I`, or `T` in a transaction.
    fn run(client: &mut TcpStream, database: &mut TcpStream, sql: &str, state: u8) {
        client.write_all(&query(sql)).unwrap();
        answer(client, database, sql, state);
    }

    /// Reads `sql` at the database, which only gets it once it is not held, and answers.
    fn answer(client: &mut TcpStream, database: &mut TcpStream, sql: &str, state: u8) {
        let mut got = vec![0; query(sql).len()];
        database.read_exact(&mut got).unwrap();
        assert_eq!(got, query(sql));
        database.write_all(&message(b'Z', &[state])).unwrap();
        client.read_exact(&mut [0; 6]).unwrap();
    }

    fn query(sql: &str) -> Vec<u8> {
        message(b'Q', format!("{sql}\0").as_bytes())
    }

    /// A proxy with two connections, whose service sent `known` by itself, and request 1 running.
    fn service_that_sent(known: &[&str]) -> (PgProxy, [(TcpStream, TcpStream); 2]) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = PgProxy::start("127.0.0.1", server.local_addr().unwrap().port()).unwrap();
        let mut conns = [open(&proxy, &server), open(&proxy, &server)];
        for sql in known {
            let (client, database) = &mut conns[0];
            run(client, database, sql, b'I');
        }
        proxy.request_sent();
        (proxy, conns)
    }

    const CHECK: &str = "SELECT status FROM orders WHERE id = $1";

    #[test]
    fn a_request_that_waits_for_words_the_service_also_sends_is_held() {
        let (proxy, [(mut client, mut database), _]) = service_that_sent(&[CHECK]);
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        run(&mut client, &mut database, "BEGIN", b'T');
        client.write_all(&query(CHECK)).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
    }

    #[test]
    fn a_request_that_goes_on_shows_that_the_command_was_of_a_worker() {
        let (proxy, [(mut worker, mut database), (mut other, _db)]) = service_that_sent(&[CHECK]);
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        run(&mut worker, &mut database, "BEGIN", b'T');
        worker.write_all(&query(CHECK)).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        // Late, and all the same: it was never waiting for the worker.
        other.write_all(&query("SELECT 1")).unwrap();
        answer(&mut worker, &mut database, CHECK, b'T');
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        // The words that end a transaction are the same for all, and it is still the worker's.
        run(&mut worker, &mut database, "COMMIT", b'I');
        let state = proxy.shared.lock();
        let background = &state.burst.as_ref().unwrap().background;
        assert_eq!(background, &[CHECK, "COMMIT"]);
        assert!(state.burst.as_ref().unwrap().confirmed.is_empty());
    }

    #[test]
    fn new_words_in_a_transaction_taken_for_a_workers_are_held() {
        let (proxy, [(mut client, mut database), (mut other, _db)]) = service_that_sent(&[CHECK]);
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        run(&mut client, &mut database, "BEGIN", b'T');
        other.write_all(&query("SELECT 1")).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        run(&mut client, &mut database, CHECK, b'T');
        let write = "UPDATE orders SET status = 'paid'";
        client.write_all(&query(write)).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1), Some(1)]);
    }

    #[test]
    fn a_transaction_that_was_open_when_the_burst_began_is_not_held() {
        let (proxy, [(mut client, mut database), _]) = service_that_sent(&[]);
        run(&mut client, &mut database, "BEGIN", b'T');
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        run(&mut client, &mut database, "SELECT 1", b'T');
        run(&mut client, &mut database, "COMMIT", b'I');
    }

    #[test]
    fn a_request_left_behind_silent_is_held_when_it_comes_back() {
        let (proxy, [(mut late, _db), (mut other, _other)]) = service_that_sent(&[CHECK]);
        let _burst = proxy.begin(2);
        set_running(&proxy, 2);
        set_running(&proxy, 1);
        other.write_all(&query("SELECT 1")).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        std::thread::sleep(NEXT_COMMAND * 2);
        // The connection was of a cron, and a request has used it since.
        proxy.shared.lock().conns.get_mut(&0).unwrap().serves = true;
        late.write_all(&query(CHECK)).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(2), Some(1)]);
    }

    #[test]
    fn a_transaction_sent_together_with_another_command_is_held() {
        let (proxy, [(mut other, _db), (mut client, mut database)]) = service_that_sent(&[CHECK]);
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        other.write_all(&query("INSERT INTO audit")).unwrap();
        run(&mut client, &mut database, "BEGIN", b'T');
        client.write_all(&query(CHECK)).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1), Some(1)]);
    }

    #[test]
    fn a_cron_on_a_connection_of_the_requests_passes_while_the_request_waits() {
        let (proxy, [(mut cron, mut database), (mut other, _db)]) = service_that_sent(&[CHECK]);
        proxy.shared.lock().conns.get_mut(&0).unwrap().serves = true;
        let _burst = proxy.begin(2);
        set_running(&proxy, 1);
        other.write_all(&query("SELECT 1")).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        std::thread::sleep(NEXT_COMMAND * 2);
        run(&mut cron, &mut database, CHECK, b'I');
        assert_eq!(parked(&proxy.shared.lock()), [Some(1)]);
    }

    #[test]
    fn a_command_of_an_answered_request_is_not_held_for_ever() {
        let (proxy, [(mut client, _db), _]) = service_that_sent(&[]);
        let burst = proxy.begin(2);
        set_running(&proxy, 1);
        client.write_all(&query("SELECT 1")).unwrap();
        wait_until(&proxy, |state| parked(state) == [Some(1)]);
        std::thread::sleep(Duration::from_millis(20));
        let limit = Duration::from_millis(10);
        assert!(!proxy.shared.lock().left_waiting(limit));
        burst.finished(1);
        assert!(proxy.shared.lock().left_waiting(limit));
        assert!(!proxy.shared.lock().left_waiting(Duration::from_secs(60)));
    }
}
