//! A small HTTP service on MySQL with concurrency bugs that can be switched on, as `pg_service.rs`.
//! It takes the address of the database in parts, as old services do.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use mysql::prelude::Queryable;
use mysql::{Conn, Error, OptsBuilder, Result};

pub const SCHEMA: &str = "
    CREATE TABLE orders (id INT PRIMARY KEY, status VARCHAR(20) NOT NULL) ENGINE=InnoDB;
    CREATE TABLE charges (id INT AUTO_INCREMENT PRIMARY KEY, order_id INT NOT NULL) ENGINE=InnoDB;
    CREATE TABLE accounts (id INT PRIMARY KEY, balance INT NOT NULL) ENGINE=InnoDB;
    CREATE TABLE doctors (id INT PRIMARY KEY, on_call BOOL NOT NULL) ENGINE=InnoDB;
    CREATE TABLE settings (id INT PRIMARY KEY) ENGINE=InnoDB;
    INSERT INTO orders VALUES (1, 'open');
    INSERT INTO accounts VALUES (1, 0), (2, 0);
    INSERT INTO doctors VALUES (1, 1), (2, 1);";

/// Connections that are kept for the next request.
type Pool = Mutex<Vec<Conn>>;

const DEADLOCK: u16 = 1213;

fn connect() -> Conn {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let opts = OptsBuilder::default()
        .ip_or_hostname(Some(var("DB_HOST")))
        .tcp_port(var("DB_PORT").parse().expect("DB_PORT"))
        .user(Some(var("DB_USER")))
        .pass(Some(var("DB_PASSWORD")))
        .db_name(Some(var("DB_NAME")))
        .prefer_socket(false);
    Conn::new(opts).expect("connect to MySQL")
}

fn status(conn: &mut Conn, lock: &str) -> Result<String> {
    let sql = format!("SELECT status FROM orders WHERE id = 1{lock}");
    Ok(conn.query_first(sql)?.expect("the order"))
}

fn move_order(conn: &mut Conn, lock: &str, to: &str) -> Result<u16> {
    if status(conn, lock)? != "open" {
        return Ok(409);
    }
    if to == "paid" {
        conn.query_drop("INSERT INTO charges (order_id) VALUES (1)")?;
    }
    conn.exec_drop("UPDATE orders SET status = ? WHERE id = 1", (to,))?;
    Ok(201)
}

fn work(conn: &mut Conn, path: &str, fixed: bool) -> Result<u16> {
    let lock = if fixed { " FOR UPDATE" } else { "" };
    match path {
        "/charge" => move_order(conn, lock, "paid"),
        "/cancel" => move_order(conn, lock, "cancelled"),
        "/deposit" => {
            let sql = format!("SELECT balance FROM accounts WHERE id = 1{lock}");
            let balance: Option<i64> = conn.query_first(sql)?;
            let next = balance.unwrap_or_default() + 10;
            conn.exec_drop("UPDATE accounts SET balance = ? WHERE id = 1", (next,))?;
            Ok(201)
        }
        "/leave/1" | "/leave/2" => {
            let sql = format!("SELECT id FROM doctors WHERE on_call{lock}");
            let on_call: Vec<i64> = conn.query(sql)?;
            if on_call.len() < 2 {
                return Ok(409);
            }
            let id = path.trim_start_matches("/leave/");
            conn.exec_drop("UPDATE doctors SET on_call = 0 WHERE id = ?", (id,))?;
            Ok(201)
        }
        "/transfer/1/2" | "/transfer/2/1" => {
            let from = if path.ends_with("/2") { 1 } else { 2 };
            let mut rows = [from, 3 - from];
            if fixed {
                rows.sort_unstable();
            }
            for id in rows {
                let change = if id == from { -1 } else { 1 };
                let sql = "UPDATE accounts SET balance = balance + ? WHERE id = ?";
                conn.exec_drop(sql, (change, id))?;
            }
            Ok(201)
        }
        // One at a time by the name of a lock, as crons do.
        "/charge-named" => {
            conn.query_drop("SELECT GET_LOCK('charge', 10)")?;
            let code = move_order(conn, "", "paid");
            conn.query_drop("COMMIT")?;
            conn.query_drop("SELECT RELEASE_LOCK('charge')")?;
            code
        }
        _ => Ok(404),
    }
}

fn answer(pool: &Pool, path: &str, fixed: bool) -> u16 {
    if path == "/health" {
        return 200;
    }
    let kept = pool.lock().unwrap().pop();
    // The database may have been put back since.
    let mut conn = kept
        .and_then(|mut conn| conn.ping().is_ok().then_some(conn))
        .unwrap_or_else(connect);
    let late = path.strip_prefix("/late");
    let mut run = || -> Result<u16> {
        // It looks up thirty other things first, so when it is sent together with another request,
        // that one has long ended. In the transaction they would fix what it sees to that moment.
        for _ in 0..if late.is_some() { 30 } else { 0 } {
            conn.query_drop("SELECT COUNT(*) FROM settings")?;
        }
        conn.query_drop("START TRANSACTION")?;
        let code = work(&mut conn, late.unwrap_or(path), fixed)?;
        conn.query_drop("COMMIT")?;
        Ok(code)
    };
    let code = run().unwrap_or_else(|e| {
        eprintln!("{path}: {e}");
        match e {
            Error::MySqlError(e) if e.code != DEADLOCK => {
                let _ = conn.query_drop("ROLLBACK");
            }
            _ => {}
        }
        500
    });
    pool.lock().unwrap().push(conn);
    code
}

fn serve(mut stream: &TcpStream, pool: &Pool, fixed: bool) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    reader.read_exact(&mut vec![0; length])?;
    let code = answer(pool, &path, fixed);
    write!(
        stream,
        "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
    )
}

/// Serves until it is killed. Everything comes from the environment.
pub fn run() {
    let fixed = std::env::var("FIXED").is_ok_and(|v| v == "1");
    let pool = Arc::new(Pool::default());
    let port: u16 = std::env::var("PORT").unwrap().parse().expect("PORT");
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    for stream in listener.incoming().flatten() {
        let pool = Arc::clone(&pool);
        std::thread::spawn(move || serve(&stream, &pool, fixed));
    }
}
