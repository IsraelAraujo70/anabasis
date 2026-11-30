//! Every JSON document the binary prints opens with a field named after its
//! format, whose value is the version `docs/formats.md` gives it (#20).

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use common::{BIN, TempDir, documented_version};
use serde_json::Value;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository")
}

fn case(variant: &str) -> PathBuf {
    repo()
        .join("corpus/cases/02-order-ship-cancel")
        .join(variant)
}

/// Runs the binary and returns its stdout, checking the exit code.
fn run(args: &[&std::ffi::OsStr], code: i32) -> String {
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("the binary runs");
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout is UTF-8")
}

/// `text` is one JSON object whose first field is `field`, holding the
/// documented version.
fn opens_with_version(text: &str, field: &str) -> Value {
    let version = documented_version(field);
    let compact = text.split_whitespace().collect::<String>();
    let start = format!("{{\"{field}\":{version},");
    assert!(
        compact.starts_with(&start),
        "expected the document to open with {start}, got {}",
        &compact[..compact.len().min(80)]
    );
    let json: Value = serde_json::from_str(text).expect("one JSON document");
    assert_eq!(json[field], version);
    json
}

#[test]
fn the_ir_carries_its_version() {
    let text = run(&["extract".as_ref(), case("buggy").as_os_str()], 0);
    let ir = opens_with_version(&text, "ir");
    assert_eq!(u64::from(anabasis::ir::VERSION), documented_version("ir"));
    assert!(ir["processes"].is_array());
}

#[test]
fn the_check_report_carries_its_version() {
    common::require_everystate();
    let text = run(
        &[
            "check".as_ref(),
            case("buggy").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let report = opens_with_version(&text, "check");
    assert_eq!(report["entities"][0]["entity"], "Order");
}

#[test]
fn the_conform_report_carries_its_version() {
    common::require_everystate();
    let stored = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/traces/02-order-ship-cancel/fixed.jsonl");
    let text = fs::read_to_string(&stored)
        .unwrap_or_else(|e| panic!("{}: {e}", stored.display()))
        .replace("{repo}", &repo().to_string_lossy());
    let dir = TempDir::new("formats-conform");
    let trace = dir.0.join("trace.jsonl");
    fs::write(&trace, text).expect("write the trace");
    let out = run(
        &[
            "conform".as_ref(),
            case("fixed").as_os_str(),
            trace.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let report = opens_with_version(&out, "conform");
    assert!(report["rows"].as_array().is_some_and(|r| !r.is_empty()));
}

#[test]
fn each_watch_line_carries_its_version() {
    common::require_everystate();
    let mut child = Command::new(BIN)
        .arg("watch")
        .arg(case("fixed"))
        .args(["--format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the binary runs");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    let line = line.expect("the watch printed within 60 s");
    let cycle = opens_with_version(&line, "watch");
    assert_eq!(cycle["report"]["check"], documented_version("check"));
}
