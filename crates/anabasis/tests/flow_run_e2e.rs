//! End-to-end tests of `anabasis run` on flow files: the real binary against real services.

#[path = "support/ports.rs"]
mod ports;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

/// Shared JSON HTTP handler base for inline Python test servers.
const HTTP_BASE: &str = r#"
import json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def answer(self, status, body):
        text = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-length", str(len(text)))
        self.end_headers()
        self.wfile.write(text)
"#;

/// Orders that are paid by a worker, some time after the answer.
const SHOP: &str = r#"
import threading, time

orders = {}
MODE = os.environ.get("MODE", "")

def work(order):
    time.sleep(0.3)
    if MODE == "dips":
        orders[order] = {"status": "ASKED", "charges": 2}
        time.sleep(0.7)
    if MODE != "stuck":
        orders[order] = {"status": "paid" if MODE == "strange" else "PAID", "charges": 2 if MODE == "twice" else 1}

class Shop(Handler):
    def do_GET(self):
        who = self.headers.get("x-who")
        name = self.path.split("/")[-1]
        if name == "health":
            return self.answer(200, {})
        if MODE == "private" and who != "test":
            return self.answer(401, {})
        self.answer(200, {"data": orders[name]}) if name in orders else self.answer(404, {})
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        name = self.path.split("/")[2]
        if MODE == "broken":
            return self.answer(500, {"error": "boom"})
        if name in orders:
            return self.answer(200 if MODE == "yes" else 409, {})
        orders[name] = {"status": "ASKED", "charges": 0}
        threading.Thread(target=work, args=(name,)).start()
        self.answer(202, {})

ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Shop).serve_forever()
"#;

const SHOP_FLOW: &str = "import { clock, expect, flow, GET, many, never, POST, readFrom, refused, scenario, service, until } from 'anabasis'

const orders = many('Order', ['a', 'b'], { status: ['NONE', 'ASKED', 'PAID'], charges: 0, note: 0 })

const pay = flow('pay', orders, async (order) => {
  await POST(`/orders/${order}/pay`, { order })
  if (order.status !== 'NONE') return refused()
  order.status = 'ASKED'
})
flow('worker', orders, async (order) => {
  await clock('soon')
  if (order.status !== 'ASKED') return
  order.status = 'PAID'
  order.charges += 1
})

never('charged twice', () => orders.some((o) => o.charges > 1))
never('noted twice', () => orders.some((o) => o.note > 1))

scenario('a payment gets there', async () => {
  await pay('a')
  await until(() => orders.some((o) => o.status === 'PAID'))
  expect(orders.filter((o) => o.charges === 1).length).toBe(1)
})
scenario('the second one is refused', async () => {
  await pay('a')
  await pay('a')
  expect(orders.some((o) => o.status === 'NONE')).toBe(true)
})

service('shop')
readFrom(orders, GET('/orders/{id}'), 'data.{field}')
";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Ran {
    exit: i32,
    json: Value,
    log: String,
}

impl Ran {
    fn scenario(&self, name: &str) -> &Value {
        let all = self.json["scenarios"].as_array().expect(&self.log);
        let found = all.iter().find(|s| s["name"] == name);
        found.unwrap_or_else(|| panic!("no {name}\n{}", self.log))
    }

    fn says(&self, exit: i32, all: &[&str]) {
        assert_eq!(self.exit, exit, "{}", self.log);
        for text in all {
            assert!(self.log.contains(text), "no {text:?} in\n{}", self.log);
        }
    }
}

fn run(dir: &Path, args: &[&str]) -> Ran {
    let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .current_dir(dir)
        .arg("run")
        .args(args)
        .args(["--out", "out"])
        .output()
        .unwrap();
    Ran {
        exit: out.status.code().unwrap_or(-1),
        json: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        log: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The wallet of the examples, on a port of its own.
fn wallet(buggy: bool, change: impl Fn(String) -> String) -> TempDir {
    let from = root().join("examples/python-wallet");
    let dir = tempfile::tempdir().unwrap();
    let flows = dir.path().join("anabasis/flows");
    std::fs::create_dir_all(&flows).unwrap();
    let port = ports::free_port();
    let race = if buggy { " --buggy-race" } else { "" };
    let config = format!(
        "version: 2
services:
  wallet:
    start: \"python3 server.py{race} --port {port}\"
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 50 }}
"
    );
    std::fs::write(dir.path().join("anabasis.yaml"), config).unwrap();
    std::fs::copy(from.join("server.py"), dir.path().join("server.py")).unwrap();
    let setup = "wallet.setup.yaml";
    std::fs::copy(from.join("anabasis/flows").join(setup), flows.join(setup)).unwrap();
    let flow = std::fs::read_to_string(from.join("anabasis/flows/wallet.ts")).unwrap();
    std::fs::write(flows.join("wallet.ts"), change(flow)).unwrap();
    dir
}

fn shop(mode: &str, change: impl Fn(String) -> String) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let port = ports::free_port();
    let config = format!(
        "version: 2
services:
  shop:
    start: python3 shop.py
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 50 }}
    env: {{ PORT: \"{port}\", MODE: \"{mode}\" }}
"
    );
    std::fs::write(dir.path().join("anabasis.yaml"), config).unwrap();
    std::fs::write(dir.path().join("shop.py"), format!("{HTTP_BASE}{SHOP}")).unwrap();
    std::fs::write(dir.path().join("shop.ts"), change(SHOP_FLOW.into())).unwrap();
    dir
}

const WALLET: &str = "anabasis/flows/wallet.ts";
const DOUBLE: &str = "wallet.a_double_click_debits_once";

