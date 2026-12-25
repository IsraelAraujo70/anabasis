//! Serves what `providers/<name>.ts` says, inside the binary: routes and answers on a loopback
//! port. A route with several answers holds each call until the scenario chooses one
//! (`await bank.answers('paid')`), when the scenario speaks for that provider.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufReader, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::chaos::{read_http_request, write_http_response};
use crate::redact;

/// How long the service may take to send a request that it began.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// What a file of `providers/` says.
#[derive(Debug, Clone, PartialEq)]
pub struct StandIn {
    pub name: String,
    /// The variable of the service with its address.
    pub env_var: String,
    pub routes: Vec<Route>,
    /// The scenario chooses its answers. Otherwise each route gives its first one.
    pub holds: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub method: String,
    /// `/charges/{id}`
    pub path: String,
    pub answers: Answers,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answers {
    Always(Reply),
    /// By name, in the order of the file.
    OneOf(Vec<(String, Reply)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    /// With `{id}` of the path and `{body.x}` of the request.
    pub body: Value,
}

/// A call that waits for its answer.
struct Held {
    number: usize,
    route: usize,
    /// What the request had, for the reply.
    given: Value,
    shown: Value,
}

#[derive(Default)]
struct State {
    calls: usize,
    /// Calls held since the start, also the ones answered by now.
    held_ever: usize,
    held: VecDeque<Held>,
    /// The answer chosen for a call, by its number.
    chosen: BTreeMap<usize, Option<Reply>>,
    /// How many times each answer was given, and each route was called.
    counts: BTreeMap<String, usize>,
    /// Requests that no route of the file takes.
    unknown: Vec<String>,
    /// Calls whose answer nobody was there to hear.
    unheard: Vec<String>,
    stopped: bool,
    /// What the run found to be secret.
    secrets: Vec<String>,
}

struct Inner {
    plan: StandIn,
    port: u16,
    log: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
}

/// A stand-in that is being served.
#[derive(Clone)]
pub struct Handle(Arc<Inner>);

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StandIn({} at {})", self.0.plan.name, self.0.port)
    }
}

/// The stand-ins of a run. Dropping them stops the servers and frees the ports.
pub struct Running {
    handles: Vec<Handle>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    /// Serves each stand-in on a port from the base on, after those that are taken, and writes its
    /// calls to `provider-<name>.log.jsonl`.
    pub fn start(
        plans: &[StandIn],
        (base, taken): (u16, usize),
        evidence_dir: &Path,
    ) -> Result<Running> {
        let mut running = Running {
            handles: Vec::new(),
            threads: Vec::new(),
        };
        for (i, plan) in plans.iter().enumerate() {
            let port = (u16::try_from(taken + i).ok())
                .and_then(|i| base.checked_add(i))
                .context("there is no port left for the stand-ins")?;
            let failed = || format!("the stand-in '{}' cannot use the port {port}", plan.name);
            let listener = bind(port).with_context(failed)?;
            let log = evidence_dir.join(format!("provider-{}.log.jsonl", plan.name));
            std::fs::write(&log, "").with_context(|| format!("cannot write {}", log.display()))?;
            let inner = Arc::new(Inner {
                plan: plan.clone(),
                port,
                log,
                state: Mutex::default(),
                changed: Condvar::new(),
            });
            running.handles.push(Handle(inner.clone()));
            running
                .threads
                .push(std::thread::spawn(move || serve(&listener, &inner)));
        }
        Ok(running)
    }

    pub fn env_vars(&self) -> BTreeMap<String, String> {
        let of = |h: &Handle| (h.0.plan.env_var.clone(), h.url());
        self.handles.iter().map(of).collect()
    }

    pub fn handles(&self) -> BTreeMap<String, Handle> {
        let of = |h: &Handle| (h.0.plan.name.clone(), h.clone());
        self.handles.iter().map(of).collect()
    }
}

