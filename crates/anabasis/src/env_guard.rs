//! Environment, HTTP header, forged origin IP, Redis value, loopback URL, and
//! dead-proxy safety guards.
//!
//! All policy checks take `&EnvGuardConfig` from `anabasis.yaml` (zero
//! project-specific hardcoding) while always enforcing built-in safe defaults
//! unless explicitly relaxed by project configuration.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::LazyLock;

use anyhow::{Result, bail};
use postgres::config::Host;
use regex::Regex;

use crate::config::EnvGuardConfig;
use crate::json_match::is_valid_var_name;

/// Origin of an environment variable requested by a reproduction spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvOrigin {
    /// Declared in `requires.flags`.
    Flag,
    /// Declared in `requires.env` or fake provider `env` / `env_var`.
    Env,
}

/// Origin IP headers allowed only when `requires.forge_origin_ip: true`.
pub const ORIGIN_IP_HEADERS: [&str; 2] = ["x-forwarded-for", "x-real-ip"];

/// Maximum number of comma-separated IP addresses in `x-forwarded-for`.
pub const MAX_CHAINED_IPS: usize = 5;

/// Maximum byte length of any HTTP header value.
pub const MAX_HEADER_VALUE_LEN: usize = 1024;

/// Maximum byte size of any Redis value written by a reproduction (1 MiB).
pub const MAX_REDIS_VALUE_BYTES: usize = 1 << 20;

static ENV_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{0,63}$").unwrap());
/// Integer without decimal point: 1–7 digits (optionally signed; `< 2^24` so
/// `inet_aton` would map to `0.x.x.x`) or 11–20 digits (checked in
/// [`is_safe_integer`] to exceed `u32::MAX` in both decimal and octal).
static INTEGER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(-?[0-9]{1,7}|[0-9]{11,20})$").unwrap());
/// Single-label identifier: no dots, colons, or slashes, so it cannot form a
/// domain name or URL.
static IDENTIFIER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,63}$").unwrap());
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
        .unwrap()
});
static HEADER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,63}$").unwrap());
static PROVIDER_ARG_LITERAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap());
static REDIS_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9:_.{}-]{1,200}$").unwrap());
static REDIS_PATTERN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9:_.{}*-]{1,200}$").unwrap());
static SCHEME_WITH_SLASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[a-z][a-z0-9+.-]*:/").unwrap());

/// Built-in exact environment variable names always protected by default.
const PROTECTED_EXACT: &[&str] = &[
    "DATABASE_URL",
    "USE_SSL",
    "NODE_ENV",
    "NODE_OPTIONS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PORT",
    "TZ",
    "LANG",
    "TMPDIR",
    "TERM",
    "ENCRYPTION_KEY",
    "CARD_VAULT_KMS_KEY",
    "COMPOSE_PROJECT_NAME",
];

/// Built-in environment variable prefixes always protected by default.
const PROTECTED_PREFIXES: &[&str] = &[
    "REDIS_",
    "KAFKA_",
    "JWT_",
    "VAULT_",
    "AWS_",
    "LD_",
    "BUN_",
    "NODE_",
    "LC_",
    "S3_",
    "DOCS_",
    "DATABASE_",
    "POSTGRES",
    "PG",
    "SMTP_",
];

/// HTTP headers controlled exclusively by the transport/harness.
const FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "forwarded",
    "via",
    "x-real-ip",
];

/// Known HTTP authorization schemes accepted before a synthetic credential or
/// `{{var}}` in secret headers.
const KNOWN_AUTH_SCHEMES: &[&str] = &["bearer", "basic", "token", "digest", "apikey", "key"];

/// Returns `true` if `value` is a safe integer that cannot parse as a 32-bit
/// IPv4 address under `inet_aton` (decimal or leading-zero octal).
fn is_safe_integer(value: &str) -> bool {
    if !INTEGER_RE.is_match(value) {
        return false;
    }
    if value.len() < 11 {
        return true;
    }
    let fits_u32 =
        |radix: u32| u64::from_str_radix(value, radix).is_ok_and(|n| n <= u64::from(u32::MAX));
    !(fits_u32(10) || (value.starts_with('0') && fits_u32(8)))
}

/// Returns `true` if an env var name matches a configured `allow` or `deny`
/// rule (entries ending in `_` or `*` match as prefixes; others match exactly).
fn matches_rule(name: &str, rule: &str) -> bool {
    if let Some(prefix) = rule.strip_suffix('*') {
        name.starts_with(prefix)
    } else if rule.ends_with('_') {
        name.starts_with(rule)
    } else {
        name == rule
    }
}

/// Returns `true` if `name` falls under the built-in protected defaults.
pub fn is_builtin_protected(name: &str) -> bool {
    PROTECTED_EXACT.contains(&name)
        || PROTECTED_PREFIXES.iter().any(|p| name.starts_with(p))
        || name.contains("PROXY")
        || name.contains("ENVIRONMENT")
        || name.ends_with("_PORT")
}

/// Returns `true` if `name` looks like a host/URL/endpoint/broker/DSN variable
/// whose value must strictly target loopback.
pub fn is_address_env(name: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "_HOST",
        "_HOSTNAME",
        "_URL",
        "_URI",
        "_ENDPOINT",
        "_ADDR",
        "_ADDRESS",
        "_SERVER",
        "_BROKER",
        "_BROKERS",
        "_DSN",
        "_DOMAIN",
    ];
    SUFFIXES.iter().any(|s| name.ends_with(s)) || name.contains("_URL_") || name.contains("_HOST_")
}

/// Returns `true` if `name` carries credential material whose value must carry
/// one of `config.synthetic_prefixes`.
pub fn is_credential_env(name: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "_KEY",
        "_SECRET",
        "_TOKEN",
        "_PASSWORD",
        "_PASS",
        "_USER",
        "_USERNAME",
        "_CLIENT_ID",
        "_CERT",
        "_P12",
        "_PFX",
        "_PEM",
        "_BASE64",
    ];
    const SUBSTRINGS: &[&str] = &["SECRET", "PASSWORD", "PRIVATE", "CREDENTIAL", "API_KEY"];
    SUFFIXES.iter().any(|s| name.ends_with(s)) || SUBSTRINGS.iter().any(|m| name.contains(m))
}

