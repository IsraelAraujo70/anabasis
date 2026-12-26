//! A secret in the query of a request, `?token=...`, reaches the service and nothing else: it is in
//! no file of the output, and in nothing that a command prints.

use std::path::{Path, PathBuf};
use std::process::Command;

const SERVICE: &str = r#"
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
class S(BaseHTTPRequestHandler):
    def do_GET(self):
        print('GET ' + self.path, flush=True)
        print(json.dumps({'at': 'http://shop' + self.path}), flush=True)
        if self.path.startswith('/dies'):
            return self.connection.close()
        came = 'hidden-7731' in self.path or 'login-7731' in self.path
        body = json.dumps({'came': came, 'token': 'given', 'n': 0, 'url': 'http://shop' + self.path}).encode()
        self.send_response(200 if came or self.path == '/health' else 401)
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_POST = do_GET
    def log_message(self, *a): pass
HTTPServer(('127.0.0.1', int(sys.argv[1])), S).serve_forever()
"#;

const SPEC: &str = r#"
id: NAME
title: a secret in the query
source: here
steps:
  - { type: http, name: once, service: shop, persona: ana, method: GET, path: "/a?x=1&token=hidden-7731", expect: { status: 200, body: [{ path: came, equals: true }] } }
  - type: http_concurrent
    name: together
    requests:
      - { service: shop, method: GET, path: "/b?api_key=hidden-7731" }
      - { service: shop, method: GET, path: "/c?api_key=hidden-7731" }
    expect: { status: 200 }
  - { type: wait_until, name: waits, timeout_s: 2, interval_s: 1, step: { type: http, name: in, service: shop, method: GET, path: "/d?password=hidden-7731", expect: { status: 200 } } }
"#;

const DIES: &str = r#"  - { type: http, name: dies, service: shop, method: GET, path: "/dies?secret=hidden-7731", expect: { status: 200 } }
"#;
const FAILS: &str = r#"  - { type: http, name: fails, service: shop, method: GET, path: "/e?secret=hidden-7731", expect: { status: 404 } }
"#;

const TESTS: &str = "import { expect, GET, service, test } from 'anabasis'
service('shop')
test('it', async () => {
  expect(await GET('/a?token=hidden-7731')).toAnswer(200, { came: true })
  expect(await GET('/a?token=hidden-7731')).toAnswer(404)
})
";

const FLOW: &str =
    "import { flow, GET, never, one, POST, readFrom, scenario, service, expect } from 'anabasis'
service('shop')
const w = one('W', { n: 0 })
const go = flow('go', async () => { await POST('/a?token=hidden-7731'); w.n += 1 })
never('below', () => w.n < 0)
readFrom(w, GET('/w?token=hidden-7731'))
scenario('goes', async () => { await go(); expect(w.n).toBe(1) })
";

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut left = vec![dir.to_path_buf()];
    let mut files = Vec::new();
    while let Some(path) = left.pop() {
        match path.is_dir() {
            true => left.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path())),
            false => files.push(path),
        }
    }
    files
}

#[test]
fn a_secret_in_a_query_goes_only_to_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let write = |name: &str, text: String| {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("service.py", SERVICE.into());
    write(
        "anabasis.yaml",
        format!(
            "version: 2\nservices:\n  shop: {{ start: 'python3 service.py {port} > shop.log', port: {port}, \
             log_file: shop.log, healthcheck: {{ path: /health, timeout_s: 15 }} }}\n\
             personas:\n  ana: {{ service: shop, auth: {{ type: http_login, path: '/login?token=login-7731', token_path: token }} }}\n\
             \x20 bob: {{ service: shop, auth: {{ type: http_login, path: '/dies?token=login-7731', token_path: token }} }}\n"
        ),
    );
    let spec = |name: &str, more: &str| SPEC.replace("NAME", name) + more;
    write("specs/dies.yaml", spec("dies", DIES));
    write("specs/fails.yaml", spec("fails", FAILS));
    write(
        "specs/login.yaml",
        spec("login", "").replace("persona: ana", "persona: bob"),
    );
    write("specs/tests.ts", TESTS.into());
    write("flow.ts", FLOW.into());
    write("passes.yaml", spec("passes", ""));

    let sources = files_under(dir.path());
    let mut leaks = Vec::new();
    for (args, code) in [
        (vec!["run", "passes.yaml", "--out", "out/one"], 0),
        (vec!["run", "specs/fails.yaml", "--out", "out/fails"], 1),
        (vec!["run", "specs", "--out", "out/all"], 1),
        (vec!["run", "flow.ts", "--out", "out/flow"], 1),
        (vec!["validate", "specs", "--requests"], 0),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}: {stderr}\n{stdout}"
        );
        for (what, text) in [("stdout", stdout), ("stderr", stderr)] {
            if let Some(at) = text.find("-7731") {
                let from = text.floor_char_boundary(at.saturating_sub(60));
                leaks.push(format!("{args:?} {what}: {}", &text[from..at + 5]));
            }
        }
    }
    let mut seen = 0;
    for file in files_under(dir.path()) {
        // What the service wrote for itself is not of the output.
        if sources.contains(&file) || file == dir.path().join("shop.log") {
            continue;
        }
        seen += 1;
        let text = String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned();
        for (at, _) in text.match_indices("-7731") {
            let from = text.floor_char_boundary(at.saturating_sub(60));
            leaks.push(format!("{}: {}", file.display(), &text[from..at + 5]));
        }
    }
    assert!(seen > 20, "{seen}");
    assert!(
        leaks.is_empty(),
        "{} leaks:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
}
