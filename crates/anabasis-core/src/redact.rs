//! Single-exit redaction and truncation pipeline for all evidence, summaries,
//! cards, and replays (`steps.jsonl`, `formal.json`, `card.md`, `replay.*`).
//!
//! Callers assembling text never truncate directly. Any span that may be long
//! (a mismatch value, a `contains` snippet, a response preview, a log line) is
//! wrapped with [`marked`], which embeds its maximum length inside Unicode
//! Private Use Area markers and leaves the full text intact. Here—and only
//! here—everything passes through this strict order:
//! 1. Pattern and key redaction (secret JSON keys -> `<redacted>`, JWTs -> `<redacted-jwt>`).
//! 2. Runtime secret masking (raw, JSON-escaped, and Rust `{:?}` forms, longest first).
//! 3. Truncation of each marked span (with `…`), followed by a second redaction
//!    and masking pass so removing untrusted markers can never reassemble a secret.
//!
//! An invariant unit test (`no_truncation_outside_redact`) scans all Rust source
//! files of every `crates/anabasis*/src/` and fails if direct truncation appears
//! anywhere outside this module.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::Value;

/// Placeholder for redacted secret fields and masked runtime secrets.
pub const REDACTED: &str = "<redacted>";

/// Placeholder for JWT-shaped tokens (`eyJ…`) scrubbed in free text.
pub const REDACTED_JWT: &str = "<redacted-jwt>";

/// Minimum byte length for a runtime secret to be masked by value.
/// Shorter values (e.g. `"0"`, `"1"`, `"200"`) would corrupt ordinary output
/// without hiding meaningful secret material.
pub const MIN_SECRET_LEN: usize = 4;

/// Default character cap for a displayed value in mismatch diagnostics,
/// summaries, and cards.
pub const MAX_SHOWN: usize = 200;

/// Maximum character length for a single card line (`card.md`).
pub const MAX_ONE_LINE: usize = 240;

/// Opening and closing Private Use Area delimiters for a marked span.
/// Immediately following `OPEN` is a PUA code point encoding the maximum length
/// as `SIZE_BASE + max_chars`.
const OPEN: char = '\u{E000}';
const CLOSE: char = '\u{E001}';
const SIZE_BASE: u32 = 0xF_0000;
const MAX_MARKED_LEN: usize = 0xFFFD;

static JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]+").unwrap()
});

fn is_reserved(c: char) -> bool {
    c == OPEN || c == CLOSE || (SIZE_BASE..=0xF_FFFF).contains(&(c as u32))
}

fn decode_len(c: char) -> Option<usize> {
    let n = (c as u32).checked_sub(SIZE_BASE)? as usize;
    (n <= MAX_MARKED_LEN).then_some(n)
}

/// Returns `true` if a JSON key, multipart field, or variable name is treated
/// as carrying secret material whose value must be redacted in evidence.
pub fn is_secret_field(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    const SUBSTRINGS: &[&str] = &[
        "token",
        "password",
        "senha",
        "secret",
        "authorization",
        "cvv",
        "credential",
        "apikey",
        "api_key",
        "api-key",
        "privatekey",
        "private_key",
        "private-key",
        "passphrase",
        "cookie",
    ];
    const EXACT: &[&str] = &[
        "pin",
        "transactionpin",
        "transaction_pin",
        "cardnumber",
        "card_number",
        "pan",
        "manualcode",
        "manual_code",
        "qrcode",
        "qr_code",
    ];
    // The same secret, typed again: `transactionPinConfirmation`, `confirm_pin`.
    const AGAIN: &[&str] = &["confirmation", "confirm"];
    let mut again = AGAIN.iter();
    let once = again.find_map(|a| k.strip_suffix(a).or_else(|| k.strip_prefix(a)));
    let once = once.map_or(k.as_str(), |name| name.trim_matches(['_', '-']));
    SUBSTRINGS.iter().any(|s| k.contains(s)) || EXACT.contains(&once)
}

