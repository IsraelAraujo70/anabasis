//! Runs one concurrent burst with the proxy holding its commands.
//!
//! Only one request runs in the service at a time. A step releases one command, then waits until
//! the request behind it comes back: with its next command, with its HTTP answer, or stuck on a
//! lock. That is what makes the same plan give the same order again, and what tells which request a
//! connection works for, because a pool hands connections out as it likes.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cause::Cause;
use crate::config::DatabaseKind;
use crate::redact;

use super::proxy::{
    BurstState, Conn, PgProxy, Phase, SILENCE, SILENCE_AFTER_MOVE, Shared, State, Whose,
};
use super::schedule::{Choice, Chooser, Plan, Standing};
use super::{mysql, pg};

/// Silence that ends a step once the request is back: a request may use two connections at once.
const LINGER: Duration = Duration::from_millis(2);
/// How long the running request may stay silent before another one goes: it may be waiting for
/// something that a held request has.
const SETTLE: Duration = Duration::from_millis(250);
/// The same, for the first command of a request.
const FIRST_SETTLE: Duration = Duration::from_millis(500);
/// The same, when nothing that is held can be what it waits for: the first request, and a
/// connection that is being opened.
const ALONE_SETTLE: Duration = Duration::from_secs(5);
/// How long to wait for the request a followed order asks for.
const FOLLOW_WAIT: Duration = Duration::from_millis(500);
/// How long a command runs before the database is asked whether it waits for a lock.
const BLOCK_CHECK_AFTER: Duration = Duration::from_millis(3);
/// The longest a request may be kept waiting by the schedule. Past that, a timeout of the service
/// could answer instead of its logic: pools and transactions often allow 2 to 5 s.
const HOLD_LIMIT: Duration = Duration::from_millis(1500);

/// What happened in a burst.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BurstReport {
    /// The request each command belonged to, in the order they were released.
    pub order: Vec<usize>,
    /// For each request, how many of its commands went before it was answered. The ones after
    /// that, which the service sends when the request is over, are in `order` too, but a switch
    /// there hands over to another request only because this one is already done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before_answer: Vec<usize>,
    /// Database connections that worked for the burst.
    pub connections: usize,
    /// The most requests that were at the database at the same time.
    pub together: usize,
    /// Commands that waited for a lock, while the request that held it went on.
    pub lock_waits: usize,
    /// Commands of a followed order that did not match what the service sent.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unmatched: usize,
    /// Commands that belong to no request, and were not held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<String>,
    /// Why the order was not controlled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncontrolled: Option<String>,
    /// Whose problem that is: `spec` when the service or the order asked for leaves nothing to
    /// control, `environment` when another try may go better.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// The hold itself may have changed an answer, so not even a failure can be trusted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disturbed: bool,
}

impl BurstReport {
    /// The order as it is written in `interleave.order`.
    pub fn describe_order(&self) -> String {
        let order: Vec<String> = self.order.iter().map(usize::to_string).collect();
        format!("[{}]", order.join(", "))
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// One burst. Request threads call [`Burst::wait_launch`] and [`Burst::finished`], and one more
/// thread calls [`Burst::drive`].
pub struct Burst<'a> {
    shared: &'a Shared,
    requests: usize,
}

impl PgProxy {
    /// Starts holding commands. One burst at a time.
    pub fn begin(&self, requests: usize) -> Burst<'_> {
        let mut state = self.shared.lock();
        for conn in state.conns.values_mut() {
            conn.belongs_to_no_request();
        }
        state.burst = Some(BurstState::new(requests));
        drop(state);
        Burst {
            shared: &self.shared,
            requests,
        }
    }
}

impl Drop for Burst<'_> {
    fn drop(&mut self) {
        self.shared.lock().burst = None;
        self.shared.changed.notify_all();
    }
}