/// Returns `true` if `value` is a synthetic credential matching either an exact
/// entry in `config.synthetic_literals` (defaults: `"local"`, `"test"`) or one
/// of `config.synthetic_prefixes` followed by 1..=64 `[A-Za-z0-9_-]` characters.
pub fn is_synthetic_credential(value: &str, config: &EnvGuardConfig) -> bool {
    if config
        .synthetic_literals
        .iter()
        .any(|lit| !lit.is_empty() && value == lit)
    {
        return true;
    }
    config.synthetic_prefixes.iter().any(|prefix| {
        !prefix.is_empty()
            && value.strip_prefix(prefix.as_str()).is_some_and(|rest| {
                (1..=64).contains(&rest.len())
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
    })
}

/// Returns `true` if `value` is a single `{{var_name}}` placeholder.
pub fn is_single_var(value: &str) -> bool {
    value.len() > 4
        && value.starts_with("{{")
        && value.ends_with("}}")
        && is_valid_var_name(&value[2..value.len() - 2])
}

/// Returns `true` if `value` is either a synthetic credential (per `config`) or
/// a single `{{var}}` placeholder. Used for `basic` auth and `hmac.secret`.
pub fn is_synthetic_or_var(value: &str, config: &EnvGuardConfig) -> bool {
    is_synthetic_credential(value, config) || is_single_var(value)
}

/// Validates an environment variable from `requires.flags` or `requires.env`
/// against `config`.
pub fn validate_env(
    origin: EnvOrigin,
    name: &str,
    value: &str,
    config: &EnvGuardConfig,
) -> Result<()> {
    if !ENV_NAME.is_match(name) {
        bail!(
            "{name}: environment variable name must use uppercase ASCII letters, digits, and '_'"
        );
    }

    if let Some(fp) = &config.flag_prefix {
        match origin {
            EnvOrigin::Flag if !name.starts_with(fp.as_str()) => {
                bail!(
                    "{name}: requires.flags entries must start with configured flag_prefix '{fp}'"
                );
            }
            EnvOrigin::Env if name.starts_with(fp.as_str()) => {
                bail!(
                    "{name}: variables starting with flag_prefix '{fp}' belong in requires.flags, not requires.env"
                );
            }
            _ => {}
        }
    }

    let stripped = config
        .flag_prefix
        .as_deref()
        .and_then(|fp| name.strip_prefix(fp))
        .unwrap_or(name);

    let explicitly_denied = config
        .deny
        .iter()
        .any(|rule| matches_rule(name, rule) || matches_rule(stripped, rule));
    if explicitly_denied {
        bail!("{name}: denied by env_guard.deny");
    }

    let explicitly_allowed = config.allow.iter().any(|rule| matches_rule(name, rule));

    let is_protected = |name: &str| {
        is_builtin_protected(name) || (config.protects_mysql && name.starts_with("MYSQL_"))
    };
    if (is_protected(name) || is_protected(stripped)) && !explicitly_allowed {
        bail!(
            "{name}: protected environment variable (infrastructure, proxy, or key) cannot be overridden"
        );
    }

    if is_address_env(name) || is_address_env(stripped) {
        if matches!(value, "127.0.0.1" | "localhost") || is_strict_loopback_env_url(value) {
            return Ok(());
        }
        bail!(
            "{name}={value}: address variables must be 127.0.0.1, localhost, or a loopback http(s) URL"
        );
    }

    if is_credential_env(name) {
        if !is_synthetic_credential(value, config) {
            let literals = if config.synthetic_literals.is_empty() {
                String::new()
            } else {
                format!(
                    " or synthetic literal ({})",
                    config.synthetic_literals.join(", ")
                )
            };
            bail!(
                "{name}: credential variables must use a synthetic prefix ({}){literals}",
                config.synthetic_prefixes.join(", ")
            );
        }
        return Ok(());
    }

    if value.contains("://") {
        if !is_strict_loopback_env_url(value) {
            bail!("{name}={value}: URL values must target loopback (127.0.0.1 or localhost)");
        }
        return Ok(());
    }

    if matches!(value, "true" | "false")
        || is_safe_integer(value)
        || IDENTIFIER_RE.is_match(value)
        || UUID_RE.is_match(value)
    {
        return Ok(());
    }

    bail!(
        "{name}={value}: value must be boolean, safe integer (1-7 or 11-20 non-IPv4 digits), single-label identifier, UUID, or loopback URL"
    );
}

/// Validates an environment variable for a `FakeProvider` process (starts from
/// a clean environment). `PORT` / `*_PORT` only accept `{port}`.
pub fn validate_provider_env(name: &str, value: &str, config: &EnvGuardConfig) -> Result<()> {
    if name == "PORT" || name.ends_with("_PORT") {
        if !ENV_NAME.is_match(name) || value != "{port}" {
            bail!("{name}: provider port variable must have value '{{port}}'");
        }
        return Ok(());
    }
    if matches!(value, "{port}" | "{log}") {
        return validate_env(EnvOrigin::Env, name, "true", config);
    }
    validate_env(EnvOrigin::Env, name, value, config)
}

/// Validates a single CLI argument passed to a `FakeProvider`.
pub fn validate_provider_arg(arg: &str) -> Result<()> {
    if matches!(arg, "{port}" | "{log}") || PROVIDER_ARG_LITERAL_RE.is_match(arg) {
        return Ok(());
    }
    bail!("provider arg '{arg}': must be '{{port}}', '{{log}}', or simple literal [A-Za-z0-9_.-]+");
}

/// Returns `true` if `name` is a secret-carrying HTTP header.
pub fn is_secret_header(name: &str) -> bool {
    const SECRET_PARTS: &[&str] = &[
        "authorization",
        "secret",
        "token",
        "password",
        "senha",
        "key",
        "signature",
        "credential",
        "cookie",
    ];
    let lower = name.to_ascii_lowercase();
    SECRET_PARTS.iter().any(|s| lower.contains(s))
}

/// Policy-independent HTTP header validation: lowercase name, forbidden
/// transport/proxy headers, printable ASCII, and length <= 1024.
pub fn validate_header_structure(name: &str, value: &str) -> Result<()> {
    if !HEADER_NAME_RE.is_match(name) {
        bail!("header '{name}': name must use lowercase ASCII letters, digits, and '-'");
    }
    if FORBIDDEN_HEADERS.contains(&name)
        || name.starts_with("proxy-")
        || name.starts_with("x-forwarded-")
    {
        bail!("header '{name}': forbidden transport or proxy header");
    }
    if value.is_empty()
        || value.len() > MAX_HEADER_VALUE_LEN
        || !value.chars().all(|c| (' '..='~').contains(&c))
    {
        bail!(
            "header '{name}': value must be 1..={MAX_HEADER_VALUE_LEN} printable ASCII characters"
        );
    }
    Ok(())
}

/// Full HTTP header validation including synthetic-credential enforcement for
/// secret headers using `config.synthetic_prefixes`.
pub fn validate_header(name: &str, value: &str, config: &EnvGuardConfig) -> Result<()> {
    validate_header_structure(name, value)?;
    if is_secret_header(name) && !is_valid_secret_header_value(value, config) {
        let literals = if config.synthetic_literals.is_empty() {
            String::new()
        } else {
            format!(
                ", synthetic literal ({})",
                config.synthetic_literals.join(", ")
            )
        };
        bail!(
            "header '{name}': secret header must use a synthetic prefix ({}){literals}, or single {{{{var}}}}",
            config.synthetic_prefixes.join(", ")
        );
    }
    Ok(())
}

fn is_valid_secret_header_value(value: &str, config: &EnvGuardConfig) -> bool {
    if is_synthetic_or_var(value, config) {
        return true;
    }
    if let Some((scheme, rest)) = value.split_once(' ') {
        let lower = scheme.to_ascii_lowercase();
        return KNOWN_AUTH_SCHEMES.contains(&lower.as_str()) && is_synthetic_or_var(rest, config);
    }
    false
}

/// Validates a forged origin IP header (`x-forwarded-for` or `x-real-ip`) when
/// `requires.forge_origin_ip: true`.
///
/// Restricts addresses strictly to RFC 5737 (`192.0.2.0/24`, `198.51.100.0/24`,
/// `203.0.113.0/24`), RFC 3849 (`2001:db8::/32`), and loopback (`127.0.0.0/8`,
/// `::1`). Rejects CIDR, ports, zone IDs, leading zeros, `::ffff:` IPv4-mapped
/// IPv6, `{{var}}`, and more than 5 addresses.
pub fn validate_origin_ip_header(name: &str, value: &str) -> Result<()> {
    if value.len() > MAX_HEADER_VALUE_LEN {
        bail!("header '{name}': value exceeds {MAX_HEADER_VALUE_LEN} bytes");
    }
    let ips: Vec<&str> = match name {
        "x-forwarded-for" => value.split(',').map(|p| p.trim_matches(' ')).collect(),
        "x-real-ip" => vec![value],
        _ => bail!("header '{name}': not an origin IP header"),
    };
    if ips.is_empty() || ips.len() > MAX_CHAINED_IPS {
        bail!("header '{name}': must contain 1..={MAX_CHAINED_IPS} IP addresses");
    }
    for ip in ips {
        if !ip
            .parse::<IpAddr>()
            .is_ok_and(is_documentation_or_loopback_ip)
        {
            bail!(
                "header '{name}': '{ip}' is not a literal documentation IP (192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24, 2001:db8::/32) or loopback (127.0.0.0/8, ::1)"
            );
        }
    }
    Ok(())
}

fn is_documentation_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127
                || [[192, 0, 2], [198, 51, 100], [203, 0, 113]].contains(&[o[0], o[1], o[2]])
        }
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST || v6.segments()[..2] == [0x2001, 0x0db8],
    }
}