/// The password of a URL, as in `postgres://user:password@host`.
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(://[^\s:/@]*:)[^\s/@]+@").unwrap());
/// The most of a log that goes to the evidence, from its end.
const LOG_BYTES: u64 = 1 << 20;

/// Writes the end of the log of a service in the evidence, line by line through [`value`] or
/// [`text`]. A service may write its own configuration there, so the passwords of URLs go too.
pub fn log(from: &Path, to: &Path, secrets: &[String]) -> Result<()> {
    let mut file = File::open(from)?;
    let skipped = file.metadata()?.len().saturating_sub(LOG_BYTES);
    file.seek(SeekFrom::Start(skipped))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let all = String::from_utf8_lossy(&bytes);
    let mut lines = all.lines();
    let mut out = String::new();
    if skipped > 0 {
        // The first line is not whole, and half of a secret would not be known.
        lines.next();
        out.push_str(&format!("(the {skipped} bytes before this are not here)\n"));
    }
    for line in lines {
        out.push_str(&log_line(line, secrets));
        out.push('\n');
    }
    std::fs::write(to, out).with_context(|| format!("failed to write '{}'", to.display()))
}

fn log_line(line: &str, secrets: &[String]) -> String {
    let line = match serde_json::from_str::<Value>(line) {
        Ok(json @ (Value::Object(_) | Value::Array(_))) => match value(&json, secrets) {
            same if same == json => line.to_string(),
            hidden => hidden.to_string(),
        },
        _ => text(line, secrets),
    };
    let hidden = format!("${{1}}{REDACTED}@");
    URL_PASSWORD.replace_all(&line, hidden).into_owned()
}

/// A file of the evidence that another process writes, such as the log of a service. When this is
/// dropped the process has ended, and each line goes through the redaction.
#[derive(Debug)]
pub struct RawLog(pub PathBuf);

impl Drop for RawLog {
    fn drop(&mut self) {
        if let Err(e) = self.redact() {
            eprintln!("anabasis: '{}' was not redacted: {e:#}", self.0.display());
        }
    }
}

impl RawLog {
    fn redact(&self) -> Result<()> {
        if !self.0.is_file() {
            return Ok(());
        }
        let mut name = self.0.clone().into_os_string();
        name.push(".tmp");
        let mut from = BufReader::new(File::open(&self.0)?);
        let mut to = BufWriter::new(File::create(&name)?);
        let mut line = Vec::new();
        while from.read_until(b'\n', &mut line)? > 0 {
            let whole = line.last() == Some(&b'\n');
            let text = String::from_utf8_lossy(&line);
            to.write_all(log_line(text.trim_end_matches('\n'), &[]).as_bytes())?;
            if whole {
                to.write_all(b"\n")?;
            }
            line.clear();
        }
        to.flush()?;
        // Windows does not replace a file that is open.
        drop((from, to));
        std::fs::rename(&name, &self.0)?;
        Ok(())
    }
}

/// Marks `input` to be truncated to at most `max` characters (with `…`) at the
/// exit boundary. Does **not** truncate here: truncation happens only after
/// redaction and runtime secret masking.
pub fn marked(input: &str, max: usize) -> String {
    let encoded =
        char::from_u32(SIZE_BASE + max.min(MAX_MARKED_LEN) as u32).expect("valid PUA code point");
    let sanitized: String = input
        .chars()
        .map(|c| {
            if is_reserved(c) {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect();
    format!("{OPEN}{encoded}{sanitized}{CLOSE}")
}

/// Scrubs JWT-shaped tokens (`eyJ…`), and the values of secret-named parameters in the query of a
/// URL (`?token=...`), in free text.
pub fn redact_text(input: &str) -> String {
    redact_queries(&JWT_RE.replace_all(input, REDACTED_JWT))
}

/// Where a parameter of a query begins, or of what comes after a `#`: `?token=`. In a JSON or in HTML
/// the `&` may be escaped, and in a URL that is a value of another all of it is.
static PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    let before = r"[?&#;]|\\u0026|%3[FfBb]|%2[36]";
    let name = r"(?:[\w.~+\[\]-]|%(?:[0-24-9A-Fa-f][0-9A-Fa-f]|3[0-9A-Ca-cE-Fe-f]))+";
    Regex::new(&format!("(?:{before})({name})(=|%3[Dd])")).unwrap()
});
/// What it has. A quote ends the text that the URL is in, unless something goes on right after it.
static ITS_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    let marks = r"\x{E000}\x{E001}\x{F0000}-\x{FFFFF}";
    Regex::new(&format!(r#"^(?:[^&\s"'`<>\\#{marks}]|\\?["'`]\w)+"#)).unwrap()
});
/// The place of a value that is only known later, and nothing else.
static PLACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\{\{[^{}]*\}\}|\$\{[^{}]*\})$").unwrap());

/// Hides what a secret-named parameter of a query has. The place of a value, `{{name}}` of a YAML or
/// `${name}` of a `.ts`, is no secret, and stays.
fn redact_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut at = 0;
    while let Some(found) = PARAMETER.captures_at(input, at) {
        let from = found.get(0).expect("the whole match").end();
        out.push_str(&input[at..from]);
        at = from;
        if !is_secret_field(&percent_decoded(&found[1])) {
            continue;
        }
        let Some(value) = ITS_VALUE.find(&input[from..]).map(|v| v.as_str()) else {
            continue;
        };
        // A parameter that is all escaped ends at an escaped `&`.
        let ends = match found[2].starts_with('%') {
            true => ["%26", "%23"].iter().filter_map(|e| value.find(e)).min(),
            false => None,
        };
        let value = &value[..ends.unwrap_or(value.len())];
        if !value.is_empty() && !PLACE.is_match(value) {
            out.push_str(REDACTED);
            at += value.len();
        }
    }
    out.push_str(&input[at..]);
    out
}

