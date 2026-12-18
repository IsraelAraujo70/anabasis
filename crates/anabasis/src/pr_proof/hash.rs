//! Artifact collection, anti-traversal replay resolution, secret redaction audit,
//! and canonical SHA-256 hashing for `anabasis pr-proof`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::redact;

use super::schema::{
    AuditRule, EvidenceDigest, EvidenceKind, RedactionAudit, RedactionFinding, ReplayLink,
};

/// Maximum evidence or replay file size accepted for hashing and auditing (64 MiB).
pub(super) const MAX_EVIDENCE_FILE_BYTES: u64 = 64 << 20;

/// Maximum number of individual redaction findings retained in JSON output.
const MAX_STORED_AUDIT_FINDINGS: usize = 200;

/// Unredacted JWT pattern (header.payload.signature starting with `eyJ`).
static AUDIT_JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"eyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{6,}")
        .expect("static regex")
});

/// PEM private key header pattern.
static AUDIT_PEM_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [^\r\n]*PRIVATE KEY-----").expect("static regex"));

/// `Authorization: Bearer <token>` pattern (covers HTTP header, JSON, and escaped JSON forms).
static AUDIT_BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bauthorization\s*(?:\\?["'])?\s*:\s*(?:\\?["'])?\s*bearer\s+([^\s"'\\,;}\]]+)"#,
    )
    .expect("static regex")
});

pub(super) struct LoadedArtifact {
    pub(super) canonical_path: PathBuf,
    pub(super) bytes: Vec<u8>,
}

pub(super) struct ArtifactCollector {
    out_canon: PathBuf,
    manifest: Vec<EvidenceDigest>,
    seen_manifest: BTreeSet<(EvidenceKind, PathBuf)>,
    scanned_paths: BTreeSet<PathBuf>,
    findings_count: usize,
    findings: Vec<RedactionFinding>,
}

impl ArtifactCollector {
    pub(super) fn new(out_canon: PathBuf) -> Self {
        Self {
            out_canon,
            manifest: Vec::new(),
            seen_manifest: BTreeSet::new(),
            scanned_paths: BTreeSet::new(),
            findings_count: 0,
            findings: Vec::new(),
        }
    }

    pub(super) fn read_input_file(
        &mut self,
        kind: EvidenceKind,
        path: &Path,
    ) -> Result<LoadedArtifact> {
        let canonical = path.canonicalize().with_context(|| {
            format!(
                "evidence file '{}' ({}) does not exist or is inaccessible",
                path.display(),
                kind.as_str()
            )
        })?;
        let meta = std::fs::metadata(&canonical).with_context(|| {
            format!("failed to inspect evidence file '{}'", canonical.display())
        })?;
        if !meta.is_file() {
            bail!(
                "evidence path '{}' ({}) is not a regular file",
                path.display(),
                kind.as_str()
            );
        }
        if meta.len() > MAX_EVIDENCE_FILE_BYTES {
            bail!(
                "evidence file '{}' ({} bytes) exceeds limit of {MAX_EVIDENCE_FILE_BYTES} bytes",
                path.display(),
                meta.len()
            );
        }
        let bytes = std::fs::read(&canonical)
            .with_context(|| format!("failed to read evidence file '{}'", canonical.display()))?;

        self.record_artifact(kind, &canonical, &bytes);
        Ok(LoadedArtifact {
            canonical_path: canonical,
            bytes,
        })
    }

    /// Validates a replay path referenced inside an evidence JSON file against
    /// path traversal and symlink escapes, then hashes and audits both the
    /// `.html` replay and its optional sibling `.md` file.
    pub(super) fn collect_referenced_replay(
        &mut self,
        evidence_dir: &Path,
        referenced: &Path,
        source_kind: EvidenceKind,
        label: &str,
    ) -> Result<Option<ReplayLink>> {
        let Some(html_canon) = resolve_safe_replay_path(evidence_dir, referenced, true)? else {
            return Ok(None);
        };
        let html_bytes = std::fs::read(&html_canon)
            .with_context(|| format!("failed to read replay file '{}'", html_canon.display()))?;
        let html_rel = self.record_artifact(EvidenceKind::ReplayHtml, &html_canon, &html_bytes);

        let md_candidate = html_canon.with_extension("md");
        let md_rel = if let Some(md_canon) =
            resolve_safe_replay_path(evidence_dir, &md_candidate, false)?
        {
            let md_bytes = std::fs::read(&md_canon)
                .with_context(|| format!("failed to read replay file '{}'", md_canon.display()))?;
            Some(self.record_artifact(EvidenceKind::ReplayMd, &md_canon, &md_bytes))
        } else {
            None
        };

        Ok(Some(ReplayLink {
            label: redact::text(label, &[]),
            source_kind,
            html_path: html_rel,
            md_path: md_rel,
        }))
    }