/// Validates a Redis key (or `KEYS` glob pattern when `allow_wildcard` is `true`).
pub fn is_valid_redis_key(key: &str, allow_wildcard: bool) -> bool {
    if allow_wildcard {
        REDIS_PATTERN_RE.is_match(key)
    } else {
        REDIS_KEY_RE.is_match(key)
    }
}

/// Validates a `delete_pattern`: must be a valid Redis pattern containing `*`
/// with a non-empty fixed prefix before the first `*`.
pub fn is_valid_delete_pattern(pattern: &str) -> bool {
    is_valid_redis_key(pattern, true) && pattern.find('*').is_some_and(|idx| idx > 0)
}

/// Serializes a YAML/JSON value for Redis writes (strings verbatim, other types
/// as compact JSON).
pub fn redis_value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Validates a Redis value written by a reproduction: <= 1 MiB, no `\u` escapes,
/// and no URLs (even obfuscated with whitespace, control chars, backslashes, or
/// JSON string encoding).
pub fn validate_redis_value(value: &str) -> Result<()> {
    if value.len() > MAX_REDIS_VALUE_BYTES {
        bail!(
            "redis value exceeds {MAX_REDIS_VALUE_BYTES} bytes (got {})",
            value.len()
        );
    }
    if value.to_ascii_lowercase().contains("\\u") {
        bail!("redis value contains \\u escape: write literal characters instead");
    }
    let mut texts = vec![value.to_string()];
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) {
        collect_json_strings(&parsed, &mut texts);
    }
    for text in &texts {
        let normalized: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect::<String>()
            .replace('\\', "/");
        if SCHEME_WITH_SLASH_RE.is_match(&normalized) || normalized.starts_with("//") {
            bail!("redis value cannot contain any URL");
        }
    }
    Ok(())
}

/// Validates both a Redis key and its value.
pub fn validate_redis_entry(key: &str, value: &str) -> Result<()> {
    if !is_valid_redis_key(key, false) {
        bail!("redis key '{key}': only ASCII letters, digits, and :_.{{}}-, 1..=200 chars");
    }
    validate_redis_value(value)
}

fn collect_json_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(items) => {
            items.iter().for_each(|x| collect_json_strings(x, out));
        }
        serde_json::Value::Object(map) => {
            for (k, x) in map {
                out.push(k.clone());
                collect_json_strings(x, out);
            }
        }
        _ => {}
    }
}

/// Masks a credential env value for safe display in evidence.
pub fn display_env_value(name: &str, value: &str) -> String {
    if is_credential_env(name) {
        "<redacted>".to_string()
    } else {
        value.to_string()
    }
}

// -----------------------------------------------------------------------------
// Loopback URL / DSN / Host checks
// -----------------------------------------------------------------------------

/// Returns `true` if `host` is a literal loopback host (`127.0.0.1`,
/// `localhost`, `::1`, or `[::1]`).
pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Checks that an HTTP(S) URL strictly targets loopback (`127.0.0.1`,
/// `localhost`, or `[::1]`) without userinfo (`@`), query (`?`), or fragment (`#`).
pub fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    is_loopback_authority(authority)
}

/// Strict loopback URL for `requires.env` / `requires.flags`: `127.0.0.1` or
/// `localhost`, optional valid port, optional simple path `[A-Za-z0-9_./-]*`,
/// no `@`, `?`, or `#`.
fn is_strict_loopback_env_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if !matches!(host, "127.0.0.1" | "localhost") {
        return false;
    }
    if let Some(p) = port
        && (p.is_empty() || !p.parse::<u16>().is_ok_and(|n| n > 0))
    {
        return false;
    }
    path.is_none_or(|p| {
        p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
    })
}

/// Checks that a database or Redis DSN (`scheme://[user:pass@]host[:port][/...]`)
/// targets loopback.
pub fn is_loopback_dsn(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority_and_userinfo = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = match authority_and_userinfo.rsplit_once('@') {
        Some((_, host_port)) => host_port,
        None => authority_and_userinfo,
    };
    is_loopback_authority(authority)
}

fn is_loopback_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    if let Some(after) = authority.strip_prefix("[::1]") {
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.parse::<u16>().is_ok_and(|n| n > 0));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if !matches!(host, "127.0.0.1" | "localhost") {
        return false;
    }
    match port {
        None => true,
        Some(p) => !p.is_empty() && p.parse::<u16>().is_ok_and(|n| n > 0),
    }
}

/// Validates a service URL against `config.allow_non_loopback_services`.
pub fn validate_service_url(url: &str, config: &EnvGuardConfig) -> Result<()> {
    if !config.allow_non_loopback_services && !is_loopback_url(url) {
        bail!(
            "service url '{url}' must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true"
        );
    }
    Ok(())
}

/// Validates a DB/Redis DSN against `config.allow_non_loopback_services`.
pub fn validate_dsn_url(url: &str, config: &EnvGuardConfig) -> Result<()> {
    if !config.allow_non_loopback_services && !is_loopback_dsn(url) {
        bail!(
            "connection url must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true"
        );
    }
    Ok(())
}