/// `%74oken` as `token`.
fn percent_decoded(name: &str) -> String {
    let mut bytes = Vec::new();
    let mut left = name.as_bytes();
    while let Some((&first, rest)) = left.split_first() {
        let escaped = (first == b'%')
            .then(|| std::str::from_utf8(rest.get(..2)?).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        (bytes, left) = match escaped {
            Some(byte) => ([bytes, vec![byte]].concat(), &rest[2..]),
            None => ([bytes, vec![first]].concat(), rest),
        };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Returns a copy of `value` with secret-named keys replaced by `<redacted>`
/// (preserving `null`) and JWT-shaped strings scrubbed.
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let next = if is_secret_field(k) && !v.is_null() {
                        Value::String(REDACTED.into())
                    } else {
                        redact_value(v)
                    };
                    (k.clone(), next)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::String(s) => Value::String(redact_text(s)),
        other => other.clone(),
    }
}

/// Masks every known runtime secret (length >= [`MIN_SECRET_LEN`]) in `input`.
///
/// In addition to the raw secret, masks its JSON-escaped string form
/// (`serde_json::to_string`) and its Rust `{:?}` debug form, which differ from
/// the raw string when a secret contains quotes, backslashes, or control chars.
/// Longer forms are replaced first so a secret containing a shorter secret
/// disappears completely.
pub fn mask_text(input: &str, secrets: &[String]) -> String {
    let mut forms: Vec<String> = Vec::new();
    for secret in secrets.iter().filter(|s| s.len() >= MIN_SECRET_LEN) {
        let json_form = serde_json::to_string(secret).unwrap_or_default();
        let debug_form = format!("{secret:?}");
        for form in [
            secret.clone(),
            strip_outer_quotes(&json_form),
            strip_outer_quotes(&debug_form),
        ] {
            if !form.is_empty() && !forms.contains(&form) {
                forms.push(form);
            }
        }
    }
    forms.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = input.to_string();
    for form in forms {
        out = out.replace(form.as_str(), REDACTED);
    }
    out
}

/// Masks known runtime secrets across a JSON value. Scalar values (such as
/// numbers) whose text representation matches a secret are replaced with
/// `"<redacted>"`.
pub fn mask_value(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::String(s) => Value::String(mask_text(s, secrets)),
        Value::Array(items) => Value::Array(items.iter().map(|v| mask_value(v, secrets)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), mask_value(v, secrets)))
                .collect(),
        ),
        other => {
            let rendered = other.to_string();
            if mask_text(&rendered, secrets) != rendered {
                Value::String(REDACTED.into())
            } else {
                other.clone()
            }
        }
    }
}

