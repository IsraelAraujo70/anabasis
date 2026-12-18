use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::json_match::interpolate;
use crate::redact::{REDACTED, is_secret_field};
use crate::spec::{
    BasicAuth, BytesFormat, ComputeStep, HmacAlgorithm, MAX_BASE64_DECODED_BYTES,
    MAX_HMAC_MESSAGE_BYTES, MultipartPart, SriAlgorithm,
};

use super::{ExecCtx, MAX_MULTIPART_FILE_BYTES, RunTarget, StepOutcome};

/// Minimum remaining time before a 30 s TOTP boundary; below this we wait past
/// the boundary so the generated code does not expire in flight.
const TOTP_MARGIN: Duration = Duration::from_secs(5);

static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(1);

// -----------------------------------------------------------------------------
// Compute (HMAC, TOTP, Basic)
// -----------------------------------------------------------------------------

pub(super) fn step_compute(
    ctx: &mut ExecCtx<'_>,
    c: &ComputeStep,
) -> (StepOutcome, Value, Value, Value) {
    let err = |e: anyhow::Error| {
        (
            StepOutcome::Error(format!("{e:#}")),
            Value::Null,
            Value::Null,
            Value::Null,
        )
    };

    let (result, input_secrets, sent) = match (&c.hmac, &c.totp, &c.basic) {
        (Some(h), None, None) => {
            let (secret, message) = match (
                interpolate(&h.secret, &ctx.vars),
                interpolate(&h.message, &ctx.vars),
            ) {
                (Ok(s), Ok(m)) => (s, m),
                (Err(e), _) | (_, Err(e)) => return err(e),
            };
            if message.is_empty() || message.len() > MAX_HMAC_MESSAGE_BYTES {
                return err(anyhow::anyhow!(
                    "hmac.message has {} bytes after interpolation (expected 1..={MAX_HMAC_MESSAGE_BYTES})",
                    message.len()
                ));
            }
            let digest = compute_hmac(h.algorithm, secret.as_bytes(), message.as_bytes(), h.format);
            let sent = json!({
                "hmac": h.algorithm,
                "format": h.format,
                "secret": REDACTED,
                "message": message,
            });
            (digest, vec![secret], sent)
        }
        (None, Some(t), None) => {
            let secret = match interpolate(&t.secret, &ctx.vars) {
                Ok(s) => s,
                Err(e) => return err(e),
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let (wait, instant_secs) = totp_instant(now);
            if !wait.is_zero() {
                sleep(wait);
            }
            match compute_totp(&secret, instant_secs) {
                Ok(code) => (code, vec![secret], json!({ "totp": REDACTED })),
                Err(e) => return err(e),
            }
        }
        (None, None, Some(b)) => match resolve_basic_auth(ctx, b) {
            Ok((_user, password, encoded)) => {
                let header_val = format!("Basic {encoded}");
                (
                    header_val,
                    vec![password, encoded],
                    json!({ "basic": REDACTED }),
                )
            }
            Err(e) => return err(e),
        },
        _ => {
            return err(anyhow::anyhow!(
                "compute requires exactly one of hmac, totp, or basic"
            ));
        }
    };

    for s in input_secrets {
        ctx.record_secret(s);
    }
    ctx.record_secret(result.clone());
    let char_len = result.chars().count();
    ctx.vars.insert(c.save.clone(), result);

    let received = json!({ "saved": c.save, "chars": char_len });
    (
        StepOutcome::Match(format!("saved {} ({char_len} chars)", c.save)),
        sent,
        received.clone(),
        received,
    )
}

pub(super) fn resolve_basic_auth(
    ctx: &ExecCtx<'_>,
    b: &BasicAuth,
) -> Result<(String, String, String)> {
    let username = interpolate(&b.username, &ctx.vars)?;
    let password = interpolate(&b.password, &ctx.vars)?;
    let valid =
        |s: &str| !s.is_empty() && s.len() <= 512 && s.chars().all(|c| ('!'..='~').contains(&c));
    if !valid(&username) || !valid(&password) || username.contains(':') {
        bail!(
            "basic auth username and password must be 1..=512 visible ASCII chars and username cannot contain ':'"
        );
    }
    let encoded = base64_encode(format!("{username}:{password}").as_bytes());
    Ok((username, password, encoded))
}

/// Computes HMAC-SHA1 / SHA256 / SHA512 formatted as hex, base64, or base64url.
pub fn compute_hmac(
    algorithm: HmacAlgorithm,
    secret: &[u8],
    message: &[u8],
    format: BytesFormat,
) -> String {
    use hmac::{Hmac, Mac};
    fn mac_bytes<M: Mac + hmac::digest::KeyInit>(secret: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac = <M as hmac::digest::KeyInit>::new_from_slice(secret)
            .expect("HMAC accepts any key size");
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }
    let bytes = match algorithm {
        HmacAlgorithm::Sha1 => mac_bytes::<Hmac<sha1::Sha1>>(secret, message),
        HmacAlgorithm::Sha256 => mac_bytes::<Hmac<sha2::Sha256>>(secret, message),
        HmacAlgorithm::Sha512 => mac_bytes::<Hmac<sha2::Sha512>>(secret, message),
    };
    match format {
        BytesFormat::Hex => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        BytesFormat::Base64 => base64_encode(&bytes),
        BytesFormat::Base64url => base64_encode(&bytes)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_"),
    }
}

/// Given `now` since UNIX_EPOCH, returns `(sleep_duration, target_unix_secs)`.
/// If fewer than 5 seconds remain in the current 30-second window, waits until
/// 200 ms into the next window and returns the next window's timestamp.
pub fn totp_instant(now: Duration) -> (Duration, u64) {
    let step_ms = 30_000u128;
    let remaining = Duration::from_millis((step_ms - now.as_millis() % step_ms) as u64);
    if remaining < TOTP_MARGIN {
        let wait = remaining + Duration::from_millis(200);
        (wait, (now + wait).as_secs())
    } else {
        (Duration::ZERO, now.as_secs())
    }
}

/// RFC 6238 TOTP (HMAC-SHA-1, 30 s step, 6 digits) from a base32 secret.
pub fn compute_totp(secret_base32: &str, unix_secs: u64) -> Result<String> {
    use hmac::{Hmac, Mac};
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u64;
    let mut n_bits = 0u32;
    let mut key = Vec::new();
    for ch in secret_base32.trim().trim_end_matches('=').chars() {
        let Some(val) = ALPHABET.find(ch.to_ascii_uppercase()) else {
            bail!("TOTP secret contains non-base32 character");
        };
        bits = (bits << 5) | (val as u64);
        n_bits += 5;
        if n_bits >= 8 {
            n_bits -= 8;
            key.push((bits >> n_bits) as u8);
            bits &= (1 << n_bits) - 1;
        }
    }
    if key.is_empty() {
        bail!("TOTP secret cannot be empty");
    }
    let mut mac = <Hmac<sha1::Sha1> as hmac::digest::KeyInit>::new_from_slice(&key)
        .expect("HMAC accepts any key size");
    mac.update(&(unix_secs / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let code = u32::from_be_bytes([
        digest[offset],
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]) & 0x7fff_ffff;
    Ok(format!("{:06}", code % 1_000_000))
}

// -----------------------------------------------------------------------------
// Multipart, Base64, SRI Integrity
// -----------------------------------------------------------------------------

fn random_hex_32() -> String {
    let mut parts = [0u64; 2];
    let counter = BOUNDARY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, slot) in parts.iter_mut().enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(counter);
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_usize(i);
        *slot = h.finish();
    }
    format!("{:016x}{:016x}", parts[0], parts[1])
}

pub(super) fn build_multipart(
    ctx: &ExecCtx<'_>,
    parts: &[MultipartPart],
) -> Result<(String, Vec<u8>, Value)> {
    let boundary = format!("anabasis-{}", random_hex_32());
    let mut payload = Vec::new();
    let mut evidence = Vec::with_capacity(parts.len());

    for part in parts {
        let (bytes, is_file) = match (&part.value, &part.content, &part.content_base64, &part.file)
        {
            (Some(v), None, None, None) => (interpolate(v, &ctx.vars)?.into_bytes(), false),
            (None, Some(c), None, None) => (interpolate(c, &ctx.vars)?.into_bytes(), true),
            (None, None, Some(b64), None) => (base64_decode(b64)?, true),
            (None, None, None, Some(rel)) => (read_multipart_file(ctx.target, rel)?, true),
            _ => bail!(
                "multipart field '{}' must specify exactly one source",
                part.field
            ),
        };

        if bytes
            .windows(boundary.len())
            .any(|w| w == boundary.as_bytes())
        {
            bail!(
                "multipart field '{}' collided with generated boundary",
                part.field
            );
        }

        payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if is_file {
            let filename = part
                .filename
                .as_deref()
                .or_else(|| {
                    part.file
                        .as_deref()
                        .and_then(|f| Path::new(f).file_name().and_then(|n| n.to_str()))
                })
                .unwrap_or(&part.field);
            let content_type = part
                .content_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            payload.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                    part.field, filename, content_type
                )
                .as_bytes(),
            );
            evidence.push(json!({
                "field": part.field,
                "file": part.file,
                "filename": filename,
                "content_type": content_type,
                "bytes": bytes.len(),
            }));
        } else {
            payload.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                    part.field
                )
                .as_bytes(),
            );
            let display_val = if is_secret_field(&part.field) {
                REDACTED.to_string()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            evidence.push(json!({
                "field": part.field,
                "value": display_val,
            }));
        }
        payload.extend_from_slice(&bytes);
        payload.extend_from_slice(b"\r\n");
    }

    payload.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok((
        format!("multipart/form-data; boundary={boundary}"),
        payload,
        Value::Array(evidence),
    ))
}