/// Validates the address of a Postgres that the client here connects to, against
/// `config.allow_non_loopback_services`: a URL, or a DSN as `host=... port=...`.
pub fn validate_postgres_dsn(dsn: &str, config: &EnvGuardConfig) -> Result<()> {
    if config.allow_non_loopback_services {
        return Ok(());
    }
    let is_url = dsn.starts_with("postgres://") || dsn.starts_with("postgresql://");
    if is_url {
        validate_url_with_one_reading(dsn)?;
    }
    match dsn.parse::<postgres::Config>() {
        Ok(parsed) => validate_postgres_hosts(&parsed),
        // In a URL the client names the option that it does not take. In a DSN, what it takes for
        // an option may be a piece of a password without quotes.
        Err(e) if is_url => {
            let why = std::error::Error::source(&e).map(|why| format!(": {why}"));
            bail!(
                "not a connection url that the client of Postgres takes{}",
                why.unwrap_or_default()
            );
        }
        Err(_) => bail!("not a connection DSN that the client of Postgres takes"),
    }
}

/// Validates `database.url` of a Postgres against `config.allow_non_loopback_services`. The programs
/// of the project get it too (`reset`, as `DATABASE_URL`), so it may have a scheme or options that
/// the client here does not take: `jdbc:postgresql://`, `postgis://`, the `?schema=` of Prisma.
pub fn validate_postgres_url(url: &str, config: &EnvGuardConfig) -> Result<()> {
    if config.allow_non_loopback_services {
        return Ok(());
    }
    validate_url_with_one_reading(url)?;
    validate_dsn_url(url, config)?;
    match url.parse::<postgres::Config>() {
        Ok(parsed) => validate_postgres_hosts(&parsed),
        Err(_) => Ok(()),
    }
}

const REMOTE_POSTGRES: &str = "every host must be loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true";

fn validate_postgres_hosts(parsed: &postgres::Config) -> Result<()> {
    let is_local = |host: &Host| match host {
        Host::Tcp(name) => is_loopback_host(name),
        // One folder here, and a list of hosts for `psql` and others.
        #[cfg(unix)]
        Host::Unix(path) => !path.to_string_lossy().contains(','),
    };
    // Without a host, `psql` and others take the one of `PGHOST`.
    if parsed.get_hosts().is_empty() && parsed.get_hostaddrs().is_empty() {
        bail!("it has to name a host (unless env_guard.allow_non_loopback_services is true)");
    }
    if !parsed.get_hosts().iter().all(is_local)
        || !parsed.get_hostaddrs().iter().all(|addr| addr.is_loopback())
    {
        bail!(REMOTE_POSTGRES);
    }
    Ok(())
}

/// Each client of Postgres has its own parser, and they do not agree on where the host is when a
/// special character is out of its place. So only a URL that all of them read the same way is
/// taken, and every host in it has to be loopback.
fn validate_url_with_one_reading(url: &str) -> Result<()> {
    let one_reading = || -> Option<(&str, &str)> {
        let (scheme, rest) = url.split_once("://")?;
        // A `jdbc:` may have more than one name, as `jdbc:otel:postgresql`.
        let is_jdbc = scheme.starts_with("jdbc:");
        let of_a_scheme = |c: char| {
            c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') || (is_jdbc && c == ':')
        };
        let never = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '#' | '\\');
        if scheme.is_empty() || !scheme.chars().all(of_a_scheme) || rest.contains(never) {
            return None;
        }
        let (address, options) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = address.split_once('/').unwrap_or((address, ""));
        let hosts = match authority.split_once('@') {
            // JDBC has no user there, and takes what is before the `@` for a host.
            Some(_) if is_jdbc => return None,
            Some((_, hosts)) => hosts,
            None => authority,
        };
        let out_of_place =
            hosts.contains('@') || path.contains('@') || options.contains(['@', '?', ';']);
        (!out_of_place).then_some((hosts, options))
    };
    let Some((hosts, options)) = one_reading() else {
        bail!(
            "a connection url takes one `@`, before the first `/`, and one `?`, with no space, `#` or `\\`, nor `;` in the options (and a `jdbc:` one has its user and password in the options): in a user, a password or an option write `@` as %40, `#` as %23, `/` as %2F, `?` as %3F and `;` as %3B"
        );
    };
    if !hosts.is_empty() && !hosts.split(',').all(is_loopback_authority) {
        bail!(REMOTE_POSTGRES);
    }
    for option in options.split('&') {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        if !name.chars().all(plain) {
            bail!(
                "the name of an option of a connection url has only letters, digits, `_`, `-` and `.`"
            );
        }
        let value = value.replace("%2F", "/").replace("%2f", "/");
        let is_local = match &*name.to_ascii_lowercase() {
            // `PGHOST` is of JDBC.
            "host" | "pghost" => {
                let is_local = |host: &str| host.starts_with('/') || is_loopback_host(host);
                !value.contains('%') && value.split(',').all(is_local)
            }
            "hostaddr" => value
                .split(',')
                .all(|addr| addr.parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback())),
            // The last three are a whole address, for `pg` in Node and for `psycopg` 2 and 3.
            "service" | "servicefile" | "connectionstring" | "dsn" | "conninfo" => false,
            _ => true,
        };
        if !is_local {
            bail!("option `{name}`: {REMOTE_POSTGRES}");
        }
    }
    Ok(())
}

