//! A small HTTP service on Postgres with concurrency bugs that can be switched on. No handler ever
//! sleeps. It runs as a process of its own: the test binary starts itself again.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use postgres::error::SqlState;
use postgres::{Client, Error, IsolationLevel, NoTls, Transaction};

/// `ORDERS` has one open order, `ACCOUNTS` two accounts with 0, `DOCTORS` two doctors on call.
pub const SCHEMA: &str = "
    CREATE TABLE orders (id int PRIMARY KEY, status text NOT NULL);
    CREATE TABLE charges (id serial PRIMARY KEY, order_id int NOT NULL);
    CREATE TABLE accounts (id int PRIMARY KEY, balance int NOT NULL);
    CREATE TABLE doctors (id int PRIMARY KEY, on_call bool NOT NULL);
    CREATE TABLE jobs (id serial PRIMARY KEY, done bool NOT NULL DEFAULT false);";

pub const SEED: &str = "DELETE FROM orders; DELETE FROM charges; DELETE FROM accounts; DELETE FROM doctors; \
    INSERT INTO orders VALUES (1, 'open'); \
    INSERT INTO accounts VALUES (1, 0), (2, 0); \
    INSERT INTO doctors VALUES (1, true), (2, true)";

/// Connections opened when they are needed, up to `max`, as the pools of real services do.
struct Pool {
    url: String,
    max: usize,
    state: Mutex<(Vec<Client>, usize)>,
    freed: Condvar,
}

impl Pool {
    fn take(&self) -> Client {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(mut client) = state.0.pop() {
                // The database may have been recreated since.
                if client.is_valid(Duration::from_secs(5)).is_ok() {
                    return client;
                }
                state.1 -= 1;
                continue;
            }
            if state.1 < self.max {
                state.1 += 1;
                drop(state);
                return Client::connect(&self.url, NoTls).expect("connect to Postgres");
            }
            state = self.freed.wait(state).unwrap();
        }
    }

    fn with<T>(&self, work: impl FnOnce(&mut Client) -> T) -> T {
        let mut client = self.take();
        let result = work(&mut client);
        self.state.lock().unwrap().0.push(client);
        self.freed.notify_one();
        result
    }
}

type Answer = Result<u16, Error>;

fn status(tx: &mut Transaction, lock: &str) -> Result<String, Error> {
    let row = tx.query_one(
        &format!("SELECT status FROM orders WHERE id = 1{lock}"),
        &[],
    )?;
    Ok(row.get(0))
}

fn charge(tx: &mut Transaction, lock: &str) -> Answer {
    if status(tx, lock)? != "open" {
        return Ok(409);
    }
    tx.execute(INSERT_CHARGE, &[])?;
    tx.execute(PAY, &[])?;
    Ok(201)
}

const SESSION: &str = "SELECT balance FROM accounts WHERE id = 2";
const STATUS: &str = "SELECT status FROM orders WHERE id = 1";
const INSERT_CHARGE: &str = "INSERT INTO charges (order_id) VALUES (1)";
const PAY: &str = "UPDATE orders SET status = 'paid' WHERE id = 1";
const PENDING_JOBS: &str = "SELECT id FROM jobs WHERE NOT done FOR UPDATE SKIP LOCKED";

/// A charge without a transaction.
fn charge_loose(client: &mut Client, fixed: bool) -> Answer {
    client.query(SESSION, &[])?;
    let status: String = client.query_one(STATUS, &[])?.get(0);
    if status != "open" {
        return Ok(409);
    }
    if fixed && client.execute(&format!("{PAY} AND status = 'open'"), &[])? == 0 {
        return Ok(409);
    }
    client.execute(INSERT_CHARGE, &[])?;
    client.execute(PAY, &[])?;
    Ok(201)
}

