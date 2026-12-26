//! Minimal RESP2 client for local loopback Redis (`127.0.0.1` / `::1`).
//!
//! Every argument is serialized as a length-prefixed RESP bulk string so no
//! value can inject another Redis command. All keys, glob patterns, queue
//! names, and written values are validated *before* opening a connection (via
//! [`RedisEndpoint`]) and *before* sending bytes (via [`RedisClient`]).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::env_guard::{
    MAX_REDIS_VALUE_BYTES, is_valid_delete_pattern, is_valid_redis_key, validate_redis_entry,
    validate_redis_value,
};
use crate::json_match::check_with;
use crate::spec::Condition;

/// Maximum cumulative bytes accepted in a single RESP2 response (20 MiB).
pub const MAX_RESPONSE_BYTES: usize = 20 << 20;

/// Maximum byte size of a value written to Redis (1 MiB).
pub const MAX_VALUE_BYTES: usize = MAX_REDIS_VALUE_BYTES;

/// Maximum line length for a single RESP2 header line.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Maximum element count in a RESP2 array response.
pub const MAX_ARRAY_LEN: usize = 100_000;

/// Maximum nesting depth for RESP2 arrays.
const MAX_RESP_DEPTH: usize = 32;

/// Default connect/read/write timeout for loopback Redis operations.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

static QUEUE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9-]{1,64}$").unwrap());

/// A decoded RESP2 value.
#[derive(Debug, Clone, PartialEq)]
pub enum Resp {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Resp>>),
}

impl Resp {
    /// Text of a bulk or simple string (UTF-8 lossy); `None` for nil.
    pub fn as_text(&self) -> Result<Option<String>> {
        match self {
            Resp::Bulk(None) | Resp::Array(None) => Ok(None),
            Resp::Bulk(Some(bytes)) => Ok(Some(String::from_utf8_lossy(bytes).into_owned())),
            Resp::Simple(s) => Ok(Some(s.clone())),
            other => bail!("unexpected Redis reply: {other:?}"),
        }
    }

    pub fn as_int(&self) -> Result<i64> {
        match self {
            Resp::Integer(n) => Ok(*n),
            other => bail!("Redis replied {other:?}, expected integer"),
        }
    }

    pub fn into_array(self) -> Result<Vec<Resp>> {
        match self {
            Resp::Array(Some(items)) => Ok(items),
            Resp::Array(None) => Ok(Vec::new()),
            other => bail!("Redis replied {other:?}, expected array"),
        }
    }

    pub fn into_texts(self) -> Result<Vec<Option<String>>> {
        self.into_array()?.iter().map(Resp::as_text).collect()
    }
}

/// Loopback-only Redis connection specification.
///
/// Methods on [`RedisEndpoint`] validate keys, patterns, queue names, and
/// values *before* opening a TCP connection so rejected operations never touch
/// the server.
#[derive(Debug, Clone)]
pub struct RedisEndpoint {
    addr: SocketAddr,
    password: Option<String>,
    timeout: Duration,
}

