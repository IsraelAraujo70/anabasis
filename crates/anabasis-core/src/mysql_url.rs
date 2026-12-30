//! The address of a MySQL database (`database.kind: mysql`), and the errors of its driver that
//! tell whose fault a failure is. A `mysql://` address is what tells the two databases apart
//! after the configuration was read. The session anabasis opens is in `anabasis::mysql_db`.

use std::fmt::Write as _;

use anyhow::{Context, Result, anyhow, bail};
use mysql::{DriverError, Opts};

use crate::config::DatabaseConfig;

const SCHEME: &str = "mysql://";

pub const NEEDS_ADMIN: &str =
    "in MySQL only an administrator sees who waits for a lock: set database.admin_url";
pub fn is_mysql(url: &str) -> bool {
    url.starts_with(SCHEME)
}

/// The address of `database.database` on `port`, with the role of the configuration.
pub fn url_of(db: &DatabaseConfig, port: u16) -> Result<String> {
    let name = (db.database.as_deref()).context("database requires url or database name")?;
    let role = db.role.as_ref().context(NO_USER)?;
    let host = db.host.trim_matches(['[', ']']);
    let host = match host.contains(':') {
        true => format!("[{host}]"),
        false => host.to_string(),
    };
    Ok(format!(
        "{SCHEME}{}:{}@{host}:{port}/{}",
        encoded(&role.name),
        encoded(&role.password),
        encoded(name)
    ))
}

pub const NO_USER: &str =
    "MySQL has no default user: set database.role, or give the whole address in database.url";

fn encoded(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Reads an address. Parameters are refused, because one of them can name another host.
pub fn parse_url(url: &str) -> Result<Opts> {
    if !is_mysql(url) {
        bail!("must be a mysql:// address, such as mysql://user:password@127.0.0.1:3306/shop");
    }
    if url.contains(['?', '#']) {
        bail!(
            "takes no parameters after '?' (nor a '#'; write '%3F' and '%23' for the ones in a password)"
        );
    }
    Opts::from_url(url).map_err(|e| anyhow!("is not a valid address: {e}"))
}

/// A query that the database took, and whose answer says that the spec is wrong.
#[derive(Debug)]
pub struct NotAReading(pub String);

impl std::fmt::Display for NotAReading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotAReading {}

/// Whether the statement is to blame for an error. `None` when it is not one of MySQL.
pub fn blames_statement(error: &(dyn std::error::Error + 'static)) -> Option<bool> {
    if error.is::<NotAReading>() {
        return Some(true);
    }
    Some(match error.downcast_ref::<mysql::Error>()? {
        mysql::Error::MySqlError(e) => !matches!(
            e.code,
            // Too many connections, no memory or disk, a server that stops or only reads, a lock
            // that did not come, a deadlock, a statement or connection that was ended, and a
            // database that is not there or does not let us in.
            1021 | 1037 | 1038 | 1040 | 1041 | 1044 | 1045 | 1049 | 1053 | 1114 | 1129 | 1130 | 1158
                ..=1161
                    | 1203
                    | 1205
                    | 1206
                    | 1213
                    | 1226
                    | 1290
                    | 1317
                    | 1836
                    | 1927
                    | 3024
                    | 3159
        ),
        // A `?` or a `:name` out of quotes.
        mysql::Error::DriverError(
            DriverError::MismatchedStmtParams(..)
            | DriverError::Params(_)
            | DriverError::MixedParams,
        ) => true,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_has_the_role_with_whatever_its_password_has() {
        let db: DatabaseConfig = serde_yaml::from_str(
            "{ kind: mysql, port: 3306, database: shop, role: { name: qa, password: 'a@b:/?#%' } }",
        )
        .unwrap();
        let url = url_of(&db, 5306).unwrap();
        assert_eq!(url, "mysql://qa:a%40b%3A%2F%3F%23%25@127.0.0.1:5306/shop");
        let opts = parse_url(&url).unwrap();
        assert_eq!(opts.get_pass(), Some("a@b:/?#%"));
        assert_eq!(opts.get_tcp_port(), 5306);
    }

    #[test]
    fn an_address_cannot_name_another_host_in_a_parameter() {
        let why = parse_url("mysql://a:b@127.0.0.1/shop?host=db.example.com").unwrap_err();
        assert!(why.to_string().contains("no parameters"), "{why}");
        assert!(parse_url("postgres://a:b@127.0.0.1/shop").is_err());
    }
}
