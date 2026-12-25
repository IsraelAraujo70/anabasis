//! The wallet service of `examples/python-wallet/WalletLedger.tla`, in process, with bugs that
//! can be switched on. Shared by `explore_e2e` and `corpus`.
#![allow(dead_code)] // each test binary uses only some of the modes

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletMode {
    /// Faithful `WalletLedger` implementation (`InitialBalance = 10`, mutex-safe).
    Clean,
    /// Faithful on sequential requests, but has a TOCTOU double-refund race when
    /// 2+ concurrent `POST /tx/refund` requests arrive for the same APPROVED tx.
    DoubleRefundRace,
    /// `InitialBalance = 5` (`Required = 4`): sequential second open returns 409,
    /// but 2+ concurrent `POST /tx/open` requests race past the balance check and
    /// drop `available` to `-3`.
    ConcurrentOverdraft,
    /// `POST /tx/refund` also accepts a `PROCESSING` transaction, never approved.
    RefundWithoutApproval,
    /// Concurrent `POST /tx/open` requests read the same balance, and the last write wins:
    /// both transactions open, and only one is debited.
    LostUpdate,
    /// Concurrent `POST /tx/open` requests for the same transaction debit it twice.
    DoubleDebitRace,
    /// `POST /tx/open` answers 200 for `t2` and does nothing.
    AcksWithoutEffect,
    /// `POST /tx/open` answers 409 for `t2` and opens it all the same.
    RefusedOpenTakesEffect,
    /// `POST /tx/refund` answers 409 for a `PROCESSING` transaction and refunds it all the same.
    RefusedRefundTakesEffect,
    /// `POST /tx/refund` answers 500 for a transaction it cannot refund.
    RefundCrashes,
    /// `POST /tx/approve` also accepts a `FAILED` transaction, whose debit was given back.
    ApproveRevivesFailed,
    /// Faithful, and answers a repeated request with 200 instead of 409: an idempotent replay.
    IdempotentReplay,
    /// Faithful, and approves each transaction by itself a moment after opening it.
    ApprovesByItself,
    /// Faithful, and fails by itself, a moment later, a transaction nobody approved.
    FailsByItself,
    /// `POST /tx/approve` answers 409 to every transaction.
    RefusesApproval,
    /// `WalletRejects`: starts with 5, and without balance answers 422 and records the rejection.
    RecordsRejections,
    /// The same, but takes the money of what it rejects.
    RejectedOpenDebits,
}

/// How long the service takes to approve by itself: longer than the next request.
const APPROVAL_DELAY: Duration = Duration::from_millis(60);
/// How long it takes to fail by itself: about as long as the next request.
const FAILURE_DELAY: Duration = Duration::from_millis(3);

struct WalletState {
    initial_balance: i64,
    available: i64,
    status: BTreeMap<String, String>,
    debits: BTreeMap<String, i64>,
    refunds: BTreeMap<String, i64>,
    /// Counts the resets, so that a late approval does not reach the next run.
    epoch: u64,
}

impl WalletState {
    fn new(initial_balance: i64) -> Self {
        let mut s = Self {
            initial_balance,
            available: initial_balance,
            status: BTreeMap::new(),
            debits: BTreeMap::new(),
            refunds: BTreeMap::new(),
            epoch: 0,
        };
        s.reset();
        s
    }

    fn reset(&mut self) {
        self.epoch += 1;
        self.available = self.initial_balance;
        self.status.clear();
        self.debits.clear();
        self.refunds.clear();
        for tx in ["t1", "t2"] {
            self.status.insert(tx.to_string(), "NONE".to_string());
            self.debits.insert(tx.to_string(), 0);
            self.refunds.insert(tx.to_string(), 0);
        }
    }

    fn snapshot(&self) -> Value {
        json!({
            "available": self.available,
            "status": self.status,
            "debits": self.debits,
            "refunds": self.refunds,
        })
    }
}