fn strip_outer_quotes(s: &str) -> String {
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(s)
        .to_string()
}

/// Single-exit text sanitizer: redacts patterns, masks runtime secrets, then
/// truncates marked spans. Runs a second redaction+masking pass after removing
/// markers so untrusted PUA bytes in external input cannot split and reassemble
/// a secret.
pub fn text(input: &str, secrets: &[String]) -> String {
    let cleaned = mask_text(&redact_text(input), secrets);
    mask_text(&redact_text(&truncate_marked(&cleaned)), secrets)
}

/// Single-exit JSON sanitizer (used for every line of `steps.jsonl` and
/// structured evidence): redacts secret keys and JWTs, masks runtime secrets
/// (including numeric scalars), and passes every string value AND every object
/// key through [`text`].
pub fn value(v: &Value, secrets: &[String]) -> Value {
    apply_text(mask_value(&redact_value(v), secrets), secrets)
}

fn apply_text(v: Value, secrets: &[String]) -> Value {
    match v {
        Value::String(s) => Value::String(text(&s, secrets)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|i| apply_text(i, secrets)).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, val)| (text(&k, secrets), apply_text(val, secrets)))
                .collect(),
        ),
        other => other,
    }
}

/// Formats text into a single line for cards (`card.md`): replaces line breaks
/// with spaces, scrubs JWTs, and truncates to [`MAX_ONE_LINE`] characters.
pub fn one_line(input: &str) -> String {
    one_line_with_secrets(input, &[])
}

/// Like [`one_line`], also masking the provided runtime `secrets`.
pub fn one_line_with_secrets(input: &str, secrets: &[String]) -> String {
    text(
        &marked(&input.replace(['\r', '\n'], " "), MAX_ONE_LINE),
        secrets,
    )
}

/// Keeps the first `max` Unicode scalar values, appending `…` if truncated.
/// Must remain private to this module.
fn truncate_chars(input: &str, max: usize) -> String {
    if input.chars().count() > max {
        format!("{}…", input.chars().take(max).collect::<String>())
    } else {
        input.to_string()
    }
}

/// Strips PUA markers while truncating each marked span to its declared limit.
/// Stray reserved characters outside a well-formed marker are dropped; an
/// unclosed marker truncates through the end of the string.
fn truncate_marked(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut span: Option<(usize, String)> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == OPEN && span.is_none() {
            if let Some(max) = chars.peek().copied().and_then(decode_len) {
                chars.next();
                span = Some((max, String::new()));
            }
            continue;
        }
        if c == CLOSE
            && let Some((max, inner)) = span.take()
        {
            out.push_str(&truncate_chars(&inner, max));
            continue;
        }
        if is_reserved(c) {
            continue;
        }
        match &mut span {
            Some((_, inner)) => inner.push(c),
            None => out.push(c),
        }
    }
    if let Some((max, inner)) = span {
        out.push_str(&truncate_chars(&inner, max));
    }
    out
}