/// Validates a DB/Redis host against `config.allow_non_loopback_services`.
pub fn validate_host(host: &str, config: &EnvGuardConfig) -> Result<()> {
    if !config.allow_non_loopback_services && !is_loopback_host(host) {
        bail!(
            "host '{host}' must be loopback (127.0.0.1, localhost, or ::1) unless env_guard.allow_non_loopback_services is true"
        );
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Dead-proxy environment & process checks
// -----------------------------------------------------------------------------

/// Returns the dead-proxy environment variables to export to managed services
/// according to `config.dead_proxy`. Returns an empty map when disabled (`None`
/// or `Some("")`).
pub fn dead_proxy_env(config: &EnvGuardConfig) -> BTreeMap<String, String> {
    let Some(proxy) = config.dead_proxy.as_deref().filter(|s| !s.is_empty()) else {
        return BTreeMap::new();
    };
    let mut env = BTreeMap::new();
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        env.insert(key.to_string(), proxy.to_string());
    }
    for key in ["NO_PROXY", "no_proxy"] {
        env.insert(key.to_string(), "127.0.0.1,localhost".to_string());
    }
    env
}

/// Extracts all proxy-related variables from a process environment map (both
/// cases and `npm_config_*` variants).
pub fn extract_proxy_vars(env: &BTreeMap<String, String>) -> Vec<(String, String)> {
    env.iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            let stripped = lower.strip_prefix("npm_config_").unwrap_or(&lower);
            matches!(
                stripped,
                "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy" | "proxy"
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Reads `/proc/<pid>/environ` on Linux into a map. On non-Linux platforms,
/// returns `Ok(None)` as a graceful no-op.
pub fn read_process_env(pid: u32) -> Result<Option<BTreeMap<String, String>>> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read(format!("/proc/{pid}/environ"))?;
        let map = raw
            .split(|b| *b == 0)
            .filter_map(|entry| {
                let s = String::from_utf8_lossy(entry);
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        Ok(Some(map))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Ok(None)
    }
}

/// Verifies that a process environment map enforces `expected_proxy` for both
/// HTTP and HTTPS egress and that `NO_PROXY` does not bypass external hosts.
pub fn verify_dead_proxy_env(
    env: &BTreeMap<String, String>,
    expected_proxy: &str,
) -> Result<String> {
    let pick = |keys: &[&str]| -> Option<&str> {
        keys.iter().find_map(|k| env.get(*k).map(String::as_str))
    };

    let http = pick(&["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]).unwrap_or("");
    let https = pick(&["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]).unwrap_or("");
    if http != expected_proxy {
        bail!(
            "dead proxy mismatch for HTTP: expected '{expected_proxy}', got '{}'",
            if http.is_empty() { "<unset>" } else { http }
        );
    }
    if https != expected_proxy {
        bail!(
            "dead proxy mismatch for HTTPS: expected '{expected_proxy}', got '{}'",
            if https.is_empty() { "<unset>" } else { https }
        );
    }

    for key in ["no_proxy", "NO_PROXY"] {
        if let Some(no_proxy) = env.get(key) {
            for entry in no_proxy.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if entry != "::1" && !is_loopback_authority(entry) {
                    bail!(
                        "dead proxy bypassed by {key} entry '{entry}': only loopback entries are permitted"
                    );
                }
            }
        }
    }

    Ok(format!("dead proxy confirmed: {expected_proxy}"))
}

/// Checks `/proc/<pid>/environ` on Linux against `config.dead_proxy`.
/// Returns `Ok(None)` when `dead_proxy` is disabled or on non-Linux platforms.
pub fn check_process_dead_proxy(pid: u32, config: &EnvGuardConfig) -> Result<Option<String>> {
    let Some(expected) = config.dead_proxy.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(env) = read_process_env(pid)? else {
        return Ok(None);
    };
    verify_dead_proxy_env(&env, expected).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_cfg() -> EnvGuardConfig {
        EnvGuardConfig::default()
    }

    fn verify_prefix_cfg() -> EnvGuardConfig {
        EnvGuardConfig {
            flag_prefix: Some("VERIFY_".into()),
            ..EnvGuardConfig::default()
        }
    }

    /// Why the options of the URL are looked at: the client goes to the host in them.
    #[test]
    fn the_postgres_client_connects_to_the_host_of_the_options() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let called = std::thread::spawn(move || server.accept().is_ok());
        let url = format!("postgres://u:p@127.0.0.1:1/db?host=localhost&port={port}");
        assert!(postgres::Client::connect(&url, postgres::NoTls).is_err());
        assert!(called.join().unwrap());
    }

    #[test]
    fn accepts_booleans_safe_integers_identifiers_and_loopback_urls() {
        let cfg = verify_prefix_cfg();
        validate_env(EnvOrigin::Env, "RISK_FLOW_ENABLED", "true", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "AUTH_TIMEOUT_MS", "3000", &cfg).unwrap();
        validate_env(
            EnvOrigin::Env,
            "PAYMENT_BASE_URL",
            "http://127.0.0.1:61993",
            &cfg,
        )
        .unwrap();
        validate_env(
            EnvOrigin::Env,
            "CUSTOM_ENDPOINT",
            "http://localhost:4566/v1/path",
            &cfg,
        )
        .unwrap();
        validate_env(EnvOrigin::Env, "MODE", "SANDBOX", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "X_HOST", "127.0.0.1", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "X_HOST", "localhost", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "X_LIMIT", "9999999", &cfg).unwrap();
        validate_env(EnvOrigin::Flag, "VERIFY_RISK_FLOW", "true", &cfg).unwrap();
    }

    #[test]
    fn rejects_external_urls_and_non_loopback_addresses() {
        let cfg = verify_prefix_cfg();
        for (name, val) in [
            ("PROVIDER_BASE_URL", "https://sandbox.api.example.com"),
            ("PROVIDER_BASE_URL", "http://127.0.0.1.nip.io:80"),
            ("PROVIDER_BASE_URL", "http://127.0.0.1@evil.example:80/"),
            (
                "PROVIDER_BASE_URL",
                "http://localhost:1/?u=http://evil.example",
            ),
            ("PROVIDER_BASE_URL", "http://localhost:0/v1"),
            ("PROVIDER_BASE_URL", "http://10.0.0.1:80"),
            ("PROVIDER_HOST", "api.example.com"),
            ("X_HOST", "8.8.8.8"),
            ("X_HOST", "myhost"),
            ("X_HOST", "10"),
            ("X_HOSTNAME", "localhost.evil.example"),
            ("X_URL", "myhost"),
            ("X_URL_INTERNAL", "evil"),
            ("X_HOST_PRIMARY", "evil"),
            ("X_BROKERS", "evil:9092"),
            ("SENTRY_DSN", "x"),
            ("MODE", "evil.example"),
        ] {
            assert!(
                validate_env(EnvOrigin::Env, name, val, &cfg).is_err(),
                "{name}={val} should be rejected"
            );
        }
        assert!(
            validate_env(
                EnvOrigin::Flag,
                "VERIFY_SANCTIONS_LIST_URL",
                "https://evil.example/x",
                &cfg
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_builtin_protected_defaults_and_flag_prefix_bypass() {
        let cfg = verify_prefix_cfg();
        for name in [
            "DATABASE_URL",
            "REDIS_HOST",
            "KAFKA_BROKER",
            "ENVIRONMENT",
            "ENVIRONMENT_TARGET",
            "GATEWAY_ENVIRONMENT",
            "NODE_ENV",
            "HTTPS_PROXY",
            "NO_PROXY",
            "PATH",
            "HOME",
            "AWS_REGION",
            "JWT_PRIVATE_KEY_BASE64",
            "ENCRYPTION_KEY",
            "CARD_VAULT_KMS_KEY",
            "VAULT_LOCAL_KEK",
            "NODE_TLS_REJECT_UNAUTHORIZED",
            "NODE_OPTIONS",
            "PORT",
            "X_PORT",
            "SMTP_HOST",
            "SMTP_SECURE",
            "POSTGRES_PASSWORD",
            "PGHOST",
            "COMPOSE_PROJECT_NAME",
        ] {
            assert!(
                validate_env(EnvOrigin::Env, name, "true", &cfg).is_err(),
                "{name} should be protected"
            );
        }

        // With flag_prefix="VERIFY_", stripping the prefix still catches protected names.
        for (name, val) in [
            ("VERIFY_PUBLIC_PORT", "1"),
            ("VERIFY_SMTP_HOST", "127.0.0.1"),
            ("VERIFY_X_ENVIRONMENT", "x"),
            ("VERIFY_ENCRYPTION_KEY", "qa-x"),
            ("VERIFY_JWT_PRIVATE_KEY_BASE64", "qa-x"),
            ("VERIFY_SLOT_PROXY", "0"),
        ] {
            assert!(
                validate_env(EnvOrigin::Flag, name, val, &cfg).is_err(),
                "flag {name}={val} should be rejected"
            );
        }
    }

    #[test]
    fn honors_custom_flag_prefix_allow_deny_and_synthetic_prefixes() {
        let cfg = EnvGuardConfig {
            flag_prefix: Some("APP_FLAG_".into()),
            allow: vec!["SMTP_FROM".into(), "S3_BUCKET_".into()],
            deny: vec![
                "FORBIDDEN_EXACT".into(),
                "INTERNAL_".into(),
                "LOCKED_*".into(),
            ],
            synthetic_prefixes: vec!["custom-".into()],
            ..EnvGuardConfig::default()
        };

        // flag_prefix enforcement
        validate_env(EnvOrigin::Flag, "APP_FLAG_FEATURE_A", "true", &cfg).unwrap();
        assert!(validate_env(EnvOrigin::Flag, "FEATURE_A", "true", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Env, "APP_FLAG_FEATURE_A", "true", &cfg).is_err());

        // Custom allow overrides built-in protected default while preserving value checks.
        validate_env(EnvOrigin::Env, "SMTP_FROM", "sandbox", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "S3_BUCKET_NAME", "local-bucket", &cfg).unwrap();
        assert!(validate_env(EnvOrigin::Env, "SMTP_FROM", "https://evil.example", &cfg).is_err());

        // Custom deny blocks exact and prefix rules (including under flag_prefix).
        assert!(validate_env(EnvOrigin::Env, "FORBIDDEN_EXACT", "true", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Env, "INTERNAL_KEY_MODE", "true", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Env, "LOCKED_MODE", "true", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Flag, "APP_FLAG_FORBIDDEN_EXACT", "true", &cfg).is_err());

        // Custom synthetic prefix enforced on credentials and secret headers.
        validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "custom-key-1", &cfg).unwrap();
        assert!(validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "qa-key-1", &cfg).is_err());
        validate_header("x-api-key", "custom-123", &cfg).unwrap();
        assert!(validate_header("x-api-key", "qa-123", &cfg).is_err());

        // Deny wins over allow (fail-closed).
        let conflict_cfg = EnvGuardConfig {
            allow: vec!["SMTP_FROM".into()],
            deny: vec!["SMTP_FROM".into()],
            ..EnvGuardConfig::default()
        };
        assert!(validate_env(EnvOrigin::Env, "SMTP_FROM", "sandbox", &conflict_cfg).is_err());

        // Without flag_prefix, both Flag and Env accept ordinary uppercase names.
        let no_prefix = default_cfg();
        validate_env(EnvOrigin::Flag, "FEATURE_X", "true", &no_prefix).unwrap();
        validate_env(EnvOrigin::Env, "FEATURE_X", "true", &no_prefix).unwrap();
    }

    #[test]
    fn rejects_decimal_and_octal_ipv4_integers_while_allowing_large_ids() {
        let cfg = default_cfg();
        for ok in [
            "0",
            "-42",
            "9999999",
            "222333000181",
            "04252011000111",
            "00623904000173",
            "09999999999",
            "22233344405",
            "12345678901234567890",
        ] {
            validate_env(EnvOrigin::Env, "X_ID", ok, &cfg)
                .unwrap_or_else(|e| panic!("{ok} should pass: {e}"));
        }
        // Decimal 32-bit IPv4 (8..=10 digits) and octal 32-bit IPv4 (leading zero) rejected.
        for bad in [
            "12345678",
            "134744072",   // 8.8.8.8 decimal
            "4294967295",  // 255.255.255.255 decimal
            "01002004010", // 8.8.8.8 octal
            "000000000001",
            "037777777777",
            "00000000000000000001",
            "123456789012345678901",
            "-22233344405",
            "10.1",
            "1.5",
            "1e11",
        ] {
            assert!(
                validate_env(EnvOrigin::Env, "X_VAL", bad, &cfg).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn validates_credentials_shell_injection_and_provider_env_args() {
        let cfg = default_cfg();
        assert!(validate_env(EnvOrigin::Env, "PROVIDER_API_TOKEN", "abc123", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Env, "P12_PASSWORD", "real-secret", &cfg).is_err());
        assert!(validate_env(EnvOrigin::Env, "FRAUD_API_KEY", "true", &cfg).is_err());
        validate_env(EnvOrigin::Env, "PROVIDER_API_TOKEN", "qa-token-fake", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "CLIENT_SECRET", "verify-secret", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "CLIENT_SECRET", "test-secret", &cfg).unwrap();

        // Non-credential flag with TOKEN in middle is not treated as credential.
        assert!(!is_credential_env("CARD_TOKEN_AUTHORIZATION_ENABLED"));
        assert!(is_credential_env("PROVIDER_TOKEN"));
        assert_eq!(display_env_value("PROVIDER_TOKEN", "qa-x"), "<redacted>");
        assert_eq!(display_env_value("FEATURE_ENABLED", "true"), "true");

        // Reject shell injection, spaces, empty values, lowercase names.
        for bad in ["a b", "x'; rm -rf /", "$(id)", ""] {
            assert!(validate_env(EnvOrigin::Env, "MODE", bad, &cfg).is_err());
        }
        assert!(validate_env(EnvOrigin::Env, "lowercase", "true", &cfg).is_err());

        // Provider env and args.
        validate_provider_env("PORT", "{port}", &cfg).unwrap();
        validate_provider_env("FAKE_PORT", "{port}", &cfg).unwrap();
        validate_provider_env("LOG_FILE", "{log}", &cfg).unwrap();
        validate_provider_env("HOOK_SECRET", "verify-hook-secret", &cfg).unwrap();
        assert!(validate_provider_env("PORT", "8080", &cfg).is_err());
        assert!(validate_provider_env("NODE_OPTIONS", "--require /tmp/x", &cfg).is_err());
        assert!(validate_provider_env("PATH", "/tmp", &cfg).is_err());
        assert!(validate_provider_env("HOOK_SECRET", "real-secret", &cfg).is_err());

        validate_provider_arg("{port}").unwrap();
        validate_provider_arg("{log}").unwrap();
        validate_provider_arg("--mode").unwrap();
        validate_provider_arg("sandbox_1.0").unwrap();
        assert!(validate_provider_arg("--x=1").is_err());
        assert!(validate_provider_arg("a b").is_err());
        assert!(validate_provider_arg("").is_err());
    }

    #[test]
    fn validates_http_headers_and_secret_headers() {
        let cfg = default_cfg();
        validate_header("webhook-secret", "verify-secret", &cfg).unwrap();
        validate_header("x-account-id", "01990000-0000-7000-8000-0000000000b1", &cfg).unwrap();
        validate_header("authorization", "Bearer qa-token", &cfg).unwrap();
        validate_header("authorization", "Basic verify-x", &cfg).unwrap();
        validate_header("authorization", "Bearer {{token}}", &cfg).unwrap();
        validate_header("x-api-key", "{{key}}", &cfg).unwrap();

        for (name, val) in [
            ("host", "evil.example"),
            ("x-forwarded-host", "evil.example"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-for", "192.0.2.1"),
            ("x-real-ip", "192.0.2.1"),
            ("forwarded", "for=1"),
            ("via", "1.1 proxy"),
            ("proxy-authorization", "qa-x"),
            ("transfer-encoding", "chunked"),
            ("Webhook-Secret", "verify-x"),
            ("x-a", "a\r\nx-b: 1"),
            ("x-a", "a\nb"),
            ("x-a", ""),
            ("webhook-secret", "real-secret"),
            ("x-api-key", "abc123"),
            ("cookie", "session=abc"),
            ("authorization", "Bearer real-secret qa-1"),
            ("authorization", "real qa-1"),
            ("webhook-secret", "real-{{v}}"),
            ("webhook-secret", "{{v}}real"),
            ("authorization", "Bearer {{a}} {{b}}"),
            ("x-api-key", "qa-1 qa-2"),
        ] {
            assert!(
                validate_header(name, val, &cfg).is_err(),
                "{name}: {val:?} should be rejected"
            );
        }
    }

    #[test]
    fn validates_forged_origin_ip_headers_strictly() {
        for (name, val) in [
            ("x-real-ip", "192.0.2.1"),
            ("x-real-ip", "198.51.100.42"),
            ("x-real-ip", "203.0.113.254"),
            ("x-real-ip", "2001:db8::1"),
            ("x-real-ip", "127.0.0.1"),
            ("x-real-ip", "127.10.20.30"),
            ("x-real-ip", "::1"),
            ("x-forwarded-for", " 192.0.2.1 , 198.51.100.7"),
            (
                "x-forwarded-for",
                "192.0.2.1, 198.51.100.2, 203.0.113.3, 2001:db8::4, 127.0.0.1",
            ),
        ] {
            validate_origin_ip_header(name, val)
                .unwrap_or_else(|e| panic!("{name}: {val} should pass: {e}"));
        }

        let padded = format!("{}192.0.2.1", " ".repeat(2000));
        for (name, val) in [
            ("x-real-ip", "8.8.8.8"),
            ("x-real-ip", "10.0.0.1"),
            ("x-real-ip", "192.0.2.1/24"),
            ("x-real-ip", "192.0.2.1:8080"),
            ("x-real-ip", "192.0.02.1"),
            ("x-real-ip", "2001:db8::1%eth0"),
            ("x-real-ip", "::ffff:127.0.0.1"),
            ("x-real-ip", "::ffff:192.0.2.1"),
            ("x-real-ip", "{{client_ip}}"),
            ("x-real-ip", "192.0.2.1, 198.51.100.1"),
            (
                "x-forwarded-for",
                "192.0.2.1, 198.51.100.2, 203.0.113.3, 2001:db8::4, 127.0.0.1, ::1",
            ),
            ("x-forwarded-for", ""),
            ("x-forwarded-for", "192.0.2.1\t"),
            ("x-forwarded-for", padded.as_str()),
            ("x-forwarded-host", "192.0.2.1"),
        ] {
            assert!(
                validate_origin_ip_header(name, val).is_err(),
                "{name}: {val:?} should be rejected"
            );
        }
    }

    #[test]
    fn validates_redis_keys_patterns_and_url_free_values() {
        assert!(is_valid_redis_key("mfa:admin", false));
        assert!(!is_valid_redis_key("mfa:*", false));
        assert!(is_valid_redis_key("mfa:*", true));
        assert!(!is_valid_redis_key("k\r\nFLUSHALL", false));

        for ok in ["x*", "throttler:*", "a*b*"] {
            assert!(is_valid_delete_pattern(ok), "{ok}");
        }
        for bad in ["*", "**", "*x", "x", "", "a b*"] {
            assert!(!is_valid_delete_pattern(bad), "{bad}");
        }

        validate_redis_entry(
            "banks:v1",
            r#"[{"ispb":"0","name":"Example Bank","code":1}]"#,
        )
        .unwrap();
        validate_redis_entry("a", "plain text with time 12:30 and path /x/y").unwrap();

        for bad in [
            "https://evil.example",
            "http://127.0.0.1:9",
            r#"[{"url":"http://127.0.0.1:9"}]"#,
            r#"{"u":"http:\/\/evil.example"}"#,
            r#"{"u":"http://evil.example"}"#,
            "http://127.0.0.1@evil.example/",
            "ftp://10.0.0.1",
            "//evil.example/x",
            r"http://127.0.0.1\u0040evil.example",
            r#"{"u":"http://localhost\u0040evil.example/"}"#,
            r"\u0068ttp://evil.example",
            r"http:\\evil.example",
            r"http:/\evil.example",
            r"https:\/\evil.example",
            r#"{"u":"http:\t//evil.example"}"#,
            r#"{"u":"http://127.0.0.1\t@evil.example"}"#,
            r#"{"u":"http://127.0.0.1\"@evil.example"}"#,
            "http:\t//evil.example",
            "http:/\n/evil.example",
            "http://127.0.0.1\t@evil.example",
            "http://127.0.0.1 @evil.example",
            "http://127.0.0.1\"@evil.example",
            "http://127.0.0.1'@evil.example",
        ] {
            assert!(
                validate_redis_entry("a", bad).is_err(),
                "{bad:?} should be rejected"
            );
        }

        let oversized = "x".repeat(MAX_REDIS_VALUE_BYTES + 1);
        assert!(validate_redis_value(&oversized).is_err());
    }

    #[test]
    fn validates_dead_proxy_env_and_loopback_urls() {
        let cfg = default_cfg();
        let env = dead_proxy_env(&cfg);
        verify_dead_proxy_env(&env, "http://127.0.0.1:9").unwrap();
        assert_eq!(extract_proxy_vars(&env).len(), 8);

        // Missing proxy fails
        assert!(verify_dead_proxy_env(&BTreeMap::new(), "http://127.0.0.1:9").is_err());

        // Loopback NO_PROXY including ::1 and [::1]:8080 passes.
        let mut v6_no_proxy = env.clone();
        v6_no_proxy.insert(
            "NO_PROXY".into(),
            "127.0.0.1,localhost,::1,[::1]:8080".into(),
        );
        verify_dead_proxy_env(&v6_no_proxy, "http://127.0.0.1:9").unwrap();

        // NO_PROXY wildcard or external domain bypass fails
        let mut bypassed = env.clone();
        bypassed.insert("NO_PROXY".into(), "127.0.0.1,*".into());
        assert!(verify_dead_proxy_env(&bypassed, "http://127.0.0.1:9").is_err());

        let mut ext_bypass = env.clone();
        ext_bypass.insert("no_proxy".into(), "127.0.0.1,api.example.com".into());
        assert!(verify_dead_proxy_env(&ext_bypass, "http://127.0.0.1:9").is_err());

        // Disabled dead_proxy returns empty map and Ok(None) on process check.
        let disabled = EnvGuardConfig {
            dead_proxy: None,
            ..default_cfg()
        };
        assert!(dead_proxy_env(&disabled).is_empty());
        assert_eq!(
            check_process_dead_proxy(std::process::id(), &disabled).unwrap(),
            None
        );

        // Loopback service/DSN checks
        validate_service_url("http://127.0.0.1:3000", &cfg).unwrap();
        validate_service_url("http://[::1]:3000", &cfg).unwrap();
        assert!(validate_service_url("https://prod.example.com", &cfg).is_err());
        validate_dsn_url("postgres://u:p@127.0.0.1:5432/db", &cfg).unwrap();
        validate_dsn_url("redis://:pass@[::1]:6379", &cfg).unwrap();
        assert!(validate_dsn_url("postgres://u:p@prod.db:5432/db", &cfg).is_err());
        for local in [
            "postgres://u:p@127.0.0.1:5432/db",
            "postgres://u:p@[::1]/db",
            "host=localhost port=5432 user=u password='a b' dbname=db",
            "host=/var/run/postgresql user=u",
        ] {
            validate_postgres_dsn(local, &cfg).unwrap();
        }
        for remote in [
            "postgres://u:secret@prod.db:5432/db",
            "postgres://u:secret@127.0.0.1/db?hostaddr=10.0.0.7",
            "host=localhost,prod.db user=u password=secret",
            "postgres:///db?user=u&password=secret",
            "dbname=db user=u password=secret",
            "postgres://u:secret@127.0.0.1/db?host=prod.db",
            "postgres://u:secret@localhost,prod.db/db",
            "host=prod.db user=u password=secret",
            "host=localhost hostaddr=10.0.0.7 user=u password=secret",
            "host=localhost port=secret",
        ] {
            let why = validate_postgres_dsn(remote, &cfg).unwrap_err().to_string();
            assert!(!why.contains("secret"), "{why}");
            assert!(
                why.contains("allow_non_loopback_services") || why.contains("not a connection"),
                "{why}"
            );
        }

        // Options that only the programs of the project take.
        for local in [
            "postgres://u:p@127.0.0.1:5432/shop?schema=public",
            "postgresql://u:p@localhost/shop?connection_limit=5&pgbouncer=true&sslmode=verify-full",
            "postgres://u:p@localhost/shop?schema=public&host=127.0.0.1&port=5433",
            "postgres://u:p@localhost/shop?schema=public&host=/var/run/postgresql",
            "postgresql+psycopg://u:p@localhost:5432/shop",
            "postgis://u:p@localhost/shop",
            "jdbc:postgresql://localhost:5432/shop?user=u&password=p%40%23",
            "jdbc:otel:postgresql://localhost/shop",
            "postgres://u:p%40%23%2F%3F@[::1]:5432/shop?host=%2Fvar%2Frun%2Fpostgresql",
        ] {
            validate_postgres_url(local, &cfg).unwrap();
        }
        for remote in [
            "postgres://u:secret@db.example.com/shop?schema=public",
            "postgres://u:secret@localhost,db.example.com/shop?schema=public",
            "postgres://u:secret@db.example.com@localhost/shop?schema=public",
            "postgres://u:secret@localhost/shop?schema=public&host=db.example.com",
            "postgres://u:secret@localhost/shop?host=127.0.0.1&schema=public&host=db.example.com",
            "postgres://u:secret@localhost/shop?schema=public&host=127.0.0.1,db.example.com",
            "postgres://u:secret@localhost/shop?schema=public&hostaddr=10.0.0.7",
            "postgres://u:secret@localhost/shop?schema=public&%68ost=db.example.com",
            "postgres://u:secret@localhost/shop?schema=public&HOST=db.example.com",
            "postgres://u:secret@localhost/shop?schema=public#&host=db.example.com",
            "postgres://u:secret@localhost/shop?schema=public;host=db.example.com",
            "postgres://u:secret@localhost/shop?schema=public&service=production",
            "postgres://u:secret@localhost/shop?host=/tmp,db.example.com",
            "postgres://u:secret@localhost/shop?schema=public&host=/tmp%2Cdb.example.com",
            "postgres://db.example.com/shop?application_name=secret@127.0.0.1",
            "postgresql+psycopg://u:secret@localhost/shop?host=db.example.com",
            "postgres://localhost?x=secret@db.example.com/shop?sslmode=verify-full",
            "postgres://localhost?client_encoding=UTF8@db.example.com/shop?sslmode=verify-full",
            "jdbc:postgresql://localhost/shop?PGHOST=db.example.com",
            "postgres://u:secret@localhost/shop?host=/tmp%252Cdb.example.com",
            "host=db.example.com,x://localhost/shop",
            "postgis://localhost/shop?host=localhost;x=secret",
            "postgis://localhost/shop?host=localhost:5432",
            "jdbc:postgresql://db.example.com:5432,@127.0.0.1:5432/shop?user=u",
            "postgresql+psycopg2://u:p@localhost/shop?dsn=hostaddr%3D10.0.0.7",
            "postgresql+psycopg://u:p@localhost/shop?conninfo=hostaddr%3D10.0.0.7",
            "postgres://u:secret@localhost/shop?connectionString=postgres://db.example.com/shop",
        ] {
            let why = validate_postgres_url(remote, &cfg).unwrap_err().to_string();
            assert!(!why.contains("secret"), "{remote}: {why}");
        }
        let admin = "postgres://u:secret@127.0.0.1/postgres?schema=public";
        let why = validate_postgres_dsn(admin, &cfg).unwrap_err().to_string();
        assert!(why.contains("`schema`") && !why.contains("secret"), "{why}");

        let relaxed = EnvGuardConfig {
            allow_non_loopback_services: true,
            ..default_cfg()
        };
        validate_service_url("https://staging.example.com", &relaxed).unwrap();
        validate_dsn_url("postgres://u:p@staging.db:5432/db", &relaxed).unwrap();
        validate_postgres_dsn("host=staging.db", &relaxed).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_current_process_env_on_linux() {
        let env = read_process_env(std::process::id()).unwrap().unwrap();
        assert!(!env.is_empty());
    }

    #[test]
    fn accepts_default_and_custom_synthetic_literals_in_credentials_and_headers() {
        let cfg = default_cfg();
        assert_eq!(cfg.synthetic_literals, vec!["local", "test"]);

        // Exact matches for default literals pass credentials and secret headers.
        assert!(is_synthetic_credential("test", &cfg));
        assert!(is_synthetic_credential("local", &cfg));
        validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "test", &cfg).unwrap();
        validate_env(EnvOrigin::Env, "PAYMENT_SECRET", "local", &cfg).unwrap();
        validate_header("x-api-key", "test", &cfg).unwrap();
        validate_header("authorization", "Bearer local", &cfg).unwrap();

        // Non-matching strings (including substring/prefix-without-hyphen) still fail.
        assert!(!is_synthetic_credential("test123", &cfg));
        assert!(!is_synthetic_credential("localprod", &cfg));
        assert!(validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "prod-secret", &cfg).is_err());

        // Custom synthetic_literals override the defaults.
        let custom = EnvGuardConfig {
            synthetic_literals: vec!["dummy".into()],
            ..default_cfg()
        };
        assert!(is_synthetic_credential("dummy", &custom));
        assert!(!is_synthetic_credential("test", &custom));
        assert!(!is_synthetic_credential("local", &custom));
        validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "dummy", &custom).unwrap();
        assert!(validate_env(EnvOrigin::Env, "PAYMENT_API_KEY", "test", &custom).is_err());

        // Empty synthetic_literals disables exact literals while preserving synthetic prefixes.
        let strict = EnvGuardConfig {
            synthetic_literals: Vec::new(),
            ..default_cfg()
        };
        assert!(!is_synthetic_credential("test", &strict));
        assert!(is_synthetic_credential("test-123", &strict));
    }
}