/// Rendezvous used to reliably widen TOCTOU windows for
/// concurrent race tests without adding flakiness under load.
struct RaceWindow {
    /// How long the first request waits for a second one.
    wait: Duration,
    /// Requests in the window, and how many times two of them met.
    mu: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl RaceWindow {
    fn new(wait: Duration) -> Self {
        Self {
            wait,
            mu: Mutex::new((0, 0)),
            cv: Condvar::new(),
        }
    }

    /// Waits up to `wait` for a second concurrent thread to enter the
    /// critical check window; wakes immediately as soon as 2+ threads overlap.
    fn overlap_briefly(&self) {
        let mut in_flight = self.mu.lock().unwrap();
        in_flight.0 += 1;
        if in_flight.0 >= 2 {
            in_flight.1 += 1;
            self.cv.notify_all();
        } else {
            let met = in_flight.1;
            let (guard, _) = self
                .cv
                .wait_timeout_while(in_flight, self.wait, |n| n.1 == met)
                .unwrap();
            in_flight = guard;
        }
        drop(in_flight);
        // Brief yield so both racing threads complete their pre-check before mutating.
        thread::sleep(Duration::from_millis(2));
        let mut in_flight = self.mu.lock().unwrap();
        in_flight.0 -= 1;
    }
}

pub struct WalletServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WalletServer {
    pub fn start(mode: WalletMode) -> Self {
        Self::start_with_window(mode, Duration::from_millis(35))
    }

    /// `window` is how long a racing request waits for its rival. A test that always sends two
    /// can wait long, so that a loaded machine does not hide the race.
    pub fn start_with_window(mode: WalletMode, window: Duration) -> Self {
        Self::launch(mode, window, 0)
    }

    /// Closes the connection of the first `drops` calls without an answer, and stays healthy.
    pub fn start_dropping(mode: WalletMode, drops: usize) -> Self {
        Self::launch(mode, Duration::from_millis(35), drops)
    }

    fn launch(mode: WalletMode, window: Duration, drops: usize) -> Self {
        let drops = Arc::new(AtomicUsize::new(drops));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind wallet test server");
        let port = listener.local_addr().unwrap().port();
        let initial_balance = match mode {
            WalletMode::ConcurrentOverdraft
            | WalletMode::RecordsRejections
            | WalletMode::RejectedOpenDebits => 5,
            _ => 10,
        };
        let state = Arc::new(Mutex::new(WalletState::new(initial_balance)));
        let race_window = Arc::new(RaceWindow::new(window));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    break;
                };
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let state = Arc::clone(&state);
                let race_window = Arc::clone(&race_window);
                let drops = Arc::clone(&drops);
                thread::spawn(move || {
                    handle_connection(stream, mode, &state, &race_window, &drops);
                });
            }
        });

        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for WalletServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn settle_later(
    tx: String,
    status: &'static str,
    back: i64,
    delay: Duration,
    state: Arc<Mutex<WalletState>>,
) {
    let epoch = state.lock().unwrap().epoch;
    thread::spawn(move || {
        thread::sleep(delay);
        let mut st = state.lock().unwrap();
        if st.epoch == epoch && st.status[&tx] == "PROCESSING" {
            st.status.insert(tx, status.to_string());
            st.available += back;
        }
    });
}

