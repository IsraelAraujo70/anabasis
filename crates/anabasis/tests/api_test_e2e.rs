//! `anabasis run` and `check` of a file of `test(...)`, against the wallet of the examples.

use std::path::Path;
use std::process::{Command, Output};

fn anabasis(args: &[&str]) -> Output {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/python-wallet");
    let out = tempfile::tempdir().unwrap();
    // A copy, on a port of its own, so that it runs beside the other tests of the example.
    let status = Command::new("cp")
        .arg("-r")
        .arg(&example)
        .arg(out.path())
        .status();
    assert!(status.unwrap().success());
    let dir = out.path().join("python-wallet");
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port().to_string();
    drop(free);
    let config = dir.join("anabasis.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    let text = (text.replace("18090", &port))
        .replace(
            "server.py --reset",
            &format!("server.py --reset --port {port}"),
        )
        .replace("server.py\"", &format!("server.py --port {port}\""));
    std::fs::write(&config, text).unwrap();
    Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .args(args)
        .current_dir(&dir)
        .output()
        .unwrap()
}

#[test]
fn each_test_of_a_file_runs_as_a_spec() {
    let out = anabasis(&["run", "anabasis/tests/open.ts"]);
    let says = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{says}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["passed"], 3, "{report}");
}

#[test]
fn check_reads_a_file_of_tests_and_starts_nothing() {
    let out = anabasis(&["check", "anabasis/tests/open.ts"]);
    let says = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{says}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["specs"].as_array().map(Vec::len),
        Some(3),
        "{report}"
    );
}

/// A service that says numbers, a secret, and one thing that is wrong.
const SERVICE: &str = r#"
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
TOKEN = '-'.join(['tok', 'of', 'ana', '7731'])
ANSWERS = {
    '/a': {'total': 10, 'big': 9007199254740993, 'nil': None, 'token': TOKEN, 'session': {'token': TOKEN}},
    '/c': {'text': 'a pencil', 'tags': ['pencil', 'cart:10', 'cart:10'], 'numbers': [10, 15], 'rows': [{'id': 'x'}],
           'none': [], 'object': {'unpaid': True}, 'yes': True, 'nil': None, 'quoted': 'say "7731"'},
    '/plain': 'say "hi"',
    '/b': {'total': 10.0, 'big': 9007199254740992, 'nil': None, 'token': 'another'},
}
class S(BaseHTTPRequestHandler):
    def answer(self, status, body, plain=False):
        body = (body if plain else json.dumps(body)).encode()
        self.send_response(status)
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == '/dies':
            self.connection.close()
        elif self.path == '/breaks':
            self.answer(500, {})
        else:
            self.answer(200, ANSWERS.get(self.path, {}), self.path == '/plain')
    def do_POST(self):
        text = self.rfile.read(int(self.headers.get('content-length', 0)))
        self.answer(201, {'got': json.loads(text), 'raw': text.decode()})
    def log_message(self, *a): pass
HTTPServer(('127.0.0.1', int(sys.argv[1])), S).serve_forever()
"#;