fn read_multipart_file(target: &RunTarget, relative: &str) -> Result<Vec<u8>> {
    let root = target.root_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize root_dir {}",
            target.root_dir.display()
        )
    })?;
    let declared = root.join(relative);
    let sym_meta = std::fs::symlink_metadata(&declared)
        .with_context(|| format!("multipart file '{relative}' does not exist"))?;
    if sym_meta.file_type().is_symlink() {
        bail!("multipart file '{relative}' cannot be a symlink");
    }
    let real = declared.canonicalize()?;
    let Ok(inside) = real.strip_prefix(&root) else {
        bail!("multipart file '{relative}' resolves outside root directory");
    };
    let inside_str = inside
        .to_str()
        .context("multipart file path is not valid UTF-8")?
        .replace('\\', "/");
    if inside_str.split('/').any(|seg| seg.starts_with('.')) {
        bail!("multipart file '{relative}' lies under a hidden path component ({inside_str})");
    }
    let meta = std::fs::metadata(&real)?;
    if !meta.is_file() {
        bail!("multipart file '{relative}' is not a regular file");
    }
    if target.require_git_tracked_files {
        let status = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["ls-files", "--error-unmatch", "--", &inside_str])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("failed to run git ls-files")?;
        if !status.success() {
            bail!("multipart file '{inside_str}' is not tracked by git");
        }
    }
    if meta.len() > MAX_MULTIPART_FILE_BYTES {
        bail!(
            "multipart file '{relative}' has {} bytes (max {MAX_MULTIPART_FILE_BYTES})",
            meta.len()
        );
    }
    Ok(std::fs::read(&real)?)
}