fn handle_connection(
    mut stream: TcpStream,
    mode: WalletMode,
    state: &Arc<Mutex<WalletState>>,
    race_window: &RaceWindow,
    drops: &AtomicUsize,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_path = parts[1];
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            content_length = n;
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        return;
    }

    let one_less = |n: usize| n.checked_sub(1);
    if method == "POST"
        && drops
            .try_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
            .is_ok()
    {
        return;
    }

    let (status, payload) = match (method, path) {
        ("GET", "/health") => {
            // Each `anabasis` run hits GET /health once before executing steps,
            // giving every explore iteration, shrink trial, and `anabasis run` clean state.
            let mut st = state.lock().unwrap();
            st.reset();
            (200, json!({"ok": true}))
        }
        ("GET", "/state") => {
            let st = state.lock().unwrap();
            (200, st.snapshot())
        }
        ("POST", "/reset") => {
            let mut st = state.lock().unwrap();
            st.reset();
            (200, json!({"ok": true, "state": st.snapshot()}))
        }
        ("POST", "/tx/open") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            let answer = handle_open(tx, mode, state, race_window);
            let own = match mode {
                WalletMode::ApprovesByItself => Some(("APPROVED", 0, APPROVAL_DELAY)),
                WalletMode::FailsByItself => Some(("FAILED", 4, FAILURE_DELAY)),
                _ => None,
            };
            if let Some((status, back, delay)) = own.filter(|_| answer.0 == 200) {
                settle_later(tx.to_string(), status, back, delay, Arc::clone(state));
            }
            answer
        }
        ("POST", "/tx/approve") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            let mut st = state.lock().unwrap();
            let status = st.status.get(tx).cloned().unwrap_or_default();
            if mode == WalletMode::IdempotentReplay && status == "APPROVED" {
                (200, st.snapshot())
            } else if (mode == WalletMode::RefusesApproval || status != "PROCESSING")
                // BUG: approves a transaction that already failed.
                && !(mode == WalletMode::ApproveRevivesFailed && status == "FAILED")
            {
                (409, json!({"error": "not PROCESSING", "tx": tx}))
            } else {
                st.status.insert(tx.to_string(), "APPROVED".to_string());
                let mut snap = st.snapshot();
                snap["tx"] = json!(tx);
                (200, snap)
            }
        }
        ("POST", "/tx/fail") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            let mut st = state.lock().unwrap();
            let status = st.status.get(tx).cloned().unwrap_or_default();
            if mode == WalletMode::IdempotentReplay && status == "FAILED" {
                (200, st.snapshot())
            } else if status != "PROCESSING" {
                (409, json!({"error": "not PROCESSING", "tx": tx}))
            } else {
                st.status.insert(tx.to_string(), "FAILED".to_string());
                st.available += 4;
                let mut snap = st.snapshot();
                snap["tx"] = json!(tx);
                (200, snap)
            }
        }
        ("POST", "/tx/refund") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            handle_refund(tx, mode, state, race_window)
        }
        _ => (404, json!({"error": "not found"})),
    };

    write_json(&mut stream, status, &payload);
}

fn handle_open(
    tx: &str,
    mode: WalletMode,
    state: &Mutex<WalletState>,
    race_window: &RaceWindow,
) -> (u16, Value) {
    const REQUIRED: i64 = 4;
    if mode == WalletMode::ConcurrentOverdraft {
        // BUG: TOCTOU check performed BEFORE releasing lock and waiting in race window!
        let check_ok = {
            let st = state.lock().unwrap();
            st.status.get(tx).map(String::as_str) == Some("NONE") && st.available >= REQUIRED
        };
        if !check_ok {
            return (409, json!({"error": "cannot open", "tx": tx}));
        }
        race_window.overlap_briefly();
        let mut st = state.lock().unwrap();
        st.available -= REQUIRED;
        st.status.insert(tx.to_string(), "PROCESSING".to_string());
        *st.debits.entry(tx.to_string()).or_insert(0) += 1;
        let mut snap = st.snapshot();
        snap["tx"] = json!(tx);
        return (200, snap);
    }

    if mode == WalletMode::AcksWithoutEffect && tx == "t2" {
        // BUG: success reported for a request that was dropped.
        return (200, json!({"tx": tx}));
    }
    if matches!(mode, WalletMode::LostUpdate | WalletMode::DoubleDebitRace) {
        // BUG: checks and reads the balance outside the lock that writes it.
        let (fresh, read_available) = {
            let st = state.lock().unwrap();
            let fresh = st.status.get(tx).map(String::as_str) == Some("NONE");
            (fresh && st.available >= REQUIRED, st.available)
        };
        if !fresh {
            return (409, json!({"error": "cannot open", "tx": tx}));
        }
        race_window.overlap_briefly();
        let mut st = state.lock().unwrap();
        let base = match mode {
            WalletMode::LostUpdate => read_available,
            _ => st.available,
        };
        st.available = base - REQUIRED;
        st.status.insert(tx.to_string(), "PROCESSING".to_string());
        *st.debits.entry(tx.to_string()).or_insert(0) += 1;
        return (200, st.snapshot());
    }

    let mut st = state.lock().unwrap();
    if !st.status.contains_key(tx) {
        return (400, json!({"error": "unknown tx", "tx": tx}));
    }
    if st.status.get(tx).map(String::as_str) != Some("NONE") {
        if mode == WalletMode::IdempotentReplay {
            return (200, st.snapshot());
        }
        return (409, json!({"error": "already opened", "tx": tx}));
    }
    if st.available < REQUIRED
        && matches!(
            mode,
            WalletMode::RecordsRejections | WalletMode::RejectedOpenDebits
        )
    {
        st.status.insert(tx.to_string(), "REJECTED".to_string());
        if mode == WalletMode::RejectedOpenDebits {
            // BUG: the rejected transaction is debited.
            st.available -= REQUIRED;
        }
        return (422, json!({"error": "insufficient balance", "tx": tx}));
    }
    if st.available < REQUIRED {
        return (409, json!({"error": "insufficient balance"}));
    }
    st.available -= REQUIRED;
    st.status.insert(tx.to_string(), "PROCESSING".to_string());
    *st.debits.entry(tx.to_string()).or_insert(0) += 1;
    if mode == WalletMode::RefusedOpenTakesEffect && tx == "t2" {
        // BUG: refusal reported for a request that was carried out.
        return (409, json!({"error": "cannot open", "tx": tx}));
    }
    let mut snap = st.snapshot();
    snap["tx"] = json!(tx);
    (200, snap)
}