#[test]
fn the_wallet_is_green_and_says_what_was_read() {
    let dir = wallet(false, |f| f);
    let ran = run(dir.path(), &[WALLET]);
    ran.says(0, &["read wallet.available = 3", "order: by chance"]);
    let scenarios = ran.json["scenarios"].as_array().unwrap();
    assert_eq!(scenarios.len(), 4);
    for s in scenarios {
        assert_eq!(s["status"], "passed", "{}", ran.log);
        assert_eq!(s["claims"][0]["status"], "held");
        assert_eq!(s["claims"][0]["read"][0]["what"], "wallet.available");
    }
    let rule = &ran.json["rules"][0];
    assert_eq!(rule["text"], "negative balance");
    assert_eq!(rule["seen"], true);
    assert_eq!(rule["evidence"].as_array().unwrap().len(), 4);
    // The evidence is where it says.
    let of = &rule["evidence"][0];
    let steps = dir.path().join("out").join(of["file"].as_str().unwrap());
    let steps = std::fs::read_to_string(steps).unwrap();
    let mut lines = steps
        .lines()
        .rev()
        .map(|l| serde_json::from_str::<Value>(l).unwrap());
    let line = lines.find(|l| l["step"] == of["step"]).unwrap();
    assert_eq!(line["type"], "look");
    let file = std::fs::read_to_string(dir.path().join("out/flow-run.json")).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&file).unwrap(), ran.json);
}

#[test]
fn two_debits_at_once_are_red_in_the_service_with_the_race() {
    let dir = wallet(true, |f| f);
    let ran = run(dir.path(), &[WALLET]);
    ran.says(
        1,
        &[
            "✓ open and approve",
            "✗ a double click debits once — FAILED",
            "await together(open('t1'), open('t1'))",
            "never 'debited twice'",
            "txs[t1].debits = 2  ← GET /state → debits.t1",
            "POST /tx/open {\"tx\":\"t1\"} → 200",
        ],
    );
    let failed = ran.scenario(DOUBLE);
    assert_eq!(failed["kind"], "regression");
    assert_eq!(failed["cause"], "product");
    assert_eq!(failed["claims"][0]["status"], "not_reached");
    assert_eq!(failed["order"]["by"], "chance");
    let replay = failed["replay"].as_str().unwrap();
    assert!(dir.path().join("out").join(replay).is_file());
    assert_eq!(ran.json["rules"][1]["status"], "broken");
}

#[test]
fn a_service_that_does_not_start_as_the_file_says_is_not_judged() {
    let dir = wallet(false, |f| {
        f.replace("setup('wallet.setup.yaml')\n", "")
            .replace("setup, ", "")
    });
    let ran = run(dir.path(), &[WALLET, "--name", "*approve"]);
    ran.says(
        2,
        &[
            "before the first step `wallet.available` is 10 in the service",
            "starts it as 7",
        ],
    );
    assert_eq!(ran.json["scenarios"][0]["cause"], "spec");
}

#[test]
fn nothing_read_is_never_green() {
    let without = |f: String| f.replace("readFrom(wallet, GET('/state'))\n", "");
    let dir = wallet(false, without);
    let ran = run(dir.path(), &[WALLET, "--name", "*approve"]);
    ran.says(
        2,
        &[
            "nothing that it expects could be read",
            "not checked: never 'negative balance': `wallet.available`: the file does not say where",
        ],
    );
    assert_eq!(
        ran.json["scenarios"][0]["claims"][0]["status"],
        "not_checked"
    );
    assert_eq!(ran.json["rules"][0]["seen"], false);
    assert_eq!(ran.json["rules"][1]["seen"], true);
}