    fn record_artifact(&mut self, kind: EvidenceKind, canonical: &Path, bytes: &[u8]) -> String {
        let portable_path = portable_relative_path(&self.out_canon, canonical);
        if self.seen_manifest.insert((kind, canonical.to_path_buf())) {
            self.manifest.push(EvidenceDigest {
                kind,
                path: portable_path.clone(),
                sha256: sha256_hex(bytes),
                bytes: bytes.len() as u64,
            });
        }
        if self.scanned_paths.insert(canonical.to_path_buf()) {
            let remaining = MAX_STORED_AUDIT_FINDINGS.saturating_sub(self.findings.len());
            let (count, found) = scan_bytes_for_secrets(&portable_path, bytes, remaining);
            self.findings_count += count;
            self.findings.extend(found);
        }
        portable_path
    }

    pub(super) fn finish(self) -> (Vec<EvidenceDigest>, RedactionAudit) {
        let audit = RedactionAudit {
            clean: self.findings_count == 0,
            files_scanned: self.scanned_paths.len(),
            findings_count: self.findings_count,
            findings: self.findings,
        };
        (self.manifest, audit)
    }
}

/// Resolves a replay path referenced by an evidence JSON file while strictly
/// preventing path traversal (`..`, backslashes, escaping absolute paths) and
/// symlinks (both on intermediate directories and on the target file itself).
///
/// Returns `Ok(None)` only when the validated path is strictly inside
/// `evidence_dir` and simply does not exist on disk.
fn resolve_safe_replay_path(
    evidence_dir: &Path,
    referenced: &Path,
    require_html_ext: bool,
) -> Result<Option<PathBuf>> {
    let raw = referenced.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        bail!("invalid replay path '{raw}': empty or contains NUL byte");
    }

    let base_canon = evidence_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize evidence directory '{}'",
            evidence_dir.display()
        )
    })?;

    // Determine relative components strictly within `evidence_dir`.
    let rel_components: Vec<std::ffi::OsString> = if referenced.is_absolute() {
        // Reject lexical `..` before checking prefix.
        if referenced
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!(
                "refusing replay path '{}': parent traversal ('..') is forbidden",
                referenced.display()
            );
        }
        // Strip either canonical (handling Windows `\\?\` verbatim prefix) or raw evidence_dir prefix.
        let stripped = strip_prefix_ignoring_verbatim(referenced, &base_canon)
            .or_else(|| strip_prefix_ignoring_verbatim(referenced, evidence_dir))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "refusing replay path '{}': escapes evidence directory '{}'",
                    referenced.display(),
                    evidence_dir.display()
                )
            })?;
        let mut parts = Vec::new();
        for comp in stripped.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_os_string()),
                Component::CurDir => {}
                _ => {
                    bail!(
                        "refusing replay path '{}': non-normal component inside evidence directory",
                        referenced.display()
                    );
                }
            }
        }
        parts
    } else {
        if raw.contains('\\') {
            bail!(
                "refusing replay path '{}': backslashes are not permitted in relative replay paths",
                referenced.display()
            );
        }
        let mut parts = Vec::new();
        for comp in referenced.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!(
                        "refusing replay path '{}': path traversal outside evidence directory is forbidden",
                        referenced.display()
                    );
                }
            }
        }
        parts
    };

    if rel_components.is_empty() {
        bail!(
            "refusing replay path '{}': points to evidence directory itself",
            referenced.display()
        );
    }

    let allowed_ext = if require_html_ext {
        matches!(
            referenced.extension().and_then(|e| e.to_str()),
            Some("html" | "md")
        )
    } else {
        referenced.extension().and_then(|e| e.to_str()) == Some("md")
    };
    if !allowed_ext {
        bail!(
            "refusing replay path '{}': only .html and .md replay artifacts are permitted",
            referenced.display()
        );
    }

    // Walk every segment from `base_canon` checking `symlink_metadata` so neither
    // an intermediate directory nor the target file can be a symlink.
    let mut cursor = base_canon.clone();
    for (idx, seg) in rel_components.iter().enumerate() {
        cursor.push(seg);
        let is_last = idx + 1 == rel_components.len();
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing replay path '{}': symlink '{}' rejected",
                        referenced.display(),
                        cursor.display()
                    );
                }
                if is_last {
                    if !meta.is_file() {
                        bail!(
                            "refusing replay path '{}': target is not a regular file",
                            referenced.display()
                        );
                    }
                    if meta.len() > MAX_EVIDENCE_FILE_BYTES {
                        bail!(
                            "refusing replay path '{}': {} bytes exceeds limit of {MAX_EVIDENCE_FILE_BYTES} bytes",
                            referenced.display(),
                            meta.len()
                        );
                    }
                } else if !meta.is_dir() {
                    bail!(
                        "refusing replay path '{}': intermediate segment '{}' is not a directory",
                        referenced.display(),
                        cursor.display()
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect replay path '{}'", cursor.display())
                });
            }
        }
    }

    let real = cursor
        .canonicalize()
        .with_context(|| format!("failed to canonicalize replay '{}'", cursor.display()))?;
    if !real.starts_with(&base_canon) {
        bail!(
            "refusing replay path '{}': resolves outside evidence directory '{}'",
            referenced.display(),
            base_canon.display()
        );
    }

    Ok(Some(real))
}

