//! The part of the Postgres wire protocol the proxy has to understand: where a message ends, where
//! a command starts and ends, and what an error says.

use std::io::{self, Read};

pub(super) const SSL_REQUEST: u32 = 80_877_103;
pub(super) const GSSENC_REQUEST: u32 = 80_877_104;
pub(super) const CANCEL_REQUEST: u32 = 80_877_102;

/// Longest startup packet Postgres itself accepts.
const MAX_STARTUP_BYTES: usize = 10_000;
/// Postgres refuses messages of 1 GiB or more.
const MAX_MESSAGE_BYTES: usize = 1 << 30;

/// One message, with its header, exactly as it came.
pub(super) struct Message {
    pub(super) kind: u8,
    pub(super) raw: Vec<u8>,
}

impl Message {
    pub(super) fn body(&self) -> &[u8] {
        &self.raw[5..]
    }
}

fn be_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// The first packet of a connection, which has no type byte: its request code and all its bytes.
pub(super) fn read_startup(stream: &mut impl Read) -> io::Result<(u32, Vec<u8>)> {
    let mut raw = vec![0; 8];
    stream.read_exact(&mut raw)?;
    let len = be_u32(&raw).unwrap_or(0) as usize;
    let code = be_u32(&raw[4..]).unwrap_or(0);
    if !(8..=MAX_STARTUP_BYTES).contains(&len) {
        return Err(io::Error::other("not a Postgres startup packet"));
    }
    raw.resize(len, 0);
    stream.read_exact(&mut raw[8..])?;
    Ok((code, raw))
}

pub(super) fn read_message(stream: &mut impl Read) -> io::Result<Message> {
    let mut raw = vec![0; 5];
    stream.read_exact(&mut raw)?;
    let len = be_u32(&raw[1..]).unwrap_or(0) as usize;
    if !(4..MAX_MESSAGE_BYTES).contains(&len) {
        return Err(io::Error::other("not a Postgres message"));
    }
    raw.resize(len + 1, 0);
    stream.read_exact(&mut raw[5..])?;
    Ok(Message { kind: raw[0], raw })
}

fn c_str(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (&bytes[..end], bytes.get(end + 1..).unwrap_or_default())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The SQL of a simple `Query`.
pub(super) fn query_text(body: &[u8]) -> String {
    text(c_str(body).0)
}

/// Statement name and SQL of a `Parse`.
pub(super) fn parse_text(body: &[u8]) -> (String, String) {
    let (name, rest) = c_str(body);
    (text(name), text(c_str(rest).0))
}

/// The name of the prepared statement a `Bind` uses.
pub(super) fn bind_statement(body: &[u8]) -> String {
    text(c_str(c_str(body).1).0)
}

/// The backend's process id, in `BackendKeyData`.
pub(super) fn backend_pid(body: &[u8]) -> Option<i32> {
    be_u32(body).map(|pid| pid as i32)
}

/// SQLSTATE and source routine of an `ErrorResponse`.
pub(super) fn error_fields(body: &[u8]) -> (String, String) {
    let (mut code, mut routine) = (String::new(), String::new());
    let mut rest = body;
    while let [kind, after @ ..] = rest {
        if *kind == 0 {
            break;
        }
        let (value, next) = c_str(after);
        match kind {
            b'C' => code = text(value),
            b'R' => routine = text(value),
            _ => {}
        }
        rest = next;
    }
    (code, routine)
}

/// A FATAL `ErrorResponse`, for a client the proxy cannot connect.
pub(super) fn fatal_error(message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (kind, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', "08006"),
        (b'M', message),
    ] {
        body.push(kind);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut raw = vec![b'E'];
    raw.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    raw.extend_from_slice(&body);
    raw
}

/// One line of SQL, to compare.
pub(super) fn normalize_sql(sql: &str) -> String {
    let line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    line.trim_end_matches([';', ' ']).to_string()
}

/// Whether a command only opens a transaction or sets a parameter. It reads no data and takes no
/// lock, so it does not matter when it runs.
pub(super) fn is_neutral(sql: &str) -> bool {
    if sql.contains(';') {
        return false;
    }
    let upper = sql.to_ascii_uppercase();
    let first = upper.split_whitespace().next().unwrap_or_default();
    matches!(
        first,
        "" | "BEGIN" | "START" | "SET" | "SHOW" | "SAVEPOINT" | "RELEASE"
    )
}

/// Whether a command ends a transaction.
pub(super) fn ends_transaction(sql: &str) -> bool {
    let first = sql.split_whitespace().next().unwrap_or_default();
    let ends = ["COMMIT", "END", "ROLLBACK", "ABORT"];
    ends.iter().any(|word| first.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_that_touch_no_data_are_neutral() {
        for sql in [
            "BEGIN",
            "begin isolation level repeatable read",
            "START TRANSACTION",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "",
        ] {
            assert!(is_neutral(sql), "{sql}");
        }
        for sql in [
            "COMMIT",
            "ROLLBACK",
            "SELECT 1",
            "BEGIN; UPDATE t SET a = 1",
        ] {
            assert!(!is_neutral(sql), "{sql}");
        }
    }

    #[test]
    fn an_error_gives_its_code_and_routine() {
        let mut body = Vec::new();
        for field in ["SERROR", "C55P03", "Mcanceling", "RProcessInterrupts"] {
            body.extend_from_slice(field.as_bytes());
            body.push(0);
        }
        body.push(0);
        assert_eq!(
            error_fields(&body),
            ("55P03".to_string(), "ProcessInterrupts".to_string())
        );
    }

    #[test]
    fn a_packet_of_another_protocol_is_refused() {
        // The start of a TLS handshake.
        let mut hello: &[u8] = &[0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc];
        assert!(read_startup(&mut hello).is_err());
    }
}