impl Burst<'_> {
    /// Blocks until request `k` (from 1) may be sent.
    pub fn wait_launch(&self, k: usize) {
        let mut state = self.shared.lock();
        while state
            .burst
            .as_ref()
            .is_some_and(|b| !b.open && !b.launched[k - 1])
        {
            state = self.shared.wait(state, Duration::from_millis(50));
        }
    }

    /// Request `k` was answered, or failed.
    pub fn finished(&self, k: usize) {
        let mut state = self.shared.lock();
        state.last_activity = Some(Instant::now());
        if let Some(burst) = &mut state.burst {
            burst.finished[k - 1] = true;
        }
        state.went_on(k, None);
        drop(state);
        self.shared.changed.notify_all();
    }

    /// Schedules the burst until every request is answered. `database_url` is where to ask who
    /// waits for whom, if the proxy got no address for that; it does not go through the proxy.
    pub fn drive(&self, plan: Plan, database_url: &str) -> BurstReport {
        let mut driver = Driver {
            shared: self.shared,
            chooser: Chooser::new(plan),
            locks: None,
            order: Vec::new(),
            meetings: BTreeSet::new(),
            answered_at: vec![None; self.requests],
            lock_waits: 0,
            launched_at: vec![None; self.requests],
            ran: vec![Duration::ZERO; self.requests],
        };
        let url = self.shared.admin_url.as_deref().unwrap_or(database_url);
        let mut why = match Locks::connect(self.shared.kind, url) {
            Ok(locks) => {
                driver.locks = Some(locks);
                driver.run().err()
            }
            Err(stop) => Some(stop),
        };
        // From here on nothing is held.
        let mut state = self.shared.lock();
        if let Some(burst) = &mut state.burst {
            burst.open = true;
        }
        self.shared.changed.notify_all();
        while state
            .burst
            .as_ref()
            .is_some_and(|b| b.finished.iter().any(|f| !f))
        {
            state = self.shared.wait(state, Duration::from_millis(50));
        }

        let tls_refused = state.tls_refused;
        let burst = state.burst.as_ref();
        let connections = burst.map_or(0, |b| b.connections.len());
        let together = burst.map_or(0, |b| driver.together(&b.confirmed));
        let disturbed = burst.and_then(|b| b.disturbed.clone());
        let held_too_long = why.as_ref().is_some_and(|(_, why)| why == HELD_TOO_LONG);
        let is_disturbed = held_too_long || disturbed.is_some();
        let few = || {
            match connections {
            0 if tls_refused => super::burst::tls_refused(self.shared.kind),
            0 if self.shared.kind == DatabaseKind::Mysql => "no command of the requests reached the database through the proxy: give the service {{interleave.port}} where it takes the port of the database".to_string(),
            0 => "no command of the requests reached the database".to_string(),
            1 => "only 1 connection reached the database, so there was no order to choose (a pool of size 1?)".to_string(),
            _ => "no two requests were at the database at the same time".to_string(),
        }
        };
        let (cause, uncontrolled) = disturbed
            .map(|what| (Cause::Environment, what))
            .or_else(|| why.take())
            .or_else(|| (together < 2).then(|| (Cause::Spec, few())))
            .unzip();
        // A request whose answer the driver did not see before it stopped has no commands after it.
        let before_answer = (1..=self.requests)
            .map(|k| {
                driver.answered_at[k - 1]
                    .unwrap_or_else(|| driver.order.iter().filter(|o| **o == k).count())
            })
            .collect();
        BurstReport {
            order: driver.order,
            before_answer,
            connections,
            together,
            lock_waits: driver.lock_waits,
            unmatched: driver.chooser.left_over(),
            background: burst.map_or_else(Vec::new, |b| {
                let shown = b.background.iter();
                shown.map(|sql| redact::marked(sql, 200)).collect()
            }),
            uncontrolled,
            cause,
            disturbed: is_disturbed,
        }
    }
}