fn handle_refund(
    tx: &str,
    mode: WalletMode,
    state: &Mutex<WalletState>,
    race_window: &RaceWindow,
) -> (u16, Value) {
    const AMOUNT: i64 = 3;
    if mode == WalletMode::DoubleRefundRace {
        // BUG: TOCTOU check on APPROVED & refunds == 0 outside mutation lock!
        let check_ok = {
            let st = state.lock().unwrap();
            st.status.get(tx).map(String::as_str) == Some("APPROVED")
                && st.refunds.get(tx).copied().unwrap_or(0) == 0
        };
        if !check_ok {
            return (409, json!({"error": "cannot refund", "tx": tx}));
        }
        race_window.overlap_briefly();
        let mut st = state.lock().unwrap();
        st.status.insert(tx.to_string(), "REFUNDED".to_string());
        st.available += AMOUNT;
        *st.refunds.entry(tx.to_string()).or_insert(0) += 1;
        let mut snap = st.snapshot();
        snap["tx"] = json!(tx);
        return (200, snap);
    }

    let mut st = state.lock().unwrap();
    if !st.status.contains_key(tx) {
        return (400, json!({"error": "unknown tx", "tx": tx}));
    }
    let status = st.status.get(tx).cloned().unwrap_or_default();
    let refundable = match status.as_str() {
        "APPROVED" => true,
        // BUG: refunds a transaction nobody approved.
        "PROCESSING" => matches!(
            mode,
            WalletMode::RefundWithoutApproval | WalletMode::RefusedRefundTakesEffect
        ),
        "REFUNDED" if mode == WalletMode::IdempotentReplay => return (200, st.snapshot()),
        _ => false,
    };
    if !refundable && mode == WalletMode::RefundCrashes {
        return (500, json!({"error": "internal error", "tx": tx}));
    }
    if !refundable || st.refunds.get(tx).copied().unwrap_or(0) != 0 {
        return (409, json!({"error": "cannot refund", "tx": tx}));
    }
    st.status.insert(tx.to_string(), "REFUNDED".to_string());
    st.available += AMOUNT;
    st.refunds.insert(tx.to_string(), 1);
    if status == "PROCESSING" && mode == WalletMode::RefusedRefundTakesEffect {
        // BUG: refusal reported for a request that was carried out.
        return (409, json!({"error": "cannot refund", "tx": tx}));
    }
    let mut snap = st.snapshot();
    snap["tx"] = json!(tx);
    (200, snap)
}

fn write_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}