/// Standard RFC 4648 base64 encoder (with `=` padding).
pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard RFC 4648 base64 decoder (ignores ASCII whitespace, enforces max decoded bytes).
pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        bail!("invalid base64 length");
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == cleaned.len();
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) {
            bail!("invalid base64 padding");
        }
        let c0 = val(chunk[0]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        let c1 = val(chunk[1]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        let c2 = if pad == 2 {
            0
        } else {
            val(chunk[2]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?
        };
        let c3 = if pad >= 1 {
            0
        } else {
            val(chunk[3]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?
        };
        let n = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((n & 0xff) as u8);
        }
        if out.len() > MAX_BASE64_DECODED_BYTES {
            bail!("decoded base64 exceeds {MAX_BASE64_DECODED_BYTES} bytes");
        }
    }
    Ok(out)
}

/// Computes Subresource Integrity (`<alg>-<base64>`) over raw bytes.
pub fn sri_digest(alg: SriAlgorithm, bytes: &[u8]) -> String {
    use sha2::Digest;
    let (prefix, digest): (&str, Vec<u8>) = match alg {
        SriAlgorithm::Sha256 => ("sha256", sha2::Sha256::digest(bytes).to_vec()),
        SriAlgorithm::Sha384 => ("sha384", sha2::Sha384::digest(bytes).to_vec()),
        SriAlgorithm::Sha512 => ("sha512", sha2::Sha512::digest(bytes).to_vec()),
    };
    format!("{prefix}-{}", base64_encode(&digest))
}

/// Validates a concrete SRI string (`sha256-...`, `sha384-...`, `sha512-...`)
/// and returns its algorithm if valid.
pub fn parse_sri(s: &str) -> Option<SriAlgorithm> {
    let (alg_str, b64) = s.split_once('-')?;
    let (alg, expected_len, expected_bytes) = match alg_str {
        "sha256" => (SriAlgorithm::Sha256, 44, 32),
        "sha384" => (SriAlgorithm::Sha384, 64, 48),
        "sha512" => (SriAlgorithm::Sha512, 88, 64),
        _ => return None,
    };
    if b64.len() != expected_len || b64.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let decoded = base64_decode(b64).ok()?;
    (decoded.len() == expected_bytes).then_some(alg)
}