#[test]
fn a_call_answered_unlike_the_design_fails() {
    // The path does not exist, and at the end the balance is what it was: only the answer tells.
    let wrong = |f: String| f.replace("'/tx/open'", "'/tx/opem'");
    let dir = wallet(false, wrong);
    let ran = run(dir.path(), &[WALLET, "--name", "*gives_the_money_back"]);
    ran.says(
        1,
        &["the design accepts this call, and the service answered 404: check the path"],
    );

    let dir = shop("yes", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(
        1,
        &["the design refuses this call, and the service answered 200"],
    );

    let dir = shop("broken", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(1, &["the service answered 500"]);
}

#[test]
fn an_until_waits_and_gives_up_at_its_deadline() {
    let dir = shop("", |f| f);
    let ran = run(dir.path(), &["shop.ts"]);
    ran.says(
        0,
        &["not checked: never 'noted twice': `orders[a].note`: it is not in GET /orders/a"],
    );
    assert_eq!(
        ran.scenario("shop.a_payment_gets_there")["claims"][0]["kind"],
        "until"
    );

    let dir = shop("stuck", |f| f);
    let ran = run(
        dir.path(),
        &["shop.ts", "--name", "*there", "--until-s", "1"],
    );
    ran.says(1, &["did not come true", "orders[a].status = \"ASKED\""]);

    // The file knows which step is slow, and the others do not pay for it.
    let own = |f: String| f.replace("=== 'PAID'))\n", "=== 'PAID'), { within: '2s' })\n");
    let dir = shop("stuck", own);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(1, &["did not come true"]);
    let message = &ran.json["scenarios"][0]["message"];
    assert!(
        message.to_string().contains("did not come true in 2 s"),
        "{message}"
    );

    let dir = shop("twice", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(1, &["never 'charged twice'", "orders[a].charges = 2"]);

    // It is right again by the time that the `until` comes true.
    let dir = shop("dips", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(1, &["never 'charged twice'"]);
}

#[test]
fn what_the_file_cannot_read_is_said() {
    let dir = shop("strange", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(
        2,
        &["is 'paid', which is not one of its words: 'NONE', 'ASKED', 'PAID'"],
    );

    let dir = shop("private", |f| f);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(2, &["GET /orders/a answered 401", "{ as: '...' }"]);

    let who = |f: String| {
        f.replace(
            "GET('/orders/{id}')",
            "GET('/orders/{id}', { headers: { 'x-who': 'test' } })",
        )
    };
    let dir = shop("private", who);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(0, &[]);

    let in_front = |f: String| {
        f.replace(
            "GET('/orders/{id}')",
            "as({ headers: { 'x-who': 'test' } }).GET('/orders/{id}')",
        )
        .replacen("import { ", "import { as, ", 1)
    };
    let dir = shop("private", in_front);
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(0, &[]);
}

#[test]
fn an_environment_that_does_not_start_is_not_green() {
    let dir = shop("", |f| f);
    std::fs::write(dir.path().join("shop.py"), "raise SystemExit(1)").unwrap();
    let ran = run(dir.path(), &["shop.ts"]);
    ran.says(2, &["INCONCLUSIVE"]);
    assert_eq!(ran.json["scenarios"][0]["cause"], "environment");
    assert_eq!(ran.json["rules"][0]["status"], "not_reached");
}

#[test]
fn what_cannot_run_is_refused_or_not_run() {
    let dir = shop("", |f| f.replace("service('shop')", "service('other')"));
    run(dir.path(), &["shop.ts"]).says(3, &["asks for the service 'other'", "shop"]);
    let dir = shop("", |f| {
        f.split("readFrom(orders")
            .next()
            .unwrap()
            .replace("readFrom, ", "")
    });
    run(dir.path(), &["shop.ts"]).says(3, &["does not say where its data are"]);
    // The design cannot follow it, so the service is not even started.
    let dir = shop("", |f| f.replace("toBe(1)", "toBe(2)"));
    let ran = run(dir.path(), &["shop.ts", "--name", "*there"]);
    ran.says(
        3,
        &["INVALID", "the design itself does not follow this path"],
    );
    let dir = shop("", |f| f);
    run(dir.path(), &["shop.ts", "--name", "nobody"]).says(3, &["matches no scenario"]);
    run(dir.path(), &["shop.ts", "--parallel", "2"]).says(3, &["need a folder"]);
    std::fs::write(dir.path().join("a.yaml"), "").unwrap();
    run(dir.path(), &["a.yaml", "--tries", "2"]).says(3, &["need a flow file"]);
    std::fs::write(dir.path().join("a.patch"), "").unwrap();
    for args in [
        &["mutant", "shop.ts", "--mutant", "a.patch"][..],
        &["validate", "shop.ts"],
        &["pair", "shop.ts", "--before", "a", "--after", "b"],
    ] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_anabasis"));
        let out = command
            .current_dir(dir.path())
            .args(["--repo", "."])
            .args(args);
        let out = out.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{said}");
        assert!(said.contains("only `check` and `run` take one"), "{said}");
    }
}

/// An order that a bank charges.
const TILL: &str = r#"
import threading, time, urllib.error, urllib.request

order = {"status": "OPEN"}
lock = threading.Lock()
MODE = os.environ.get("MODE", "")
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

def ask(path):
    body = json.dumps({"amount": 4}).encode()
    url = os.environ["BANK_URL"] + path
    request = urllib.request.Request(url, body, {"content-type": "application/json"}, method="POST")
    try:
        with opener.open(request, timeout=20) as answer:
            return answer.status, json.loads(answer.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, None

def charge():
    status, body = ask("/charges/o1")
    if MODE == "hangs":
        time.sleep(30)
    good = status == 201 and body == {"id": "ch_o1", "amount": 4}
    order["status"] = "PAID" if good else "REFUSED"
    if good and MODE != "quiet":
        ask("/receipts")
    if MODE == "nosy":
        ask("/unknown")

def pay():
    if MODE.startswith("lock"):
        with lock:
            if order["status"] != "OPEN" and MODE != "locks but does not look":
                return 409
            order["status"] = "CHARGING"
            charge()
            return 200
    with lock:
        no = order["status"] not in (["OPEN", "CHARGING"] if MODE == "twice" else ["OPEN"])
        if not no:
            order["status"] = "CHARGING"
    if no:
        time.sleep(1.5 if MODE.endswith("slow no") else 0)
        return 409
    if MODE.startswith("later"):
        threading.Thread(target=charge).start()
        return 202
    if MODE != "never":
        charge()
    return 200

class Till(Handler):
    def do_GET(self):
        self.answer(200, order)
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        self.answer(pay(), {})

ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Till).serve_forever()
"#;

const TILL_FLOW: &str = "import { answers, expect, fake, flow, GET, never, one, oneOf, POST, provider, readFrom, refused, regression, scenario, service, together, until } from 'anabasis'

const order = one('Order', { status: ['OPEN', 'CHARGING', 'PAID', 'REFUSED'] })
const money = one('Money', { charged: 0, receipts: 0 })

const charge = provider('bank', () => {
  const answer = oneOf('paid', 'refused')
  if (answer === 'paid') money.charged += 1
  return answer
})
const pay = flow('pay', async () => {
  await POST('/pay')
  if (order.status !== 'OPEN') return refused()
  order.status = 'CHARGING'
  const answer = await charge()
  order.status = answer === 'paid' ? 'PAID' : 'REFUSED'
  if (answer === 'paid') money.receipts += 1
})

never('charged twice', () => money.charged > 1)
never('paid for nothing', () => order.status === 'PAID' && money.charged === 0)

scenario('paid', async () => {
  await pay()
  await charge.called()
  expect(order.status).toBe('CHARGING')
  await charge.answers('paid')
  expect(order.status).toBe('PAID')
  expect(money.receipts).toBe(1)
})
scenario('refused', async () => {
  await pay()
  await charge.answers('refused')
  expect(order.status).toBe('REFUSED')
})
regression('a double click asks once', async () => {
  await together(pay(), pay())
  await charge.answers('paid')
  expect(money.charged).toBe(1)
})
scenario('paid is over', async () => {
  await pay()
  await charge.answers('paid')
  await until(() => order.status === 'PAID')
  await together(pay(), pay())
  expect(money.charged).toBe(1)
})
scenario('whatever the bank says', async () => {
  await pay()
  await until(() => order.status === 'PAID' || order.status === 'REFUSED')
})

service('till')
answers(charge, 'bank')
readFrom(order, GET('/order'))
readFrom(money, fake('bank'), { charged: 'paid', receipts: 'POST /receipts' })
";

const BANK: &str = "import { on, reply, standsFor } from 'anabasis'
standsFor('BANK_URL')
on('POST /charges/{id}', {
  paid: reply(201, { id: 'ch_{id}', amount: '{body.amount}' }),
  refused: reply(422, { error: 'no' }),
})
on('POST /receipts', reply(204))
";

fn till(mode: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let (port, bank) = (ports::free_port(), ports::free_port());
    let config = format!(
        "version: 2
services:
  till:
    start: python3 till.py
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 50 }}
    env: {{ PORT: \"{port}\", MODE: \"{mode}\" }}
providers: {{ port_base: {bank} }}
"
    );
    let till_py = format!("{HTTP_BASE}{TILL}");
    std::fs::create_dir(dir.path().join("providers")).unwrap();
    for (name, text) in [
        ("anabasis.yaml", config.as_str()),
        ("till.py", till_py.as_str()),
        ("till.ts", TILL_FLOW),
        ("providers/bank.ts", BANK),
    ] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    dir
}

/// Its defect: it never looks whether the order is already paid. With a limit, that takes one payment
/// in a second, it does not come to it.
const PAID_TWICE: &str = r#"
import time

paid = []
last = [-10]
limited = os.environ.get("MODE") == "limited"

class Shop(Handler):
    def do_GET(self):
        self.answer(200, {"status": "PAID" if paid else "OPEN"})
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        if limited and time.monotonic() - last[0] < 1:
            return self.answer(429, {})
        last[0] = time.monotonic()
        paid.append(1)
        self.answer(200, {})

ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Shop).serve_forever()
"#;

const PAID_TWICE_FLOW: &str = "import { expect, flow, GET, never, one, POST, readFrom, refused, scenario, service } from 'anabasis'

const order = one('Order', { status: ['OPEN', 'PAID'], lost: false })
const pay = flow('pay', async () => {
  await POST('/pay')
  if (order.status !== 'OPEN') return refused()
  order.status = 'PAID'
})
never('lost', () => order.lost)
scenario('the second click is refused', async () => {
  await pay()
  await pay()
  expect(order.status).toBe('PAID')
})
service('shop')
readFrom(order, GET('/order'))
";

#[test]
fn a_429_says_that_it_may_be_a_limit_and_changes_no_result() {
    let click = |mode: &str, limit: &str, flow: &str| {
        let dir = tempfile::tempdir().unwrap();
        let port = ports::free_port();
        let config = format!(
            "version: 2
{limit}services:
  shop:
    start: python3 shop.py
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 50 }}
    env: {{ PORT: \"{port}\", MODE: \"{mode}\" }}
"
        );
        for (name, text) in [
            ("anabasis.yaml", config),
            ("shop.py", format!("{HTTP_BASE}{PAID_TWICE}")),
            ("shop.ts", flow.to_string()),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let ran = run(dir.path(), &["shop.ts"]);
        let scenario = ran.scenario("shop.the_second_click_is_refused").clone();
        let warnings = scenario["warnings"].as_array().unwrap().clone();
        for warning in &warnings {
            assert!(ran.log.contains(warning.as_str().unwrap()), "{}", ran.log);
        }
        (ran, scenario["status"].clone(), warnings)
    };
    let keeps = "http_rate_limit: { max: 1, per_ms: 1000 }\n";
    let too_many = "http_rate_limit: { max: 9, per_ms: 1000 }\n";

    // The service has the defect in all of them.
    for (mode, limit) in [("", ""), ("limited", keeps)] {
        let (ran, status, warnings) = click(mode, limit, PAID_TWICE_FLOW);
        ran.says(
            1,
            &["the design refuses this call, and the service answered 200"],
        );
        assert_eq!((status, warnings.len()), ("failed".into(), 0));
    }
    let (ran, status, warnings) = click("limited", "", PAID_TWICE_FLOW);
    ran.says(
        0,
        &[
            "line 12: POST /pay was answered 429",
            "makes `run` keep to the limit",
        ],
    );
    assert_eq!((status, warnings.len()), ("passed".into(), 1));
    let (ran, status, warnings) = click("limited", too_many, PAID_TWICE_FLOW);
    ran.says(0, &["`max` or `per_ms` may not be what the service takes"]);
    assert!(!ran.log.contains("makes `run` keep"), "{}", ran.log);
    assert_eq!((status, warnings.len()), ("passed".into(), 1));

    // The path of the call is in the warning, and a secret of it is not.
    let secret = PAID_TWICE_FLOW.replace("POST('/pay')", "POST('/pay?token=s3cr3t-of-ana')");
    let (ran, status, warnings) = click("limited", "", &secret);
    ran.says(0, &["POST /pay?token=<redacted> was answered 429"]);
    assert_eq!((status, warnings.len()), ("passed".into(), 1));
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains("/pay?token=<redacted> was"), "{warning}");
    assert!(!format!("{}{}", ran.log, ran.json["scenarios"]).contains("s3cr3t"));

    // A design that takes both.
    let takes = PAID_TWICE_FLOW
        .replace("  if (order.status !== 'OPEN') return refused()\n", "")
        .replace("refused, ", "");
    let (ran, status, warnings) = click("limited", "", &takes);
    ran.says(
        1,
        &[
            "the design accepts this call, and the service answered 429: a rate limit may",
            "makes `run` keep to the limit",
        ],
    );
    assert_eq!((status, warnings.len()), ("failed".into(), 1));
}

/// Takes one payment in a second, and is slow to count the first one, as a service that just came up.
const LIMITED_TILL: &str = r#"
import threading, time, urllib.request

lock = threading.Lock()
until = 0
delay = [0.3]

class Till(Handler):
    def do_GET(self):
        self.answer(200, {})
    def do_POST(self):
        global until
        time.sleep(delay.pop() if delay else 0)
        with lock:
            over = time.monotonic() < until
            if not over:
                until = time.monotonic() + 1
        if over:
            return self.answer(429, {})
        ask = urllib.request.Request(os.environ["BANK_URL"] + "/charges/o1", b"{}", method="POST")
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        opener.open(ask, timeout=20).read()
        self.answer(200, {})

ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Till).serve_forever()
"#;

const LIMITED_TILL_FLOW: &str = "import { answers, expect, fake, flow, never, one, POST, provider, readFrom, scenario, service } from 'anabasis'

const money = one('Money', { charged: 0 })
const charge = provider('bank', () => {
  money.charged += 1
  return 'paid'
})
const pay = flow('pay', async () => {
  await POST('/pay')
  await charge()
})
never('charged too often', () => money.charged > 2)
scenario('one pays while the other is held', async () => {
  await pay()
  await pay()
  await charge.answers('paid')
  await charge.answers('paid')
  expect(money.charged).toBe(2)
})
service('till')
answers(charge, 'bank')
readFrom(money, fake('bank'), { charged: 'paid' })
";

fn limited_till(service: &str, flow: &str) -> TempDir {
    let dir = till("");
    let file = |name: &str| dir.path().join(name);
    std::fs::write(file("till.py"), format!("{HTTP_BASE}{service}")).unwrap();
    std::fs::write(file("till.ts"), flow).unwrap();
    let config = std::fs::read_to_string(file("anabasis.yaml")).unwrap();
    let limit = "http_rate_limit: { max: 1, per_ms: 1000 }\n";
    std::fs::write(file("anabasis.yaml"), config + limit).unwrap();
    dir
}

#[test]
fn a_held_call_counts_for_the_rate_limit_from_when_it_was_held() {
    let dir = limited_till(LIMITED_TILL, LIMITED_TILL_FLOW);
    run(dir.path(), &["till.ts"]).says(0, &[]);
}

/// Says yes to the first payment, asks the provider half a second later, and is slow to say no to
/// the second. That one waits for the limit, and the first asks meanwhile.
#[test]
fn what_a_step_before_asks_during_the_wait_is_not_of_this_one() {
    let till_py = "
import threading, time, urllib.request
paid = []

def charge():
    time.sleep(0.5)
    ask = urllib.request.Request(os.environ['BANK_URL'] + '/charges/o1', b'{}', method='POST')
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    opener.open(ask, timeout=20).read()

class Till(Handler):
    def do_GET(self):
        self.answer(200, {})
    def do_POST(self):
        if paid:
            time.sleep(1.5)
            return self.answer(409, {})
        paid.append(1)
        threading.Thread(target=charge).start()
        self.answer(202, {})

ThreadingHTTPServer(('127.0.0.1', int(os.environ['PORT'])), Till).serve_forever()
";
    let flow = LIMITED_TILL_FLOW
        .replace("one('Money', { charged: 0 })", "one('Money', { charged: 0 })\nconst order = one('Order', { status: ['OPEN', 'CHARGING'] })")
        .replace("await POST('/pay')", "await POST('/pay')\n  if (order.status !== 'OPEN') return refused()\n  order.status = 'CHARGING'")
        .replace("readFrom, scenario", "readFrom, refused, scenario")
        .replacen("  await charge.answers('paid')\n", "", 1)
        .replace("toBe(2)", "toBe(1)");
    let dir = limited_till(till_py, &flow);
    run(dir.path(), &["till.ts"]).says(0, &[]);
}

#[test]
fn a_scenario_answers_for_the_provider() {
    let dir = till("");
    let ran = run(dir.path(), &["till.ts"]);
    ran.says(0, &["read money.receipts = 1, order.status = \"CHARGING\""]);
    let paid = &ran.scenario("till.paid")["steps"];
    // The call was held, and its response came with the answer.
    assert_eq!(paid[0]["calls"][0]["status"], 200, "{}", ran.log);
    assert_eq!(paid[1]["provider"]["call"]["path"], "/charges/o1");
    let reply = &paid[3]["provider"]["reply"];
    assert_eq!(reply["body"]["id"], "ch_o1");
    assert_eq!(reply["body"]["amount"], 4);
    let double = ran.scenario("till.a_double_click_asks_once");
    let calls = double["steps"][0]["calls"].as_array().unwrap();
    let mut told: Vec<_> = calls.iter().map(|c| c["status"].as_u64()).collect();
    told.sort_unstable();
    assert_eq!(told, [Some(200), Some(409)], "{}", ran.log);
}

#[test]
fn a_call_that_waits_for_a_lock_or_answers_first_is_right_too() {
    for mode in ["lock", "later", "later, and a slow no"] {
        let dir = till(mode);
        run(dir.path(), &["till.ts"]).says(0, &[]);
    }
}

#[test]
fn a_provider_asked_twice_or_never_is_a_failure() {
    let dir = till("twice");
    let ran = run(dir.path(), &["till.ts", "--name", "*once"]);
    ran.says(
        1,
        &[
            "of these 2 calls the design accepts 1, and 2 went on to ask the provider",
            "order: by chance",
        ],
    );
    // The second one waits for the lock of the first, which should not have asked.
    let dir = till("locks but does not look");
    let ran = run(dir.path(), &["till.ts", "--name", "*over"]);
    ran.says(
        1,
        &["the design accepts 0, and 1 went on to ask the provider"],
    );
    let dir = till("hangs");
    let ran = run(
        dir.path(),
        &["till.ts", "--name", "*.refused", "--until-s", "1"],
    );
    ran.says(1, &["neither answered the call nor asked again"]);
    let dir = till("never");
    let ran = run(
        dir.path(),
        &["till.ts", "--name", "*.refused", "--until-s", "1"],
    );
    ran.says(1, &["the service did not call 'bank'"]);
    let dir = till("quiet");
    let ran = run(dir.path(), &["till.ts", "--name", "*.paid"]);
    ran.says(
        1,
        &[
            "expected 1, found 0",
            "money.receipts = 0  ← stand-in bank → POST /receipts",
            "bank ← POST /charges/o1 {\"amount\":4} → 'paid' (201",
        ],
    );
    let dir = till("nosy");
    let ran = run(dir.path(), &["till.ts", "--name", "*.paid"]);
    ran.says(0, &["the service called POST /unknown at 'bank'"]);
}

#[test]
fn a_scenario_that_answers_is_held_to_the_same_rules() {
    let change = |from: &str, to: &str| {
        let dir = till("");
        let flow = TILL_FLOW.replace(from, to);
        assert_ne!(flow, TILL_FLOW);
        std::fs::write(dir.path().join("till.ts"), flow).unwrap();
        let setup = "requires: { env: { BANK_URL: 'http://127.0.0.1:9' } }";
        std::fs::write(dir.path().join("till.setup.yaml"), setup).unwrap();
        run(dir.path(), &["till.ts", "--name", "*.paid"])
    };
    let key = "POST('/pay', {}, { headers: { 'x-api-key': 'a real one' } })";
    change("POST('/pay')", key).says(3, &["x-api-key"]);
    let nobody = "POST('/pay', {}, { as: 'nobody' })";
    change("POST('/pay')", nobody).says(3, &["unknown persona 'nobody'"]);
    let ran = change(
        "service, together, until } from 'anabasis'",
        "service, setup, together, until } from 'anabasis'\nsetup('till.setup.yaml')",
    );
    ran.says(
        3,
        &["stands for 'BANK_URL', which something else already sets"],
    );
}

/// The worker of the first call asks the bank, and the second call asks and waits for its turn.
#[test]
fn an_answer_does_not_wait_for_a_call_that_is_still_held() {
    let dir = till("");
    let both = format!(
        "{HTTP_BASE}import threading, urllib.request
opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
state = {{'a': 'NEW', 'b': 'NEW'}}
def ask(name):
    request = urllib.request.Request(os.environ['BANK_URL'] + '/charges/' + name, b'{{}}', method='POST')
    opener.open(request, timeout=20).read()
    state[name] = 'PAID'
class S(Handler):
    def do_GET(self): self.answer(200, state)
    def do_POST(self):
        name = self.path[-1]
        if name == 'a':
            threading.Thread(target=ask, args=(name,)).start()
            return self.answer(202, {{}})
        ask(name)
        self.answer(200, {{}})
ThreadingHTTPServer(('127.0.0.1', int(os.environ['PORT'])), S).serve_forever()
"
    );
    let flow = "import { answers, expect, flow, GET, never, one, oneOf, POST, provider, readFrom, scenario, service } from 'anabasis'
const s = one('S', { a: ['NEW', 'PAID'], b: ['NEW', 'PAID'] })
const bank = provider('bank', () => oneOf('paid'))
const first = flow('first', async () => { await POST('/a'); await bank(); s.a = 'PAID' })
const second = flow('second', async () => { await POST('/b'); await bank(); s.b = 'PAID' })
never('second alone', () => s.b === 'PAID' && s.a === 'NEW')
scenario('one by one', async () => {
  await first()
  await bank.called()
  await second()
  await bank.answers('paid')
  await bank.answers('paid')
  expect(s.b).toBe('PAID')
})
service('till')
answers(bank, 'bank')
readFrom(s, GET('/s'))
";
    std::fs::write(dir.path().join("till.py"), both).unwrap();
    std::fs::write(dir.path().join("till.ts"), flow).unwrap();
    let ran = run(dir.path(), &["till.ts", "--until-s", "4"]);
    ran.says(0, &[]);
}

/// One worker takes the messages, and the first one waits for the bank.
#[test]
fn an_until_that_gives_up_tells_of_the_call_that_is_still_held() {
    let dir = till("");
    let one_worker = format!(
        "{HTTP_BASE}import queue, threading, urllib.request
opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
state = {{'a': 'NEW', 'b': 'NEW'}}
todo = queue.Queue()
def work():
    while True:
        name = todo.get()
        if name == 'a':
            request = urllib.request.Request(os.environ['BANK_URL'] + '/charges/a', b'{{}}', method='POST')
            opener.open(request, timeout=20).read()
        state[name] = 'DONE'
class S(Handler):
    def do_GET(self): self.answer(200, state)
    def do_POST(self):
        todo.put(self.path[-1])
        self.answer(202, {{}})
threading.Thread(target=work, daemon=True).start()
ThreadingHTTPServer(('127.0.0.1', int(os.environ['PORT'])), S).serve_forever()
"
    );
    let flow = "import { answers, consumer, flow, GET, never, one, oneOf, POST, provider, readFrom, scenario, service, topic, until } from 'anabasis'
const s = one('S', { a: ['NEW', 'DONE'], b: ['NEW', 'DONE'] })
const bank = provider('bank', () => oneOf('paid'))
const as = topic('a')
const bs = topic('b')
const first = flow('first', { times: 1 }, async () => { await POST('/a'); as.send() })
const second = flow('second', { times: 1 }, async () => { await POST('/b'); bs.send() })
consumer(as, { retries: 0 }, async () => { await bank(); s.a = 'DONE' })
consumer(bs, { retries: 0 }, async () => { s.b = 'DONE' })
never('both undone', () => s.a !== 'NEW' && s.a !== 'DONE')
scenario('the second does not wait', async () => {
  await first()
  await bank.called()
  await second()
  await until(() => s.b === 'DONE')
})
service('till')
answers(bank, 'bank')
readFrom(s, GET('/s'))
";
    std::fs::write(dir.path().join("till.py"), one_worker).unwrap();
    std::fs::write(dir.path().join("till.ts"), flow).unwrap();
    let ran = run(dir.path(), &["till.ts", "--until-s", "1"]);
    ran.says(
        1,
        &[
            "it did not come true",
            "'bank' still held POST /charges/a when this gave up",
        ],
    );
}

/// Bookings that a webhook, a script and the time change.
const DESK: &str = r#"
bookings = {"b1": "HELD", "b2": "HELD"}

class Desk(Handler):
    def do_GET(self):
        self.answer(200, bookings)
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        if self.path == "/dev/clock":
            if body.get("seconds", 0) >= 600:
                for b in bookings:
                    bookings[b] = "EXPIRED" if bookings[b] == "HELD" else bookings[b]
            return self.answer(200, {})
        booking = body.get("booking", "").replace("ref-", "")
        if bookings.get(booking) != "HELD":
            return self.answer(200, {})
        bookings[booking] = "PAID" if self.path == "/webhooks/bank" else "RELEASED"
        self.answer(200, {})

ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Desk).serve_forever()
"#;

const JOB: &str = r#"
import json, sys, time, urllib.request
if sys.argv[1] == "b2":
    sys.exit("no such booking")
if sys.argv[1] == "{{run_id}}":
    time.sleep(20)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
body = json.dumps({"booking": sys.argv[1]}).encode()
opener.open(urllib.request.Request(sys.argv[2] + "/jobs/release", body), timeout=10).read()
"#;

const DESK_FLOW: &str = "import { clock, command, expect, flow, GET, many, never, POST, readFrom, scenario, service, someone, together, trigger, webhook } from 'anabasis'

const bookings = many('Booking', ['b1', 'b2'], { status: ['HELD', 'PAID', 'RELEASED', 'EXPIRED'] })

const paid = flow('paid', bookings, async (b) => {
  await webhook('the bank says it is paid')
  if (b.status === 'HELD') b.status = 'PAID'
})
const release = flow('release', bookings, async (b) => {
  await clock('every night')
  if (b.status === 'HELD') b.status = 'RELEASED'
})
const expire = flow('expire', bookings, async (b) => {
  await clock('10 minutes')
  if (b.status === 'HELD') b.status = 'EXPIRED'
})
const cancel = flow('cancel', bookings, async (b) => {
  await someone('an operator')
  if (b.status === 'HELD') b.status = 'RELEASED'
})

never('all expired and paid', () => bookings.every((b) => b.status === 'PAID'))

scenario('a webhook', async () => {
  await paid('b1')
  expect(bookings.some((b) => b.status === 'PAID')).toBe(true)
})
scenario('a job', async () => {
  await release('b1')
  expect(bookings.some((b) => b.status === 'RELEASED')).toBe(true)
})
scenario('time', async () => {
  await paid('b1')
  await expire('b2')
  expect(bookings.some((b) => b.status === 'EXPIRED')).toBe(true)
})
scenario('both', async () => {
  await together(paid('b1'), release('b1'))
  expect(bookings.some((b) => b.status !== 'HELD')).toBe(true)
})
scenario('a job that fails', async () => {
  await release('b2')
})
scenario('an operator', async () => {
  await cancel('b1')
})

service('desk')
readFrom(bookings, GET('/bookings'), { status: '{id}' })
trigger(paid, POST('/webhooks/bank', { booking: 'ref-{id}' }))
trigger(release, command('python3', 'job.py', '{id}', '{{services.desk.url}}'))
";

#[test]
fn a_flow_that_no_request_starts_has_a_trigger() {
    let desk = |clock: &str| {
        let dir = tempfile::tempdir().unwrap();
        let port = ports::free_port();
        let config = format!(
            "version: 2
services:
  desk:
    start: python3 desk.py
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 50 }}
    env: {{ PORT: \"{port}\" }}
{clock}"
        );
        let desk_py = format!("{HTTP_BASE}{DESK}");
        for (name, text) in [
            ("anabasis.yaml", config.as_str()),
            ("desk.py", desk_py.as_str()),
            ("job.py", JOB),
            ("desk.ts", DESK_FLOW),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    };
    let dir = desk("clock: { kind: http, service: desk }\n");
    let ran = run(dir.path(), &["desk.ts"]);
    ran.says(
        2,
        &[
            "✓ a webhook",
            "✓ a job —",
            "✓ time",
            "✓ both",
            "only requests can be ordered in the database",
            "the command ended with exit status: 1: no such booking",
            "nothing tells how a test makes 'cancel' begin: write `trigger(cancel, POST(...))`",
        ],
    );
    let call = |name: &str, step: usize| ran.scenario(name)["steps"][step]["calls"][0].clone();
    assert_eq!(call("desk.a_webhook", 0)["body"]["booking"], "ref-b1");
    assert_eq!(call("desk.a_job", 0)["by"], "command");
    assert_eq!(call("desk.time", 1)["by"], "clock");
    assert_eq!(call("desk.time", 1)["seconds"], 600);
    let status = |name: &str| ran.scenario(name)["status"].clone();
    assert_eq!(status("desk.a_job_that_fails"), "inconclusive");
    assert_eq!(status("desk.an_operator"), "not_run");

    // An id is never a template, and what does not end is not a failure of the service.
    let slow = DESK_FLOW.replace("['b1', 'b2'], {", "['b1', 'b2', '{{run_id}}'], {");
    let slow = slow.replace("await release('b2')", "await release('{{run_id}}')");
    std::fs::write(dir.path().join("desk.ts"), slow).unwrap();
    let ran = run(
        dir.path(),
        &["desk.ts", "--name", "*fails", "--until-s", "1"],
    );
    ran.says(
        2,
        &["$ python3 job.py {{run_id}} http://", "the command failed"],
    );
    // One word is a program too, and no shell reads it.
    let alone = "command('echo$IFS$(touch${IFS}made);true')";
    let i = DESK_FLOW.find("command('python3'").unwrap();
    let alone = format!("{}{alone})\n", &DESK_FLOW[..i]);
    std::fs::write(dir.path().join("desk.ts"), alone).unwrap();
    run(dir.path(), &["desk.ts", "--name", "*fails"]).says(2, &["the command failed"]);
    assert!(!dir.path().join("made").exists());

    let dir = desk("");
    let ran = run(dir.path(), &["desk.ts", "--name", "*time"]);
    ran.says(2, &["NOT RUN", "there is no `clock` in anabasis.yaml"]);
}

/// Green in the scenario that never gets there, and unknown in the one that does.
#[test]
fn a_rule_is_held_only_where_something_tried_it() {
    let rule =
        "never('paid without a note', () => orders.some((o) => o.status === 'PAID' && o.note < 1))
never('charged twice'";
    let dir = shop("", |f| f.replacen("never('charged twice'", rule, 1));
    let ran = run(dir.path(), &["shop.ts"]);
    ran.says(
        0,
        &[
            "? never 'paid without a note' — NOT CHECKED  (scenarios: not_checked 1, not_tried 1)",
            "`orders[a].note`: it is not in GET /orders/a",
            "✓ never 'charged twice' — held  (scenarios: held 1, not_tried 1)",
        ],
    );
    let status = |s: &Value| s["rules"][0]["status"].clone();
    assert_eq!(
        status(ran.scenario("shop.a_payment_gets_there")),
        "not_checked"
    );
    assert_eq!(
        status(ran.scenario("shop.the_second_one_is_refused")),
        "not_tried"
    );
    let all = &ran.json["rules"][0];
    assert_eq!(all["status"], "not_checked");
    assert_eq!(
        all["scenarios"],
        serde_json::json!({ "not_checked": 1, "not_tried": 1 })
    );
    let evidence = all["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["scenario"], "shop.a_payment_gets_there");

    // Alone, the other scenario shows nothing about it, and says so.
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(
        0,
        &["· never 'paid without a note' — not put to the test: nothing came close to breaking it"],
    );
    assert_eq!(ran.json["rules"][0]["status"], "not_tried");
    assert_eq!(ran.json["rules"][0]["seen"], true);
}

/// What a service says when it starts: its configuration, and a line of JSON.
const TALKS: &str = r#"
import os, sys
print("db", os.environ.get("DB_URL"), "key", os.environ.get("BANK_SECRET"), flush=True)
print('{"msg": "up", "password": "hunter22"}', flush=True)
"#;

#[test]
fn a_scenario_that_fails_keeps_what_its_services_wrote() {
    let talks = |dir: &TempDir, config: &str| {
        std::fs::write(
            dir.path().join("shop.py"),
            format!("{TALKS}{HTTP_BASE}{SHOP}"),
        )
        .unwrap();
        let path = dir.path().join("anabasis.yaml");
        let old = std::fs::read_to_string(&path).unwrap();
        let env =
            "env: { DB_URL: \"postgres://u:pw-123456@127.0.0.1/x\", BANK_SECRET: \"sk-abcdef\", ";
        std::fs::write(
            path,
            old.replace("env: { ", env)
                .replace("    start: python3 shop.py\n", config),
        )
        .unwrap();
    };
    let start = "    start: python3 shop.py\n";
    let to_file = "    start: python3 shop.py\n    log_file: logs/shop.log\n";
    for config in [start, to_file] {
        let dir = shop("broken", |f| f);
        talks(&dir, config);
        let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
        ran.says(
            1,
            &["log:    shop.the_second_one_is_refused/service-shop.log"],
        );
        let log = ran.json["scenarios"][0]["logs"][0].as_str().unwrap();
        let text = std::fs::read_to_string(dir.path().join("out").join(log)).unwrap();
        assert!(
            text.contains("db postgres://u:<redacted>@127.0.0.1/x key <redacted>"),
            "{text}"
        );
        assert!(text.contains("up") && !text.contains("hunter22"), "{text}");
    }

    // One that passes says nothing of them, and what is in its folder is redacted too.
    let dir = shop("", |f| f);
    talks(&dir, start);
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(0, &[]);
    assert_eq!(ran.json["scenarios"][0]["logs"], Value::Null);
    let log = dir
        .path()
        .join("out/shop.the_second_one_is_refused/service-shop.log");
    assert!(!std::fs::read_to_string(log).unwrap().contains("sk-abcdef"));

    // The hook starts it and it dies: nobody else knows why it does not answer.
    let dir = shop("", |f| f);
    let path = dir.path().join("anabasis.yaml");
    let config = std::fs::read_to_string(&path).unwrap();
    let config = config
        .replace("    start: python3 shop.py\n", "    log_file: shop.log\n")
        .replace("interval_ms: 50", "interval_ms: 50, timeout_s: 1");
    let up = format!("{config}lifecycle:\n  up: sh up.sh\n");
    std::fs::write(&path, up).unwrap();
    let hook = "python3 -c 'raise SystemExit(\"the port is taken\")' > shop.log 2>&1 &\n";
    std::fs::write(dir.path().join("up.sh"), hook).unwrap();
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(2, &["did not return status 200", "service-shop.log"]);
    let log = ran.json["scenarios"][0]["logs"][0]
        .as_str()
        .expect(&ran.log);
    let text = std::fs::read_to_string(dir.path().join("out").join(log)).unwrap();
    assert_eq!(text, "the port is taken\n");
}