/// The last run may be closing the same port.
fn bind(port: u16) -> Result<TcpListener> {
    let started = Instant::now();
    loop {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return Ok(listener),
            Err(e) if started.elapsed() > READ_TIMEOUT => bail!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        for h in &self.handles {
            h.0.lock().stopped = true;
            h.0.changed.notify_all();
            // Wakes the thread that waits for a connection.
            let at = SocketAddr::from((Ipv4Addr::LOCALHOST, h.0.port));
            let _ = TcpStream::connect_timeout(&at, Duration::from_millis(250));
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_log(&self, line: &Value) {
        let state = self.lock();
        let line = redact::value(line, &state.secrets).to_string();
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&self.log) {
            let _ = writeln!(file, "{line}");
        }
    }
}

impl Handle {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.0.port)
    }

    /// Calls held since the start of the run.
    pub fn held_ever(&self) -> usize {
        self.0.lock().held_ever
    }

    /// The call that is answered next, when one waits.
    pub fn waiting(&self) -> Option<Value> {
        self.0.lock().held.front().map(|h| h.shown.clone())
    }

    /// How many calls wait for an answer.
    pub fn held_now(&self) -> usize {
        self.0.lock().held.len()
    }

    /// Gives this answer to the call that has waited for longest. `None` when none waits, and an
    /// error when its route has no such answer.
    pub fn answer(&self, word: &str) -> Option<Result<Value, String>> {
        let mut state = self.0.lock();
        let held = state.held.front()?;
        let route = &self.0.plan.routes[held.route];
        let reply = match &route.answers {
            Answers::OneOf(all) => all.iter().find(|(w, _)| w == word),
            Answers::Always(_) => None,
        };
        let Some((_, reply)) = reply else {
            return Some(Err(format!(
                "the service called {} {} of '{}', which has no answer '{word}'",
                route.method, route.path, self.0.plan.name
            )));
        };
        let reply = filled(reply, &held.given);
        let held = state.held.pop_front().expect("it is there");
        let shown = json!({
            "call": held.shown,
            "answer": word,
            "reply": { "status": reply.status, "body": reply.body },
        });
        *state.counts.entry(word.to_string()).or_default() += 1;
        state.chosen.insert(held.number, Some(reply));
        drop(state);
        self.0.changed.notify_all();
        Some(Ok(shown))
    }

    /// What it counted: `calls`, each answer given, and the calls of each route
    /// (`POST /charges`).
    pub fn counts(&self) -> Value {
        let state = self.0.lock();
        let mut all = Map::from_iter([("calls".to_string(), Value::from(state.calls))]);
        for route in &self.0.plan.routes {
            let mut names = vec![format!("{} {}", route.method, route.path)];
            if let Answers::OneOf(answers) = &route.answers {
                names.extend(answers.iter().map(|(word, _)| word.clone()));
            }
            for name in names {
                let count = state.counts.get(&name).copied().unwrap_or(0);
                all.insert(name, Value::from(count));
            }
        }
        Value::Object(all)
    }

    /// Hides in the log what the run found to be secret, also in what is still to come.
    pub fn mask_log(&self, secrets: &[String]) {
        let mut state = self.0.lock();
        state.secrets = secrets.to_vec();
        if let Ok(text) = std::fs::read_to_string(&self.0.log) {
            let lines = text.lines().map(|line| match serde_json::from_str(line) {
                Ok(line) => format!("{}\n", redact::value(&line, secrets)),
                Err(_) => format!("{}\n", redact::text(line, secrets)),
            });
            let _ = std::fs::write(&self.0.log, lines.collect::<String>());
        }
    }

    /// What a person has to know about the calls.
    pub fn complaints(&self) -> Vec<String> {
        let state = self.0.lock();
        let name = &self.0.plan.name;
        let unknown = state.unknown.iter().map(|call| {
            format!("the service called {call} at '{name}', and providers/{name}.ts has no such route: it got a 404")
        });
        let unheard = state.unheard.iter().map(|call| {
            format!("the service gave up waiting for the answer of {call} at '{name}'")
        });
        unknown.chain(unheard).collect()
    }
}

fn serve(listener: &TcpListener, inner: &Arc<Inner>) {
    let mut workers = Vec::new();
    for stream in listener.incoming() {
        if inner.lock().stopped {
            break;
        }
        let Ok(stream) = stream else { continue };
        let inner = inner.clone();
        workers.push(std::thread::spawn(move || answer_one(stream, &inner)));
        workers.retain(|w: &JoinHandle<()>| !w.is_finished());
    }
    for w in workers {
        let _ = w.join();
    }
}