/// Atomic writer for `steps.jsonl`.
///
/// Each line is written immediately through [`value`] with the secrets known at
/// that step, while the raw JSON value is kept in memory. At the end of a run
/// (including error paths), [`EvidenceWriter::rewrite`] or
/// [`EvidenceWriter::finish_with`] rewrites the file atomically (`<name>.tmp` +
/// `sync_all` + `rename`) using all secrets collected across the entire run.
pub struct EvidenceWriter {
    path: PathBuf,
    file: File,
    raw_lines: Vec<Value>,
}

impl EvidenceWriter {
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("failed to create evidence at {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            raw_lines: Vec::new(),
        })
    }

    /// Writes one redacted JSONL line immediately and retains the raw line for
    /// final full-secret rewrite.
    pub fn write_line(&mut self, line: Value, secrets: &[String]) -> Result<()> {
        let rendered = serde_json::to_string(&value(&line, secrets))?;
        writeln!(self.file, "{rendered}")?;
        self.raw_lines.push(line);
        Ok(())
    }

    /// Rewrites `steps.jsonl` atomically from the retained raw lines using the
    /// complete set of runtime `secrets`.
    pub fn rewrite(self, secrets: &[String]) -> Result<()> {
        drop(self.file);
        let mut tmp_name = self.path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = self.path.with_file_name(tmp_name);
        let mut tmp = File::create(&tmp_path)
            .with_context(|| format!("failed to create temp evidence at {}", tmp_path.display()))?;
        for raw in &self.raw_lines {
            let rendered = serde_json::to_string(&value(raw, secrets))?;
            writeln!(tmp, "{rendered}")?;
        }
        tmp.sync_all()?;
        drop(tmp);
        std::fs::rename(&tmp_path, &self.path).with_context(|| {
            format!(
                "failed to replace evidence {} from {}",
                self.path.display(),
                tmp_path.display()
            )
        })?;
        Ok(())
    }

    /// Rewrites the evidence file unconditionally with `secrets`, preserving the
    /// original `Err` when `run_result` failed while still ensuring the on-disk
    /// file is scrubbed with all secrets collected up to the failure.
    pub fn finish_with<T>(self, run_result: Result<T>, secrets: &[String]) -> Result<T> {
        let rewrite_res = self.rewrite(secrets);
        match run_result {
            Err(orig) => Err(orig),
            Ok(val) => rewrite_res.map(|()| val),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn a_secret_in_a_query_is_hidden_wherever_it_is_shown() {
        for (shown, hidden) in [
            ("/a?x=1;token=abc", "/a?x=1;token=<redacted>"),
            (
                "/login?next=/reset?token=abc",
                "/login?next=/reset?token=<redacted>",
            ),
            ("/a?token={{a}}:abc-{{b}}", "/a?token=<redacted>"),
            (
                "GET(`/a?token=${a}:abc-${b}`)",
                "GET(`/a?token=<redacted>`)",
            ),
            ("/a?password=p'ss-abc", "/a?password=<redacted>"),
            (
                r#"{"path":"/a?password=p\"ss-abc","b":1}"#,
                r#"{"path":"/a?password=<redacted>","b":1}"#,
            ),
            (
                "/login?next=http%3A%2F%2Fshop%2Freset%3Fx%3D1%26token%3Dabc%26b%3D2&c=3",
                "/login?next=http%3A%2F%2Fshop%2Freset%3Fx%3D1%26token%3D<redacted>%26b%3D2&c=3",
            ),
            ("/a?%74oken=abc", "/a?%74oken=<redacted>"),
            ("/a?user[password]=abc", "/a?user[password]=<redacted>"),
            ("/a?x=1&token=abc&b=2", "/a?x=1&token=<redacted>&b=2"),
            (
                "GET /a?API_KEY=abc as ana",
                "GET /a?API_KEY=<redacted> as ana",
            ),
            (
                "expect(await GET('/a?token=abc')).toAnswer(200)",
                "expect(await GET('/a?token=<redacted>')).toAnswer(200)",
            ),
            (
                "http://127.0.0.1:1/cb#access_token=abc&x=1",
                "http://127.0.0.1:1/cb#access_token=<redacted>&x=1",
            ),
            (
                r#"{"at":"/a?x=1\u0026token=abc\" x"}"#,
                r#"{"at":"/a?x=1\u0026token=<redacted>\" x"}"#,
            ),
            (
                "<a href=\"/a?x=1&amp;token=abc\">",
                "<a href=\"/a?x=1&amp;token=<redacted>\">",
            ),
        ] {
            assert_eq!(redact_text(shown), hidden);
            assert_eq!(redact_text(hidden), hidden);
        }
        let near = format!("near '{}': write it well", marked("{{bad}}&token=abc", 60));
        assert_eq!(
            text(&near, &[]),
            "near '{{bad}}&token=<redacted>': write it well"
        );
        for same in [
            "/a?x=1&token={{v_token_1}}",
            "GET(`/a?token=${a.body.token}`)",
            "/a?x=1&page=2",
            "/a?token=&x=1",
            "is the token=abc right?",
            "SELECT 1 WHERE token = 'abc'",
        ] {
            assert_eq!(redact_text(same), same);
        }
    }

    #[test]
    fn no_truncation_outside_redact() {
        // Direct string truncation outside redact.rs would split a secret or JWT
        // before masking. Callers that need bounded output must wrap spans with `redact::marked`.
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let truncation_re =
            Regex::new(r"(^|[^A-Za-z0-9_])(truncate_chars|cortar)\(|\.chars\(\)\s*\.take\(")
                .unwrap();
        let mut files = Vec::new();
        let mut scanned = 0;
        for entry in std::fs::read_dir(&crates).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().starts_with("anabasis") {
                collect_rs_files(&entry.path().join("src"), &mut files);
                scanned += 1;
            }
        }
        assert!(
            scanned >= 7,
            "found only {scanned} crates/anabasis*/src folders"
        );

        let mut findings = Vec::new();
        for path in files {
            if path.ends_with("redact.rs") {
                continue;
            }
            let contents = std::fs::read_to_string(&path).unwrap();
            for (idx, line) in contents.lines().enumerate() {
                if truncation_re.is_match(line) {
                    findings.push(format!("{}:{}: {}", path.display(), idx + 1, line.trim()));
                }
            }
        }
        assert!(
            findings.is_empty(),
            "direct string truncation found outside redact.rs:\n{}",
            findings.join("\n")
        );
    }

    #[test]
    fn truncates_each_marked_span_after_masking() {
        let secret = "SECRET-123".to_string();
        let input = format!(
            "a {} b {} c",
            marked(&format!("{}{secret}", "x".repeat(8)), 10),
            marked("short", 10)
        );
        // "xxxxxxxx<redacted>" truncated to 10 chars => "xxxxxxxx<r…" (secret never leaks)
        let out = text(&input, &[secret]);
        assert_eq!(out, "a xxxxxxxx<r… b short c");
        assert!(!out.contains("SEC"), "{out}");
    }

    #[test]
    fn jwt_crossing_truncation_boundary_is_redacted_before_truncation() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
        let input = marked(&format!("xx{jwt}"), 25);
        assert_eq!(text(&input, &[]), "xx<redacted-jwt>");
    }

    #[test]
    fn external_pua_markers_cannot_reassemble_secret() {
        let injected = format!(
            "SEC{OPEN}{}RE{CLOSE}T-1",
            char::from_u32(SIZE_BASE + 50).unwrap()
        );
        assert_eq!(text(&injected, &["SECRET-1".into()]), "<redacted>");
        assert!(
            !marked(&injected, 5)
                .chars()
                .skip(2)
                .take_while(|c| *c != CLOSE)
                .any(is_reserved)
        );
    }

    #[test]
    fn value_redacts_keys_masks_scalars_and_truncates_strings() {
        let v = json!({
            "token": "abc",
            "nullToken": null,
            "code": 4821,
            "items": [marked(&"y".repeat(50), 3)],
        });
        let out = value(&v, &["4821".into()]);
        assert_eq!(
            out,
            json!({
                "token": "<redacted>",
                "nullToken": null,
                "code": "<redacted>",
                "items": ["yyy…"]
            })
        );
    }

    #[test]
    fn secret_used_as_object_key_is_also_masked() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let line = json!({
            "sent": {
                "body": {
                    "code-SECRET-123": 1,
                    jwt: { "inner-code-SECRET-123": [2] }
                }
            }
        });
        let rendered = serde_json::to_string(&value(&line, &["code-SECRET-123".into()])).unwrap();
        assert!(!rendered.contains("code-SECRET-123"), "{rendered}");
        assert!(!rendered.contains(jwt), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("<redacted-jwt>"), "{rendered}");
    }

    #[test]
    fn secret_with_quotes_backslashes_and_newlines_is_masked_in_escaped_forms() {
        for secret in ["ab\"cd-1", "ab\\cd-2", "ab\ncd-3", "ab\tcd\u{1}-4"] {
            let secrets = vec![secret.to_string()];
            let json_repr = serde_json::to_string(&json!({"x": secret})).unwrap();
            let debug_repr = format!("snippet {secret:?}");
            let combined = format!("{json_repr} {debug_repr}");
            let masked = mask_text(&combined, &secrets);
            assert!(!masked.contains("ab"), "{secret:?}: {masked}");
            assert!(masked.contains("<redacted>"), "{secret:?}: {masked}");
        }
    }

    #[test]
    fn short_secrets_below_min_len_are_not_masked() {
        assert_eq!(mask_text("status 200 ok", &["200".into()]), "status 200 ok");
        assert_eq!(
            mask_text("code 4829 ok", &["4829".into()]),
            "code <redacted> ok"
        );
    }

    #[test]
    fn redacts_secret_field_names_cookies_and_jwts() {
        let out = redact_value(&json!({
            "accessToken": "x",
            "password": "y",
            "clientSecret": "z",
            "manualCode": "mc",
            "qrCode": "qr",
            "transactionPin": "1234",
            "credentials": ["qa-token"],
            "apiKey": "a",
            "x_api_key": "b",
            "privateKey": "c",
            "private_key_pem": "d",
            "passphrase": "e",
            "cookie": "f",
            "Set-Cookie": ["g"],
            "set_cookie": "h",
            "cookies": {"s": "i"},
            "authorization": "Bearer tok",
            "text": "Bearer eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.signature",
            "conflictCount": 1,
            "name": "alice"
        }));
        for key in [
            "accessToken",
            "password",
            "clientSecret",
            "manualCode",
            "qrCode",
            "transactionPin",
            "credentials",
            "apiKey",
            "x_api_key",
            "privateKey",
            "private_key_pem",
            "passphrase",
            "cookie",
            "Set-Cookie",
            "set_cookie",
            "cookies",
            "authorization",
        ] {
            assert_eq!(out[key], "<redacted>", "key {key}");
        }
        assert_eq!(out["text"], "Bearer <redacted-jwt>");
        assert_eq!(out["conflictCount"], 1);
        assert_eq!(out["name"], "alice");
    }

    #[test]
    fn a_secret_typed_again_is_redacted_and_what_only_looks_like_one_is_not() {
        for key in [
            "transactionPinConfirmation",
            "transaction_pin_confirmation",
            "TRANSACTION_PIN_CONFIRMATION",
            "pinConfirmation",
            "pin_confirm",
            "pin-confirmation",
            "cardNumberConfirmation",
            "confirmPin",
            "confirm_pin",
            "confirm-pin",
            "confirmTransactionPin",
            "confirmation_transaction_pin",
            "passwordConfirmation",
            "password_confirmation",
        ] {
            assert!(is_secret_field(key), "{key}");
            let hidden = format!("/reset?{key}={REDACTED}&page=2");
            assert_eq!(redact_text(&format!("/reset?{key}=1234&page=2")), hidden);
            assert_eq!(redact_value(&json!({ key: "1234" }))[key], REDACTED);
        }
        for key in [
            "pinned",
            "pinnedAt",
            "pinCount",
            "pin_confirmed_at",
            "pinConfirmationRequired",
            "shippingConfirmation",
            "spinConfirmation",
            "company_confirmation",
            "japanConfirmation",
            "confirmation",
            "confirm",
            "orderConfirmation",
            "confirmOrder",
            "confirmPinned",
            "confirm_pin_count",
            "confirmedPin",
            "confirmationId",
        ] {
            assert!(!is_secret_field(key), "{key}");
            assert_eq!(redact_value(&json!({ key: "1234" }))[key], "1234");
        }
    }

    #[test]
    fn secret_discovered_in_later_step_scrubs_earlier_lines_and_preserves_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("steps.jsonl");
        let mut writer = EvidenceWriter::create(&path).unwrap();
        // Step 1 wrote a code before we knew it was a secret.
        writer
            .write_line(json!({"step": 1, "detail": "code 482913"}), &[])
            .unwrap();
        // Step 2 discovers 482913 as a secret.
        let secrets = vec!["482913".to_string()];
        writer
            .write_line(json!({"step": 2, "detail": "confirmed 482913"}), &secrets)
            .unwrap();

        // A sibling hardlink simulates an open reader holding the old inode:
        // atomic rename must not truncate or overwrite it in place.
        let sibling = dir.path().join("open-reader.jsonl");
        std::fs::hard_link(&path, &sibling).unwrap();

        writer.rewrite(&secrets).unwrap();

        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            rewritten,
            "{\"detail\":\"code <redacted>\",\"step\":1}\n{\"detail\":\"confirmed <redacted>\",\"step\":2}\n"
        );
        let old_inode = std::fs::read_to_string(&sibling).unwrap();
        assert!(old_inode.contains("code 482913"), "{old_inode}");
        assert!(!dir.path().join("steps.jsonl.tmp").exists());
    }

    #[test]
    fn finish_with_preserves_original_error_while_rewriting_clean_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("steps.jsonl");
        let mut writer = EvidenceWriter::create(&path).unwrap();
        writer
            .write_line(json!({"step": 1, "detail": "otp 998877"}), &[])
            .unwrap();

        let err = writer
            .finish_with::<()>(
                Err(anyhow::anyhow!("boom: upstream timeout")),
                &["998877".into()],
            )
            .unwrap_err();
        assert!(err.to_string().contains("boom: upstream timeout"), "{err}");

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("998877"), "{on_disk}");
        assert!(on_disk.contains("<redacted>"), "{on_disk}");
    }

    #[test]
    fn one_line_strips_newlines_scrubs_jwt_and_truncates() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
        let s = one_line(&format!("line1\r\nline2 {jwt}"));
        assert_eq!(s, "line1  line2 <redacted-jwt>");

        let long = one_line(&"a".repeat(300));
        assert_eq!(long.chars().count(), MAX_ONE_LINE + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn the_end_of_a_long_log_begins_at_a_whole_line() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        let secret = "s3cr3t-value".to_string();
        let line = format!("{secret} {}\n", "x".repeat(1000));
        std::fs::write(&from, line.repeat(1500)).unwrap();
        log(&from, &to, &[secret]).unwrap();
        let out = std::fs::read_to_string(to).unwrap();
        assert!(out.starts_with("(the "), "{}", out.lines().next().unwrap());
        assert!(out.lines().skip(1).all(|l| l.starts_with("<redacted> x")));
        assert!(!out.contains("value"));
    }
}