pub(super) fn tls_refused(kind: DatabaseKind) -> String {
    let instead = match kind {
        DatabaseKind::Postgres => "use sslmode=disable",
        DatabaseKind::Mysql => "turn it off for this database",
    };
    format!("the service asks for TLS, which the proxy of interleave does not offer: {instead}")
}
const HELD_TOO_LONG: &str = "a request was held for 1.5 s, long enough for a timeout of the service to answer instead of its logic";

/// Why the driver stopped ordering, and whose problem it is.
pub(super) type Stop = (Cause, String);

pub(super) fn no_locks(e: &dyn std::fmt::Display) -> Stop {
    let why = format!("cannot ask the database about locks: {e}");
    (Cause::Environment, why)
}

/// Where to ask who waits for whom.
enum Locks {
    Postgres(Box<pg::Locks>),
    Mysql(mysql::Locks),
}

impl Locks {
    fn connect(kind: DatabaseKind, url: &str) -> Result<Self, Stop> {
        match kind {
            DatabaseKind::Postgres => pg::Locks::connect(url)
                .map(|locks| Self::Postgres(Box::new(locks)))
                .map_err(|e| no_locks(&e)),
            DatabaseKind::Mysql => mysql::Locks::connect(url)
                .map(Self::Mysql)
                .map_err(|e| no_locks(&format!("{e:#}"))),
        }
    }

    /// For each connection that waits, those that keep it waiting: at least for the ones `asked`,
    /// and for whoever of the others is in their way and not one of `ours`. `None` while the
    /// database does not say how it is now.
    fn waits(
        &mut self,
        asked: &[i32],
        ours: &BTreeSet<i32>,
    ) -> Result<Option<BTreeMap<i32, Vec<i32>>>, Stop> {
        let locks = match self {
            Self::Mysql(locks) => return locks.waits(asked),
            Self::Postgres(locks) => locks,
        };
        let mut waits: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
        let mut next = asked.to_vec();
        while !next.is_empty() {
            let mut found = Vec::new();
            for (pid, blockers) in locks.blockers(&next).map_err(|e| no_locks(&e))? {
                found.extend(blockers.iter().copied().filter(|p| !ours.contains(p)));
                waits.insert(pid, blockers);
            }
            found.retain(|pid| !waits.contains_key(pid));
            next = found;
        }
        Ok(Some(waits))
    }
}

struct Driver<'a> {
    shared: &'a Shared,
    chooser: Chooser,
    locks: Option<Locks>,
    order: Vec<usize>,
    /// Requests that were at the database at the same time: for each one `None`, or the number of
    /// its command when that one is only presumed to be its own.
    meetings: BTreeSet<Vec<Option<u64>>>,
    /// How many commands of each request had been released when its answer was seen.
    answered_at: Vec<Option<usize>>,
    lock_waits: usize,
    launched_at: Vec<Option<Instant>>,
    /// How long each request was the one running.
    ran: Vec<Duration>,
}