fn strip_prefix_ignoring_verbatim<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel);
    }
    if let Some(unprefixed) = base.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && let Ok(rel) = path.strip_prefix(Path::new(unprefixed))
    {
        return Some(rel);
    }
    None
}

pub(super) fn scan_bytes_for_secrets(
    display_path: &str,
    bytes: &[u8],
    max_store: usize,
) -> (usize, Vec<RedactionFinding>) {
    let text = String::from_utf8_lossy(bytes);
    let mut total = 0usize;
    let mut stored = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;

        for _ in AUDIT_JWT_RE.find_iter(line) {
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::UnredactedJwt,
                    line: line_no,
                });
            }
        }

        for _ in AUDIT_PEM_KEY_RE.find_iter(line) {
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::PemPrivateKey,
                    line: line_no,
                });
            }
        }

        for caps in AUDIT_BEARER_RE.captures_iter(line) {
            let token = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            if is_redacted_bearer_placeholder(token) {
                continue;
            }
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::AuthorizationBearer,
                    line: line_no,
                });
            }
        }
    }

    (total, stored)
}

fn is_redacted_bearer_placeholder(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "<redacted>" | "<redacted-jwt>" | "[redacted]" | "redacted" | "***" | "…"
    ) || lower.starts_with("{{")
        || lower.starts_with("<redacted")
}

/// Computes deterministic SHA-256 hex digest over the canonical JSON
/// representation of `bundle_val` with the top-level `"bundle_sha256"` key
/// removed.
pub fn compute_bundle_sha256_from_value(bundle_val: &Value) -> Result<String> {
    let Some(map) = bundle_val.as_object() else {
        bail!("pr-proof bundle payload must be a JSON object");
    };
    let mut stripped = Map::with_capacity(map.len());
    for (k, v) in map {
        if k != "bundle_sha256" {
            stripped.insert(k.clone(), v.clone());
        }
    }
    let mut buf = Vec::new();
    write_canonical_json(&Value::Object(stripped), &mut buf)?;
    Ok(sha256_hex(&buf))
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Object(map) => {
            out.push(b'{');
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k)?;
                out.push(b':');
                write_canonical_json(v, out)?;
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out)?;
            }
            out.push(b']');
        }
        scalar => {
            serde_json::to_writer(&mut *out, scalar)?;
        }
    }
    Ok(())
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub(super) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Computes a portable forward-slash relative path from `base` directory to
/// `target` file when they share a filesystem root/prefix, falling back to a
/// clean forward-slash canonical path across Windows drive boundaries.
fn portable_relative_path(base: &Path, target: &Path) -> String {
    let base_comps: Vec<Component<'_>> = base.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();

    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common] == target_comps[common]
    {
        common += 1;
    }

    // If neither prefix nor root matched (e.g. different Windows drives), keep full path.
    if common == 0 && (base.is_absolute() || target.is_absolute()) {
        return target.to_string_lossy().replace('\\', "/");
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in &base_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_string());
        }
    }
    for comp in &target_comps[common..] {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_string()),
            _ => {}
        }
    }

    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

pub(super) fn resolve_manifest_path(bundle_dir: &Path, manifest_path: &str) -> PathBuf {
    let candidate = Path::new(manifest_path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        bundle_dir.join(candidate)
    }
}