/// What a service sends by itself while it starts, with the words its requests use later.
fn boot(url: &str, what: &str) {
    let mut client = Client::connect(url, NoTls).expect("connect at boot");
    let mut tx = client.transaction().unwrap();
    let statements: &[&str] = match what {
        "check" => &[STATUS],
        "charge" => &[STATUS, INSERT_CHARGE, PAY],
        "everything" => &[SESSION, STATUS, INSERT_CHARGE, PAY],
        _ => &[],
    };
    for sql in statements {
        tx.execute(*sql, &[]).unwrap();
    }
    tx.rollback().unwrap();
}

/// Work that no request asked for, on a connection of its own. It has begun when this returns.
fn start_worker(url: String, what: &'static str, every: Duration) {
    let (begun, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut client = Client::connect(&url, NoTls).expect("connect the worker");
        if what == "open" {
            // One transaction that never ends.
            let mut tx = client.transaction().unwrap();
            loop {
                tx.query("SELECT count(*) FROM jobs", &[]).unwrap();
                let _ = begun.send(());
                std::thread::sleep(every);
            }
        }
        loop {
            if what == "poll" {
                client.query(STATUS, &[]).unwrap();
            } else {
                let mut tx = client.transaction().unwrap();
                for job in tx.query(PENDING_JOBS, &[]).unwrap() {
                    let id: i32 = job.get(0);
                    tx.execute("UPDATE jobs SET done = true WHERE id = $1", &[&id])
                        .unwrap();
                }
                tx.commit().unwrap();
            }
            let _ = begun.send(());
            std::thread::sleep(every);
        }
    });
    wait.recv().expect("the worker works");
}

fn deposit(tx: &mut Transaction, fixed: bool) -> Answer {
    if fixed {
        let sql = "UPDATE accounts SET balance = balance + 10 WHERE id = 1";
        tx.execute(sql, &[])?;
        return Ok(201);
    }
    let row = tx.query_one("SELECT balance FROM accounts WHERE id = 1", &[])?;
    let balance: i32 = row.get(0);
    tx.execute(
        "UPDATE accounts SET balance = $1 WHERE id = 1",
        &[&(balance + 10)],
    )?;
    Ok(201)
}

fn leave(tx: &mut Transaction, doctor: i32) -> Answer {
    let row = tx.query_one("SELECT count(*) FROM doctors WHERE on_call", &[])?;
    if row.get::<_, i64>(0) < 2 {
        return Ok(409);
    }
    tx.execute(
        "UPDATE doctors SET on_call = false WHERE id = $1",
        &[&doctor],
    )?;
    Ok(201)
}

/// Shipping reads six other things before it looks at the order, so that when it is sent together
/// with a cancellation, the cancellation has long ended.
fn ship(tx: &mut Transaction, lock: &str) -> Answer {
    for _ in 0..6 {
        tx.query("SELECT on_call FROM doctors ORDER BY id", &[])?;
    }
    if status(tx, lock)? != "open" {
        return Ok(409);
    }
    tx.execute("UPDATE orders SET status = 'shipped' WHERE id = 1", &[])?;
    Ok(201)
}

fn cancel(tx: &mut Transaction, lock: &str) -> Answer {
    if status(tx, lock)? != "open" {
        return Ok(409);
    }
    tx.execute("UPDATE orders SET status = 'cancelled' WHERE id = 1", &[])?;
    Ok(201)
}

/// The bug takes the whole service down.
fn charge_or_crash(tx: &mut Transaction) -> Answer {
    let answer = charge(tx, "")?;
    let row = tx.query_one("SELECT count(*) FROM charges", &[])?;
    if row.get::<_, i64>(0) > 1 {
        std::process::exit(1);
    }
    Ok(answer)
}

/// Two transfers in opposite directions lock the two rows in opposite orders.
fn transfer(tx: &mut Transaction, from: i32, to: i32, fixed: bool) -> Answer {
    let mut rows = [from, to];
    if fixed {
        rows.sort_unstable();
    }
    for id in rows {
        let change = if id == from { -1 } else { 1 };
        let sql = "UPDATE accounts SET balance = balance + $1 WHERE id = $2";
        tx.execute(sql, &[&change, &id])?;
    }
    Ok(201)
}