/// Runs a file with these tests, one after the other, and gives how each one ended, with why.
fn ended(tests: &str) -> (Vec<(String, String)>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let write = |name: &str, text: String| std::fs::write(dir.path().join(name), text).unwrap();
    write("service.py", SERVICE.into());
    write(
        "anabasis.yaml",
        format!(
            "version: 2\nservices:\n  api: {{ start: 'python3 service.py {port}', port: {port}, \
             healthcheck: {{ path: /health, timeout_s: 15 }} }}\n"
        ),
    );
    let head = "import { as, expect, given, GET, POST, service, test, together, until } from 'anabasis'\n\
                service('api')\n";
    write("all.ts", format!("{head}{tests}"));
    let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .args(["run", "all.ts", "--out", "out"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let says = String::from_utf8_lossy(&out.stderr);
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{says}"));
    let specs = report["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{report}"));
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let all = specs.iter().map(|s| (text(&s["status"]), s.to_string()));
    (all.collect(), dir)
}

#[test]
fn a_failure_of_the_proof_and_one_of_the_preparation_are_not_the_same() {
    let (ends, _dir) = ended(
        "test('a green', async () => { expect(await GET('/a')).toAnswer(200) })\n\
         test('b proof', async () => { expect(await GET('/a')).toAnswer(404) })\n\
         test('c given', async () => { given(await GET('/a')).toAnswer(404); expect(await GET('/a')).toAnswer(200) })\n\
         test('d alone', async () => { await GET('/breaks'); expect(await GET('/a')).toAnswer(200) })\n\
         test('e waits', async () => { await until(() => GET('/a'), { within: '1s' }).toAnswer(404); expect(await GET('/a')).toAnswer(200) })\n\
         test('f waited', async () => { await expect(until(() => GET('/a'), { within: '1s' })).toAnswer(404) })\n\
         test('g not answered', async () => { expect(await GET('/dies')).toAnswer(200) })",
    );
    let how: Vec<&str> = ends.iter().map(|e| e.0.as_str()).collect();
    let (green, red, neither) = ("Pass", "Fail", "Inconclusive");
    assert_eq!(
        how,
        [green, red, neither, neither, neither, red, neither],
        "{ends:?}"
    );
}

/// What a service gave is compared as it was: with its type, and only when it is there.
#[test]
fn a_value_of_an_answer_is_compared_as_it_is() {
    let both = "const a = await GET('/a'); const b = await GET('/b');";
    let (ends, dir) = ended(&format!(
        "test('a number', async () => {{ {both} expect(b.body.total).toBe(a.body.total) }})\n\
         test('b null', async () => {{ {both} expect(b.body.nil).toBe(a.body.nil) }})\n\
         test('c digits', async () => {{ {both} expect(b.body.big).toBe(a.body.big) }})\n\
         test('d nowhere', async () => {{ {both} expect(b.body.none).toBe(a.body.none) }})\n\
         test('e secret', async () => {{ {both} expect(b.body.token).toBe(a.body.token) }})\n\
         test('f sent', async () => {{ const a = await GET('/a')\n\
           const sent = await POST('/x', {{ total: a.body.total, session: a.body.session, all: a.body, text: `${{a.body.total}}` }})\n\
           expect(sent).toAnswer(201, {{ got: {{ total: 10, text: '10', all: a.body, session: a.body.session }} }}) }})\n\
         test('g raw', async () => {{ const a = await GET('/a')\n\
           expect(await POST('/x', a.body.session)).toAnswer(201) }})\n\
         test('h together', async () => {{ const both = await together(GET('/a'), POST('/x', {{ total: 10 }}))\n\
           expect(both).toAnswer([200, 201])\n\
           const one = both.find((r) => r.status === 200), other = both.find((r) => r.status === 201)\n\
           expect(other.body.got.total).toBe(one.body.total) }})\n\
         test('i together nowhere', async () => {{ const both = await together(GET('/a'), POST('/x', {{}}))\n\
           expect(both).toAnswer([200, 201])\n\
           const one = both.find((r) => r.status === 200), other = both.find((r) => r.status === 201)\n\
           expect(other.body.got.none).toBe(one.body.none) }})",
    ));
    let how: Vec<&str> = ends.iter().map(|e| e.0.as_str()).collect();
    let (green, red, neither) = ("Pass", "Fail", "Inconclusive");
    assert_eq!(
        how,
        [green, green, red, neither, red, green, green, green, red],
        "{ends:#?}"
    );
    assert!(ends[3].1.contains("nothing found at 'none'") && ends[3].1.contains("line 6"));
    let mut left = vec![dir.path().join("out"), dir.path().join(".anabasis")];
    let mut files = 0;
    while let Some(path) = left.pop() {
        if path.is_dir() {
            left.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
        } else {
            files += 1;
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
            assert!(!text.contains("tok-of-ana-7731"), "{}", path.display());
            // A value that was never kept does not go out as its name.
            assert!(
                !path.ends_with("steps.jsonl") || !text.contains("\"{{"),
                "{text}"
            );
        }
    }
    assert!(files > 9);
}

/// Each cell of the table of `toContain` in the contract. What it cannot look at is never green.
#[test]
fn to_contain_looks_at_what_the_value_is() {
    let cases = [
        ("c.body.text", "toContain('pen')", true),
        ("c.body.text", "toContain('pen', { times: 1 })", true),
        ("c.body.text", "toContain('pen', { times: 2 })", false),
        ("c.body.text", "toContain('paper')", false),
        ("c.body.text", "toContain(1)", false),
        ("c.body.text", "not.toContain('paper')", true),
        ("c.body.text", "not.toContain('pen')", false),
        ("c.body.text", "not.toContain(1)", false),
        ("c.body.tags", "toContain('pencil')", true),
        ("c.body.tags", "toContain('pen')", false),
        ("c.body.tags", "toContain('cart:1')", false),
        ("c.body.tags", "not.toContain('cart:1')", true),
        ("c.body.tags", "not.toContain('cart:10')", false),
        ("c.body.tags", "toContain('cart:10', { times: 2 })", true),
        ("c.body.tags", "toContain('cart:10', { times: 1 })", false),
        ("c.body.tags", "not.toContain(10)", false),
        ("c.body.numbers", "toContain(10)", true),
        ("c.body.numbers", "toContain('10')", false),
        ("c.body.numbers", "not.toContain('10')", false),
        ("c.body.numbers", "not.toContain(1)", true),
        ("c.body.rows", "not.toContain('secret')", false),
        ("c.body.none", "not.toContain('secret')", true),
        ("c.body.none", "toContain('secret')", false),
        ("c.body", "toContain('paid')", false),
        ("c.body", "not.toContain('secret')", false),
        ("c.body.yes", "toContain('true')", false),
        ("c.body.yes", "not.toContain('x')", false),
        ("c.body.nil", "toContain('null')", false),
        ("c.body.nil", "not.toContain('x')", false),
        ("c.body.gone", "toContain('x')", false),
        ("c.body.gone", "not.toContain('x')", false),
        (
            "JSON.stringify(c.body)",
            "toContain('\"unpaid\":true')",
            true,
        ),
        (
            "JSON.stringify(c.body)",
            "toContain('cart:1', { times: 2 })",
            true,
        ),
        (
            "JSON.stringify(c.body)",
            "toContain('\"nil\":null,\"none\":[]')",
            true,
        ),
        ("JSON.stringify(c.body)", "not.toContain('secret')", true),
        ("JSON.stringify(c.body)", "not.toContain('unpaid')", false),
        (
            "JSON.stringify(c.body)",
            "not.toContain('say \"7731\"')",
            false,
        ),
        ("JSON.stringify(c.body.gone)", "not.toContain('x')", false),
        ("plain.body", "toContain('say \"hi\"')", true),
        ("plain.body", "toStartWith('say')", true),
        ("c.body", "toStartWith('{')", false),
        (
            "JSON.stringify(plain.body)",
            "toContain('say \"hi\"')",
            false,
        ),
        ("JSON.stringify(plain.body)", "toContain('\"say ')", true),
        (
            "JSON.stringify(plain.body)",
            "not.toContain('say \"hi\"')",
            false,
        ),
    ];
    // Several files at the same time, since what fails is tried twice.
    let run = |cases: &[(&str, &str, bool)]| {
        let tests = cases.iter().enumerate().map(|(i, (of, says, _))| {
            let from = if of.contains("plain") { "/plain" } else { "/c" };
            let of = of.replace("plain.", "c.");
            format!("test('n{i:02}', async () => {{ const c = await GET('{from}'); expect({of}).{says} }})")
        });
        let (ends, _dir) = ended(&tests.collect::<Vec<_>>().join("\n"));
        assert_eq!(ends.len(), cases.len());
        for ((of, says, green), (how, why)) in cases.iter().zip(ends) {
            let right = if *green { "Pass" } else { "Fail" };
            assert_eq!(how, right, "expect({of}).{says}: {why}");
        }
    };
    std::thread::scope(|scope| {
        for part in cases.chunks(11) {
            scope.spawn(move || run(part));
        }
    });
}

/// There is no model to search, so an option of `check` would be left out without a word.
#[test]
fn check_of_a_file_of_tests_takes_no_option() {
    for option in [
        "--name=a",
        "--cfg=a.cfg",
        "--jobs=2",
        "--out=a",
        "--max-states=5",
    ] {
        let out = anabasis(&["check", "anabasis/tests/open.ts", option]);
        let says = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{option}: {says}");
        assert!(says.contains("takes no option"), "{option}: {says}");
    }
}
