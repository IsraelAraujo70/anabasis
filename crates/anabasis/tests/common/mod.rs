//! Helpers for the tests that run the binary on a copy of a fixture.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

pub const BIN: &str = env!("CARGO_BIN_EXE_anabasis");

/// Path to `corpus/cases/<case>/<variant>`.
pub fn case_twin(case: &str, variant: &str) -> PathBuf {
    anabasis_corpus::cases_dir().join(case).join(variant)
}

/// Strips `//` and `/* */` comments (via oxc comment spans, respecting strings
/// and template literals) and removes all whitespace.
pub fn normalize_source(source: &str, path: &Path) -> String {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "failed to parse {} while normalizing",
        path.display()
    );
    let mut out = String::with_capacity(source.len());
    let mut from = 0usize;
    for comment in &parsed.program.comments {
        let start = comment.span.start as usize;
        let end = comment.span.end as usize;
        for c in source[from..start].chars() {
            if !c.is_whitespace() {
                out.push(c);
            }
        }
        from = end;
    }
    for c in source[from..].chars() {
        if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// A directory under the system's temporary directory, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("anabasis-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copies `tests/fixtures/<name>` to `to`.
pub fn copy_fixture(name: &str, to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    copy_dir(&from, to);
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
    for entry in fs::read_dir(from).unwrap_or_else(|e| panic!("{}: {e}", from.display())) {
        let path = entry.expect("a directory entry").path();
        let target = to.join(path.file_name().expect("a file name"));
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
    }
}

/// Copies the project at `from` (a corpus twin) to `to`, without
/// `node_modules` or the generated Prisma client.
pub fn copy_project(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
    for entry in fs::read_dir(from).unwrap_or_else(|e| panic!("{}: {e}", from.display())) {
        let entry = entry.expect("a directory entry");
        let name = entry.file_name();
        if name == "node_modules" || name == "generated" {
            continue;
        }
        let path = entry.path();
        let target = to.join(&name);
        if entry.file_type().expect("a file type").is_dir() {
            copy_project(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
    }
}

/// Replaces the only occurrence of `from` in `file` with `to`.
pub fn edit(file: &Path, from: &str, to: &str) {
    edits(file, &[(from, to)]);
}

/// Several replacements, saved in one write.
pub fn edits(file: &Path, pairs: &[(&str, &str)]) {
    let mut text = fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    for (from, to) in pairs {
        assert_eq!(
            text.matches(from).count(),
            1,
            "`{from}` once in {}",
            file.display()
        );
        text = text.replacen(from, to, 1);
    }
    fs::write(file, text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
}

/// The planted bug of `fixtures/two-entities`: `send` loses its status
/// filter, so it can take a VOID invoice back to SENT.
pub const UNGUARDED_SEND: (&str, &str, &str) = (
    "src/invoices.controller.ts",
    "where: { id, status: 'DRAFT' },",
    "where: { id },",
);

/// The verdict of `promise` on `entity` in a JSON report.
pub fn verdict(report: &serde_json::Value, entity: &str, promise: &str) -> String {
    report["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .find(|e| e["entity"] == entity)
        .unwrap_or_else(|| panic!("no {entity} in {report}"))["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == promise)
        .unwrap_or_else(|| panic!("no {promise}"))["verdict"]
        .as_str()
        .expect("a verdict")
        .to_owned()
}

/// The names in a JSON array of strings.
pub fn names(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().expect("a string").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The entities a JSON report has a report for, in its order.
pub fn entities(report: &serde_json::Value) -> Vec<String> {
    report["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .map(|e| e["entity"].as_str().expect("a name").to_owned())
        .collect()
}

/// The version `docs/formats.md` gives the format whose field is `field`
/// (the last column of its row in the table of versions).
pub fn documented_version(field: &str) -> u64 {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/formats.md");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let cell = format!("| `{field}` |");
    let row = text
        .lines()
        .find(|l| l.starts_with('|') && l.contains(&cell))
        .unwrap_or_else(|| panic!("docs/formats.md has no row for `{field}`"));
    let last = row.trim_end_matches('|').rsplit('|').next().unwrap_or("");
    last.trim()
        .parse()
        .unwrap_or_else(|e| panic!("docs/formats.md, row of `{field}`: {last:?} ({e})"))
}