fn in_transaction(
    client: &mut Client,
    level: IsolationLevel,
    work: impl Fn(&mut Transaction) -> Answer,
) -> Answer {
    loop {
        let run = |client: &mut Client| -> Answer {
            let mut tx = client.build_transaction().isolation_level(level).start()?;
            let answer = work(&mut tx)?;
            tx.commit()?;
            Ok(answer)
        };
        match run(client) {
            // What the documentation of Postgres asks of SERIALIZABLE: try again.
            Err(e) if e.code() == Some(&SqlState::T_R_SERIALIZATION_FAILURE) => {}
            answer => return answer,
        }
    }
}

fn answer(pool: &Pool, path: &str, fixed: bool) -> Answer {
    use IsolationLevel::{ReadCommitted, RepeatableRead, Serializable};
    let lock = if fixed { " FOR UPDATE" } else { "" };
    let snapshot = if fixed { Serializable } else { RepeatableRead };
    // A lock inside the process, which the database knows nothing about.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = path
        .starts_with("/charge-alone")
        .then(|| ONE_AT_A_TIME.lock());
    pool.with(|c| match path {
        "/health" => Ok(200),
        "/charge" | "/charge-alone" => in_transaction(c, ReadCommitted, |tx| charge(tx, lock)),
        // It looks up who asks before it opens the transaction.
        "/charge-session" => {
            c.query(SESSION, &[])?;
            in_transaction(c, ReadCommitted, |tx| charge(tx, lock))
        }
        "/charge-outbox" => in_transaction(c, ReadCommitted, |tx| {
            let answer = charge(tx, lock)?;
            tx.execute("INSERT INTO jobs DEFAULT VALUES", &[])?;
            Ok(answer)
        }),
        // It writes who asked on another connection, and does not wait for it.
        "/charge-audited" => std::thread::scope(|scope| {
            scope.spawn(|| {
                pool.with(|c| {
                    c.execute(
                        "INSERT INTO accounts VALUES (3, 0) ON CONFLICT DO NOTHING",
                        &[],
                    )
                })
            });
            in_transaction(c, ReadCommitted, |tx| charge(tx, lock))
        }),
        // It computes something before each command.
        "/charge-slow" => {
            let think = || std::thread::sleep(Duration::from_millis(50));
            think();
            c.query(SESSION, &[])?;
            think();
            in_transaction(c, ReadCommitted, |tx| {
                think();
                charge(tx, lock)
            })
        }
        // The first request of the process reads something that is remembered from then on.
        "/charge-cached" => {
            static READ: AtomicBool = AtomicBool::new(false);
            if !READ.swap(true, Ordering::SeqCst) {
                c.query(SESSION, &[])?;
            }
            in_transaction(c, ReadCommitted, |tx| charge(tx, lock))
        }
        // The process remembers that it charged, also when the order is another one by now.
        "/charge-once" => {
            static CHARGED: AtomicUsize = AtomicUsize::new(0);
            let code = in_transaction(c, ReadCommitted, |tx| charge(tx, lock))?;
            let charges = CHARGED.fetch_add(usize::from(code == 201), Ordering::SeqCst);
            Ok(if code == 201 && charges > 0 {
                500
            } else {
                code
            })
        }
        "/charge-loose" => charge_loose(c, fixed),
        "/charge-impatient" => in_transaction(c, ReadCommitted, |tx| {
            tx.batch_execute("SET LOCAL lock_timeout = '1ms'")?;
            charge(tx, lock)
        }),
        "/charge-crash" => in_transaction(c, ReadCommitted, charge_or_crash),
        "/deposit" => in_transaction(c, ReadCommitted, |tx| deposit(tx, fixed)),
        "/leave/1" => in_transaction(c, snapshot, |tx| leave(tx, 1)),
        "/leave/2" => in_transaction(c, snapshot, |tx| leave(tx, 2)),
        "/ship" => in_transaction(c, ReadCommitted, |tx| ship(tx, lock)),
        "/cancel" => in_transaction(c, ReadCommitted, |tx| cancel(tx, lock)),
        "/transfer/1/2" => in_transaction(c, ReadCommitted, |tx| transfer(tx, 1, 2, fixed)),
        "/transfer/2/1" => in_transaction(c, ReadCommitted, |tx| transfer(tx, 2, 1, fixed)),
        "/order" => Ok(200),
        _ => Ok(404),
    })
}