/// The values of `{x}` in a path.
fn matched(pattern: &str, path: &str) -> Option<Map<String, Value>> {
    let (pattern, path) = (pattern.trim_matches('/'), path.trim_matches('/'));
    let (mut a, mut b) = (pattern.split('/'), path.split('/'));
    let mut given = Map::new();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Some(given),
            (Some(p), Some(text)) => match p.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                Some(name) if !text.is_empty() => {
                    given.insert(name.to_string(), Value::from(text));
                }
                _ if p == text => {}
                _ => return None,
            },
            _ => return None,
        }
    }
}

fn answer_one(mut stream: TcpStream, inner: &Inner) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let Ok(reading) = stream.try_clone() else {
        return;
    };
    let Some(request) = read_http_request(&mut BufReader::new(reading)) else {
        return;
    };
    let path = request.path.split('?').next().unwrap_or_default();
    let shown = json!({ "method": request.method, "path": request.path, "body": request.body });
    let label = format!("{} {path}", request.method);
    let route = (inner.plan.routes.iter().enumerate()).find_map(|(i, r)| {
        let given = (r.method == request.method).then(|| matched(&r.path, path))??;
        Some((i, r, given))
    });
    let Some((at, route, mut given)) = route else {
        inner.write_log(&json!({ "request": shown, "status": 404, "route": null }));
        inner.lock().unknown.push(label);
        let body = json!({ "error": "no such route" }).to_string();
        let _ = reply_with(&mut stream, 404, body.as_bytes());
        return;
    };
    given.insert("body".into(), request.body.clone());
    let given = Value::Object(given);

    let mut state = inner.lock();
    state.calls += 1;
    let number = state.calls;
    let called = format!("{} {}", route.method, route.path);
    *state.counts.entry(called.clone()).or_default() += 1;
    let reply = match &route.answers {
        Answers::Always(reply) => Some(filled(reply, &given)),
        Answers::OneOf(all) if !inner.plan.holds => {
            let (word, reply) = &all[0];
            *state.counts.entry(word.clone()).or_default() += 1;
            Some(filled(reply, &given))
        }
        Answers::OneOf(_) => {
            state.held_ever += 1;
            state.held.push_back(Held {
                number,
                route: at,
                given: given.clone(),
                shown: shown.clone(),
            });
            inner.changed.notify_all();
            while !state.stopped && !state.chosen.contains_key(&number) {
                state = (inner.changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
            }
            state.chosen.remove(&number).flatten()
        }
    };
    drop(state);
    // The run is over, and nobody answers any more.
    let Some(Reply { status, body }) = reply else {
        return;
    };
    inner.write_log(&json!({
        "request": shown,
        "route": called,
        "status": status,
        "reply": body,
    }));
    let text = match &body {
        Value::Null => String::new(),
        body => body.to_string(),
    };
    if reply_with(&mut stream, status, text.as_bytes()).is_err() {
        inner.lock().unheard.push(label);
    }
}

fn filled(reply: &Reply, given: &Value) -> Reply {
    Reply {
        status: reply.status,
        body: fill(&reply.body, given),
    }
}

fn reply_with(stream: &mut TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let headers = [("content-type".to_string(), "application/json".to_string())];
    write_http_response(stream, status, &headers, body)
}

/// Puts what the request had in the place of `{id}` and `{body.x}`. A text that is only one of
/// them becomes the value itself, so a number stays one.
fn fill(value: &Value, given: &Value) -> Value {
    match value {
        Value::String(text) => {
            let whole = text.strip_prefix('{').and_then(|t| t.strip_suffix('}'));
            if let Some(path) = whole.filter(|t| !t.contains(['{', '}'])) {
                return crate::json_match::lookup(given, path)
                    .cloned()
                    .unwrap_or(Value::Null);
            }
            let mut out = String::new();
            let mut rest = text.as_str();
            while let Some((before, after)) = rest.split_once('{') {
                let Some((path, after)) = after.split_once('}') else {
                    break;
                };
                out.push_str(before);
                match crate::json_match::lookup(given, path) {
                    Some(Value::String(s)) => out.push_str(s),
                    Some(Value::Null) | None => {}
                    Some(other) => out.push_str(&other.to_string()),
                }
                rest = after;
            }
            out.push_str(rest);
            Value::from(out)
        }
        Value::Array(all) => all.iter().map(|v| fill(v, given)).collect(),
        Value::Object(all) => (all.iter())
            .map(|(k, v)| (k.clone(), fill(v, given)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}