impl Driver<'_> {
    fn run(&mut self) -> Result<(), Stop> {
        let mut settle = FIRST_SETTLE;
        for k in 1..=self.launched_at.len() {
            {
                let mut state = self.shared.lock();
                state.last_activity = Some(Instant::now());
                if let Some(burst) = &mut state.burst {
                    burst.launched[k - 1] = true;
                    burst.run(k, None, None);
                }
            }
            self.launched_at[k - 1] = Some(Instant::now());
            self.shared.changed.notify_all();
            let back = self.wait_quiet(k, if k == 1 { ALONE_SETTLE } else { settle })?;
            if k > 1 && !back {
                // It waits for something, and the next ones probably will too.
                settle /= 2;
            }
        }
        let mut missing_since: Option<Instant> = None;
        loop {
            self.check_limit()?;
            if self.deliver_answer()? {
                continue;
            }
            let standing = self.standing();
            if standing.iter().all(|s| *s == Standing::Finished) {
                return Ok(());
            }
            self.note_meeting();
            match self.chooser.choose(&standing) {
                Choice::Release(k) => {
                    missing_since = None;
                    self.let_it_speak(k);
                    // The command may just have turned out to be of a worker.
                    if self.release(k, Phase::Parked) {
                        self.order.push(k);
                        self.wait_quiet(k, SETTLE)?;
                    } else {
                        self.chooser.take_back();
                    }
                }
                Choice::Missing(k) => {
                    let since = *missing_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= FOLLOW_WAIT {
                        let why = format!(
                            "the order could not be followed: command {} should be of request {k}, which was not at the database",
                            self.order.len() + 1
                        );
                        return Err((Cause::Spec, why));
                    }
                    self.idle_wait()?;
                }
                Choice::Nobody => self.idle_wait()?,
            }
        }
    }

    fn standing(&mut self) -> Vec<Standing> {
        let shared = self.shared;
        let state = shared.lock();
        let Some(burst) = &state.burst else {
            return Vec::new();
        };
        // Seen under the same lock as the standing, so no command is counted on the wrong side.
        for (i, done) in burst.finished.iter().enumerate() {
            if *done && self.answered_at[i].is_none() {
                self.answered_at[i] = Some(self.order.iter().filter(|k| **k == i + 1).count());
            }
        }
        let of = |k: usize| {
            let has = |phase| {
                let mut conns = state.conns.values();
                conns.any(|c| c.owner == Some(k) && c.phase == phase)
            };
            if has(Phase::Parked) {
                Standing::Ready
            } else if burst.finished[k - 1] {
                Standing::Finished
            } else if has(Phase::Blocked) {
                Standing::Blocked
            } else {
                Standing::Away
            }
        };
        (1..=burst.finished.len()).map(of).collect()
    }

    fn note_meeting(&mut self) {
        let state = self.shared.lock();
        let mut at_database: BTreeMap<usize, Option<u64>> = BTreeMap::new();
        for conn in state.conns.values() {
            if let (Some(k), Phase::Parked | Phase::Blocked) = (conn.owner, conn.phase) {
                let presumed = (conn.whose == Whose::Presumed).then_some(conn.presumed);
                let presumed = presumed.flatten();
                let known = at_database.entry(k).or_insert(presumed);
                // `None` is the least: one command that is surely its own is enough.
                *known = (*known).min(presumed);
            }
        }
        if at_database.len() > 1 {
            self.meetings.insert(at_database.into_values().collect());
        }
    }

    /// The most requests that were at the database at the same time.
    fn together(&self, confirmed: &BTreeSet<u64>) -> usize {
        let sure = |met: &Vec<Option<u64>>| {
            let presumed = met
                .iter()
                .filter(|c| c.is_none_or(|c| confirmed.contains(&c)));
            presumed.count()
        };
        self.meetings.iter().map(sure).max().unwrap_or(0)
    }

    /// Before request `k` takes over with a command that is only presumed to be its own: another
    /// request may just have let it go on, and then what it sends says that the command is not.
    fn let_it_speak(&self, k: usize) {
        let mut state = self.shared.lock();
        if state.burst.as_ref().is_none_or(|b| b.running == Some(k)) {
            return;
        }
        let started = Instant::now();
        let mut silent_since = started;
        while silent_since.elapsed() < SILENCE_AFTER_MOVE && started.elapsed() < SILENCE {
            let of_k = || {
                let conns = state.conns.values();
                conns.filter(|c| c.owner == Some(k) && c.phase != Phase::Idle)
            };
            let opening = |c: &Conn| matches!(c.phase, Phase::Startup | Phase::Running);
            let mut waiting = of_k().filter(|c| !opening(c));
            let first = waiting.next();
            let presumed =
                first.is_some_and(|c| c.phase == Phase::Parked && c.whose == Whose::Presumed);
            if !presumed || waiting.next().is_some() {
                return;
            }
            if of_k().any(opening) {
                silent_since = Instant::now();
            }
            state = self.shared.wait(state, Duration::from_millis(1));
        }
    }

    /// Lets the first waiting connection of request `k` go on. `false` when there is none.
    fn release(&self, k: usize, from: Phase) -> bool {
        let mut state = self.shared.lock();
        let first = state
            .conns
            .values_mut()
            .filter(|c| c.owner == Some(k) && c.phase == from)
            .min_by_key(|c| c.arrival);
        let Some(conn) = first else {
            return false;
        };
        let presumed = conn.presumed;
        let arrival = conn.arrival;
        conn.phase = Phase::Running;
        conn.running_since = Instant::now();
        conn.hold_answer = false;
        let arrival = (from == Phase::Parked && presumed.is_some()).then_some(arrival);
        if let Some(burst) = &mut state.burst {
            burst.run(k, arrival, presumed);
        }
        state.last_activity = Some(Instant::now());
        drop(state);
        self.shared.changed.notify_all();
        true
    }

    /// Delivers the answer of a command that had been blocked, if there is one. It is not a choice:
    /// the database already decided.
    fn deliver_answer(&mut self) -> Result<bool, Stop> {
        let owner = {
            let state = self.shared.lock();
            let answered = state.conns.values().filter(|c| c.phase == Phase::Answered);
            answered.min_by_key(|c| c.arrival).and_then(|c| c.owner)
        };
        let Some(k) = owner else {
            return Ok(false);
        };
        self.release(k, Phase::Answered);
        self.wait_quiet(k, SETTLE)?;
        Ok(true)
    }

    /// Waits for anything to happen while no command can be released.
    fn idle_wait(&mut self) -> Result<(), Stop> {
        let started = Instant::now();
        let state = self.shared.lock();
        let state = self.shared.wait(state, Duration::from_millis(5));
        let nobody_held = !state.conns.values().any(|c| c.phase == Phase::Parked);
        drop(state);
        if nobody_held {
            // The service takes this time by itself, or the database does to find a deadlock.
            for ran in &mut self.ran {
                *ran += started.elapsed();
            }
        }
        self.settle_commands(None)
    }

    /// Waits until request `k` is back and nothing else runs. `false` when it did not come back.
    fn wait_quiet(&mut self, k: usize, settle: Duration) -> Result<bool, Stop> {
        let started = Instant::now();
        let back = loop {
            self.settle_commands(Some(k))?;
            let state = self.shared.lock();
            let quiet = state.last_activity.map_or(Duration::MAX, |t| t.elapsed());
            let back = is_back(&state, k);
            let connecting = state.conns.values().any(|c| c.phase == Phase::Startup);
            // A command that waits to know whether it is of this request, which is never for long.
            let doubt = |c: &Conn| c.phase == Phase::Doubt && c.owner == Some(k);
            let connecting = connecting || !back && state.conns.values().any(doubt);
            let enough = match (connecting, back) {
                (true, _) => ALONE_SETTLE,
                (false, true) => LINGER,
                (false, false) => settle,
            };
            if quiet >= enough {
                break back;
            }
            let left = enough.saturating_sub(quiet).max(Duration::from_millis(1));
            drop(self.shared.wait(state, left));
        };
        self.ran[k - 1] += started.elapsed();
        Ok(back)
    }

    /// Waits until each command of the burst in the database is answered or waits for a lock.
    fn settle_commands(&mut self, running: Option<usize>) -> Result<(), Stop> {
        let mut checked = false;
        loop {
            self.check_limit_except(running)?;
            let state = self.shared.lock();
            let now = Instant::now();
            let of = |phase| {
                let conns = state.conns.values();
                conns.filter(move |c| c.scheduled && c.phase == phase)
            };
            let running_for = of(Phase::Running).map(|c| now.duration_since(c.running_since));
            let longest = running_for.max();
            let blocked = of(Phase::Blocked).count();
            if longest.is_none() && (blocked == 0 || checked) {
                return Ok(());
            }
            // Whatever just ended may have let a blocked command go on.
            if longest.is_none() || longest >= Some(BLOCK_CHECK_AFTER) {
                drop(state);
                checked = self.check_locks()?;
                if longest.is_none() {
                    if !checked {
                        let state = self.shared.lock();
                        drop(self.shared.wait(state, Duration::from_millis(1)));
                    }
                    continue;
                }
            } else {
                drop(state);
            }
            let state = self.shared.lock();
            if state
                .conns
                .values()
                .any(|c| c.scheduled && c.phase == Phase::Running)
            {
                drop(self.shared.wait(state, Duration::from_millis(1)));
                checked = false;
            }
        }
    }

    /// Asks the database which commands of the burst wait for a lock that a connection of the proxy
    /// holds, directly or behind others. `false` when the database does not know yet.
    fn check_locks(&mut self) -> Result<bool, Stop> {
        let (ours, asked): (BTreeSet<i32>, Vec<i32>) = {
            let state = self.shared.lock();
            let in_database = |phase| matches!(phase, Phase::Running | Phase::Blocked);
            let asked = state
                .conns
                .values()
                .filter(|c| c.scheduled && in_database(c.phase));
            (
                // A worker goes on by itself.
                state
                    .conns
                    .values()
                    .filter(|c| !c.is_background())
                    .filter_map(|c| c.pid)
                    .collect(),
                asked.filter_map(|c| c.pid).collect(),
            )
        };
        let Some(locks) = &mut self.locks else {
            return Ok(true);
        };
        let Some(waits) = locks.waits(&asked, &ours)? else {
            return Ok(false);
        };
        let waits_for_us = |pid: i32| {
            let mut seen = BTreeSet::from([pid]);
            let mut stack = vec![pid];
            while let Some(at) = stack.pop() {
                for blocker in waits.get(&at).into_iter().flatten() {
                    if ours.contains(blocker) {
                        return true;
                    }
                    if seen.insert(*blocker) {
                        stack.push(*blocker);
                    }
                }
            }
            false
        };
        let mut state = self.shared.lock();
        for conn in state.conns.values_mut().filter(|c| c.scheduled) {
            let Some(pid) = conn.pid.filter(|p| asked.contains(p)) else {
                continue;
            };
            match (conn.phase, waits_for_us(pid)) {
                (Phase::Running, true) => {
                    conn.phase = Phase::Blocked;
                    // One command can wait for several locks in turn.
                    self.lock_waits += usize::from(!conn.hold_answer);
                    conn.hold_answer = true;
                }
                (Phase::Blocked, false) => {
                    conn.phase = Phase::Running;
                    conn.running_since = Instant::now();
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn check_limit(&self) -> Result<(), Stop> {
        self.check_limit_except(None)
    }

    /// Stops scheduling when a request waited too long for the others.
    fn check_limit_except(&self, running: Option<usize>) -> Result<(), Stop> {
        let state = self.shared.lock();
        let Some(burst) = &state.burst else {
            return Ok(());
        };
        if state.left_waiting(HOLD_LIMIT) {
            return Err((Cause::Environment, HELD_TOO_LONG.to_string()));
        }
        for (i, launched) in self.launched_at.iter().enumerate() {
            if let Some(at) = launched
                && !burst.finished[i]
                && running != Some(i + 1)
                && at.elapsed().saturating_sub(self.ran[i]) > HOLD_LIMIT
            {
                return Err((Cause::Environment, HELD_TOO_LONG.to_string()));
            }
        }
        Ok(())
    }
}

/// Whether request `k` was answered, or has a command waiting here or for a lock.
fn is_back(state: &State, k: usize) -> bool {
    let finished = state.burst.as_ref().is_none_or(|b| b.finished[k - 1]);
    finished
        || state.conns.values().any(|c| {
            c.owner == Some(k)
                && matches!(c.phase, Phase::Parked | Phase::Blocked | Phase::Answered)
        })
}