/// What `GET /order` shows to the probes of the model.
fn order_json(pool: &Pool) -> Result<String, Error> {
    pool.with(|c| {
        let status: String = c
            .query_one("SELECT status FROM orders WHERE id = 1", &[])?
            .get(0);
        let charges: i64 = c.query_one("SELECT count(*) FROM charges", &[])?.get(0);
        Ok(format!("{{\"status\":\"{status}\",\"charges\":{charges}}}"))
    })
}

fn serve(stream: &mut TcpStream, pool: &Pool, fixed: bool) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        if header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    reader.read_exact(&mut vec![0; length])?;
    if path == "/charge-audit" {
        return charge_and_audit(stream, pool, fixed);
    }
    let (code, body) = match answer(pool, &path, fixed) {
        Ok(200) if path == "/order" => (200, order_json(pool).unwrap_or_default()),
        Ok(code) => (code, "{}".to_string()),
        Err(e) => {
            eprintln!("{path}: {e:?}");
            (500, "{}".to_string())
        }
    };
    respond(stream, code, &body)
}

fn respond(mut stream: &TcpStream, code: u16, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

/// Answers while the transaction is still open and goes on in it: six reads of an audit trail.
fn charge_and_audit(stream: &TcpStream, pool: &Pool, fixed: bool) -> std::io::Result<()> {
    let lock = if fixed { " FOR UPDATE" } else { "" };
    let done = pool.with(|c| {
        in_transaction(c, IsolationLevel::ReadCommitted, |tx| {
            let code = charge(tx, lock)?;
            let _ = respond(stream, code, "{}");
            for _ in 0..6 {
                tx.query("SELECT count(*) FROM charges", &[])?;
            }
            Ok(code)
        })
    });
    if let Err(e) = done {
        eprintln!("/charge-audit: {e:?}");
    }
    Ok(())
}

/// Serves until it is killed. Everything comes from the environment.
pub fn run() {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let pool = Arc::new(Pool {
        url: var("DATABASE_URL"),
        max: var("POOL").parse().unwrap_or(10),
        state: Mutex::default(),
        freed: Condvar::new(),
    });
    let fixed = var("FIXED") == "1";
    if var("TLS") == "1" {
        // What a driver with sslmode=require does: it asks, and leaves when the answer is no.
        let config: postgres::Config = pool.url.parse().unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", config.get_ports()[0])).unwrap();
        stream.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).unwrap();
        let mut answer = [0];
        stream.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"S", "the server does not offer TLS");
    }
    if !var("BOOT").is_empty() {
        boot(&pool.url, &var("BOOT"));
    }
    let every = |ms| Duration::from_millis(ms);
    match var("WORKER").as_str() {
        "1" => start_worker(pool.url.clone(), "outbox", every(3)),
        "outbox" => start_worker(pool.url.clone(), "outbox", every(100)),
        // It takes a connection of the requests each time.
        "pool" => {
            let pool = Arc::clone(&pool);
            pool.with(|c| c.query(STATUS, &[]).map(drop)).unwrap();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(every(100));
                    let _ = pool.with(|c| c.query(STATUS, &[]).map(drop));
                }
            });
        }
        "poll" => start_worker(pool.url.clone(), "poll", every(100)),
        "open" => start_worker(pool.url.clone(), "open", every(100)),
        _ => {}
    }
    let port: u16 = var("PORT").parse().expect("PORT");
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    for stream in listener.incoming().flatten() {
        let pool = Arc::clone(&pool);
        std::thread::spawn(move || {
            let mut stream = stream;
            let _ = serve(&mut stream, &pool, fixed);
        });
    }
}