impl RedisEndpoint {
    /// Creates a loopback endpoint targeting `127.0.0.1:<port>`.
    pub fn loopback(port: u16, password: Option<String>) -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            password,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Creates a loopback endpoint targeting `127.0.0.1` or `::1` (`localhost`
    /// resolves strictly to `127.0.0.1` without DNS). Rejects non-loopback hosts.
    pub fn new(host: &str, port: u16, password: Option<String>) -> Result<Self> {
        let ip = parse_loopback_ip(host)?;
        Ok(Self {
            addr: SocketAddr::from((ip, port)),
            password,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Opens an authenticated (when password is set) TCP connection.
    pub fn connect(&self) -> Result<RedisClient> {
        RedisClient::connect_addr(self.addr, self.password.as_deref(), self.timeout)
    }

    /// Reads one key after validating the key syntax before connecting.
    pub fn read_key(&self, key: &str) -> Result<Value> {
        validate_key(key, false)?;
        let mut client = self.connect()?;
        client.read_key(key)
    }

    /// Lists keys matching `pattern` (sorted) after validating before connecting.
    pub fn read_keys(&self, pattern: &str) -> Result<Value> {
        validate_key(pattern, true)?;
        let mut client = self.connect()?;
        client.read_keys(pattern)
    }

    /// Reads BullMQ jobs for `queue` (newest first, filtered via `json_match`)
    /// after validating the queue name before connecting.
    pub fn read_queue(&self, queue: &str, filter: &[Condition]) -> Result<Value> {
        validate_queue_name(queue)?;
        let mut client = self.connect()?;
        client.read_queue(queue, filter)
    }

    /// `SET key value [EX ttl_s]` validated before connecting.
    pub fn set_ex(&self, key: &str, value: &str, ttl_s: Option<u64>) -> Result<()> {
        validate_set_args(key, value, ttl_s, "ttl_s")?;
        let mut client = self.connect()?;
        client.set_ex(key, value, ttl_s)
    }

    /// `SET key value [PX ttl_ms]` validated before connecting.
    pub fn set_px(&self, key: &str, value: &str, ttl_ms: Option<u64>) -> Result<()> {
        validate_set_args(key, value, ttl_ms, "ttl_ms")?;
        let mut client = self.connect()?;
        client.set_px(key, value, ttl_ms)
    }

    /// `HSET key field value` validated before connecting.
    pub fn hset(&self, key: &str, field: &str, value: &str) -> Result<i64> {
        validate_hset_args(key, field, value)?;
        let mut client = self.connect()?;
        client.hset(key, field, value)
    }

    /// `DEL key...` validated before connecting.
    pub fn del(&self, keys: &[String]) -> Result<u64> {
        validate_del_keys(keys)?;
        let mut client = self.connect()?;
        client.del(keys)
    }

    /// `KEYS pattern` + `DEL` validated before connecting (rejects patterns
    /// without a non-empty fixed prefix before the first `*`).
    pub fn del_pattern(&self, pattern: &str) -> Result<(Vec<String>, u64)> {
        validate_delete_pattern(pattern)?;
        let mut client = self.connect()?;
        client.del_pattern(pattern)
    }

    /// `FLUSHALL` on the loopback Redis instance.
    pub fn flushall(&self) -> Result<()> {
        let mut client = self.connect()?;
        client.flushall()
    }
}

/// Active TCP connection to a loopback Redis instance.
pub struct RedisClient {
    reader: BufReader<TcpStream>,
}

impl RedisClient {
    /// Connects strictly to `127.0.0.1:<port>` with optional `AUTH`.
    pub fn connect(port: u16, password: Option<&str>) -> Result<Self> {
        Self::connect_addr(
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            password,
            DEFAULT_TIMEOUT,
        )
    }

    /// Connects strictly to a loopback host (`127.0.0.1`, `localhost`, `::1`,
    /// or `[::1]`) with optional `AUTH` and timeout.
    pub fn connect_host(
        host: &str,
        port: u16,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let ip = parse_loopback_ip(host)?;
        Self::connect_addr(SocketAddr::from((ip, port)), password, timeout)
    }

    fn connect_addr(addr: SocketAddr, password: Option<&str>, timeout: Duration) -> Result<Self> {
        if !addr.ip().is_loopback() {
            bail!("Redis client only connects to loopback addresses, refused {addr}");
        }
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .with_context(|| format!("failed to connect to Redis at {addr}"))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut client = Self {
            reader: BufReader::new(stream),
        };
        if let Some(pw) = password.filter(|s| !s.is_empty()) {
            match client.command(&[b"AUTH", pw.as_bytes()])? {
                Resp::Simple(ok) if ok == "OK" => {}
                other => bail!("Redis AUTH replied {other:?}"),
            }
        }
        Ok(client)
    }

    /// Sends a single RESP2 command with every argument encoded as a bulk
    /// string and reads the full response (capped at [`MAX_RESPONSE_BYTES`]).
    /// Redis `-ERR` replies are returned as `Err`.
    pub fn command(&mut self, args: &[&[u8]]) -> Result<Resp> {
        match self.ask(args)? {
            Resp::Error(msg) => bail!(
                "{} replied {msg}",
                String::from_utf8_lossy(args.first().copied().unwrap_or_default())
            ),
            reply => Ok(reply),
        }
    }

    /// Like [`Self::command`], with what Redis refused as an answer: an `Err` is only that none came.
    pub(crate) fn ask(&mut self, args: &[&[u8]]) -> Result<Resp> {
        if args.is_empty() {
            bail!("cannot send empty Redis command");
        }
        let mut request = format!("*{}\r\n", args.len()).into_bytes();
        for arg in args {
            request.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
            request.extend_from_slice(arg);
            request.extend_from_slice(b"\r\n");
        }
        self.reader.get_mut().write_all(&request)?;
        read_resp(&mut self.reader)
    }

    /// Reads one key into `{ exists, kind, ttl_ms, value, length }`.
    ///
    /// - Missing key: `exists: false` and all other fields `null`.
    /// - `string`: `value` is the string, `length: null`.
    /// - `hash`: `value` is a JSON object of fields, `length` is field count.
    /// - `list` / `set` / `zset`: `value: null`, `length` is cardinality.
    pub fn read_key(&mut self, key: &str) -> Result<Value> {
        validate_key(key, false)?;
        let k = key.as_bytes();
        let kind = self.command(&[b"TYPE", k])?.as_text()?.unwrap_or_default();
        if kind == "none" {
            return Ok(json!({
                "exists": false,
                "kind": null,
                "ttl_ms": null,
                "value": null,
                "length": null
            }));
        }
        let ttl_ms = self.command(&[b"PTTL", k])?.as_int()?;
        let (value, length) = match kind.as_str() {
            "string" => (json!(self.command(&[b"GET", k])?.as_text()?), Value::Null),
            "hash" => {
                let pairs = self.command(&[b"HGETALL", k])?.into_texts()?;
                let mut map = Map::new();
                for pair in pairs.chunks(2) {
                    if let [Some(field), val] = pair {
                        map.insert(field.clone(), json!(val));
                    }
                }
                let len = map.len();
                (Value::Object(map), json!(len))
            }
            "list" => (Value::Null, json!(self.command(&[b"LLEN", k])?.as_int()?)),
            "set" => (Value::Null, json!(self.command(&[b"SCARD", k])?.as_int()?)),
            "zset" => (Value::Null, json!(self.command(&[b"ZCARD", k])?.as_int()?)),
            other => bail!("key '{key}' has unsupported Redis type '{other}'"),
        };
        Ok(json!({
            "exists": true,
            "kind": kind,
            "ttl_ms": ttl_ms,
            "value": value,
            "length": length
        }))
    }

    /// Lists keys matching `pattern` sorted ascending: `{ count, keys }`.
    pub fn read_keys(&mut self, pattern: &str) -> Result<Value> {
        validate_key(pattern, true)?;
        let mut keys: Vec<String> = self
            .command(&[b"KEYS", pattern.as_bytes()])?
            .into_texts()?
            .into_iter()
            .flatten()
            .collect();
        keys.sort();
        Ok(json!({
            "count": keys.len(),
            "keys": keys
        }))
    }

    /// Reads BullMQ jobs from `bull:<queue>:<numeric-id>` hashes, newest first:
    /// `{ count, jobs: [{ id, name, data, attempts, failed_reason }] }`,
    /// keeping only jobs that satisfy every condition in `filter`.
    pub fn read_queue(&mut self, queue: &str, filter: &[Condition]) -> Result<Value> {
        validate_queue_name(queue)?;
        let prefix = format!("bull:{queue}:");
        let pattern = format!("{prefix}*");
        let mut ids: Vec<u64> = self
            .command(&[b"KEYS", pattern.as_bytes()])?
            .into_texts()?
            .into_iter()
            .flatten()
            .filter_map(|k| {
                k.strip_prefix(&prefix)
                    .and_then(|id| id.parse::<u64>().ok())
            })
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));

        let mut jobs = Vec::new();
        for id in ids {
            let key = format!("{prefix}{id}");
            let fields = self
                .command(&[
                    b"HMGET",
                    key.as_bytes(),
                    b"name",
                    b"data",
                    b"atm",
                    b"failedReason",
                ])?
                .into_texts()?;
            let [name, data, atm, failed_reason] = <[Option<String>; 4]>::try_from(fields)
                .map_err(|_| anyhow::anyhow!("HMGET for {key} did not return 4 fields"))?;
            let Some(data_raw) = data else { continue };
            let job = json!({
                "id": id.to_string(),
                "name": name,
                "data": serde_json::from_str::<Value>(&data_raw).unwrap_or(Value::String(data_raw)),
                "attempts": atm.and_then(|a| a.parse::<u64>().ok()),
                "failed_reason": failed_reason,
            });
            if check_with(&job, filter, true)?.is_none() {
                jobs.push(job);
            }
        }
        Ok(json!({
            "count": jobs.len(),
            "jobs": jobs
        }))
    }

    /// Executes `SET key value [EX ttl_s]`.
    pub fn set_ex(&mut self, key: &str, value: &str, ttl_s: Option<u64>) -> Result<()> {
        validate_set_args(key, value, ttl_s, "ttl_s")?;
        self.set(key, value, b"EX", ttl_s)
    }

    /// Executes `SET key value [PX ttl_ms]`.
    pub fn set_px(&mut self, key: &str, value: &str, ttl_ms: Option<u64>) -> Result<()> {
        validate_set_args(key, value, ttl_ms, "ttl_ms")?;
        self.set(key, value, b"PX", ttl_ms)
    }

    fn set(&mut self, key: &str, value: &str, unit: &[u8], ttl: Option<u64>) -> Result<()> {
        let ttl = ttl.map(|t| t.to_string());
        let mut args: Vec<&[u8]> = vec![b"SET", key.as_bytes(), value.as_bytes()];
        if let Some(t) = &ttl {
            args.extend([unit, t.as_bytes()]);
        }
        let reply = self.command(&args)?.as_text()?;
        if reply.as_deref() != Some("OK") {
            bail!("SET {key} replied {reply:?}");
        }
        Ok(())
    }

    /// Executes `HSET key field value` and returns the count of newly created fields.
    pub fn hset(&mut self, key: &str, field: &str, value: &str) -> Result<i64> {
        validate_hset_args(key, field, value)?;
        self.command(&[b"HSET", key.as_bytes(), field.as_bytes(), value.as_bytes()])?
            .as_int()
    }

    /// Executes `DEL key...` and returns the number of deleted keys.
    pub fn del(&mut self, keys: &[String]) -> Result<u64> {
        validate_del_keys(keys)?;
        let mut args: Vec<&[u8]> = Vec::with_capacity(keys.len() + 1);
        args.push(b"DEL");
        args.extend(keys.iter().map(String::as_bytes));
        let deleted = self.command(&args)?.as_int()?;
        u64::try_from(deleted).with_context(|| format!("DEL returned negative count {deleted}"))
    }

    /// Executes `KEYS pattern` followed by `DEL` on all matched keys.
    /// Rejects patterns without a non-empty fixed prefix before the first `*`.
    pub fn del_pattern(&mut self, pattern: &str) -> Result<(Vec<String>, u64)> {
        validate_delete_pattern(pattern)?;
        let mut matched: Vec<String> = self
            .command(&[b"KEYS", pattern.as_bytes()])?
            .into_texts()?
            .into_iter()
            .flatten()
            .collect();
        matched.sort();
        if matched.is_empty() {
            return Ok((matched, 0));
        }
        let mut args: Vec<&[u8]> = Vec::with_capacity(matched.len() + 1);
        args.push(b"DEL");
        args.extend(matched.iter().map(String::as_bytes));
        let deleted = self.command(&args)?.as_int()?;
        let deleted = u64::try_from(deleted)
            .with_context(|| format!("DEL returned negative count {deleted}"))?;
        Ok((matched, deleted))
    }

    /// The keys matching `pattern`, a page at a time: `KEYS` holds everybody until it is done. The
    /// pattern is one the config checked, with letters a key of a spec may not have.
    pub(crate) fn scan(&mut self, pattern: &str) -> Result<Vec<String>> {
        let (mut cursor, mut found) = ("0".to_string(), Vec::new());
        loop {
            let args: [&[u8]; 6] = [
                b"SCAN",
                cursor.as_bytes(),
                b"MATCH",
                pattern.as_bytes(),
                b"COUNT",
                b"1000",
            ];
            let page = <[Resp; 2]>::try_from(self.command(&args)?.into_array()?)
                .map_err(|other| anyhow::anyhow!("SCAN replied {other:?}"))?;
            let [next, keys] = page;
            found.extend(keys.into_texts()?.into_iter().flatten());
            cursor = next.as_text()?.unwrap_or_default();
            if cursor == "0" || cursor.is_empty() {
                return Ok(found);
            }
        }
    }

    /// Executes `FLUSHALL`.
    pub fn flushall(&mut self) -> Result<()> {
        let reply = self.command(&[b"FLUSHALL"])?.as_text()?;
        if reply.as_deref() != Some("OK") {
            bail!("FLUSHALL replied {reply:?}");
        }
        Ok(())
    }
}

/// Converts a Redis read result into an evidence-safe shape: preserves `keys`,
/// `kind`, BullMQ job `id`/`name`, numbers, booleans, and `null`, while
/// replacing all other strings with `<text, N chars>`.
pub fn shape_for_evidence(v: &Value) -> Value {
    fn skeleton(v: &Value) -> Value {
        match v {
            Value::String(s) => json!(format!("<text, {} chars>", s.chars().count())),
            Value::Array(items) => Value::Array(items.iter().map(skeleton).collect()),
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, x)| (k.clone(), skeleton(x))).collect())
            }
            other => other.clone(),
        }
    }
    let mut out = skeleton(v);
    for field in ["keys", "kind"] {
        if let (Some(orig), Some(obj)) = (v.get(field), out.as_object_mut()) {
            obj.insert(field.into(), orig.clone());
        }
    }
    if let (Some(Value::Array(jobs)), Some(Value::Array(out_jobs))) =
        (v.get("jobs"), out.get_mut("jobs"))
    {
        for (orig_job, out_job) in jobs.iter().zip(out_jobs) {
            for field in ["id", "name"] {
                if let (Some(val), Some(obj)) = (orig_job.get(field), out_job.as_object_mut()) {
                    obj.insert(field.into(), val.clone());
                }
            }
        }
    }
    out
}

