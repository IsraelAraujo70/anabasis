//! End-to-end tests of `anabasis run` on flow files: the real binary against real services.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

/// Orders that are paid by a worker, some time after the answer.
const SHOP: &str = r#"
import json, os, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

orders = {}
MODE = os.environ.get("MODE", "")

def work(order):
    time.sleep(0.3)
    if MODE == "dips":
        orders[order] = {"status": "ASKED", "charges": 2}
        time.sleep(0.7)
    if MODE != "stuck":
        orders[order] = {"status": "paid" if MODE == "strange" else "PAID", "charges": 2 if MODE == "twice" else 1}

class Shop(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def answer(self, status, body):
        text = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-length", str(len(text)))
        self.end_headers()
        self.wfile.write(text)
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

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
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
    let port = free_port();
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
    let port = free_port();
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
    std::fs::write(dir.path().join("shop.py"), SHOP).unwrap();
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
    // Nothing makes the clock of a flow go.
    let clock = |f: String| {
        f.replace("flow('worker'", "const worker = flow('worker'")
            .replace(
                "  await pay('a')\n  await pay('a')",
                "  await worker('a')\n  await pay('a')",
            )
    };
    let dir = shop("", clock);
    let ran = run(dir.path(), &["shop.ts", "--name", "*refused"]);
    ran.says(2, &["NOT RUN", "'worker' does not begin with a request"]);
    let dir = shop("", |f| f);
    run(dir.path(), &["shop.ts", "--name", "nobody"]).says(3, &["matches no scenario"]);
    run(dir.path(), &["shop.ts", "--parallel", "2"]).says(3, &["need a folder"]);
    std::fs::write(dir.path().join("a.yaml"), "").unwrap();
    run(dir.path(), &["a.yaml", "--tries", "2"]).says(3, &["need a flow file"]);
}