fn parse_loopback_ip(host: &str) -> Result<IpAddr> {
    match host {
        "127.0.0.1" | "localhost" => Ok(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        "::1" | "[::1]" => Ok(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        other => bail!("Redis host '{other}' is not loopback (127.0.0.1, localhost, or ::1)"),
    }
}

fn validate_key(key: &str, allow_wildcard: bool) -> Result<()> {
    if !is_valid_redis_key(key, allow_wildcard) {
        bail!("invalid Redis key/pattern '{key}'");
    }
    Ok(())
}

fn validate_queue_name(queue: &str) -> Result<()> {
    if !QUEUE_NAME_RE.is_match(queue) {
        bail!(
            "invalid BullMQ queue name '{queue}': only lowercase ASCII, digits, and '-' (1..=64)"
        );
    }
    Ok(())
}

fn validate_delete_pattern(pattern: &str) -> Result<()> {
    if !is_valid_delete_pattern(pattern) {
        bail!(
            "invalid delete_pattern '{pattern}': must contain '*' with a non-empty fixed prefix before the first '*'"
        );
    }
    Ok(())
}

fn validate_set_args(key: &str, value: &str, ttl: Option<u64>, ttl_label: &str) -> Result<()> {
    validate_redis_entry(key, value)?;
    if ttl == Some(0) {
        bail!("Redis SET {ttl_label} must be >= 1");
    }
    Ok(())
}

fn validate_hset_args(key: &str, field: &str, value: &str) -> Result<()> {
    validate_key(key, false)?;
    validate_key(field, false)?;
    validate_redis_value(value)
}

fn validate_del_keys(keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        bail!("Redis DEL requires at least one key");
    }
    for k in keys {
        validate_key(k, false)?;
    }
    Ok(())
}

/// Reads one RESP2 value from `reader`, enforcing [`MAX_RESPONSE_BYTES`],
/// [`MAX_ARRAY_LEN`], and nesting depth limits.
pub fn read_resp(reader: &mut impl BufRead) -> Result<Resp> {
    let mut remaining = MAX_RESPONSE_BYTES;
    read_resp_inner(reader, &mut remaining, 0)
}

fn consume_budget(remaining: &mut usize, bytes: usize) -> Result<()> {
    match remaining.checked_sub(bytes) {
        Some(next) => {
            *remaining = next;
            Ok(())
        }
        None => bail!("Redis response exceeded {MAX_RESPONSE_BYTES} byte cap"),
    }
}

fn read_line(reader: &mut impl BufRead, remaining: &mut usize) -> Result<String> {
    let cap = MAX_LINE_BYTES.min(*remaining + 2);
    let mut buf = Vec::new();
    let n = reader.take(cap as u64).read_until(b'\n', &mut buf)?;
    consume_budget(remaining, n)?;
    if !buf.ends_with(b"\r\n") {
        bail!("truncated Redis RESP2 line");
    }
    buf.truncate(buf.len() - 2);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_resp_inner(reader: &mut impl BufRead, remaining: &mut usize, depth: usize) -> Result<Resp> {
    if depth > MAX_RESP_DEPTH {
        bail!("Redis RESP2 nesting exceeded {MAX_RESP_DEPTH} levels");
    }
    let line = read_line(reader, remaining)?;
    let (prefix, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
    let parse_len = || {
        rest.parse::<i64>()
            .with_context(|| format!("invalid RESP2 length in {line:?}"))
    };
    Ok(match prefix {
        "+" => Resp::Simple(rest.to_string()),
        "-" => Resp::Error(rest.to_string()),
        ":" => Resp::Integer(parse_len()?),
        "$" => {
            let n = parse_len()?;
            if n < 0 {
                Resp::Bulk(None)
            } else {
                let n = usize::try_from(n).context("invalid bulk string length")?;
                let wire_len = n
                    .checked_add(2)
                    .ok_or_else(|| anyhow::anyhow!("bulk string length overflow"))?;
                consume_budget(remaining, wire_len)?;
                let mut buf = vec![0u8; wire_len];
                reader.read_exact(&mut buf)?;
                if !buf.ends_with(b"\r\n") {
                    bail!("Redis bulk string missing trailing CRLF");
                }
                buf.truncate(n);
                Resp::Bulk(Some(buf))
            }
        }
        "*" => {
            let n = parse_len()?;
            if n < 0 {
                Resp::Array(None)
            } else {
                let count = usize::try_from(n).context("invalid array length")?;
                if count > MAX_ARRAY_LEN {
                    bail!("Redis array has {count} items (max {MAX_ARRAY_LEN})");
                }
                let mut items = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    items.push(read_resp_inner(reader, remaining, depth + 1)?);
                }
                Resp::Array(Some(items))
            }
        }
        _ => bail!("non-RESP2 Redis reply: {line:?}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    enum FakeEntry {
        String(String),
        Hash(Vec<(String, String)>),
        List(i64),
        Set(i64),
        Zset(i64),
    }

    struct FakeRedisServer {
        port: u16,
        commands: Arc<Mutex<Vec<String>>>,
        connections: Arc<AtomicUsize>,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeRedisServer {
        fn start(
            expected_password: Option<&'static str>,
            entries: Vec<(&'static str, FakeEntry)>,
        ) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();

            let commands = Arc::new(Mutex::new(Vec::new()));
            let connections = Arc::new(AtomicUsize::new(0));
            let shutdown = Arc::new(AtomicBool::new(false));

            let cmd_log = commands.clone();
            let conn_count = connections.clone();
            let stop = shutdown.clone();
            let data: Vec<(String, FakeEntry)> = entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();

            let handle = std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            conn_count.fetch_add(1, Ordering::SeqCst);
                            stream.set_nonblocking(false).unwrap();
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            while let Ok(Resp::Array(Some(args))) = read_resp(&mut reader) {
                                let parts: Vec<String> =
                                    args.iter().map(|x| x.as_text().unwrap().unwrap()).collect();
                                cmd_log.lock().unwrap().push(parts.join(" "));
                                let find = |k: &str| {
                                    data.iter()
                                        .find(|(key, _)| key == k)
                                        .map(|(_, v)| v.clone())
                                };
                                let bulk = |s: &str| format!("${}\r\n{s}\r\n", s.len());
                                let reply =
                                    match (parts[0].as_str(), parts.get(1).map(String::as_str)) {
                                        ("AUTH", Some(pw)) => match expected_password {
                                            Some(exp) if exp == pw => "+OK\r\n".to_string(),
                                            _ => "-ERR invalid password\r\n".to_string(),
                                        },
                                        ("FLUSHALL", _) => "+OK\r\n".to_string(),
                                        ("TYPE", Some(k)) => match find(k) {
                                            None => "+none\r\n".into(),
                                            Some(FakeEntry::String(_)) => "+string\r\n".into(),
                                            Some(FakeEntry::Hash(_)) => "+hash\r\n".into(),
                                            Some(FakeEntry::List(_)) => "+list\r\n".into(),
                                            Some(FakeEntry::Set(_)) => "+set\r\n".into(),
                                            Some(FakeEntry::Zset(_)) => "+zset\r\n".into(),
                                        },
                                        ("PTTL", _) => ":-1\r\n".into(),
                                        ("GET", Some(k)) => match find(k) {
                                            Some(FakeEntry::String(s)) => bulk(&s),
                                            _ => "$-1\r\n".into(),
                                        },
                                        ("LLEN", Some(k)) => match find(k) {
                                            Some(FakeEntry::List(n)) => format!(":{n}\r\n"),
                                            _ => ":0\r\n".into(),
                                        },
                                        ("SCARD", Some(k)) => match find(k) {
                                            Some(FakeEntry::Set(n)) => format!(":{n}\r\n"),
                                            _ => ":0\r\n".into(),
                                        },
                                        ("ZCARD", Some(k)) => match find(k) {
                                            Some(FakeEntry::Zset(n)) => format!(":{n}\r\n"),
                                            _ => ":0\r\n".into(),
                                        },
                                        ("HGETALL", Some(k)) => match find(k) {
                                            Some(FakeEntry::Hash(fields)) => {
                                                let mut r = format!("*{}\r\n", fields.len() * 2);
                                                for (f, v) in fields {
                                                    r += &bulk(&f);
                                                    r += &bulk(&v);
                                                }
                                                r
                                            }
                                            _ => "*0\r\n".into(),
                                        },
                                        ("HMGET", Some(k)) => {
                                            let mut r = format!("*{}\r\n", parts.len() - 2);
                                            for field in &parts[2..] {
                                                let v = match find(k) {
                                                    Some(FakeEntry::Hash(fields)) => fields
                                                        .iter()
                                                        .find(|(f, _)| f == field)
                                                        .map(|(_, v)| v.clone()),
                                                    _ => None,
                                                };
                                                r += &v.map_or_else(
                                                    || "$-1\r\n".to_string(),
                                                    |s| bulk(&s),
                                                );
                                            }
                                            r
                                        }
                                        ("KEYS", Some(pat)) => {
                                            let prefix = pat.trim_end_matches('*');
                                            let matched: Vec<&str> = data
                                                .iter()
                                                .map(|(k, _)| k.as_str())
                                                .filter(|k| k.starts_with(prefix))
                                                .collect();
                                            let mut r = format!("*{}\r\n", matched.len());
                                            for k in matched {
                                                r += &bulk(k);
                                            }
                                            r
                                        }
                                        ("DEL", _) => {
                                            let n = parts[1..]
                                                .iter()
                                                .filter(|k| find(k).is_some())
                                                .count();
                                            format!(":{n}\r\n")
                                        }
                                        ("SET", _) => "+OK\r\n".into(),
                                        ("HSET", _) => ":1\r\n".into(),
                                        _ => "-ERR unknown command\r\n".into(),
                                    };
                                if stream.write_all(reply.as_bytes()).is_err() {
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                commands,
                connections,
                shutdown,
                handle: Some(handle),
            }
        }

        fn endpoint(&self, password: Option<&str>) -> RedisEndpoint {
            RedisEndpoint::loopback(self.port, password.map(String::from))
        }
    }

    impl Drop for FakeRedisServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            // Wake listener if needed.
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn bullmq_job(to: &str, template: &str, link: &str, failed: Option<&str>) -> FakeEntry {
        let mut fields = vec![
            ("name".into(), "send".into()),
            (
                "data".into(),
                json!({"to": to, "template": template, "context": {"link": link}}).to_string(),
            ),
            ("atm".into(), "2".into()),
        ];
        if let Some(reason) = failed {
            fields.push(("failedReason".into(), reason.into()));
        }
        FakeEntry::Hash(fields)
    }

    #[test]
    fn parses_all_resp2_types_and_enforces_response_cap() {
        let mut cursor = Cursor::new(
            b"+OK\r\n-ERR x\r\n:42\r\n$4\r\na\r\nb\r\n$-1\r\n*2\r\n$1\r\nk\r\n:1\r\n*-1\r\n"
                .to_vec(),
        );
        assert_eq!(read_resp(&mut cursor).unwrap(), Resp::Simple("OK".into()));
        assert_eq!(read_resp(&mut cursor).unwrap(), Resp::Error("ERR x".into()));
        assert_eq!(read_resp(&mut cursor).unwrap(), Resp::Integer(42));
        assert_eq!(
            read_resp(&mut cursor).unwrap(),
            Resp::Bulk(Some(b"a\r\nb".to_vec()))
        );
        assert_eq!(read_resp(&mut cursor).unwrap(), Resp::Bulk(None));
        assert_eq!(
            read_resp(&mut cursor).unwrap(),
            Resp::Array(Some(vec![
                Resp::Bulk(Some(b"k".to_vec())),
                Resp::Integer(1),
            ]))
        );
        assert_eq!(read_resp(&mut cursor).unwrap(), Resp::Array(None));

        // Truncated / malformed / over 20 MiB cap rejected.
        assert!(read_resp(&mut Cursor::new(b"$5\r\nab".to_vec())).is_err());
        assert!(read_resp(&mut Cursor::new(b"+OK".to_vec())).is_err());
        assert!(read_resp(&mut Cursor::new(b"?x\r\n".to_vec())).is_err());
        assert!(
            read_resp(&mut Cursor::new(
                format!("${}\r\n", MAX_RESPONSE_BYTES + 1).into_bytes()
            ))
            .is_err()
        );

        // Cumulative array response cap across multiple smaller bulk strings.
        let mut budget = 64usize;
        let payload = b"*3\r\n$30\r\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n$30\r\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\r\n$10\r\ncccccccccc\r\n";
        assert!(read_resp_inner(&mut Cursor::new(payload.to_vec()), &mut budget, 0).is_err());
    }

    #[test]
    fn rejects_non_loopback_hosts() {
        assert!(RedisEndpoint::new("10.0.0.5", 6379, None).is_err());
        assert!(RedisEndpoint::new("redis.prod.internal", 6379, None).is_err());
        assert!(RedisClient::connect_host("example.com", 6379, None, DEFAULT_TIMEOUT).is_err());
        assert!(RedisEndpoint::new("127.0.0.1", 6379, None).is_ok());
        assert!(RedisEndpoint::new("localhost", 6379, None).is_ok());
        assert!(RedisEndpoint::new("::1", 6379, None).is_ok());
        assert!(RedisEndpoint::new("[::1]", 6379, None).is_ok());
    }

    #[test]
    fn reads_all_key_types_keys_pattern_and_bullmq_queues() {
        let server = FakeRedisServer::start(
            Some("secret-pw"),
            vec![
                ("mfa:admin", FakeEntry::String("482913".into())),
                (
                    "signup:r1:verify",
                    FakeEntry::Hash(vec![
                        ("code".into(), "771204".into()),
                        ("failures".into(), "0".into()),
                    ]),
                ),
                ("events:list", FakeEntry::List(4)),
                ("members:set", FakeEntry::Set(2)),
                ("rate:zset", FakeEntry::Zset(3)),
                ("beta:k2", FakeEntry::String("b".into())),
                ("beta:k1", FakeEntry::String("a".into())),
                (
                    "bull:mail-queue:9",
                    bullmq_job("a@x.test", "Invite", "http://app#old-a", None),
                ),
                (
                    "bull:mail-queue:10",
                    bullmq_job("b@x.test", "Invite", "http://app#b", Some("smtp err")),
                ),
                (
                    "bull:mail-queue:11",
                    bullmq_job("a@x.test", "Invite", "http://app#new-a", None),
                ),
                ("bull:mail-queue:11:logs", FakeEntry::Zset(1)),
                ("bull:mail-queue:wait", FakeEntry::Zset(3)),
            ],
        );

        let ep = server.endpoint(Some("secret-pw"));

        // String key
        let str_val = ep.read_key("mfa:admin").unwrap();
        assert_eq!(
            str_val,
            json!({
                "exists": true,
                "kind": "string",
                "ttl_ms": -1,
                "value": "482913",
                "length": null
            })
        );
        let shaped = shape_for_evidence(&str_val);
        assert_eq!(shaped["kind"], "string");
        assert_eq!(shaped["value"], "<text, 6 chars>");
        assert!(!shaped.to_string().contains("482913"));

        // Hash, list, set, zset, and missing keys
        let hash_val = ep.read_key("signup:r1:verify").unwrap();
        assert_eq!(hash_val["kind"], "hash");
        assert_eq!(hash_val["length"], 2);
        assert_eq!(hash_val["value"]["code"], "771204");

        assert_eq!(ep.read_key("events:list").unwrap()["length"], 4);
        assert_eq!(ep.read_key("events:list").unwrap()["kind"], "list");
        assert_eq!(ep.read_key("members:set").unwrap()["length"], 2);
        assert_eq!(ep.read_key("members:set").unwrap()["kind"], "set");
        assert_eq!(ep.read_key("rate:zset").unwrap()["length"], 3);
        assert_eq!(ep.read_key("rate:zset").unwrap()["kind"], "zset");

        assert_eq!(
            ep.read_key("missing:key").unwrap(),
            json!({
                "exists": false,
                "kind": null,
                "ttl_ms": null,
                "value": null,
                "length": null
            })
        );

        // KEYS sorted ascending
        let keys = ep.read_keys("beta:*").unwrap();
        assert_eq!(keys, json!({"count": 2, "keys": ["beta:k1", "beta:k2"]}));

        // BullMQ queue: numeric IDs only, newest first, filtered via json_match
        let filter: Vec<Condition> = serde_yaml::from_str(
            "[{path: data.to, equals: a@x.test}, {path: data.template, equals: Invite}]",
        )
        .unwrap();
        let queue = ep.read_queue("mail-queue", &filter).unwrap();
        assert_eq!(queue["count"], 2);
        assert_eq!(queue["jobs"][0]["id"], "11");
        assert_eq!(queue["jobs"][0]["name"], "send");
        assert_eq!(queue["jobs"][0]["attempts"], 2);
        assert_eq!(queue["jobs"][0]["failed_reason"], Value::Null);
        assert_eq!(
            queue["jobs"][0]["data"]["context"]["link"],
            "http://app#new-a"
        );
        assert_eq!(queue["jobs"][1]["id"], "9");

        // Unfiltered queue includes failed_reason
        let all_jobs = ep.read_queue("mail-queue", &[]).unwrap();
        assert_eq!(all_jobs["count"], 3);
        assert_eq!(all_jobs["jobs"][1]["failed_reason"], "smtp err");

        let shaped_q = shape_for_evidence(&queue);
        assert_eq!(shaped_q["jobs"][0]["id"], "11");
        assert_eq!(shaped_q["jobs"][0]["name"], "send");
        assert!(!shaped_q.to_string().contains("new-a"));

        // Wrong password rejected
        let bad_auth = server.endpoint(Some("wrong"));
        assert!(bad_auth.read_key("mfa:admin").is_err());
    }

    #[test]
    fn writes_and_blocks_injection_wildcards_and_oversized_values_before_connecting() {
        let server = FakeRedisServer::start(
            None,
            vec![
                ("mfa:admin", FakeEntry::String("123".into())),
                ("cache:a", FakeEntry::String("1".into())),
                ("cache:b", FakeEntry::String("2".into())),
            ],
        );
        let ep = server.endpoint(None);

        // 1. Key containing `\r\nFLUSHALL` blocked BEFORE connecting or sending anything.
        assert!(ep.read_key("k\r\nFLUSHALL").is_err());
        assert!(ep.del(&["k\r\nFLUSHALL".into()]).is_err());
        assert!(ep.set_ex("k\r\nFLUSHALL", "v", None).is_err());

        // 2. delete_pattern becoming `*` (including via interpolation) blocked BEFORE connecting.
        let vars = BTreeMap::from([("prefix".to_string(), String::new())]);
        let interpolated = crate::json_match::interpolate("{{prefix}}*", &vars).unwrap();
        assert_eq!(interpolated, "*");
        assert!(ep.del_pattern(&interpolated).is_err());
        assert!(ep.del_pattern("*").is_err());
        assert!(ep.del_pattern("**").is_err());
        assert!(ep.del_pattern("*suffix").is_err());

        // 3. Value > 1 MiB and value containing URL blocked BEFORE connecting.
        let oversized = "x".repeat(MAX_VALUE_BYTES + 1);
        assert!(ep.set_px("k", &oversized, Some(1000)).is_err());
        assert!(ep.set_ex("k", &oversized, Some(10)).is_err());
        assert!(ep.hset("k", "f", &oversized).is_err());
        assert!(ep.set_px("k", "http://evil.example/x", None).is_err());

        // Confirm zero TCP connections were opened for all rejected operations!
        assert_eq!(server.connections.load(Ordering::SeqCst), 0);
        assert!(server.commands.lock().unwrap().is_empty());

        // 4. Valid write operations succeed without AUTH (password = None).
        ep.set_ex("lock:1", "ok", Some(60)).unwrap();
        ep.set_px("lock:2", "ok", Some(5000)).unwrap();
        assert_eq!(ep.hset("hash:1", "lockedUntil", "0").unwrap(), 1);
        assert_eq!(ep.del(&["mfa:admin".into(), "missing".into()]).unwrap(), 1);
        let (matched, deleted) = ep.del_pattern("cache:*").unwrap();
        assert_eq!(matched, vec!["cache:a", "cache:b"]);
        assert_eq!(deleted, 2);
        ep.flushall().unwrap();

        let cmds = server.commands.lock().unwrap();
        for expected in [
            "SET lock:1 ok EX 60",
            "SET lock:2 ok PX 5000",
            "HSET hash:1 lockedUntil 0",
            "DEL mfa:admin missing",
            "KEYS cache:*",
            "DEL cache:a cache:b",
            "FLUSHALL",
        ] {
            assert!(
                cmds.iter().any(|c| c == expected),
                "missing '{expected}' in {cmds:?}"
            );
        }
    }

    #[test]
    fn open_client_also_blocks_invalid_keys_before_sending_command() {
        let server = FakeRedisServer::start(None, vec![]);
        let mut client = server.endpoint(None).connect().unwrap();
        assert!(client.read_key("mfa:a\r\nFLUSHALL").is_err());
        assert!(client.del_pattern("*").is_err());
        assert!(
            client
                .set_px("k", &"a".repeat(MAX_VALUE_BYTES + 1), None)
                .is_err()
        );
        assert!(server.commands.lock().unwrap().is_empty());
    }
}
