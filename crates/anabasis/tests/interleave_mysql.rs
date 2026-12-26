//! `interleave:` against a real MySQL, 5.7 or 8, activated as `live_mysql.rs` is.

#[path = "support/live_env.rs"]
mod live_env;

#[path = "support/ports.rs"]
mod ports;

#[path = "support/cli.rs"]
mod cli;

#[path = "support/mysql_service.rs"]
mod mysql_service;

use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use anabasis::cause::Cause;
use anabasis::config::DatabaseKind;
use anabasis::interleave::{BurstReport, PgProxy, Plan};
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder};
use serde_json::Value;

/// A database of its own, dropped at the end, and the proxy before it.
struct Db {
    admin: String,
    name: String,
    proxy: PgProxy,
    _alone: MutexGuard<'static, ()>,
}

impl Db {
    fn create(test: &str) -> Option<Self> {
        let (admin, alone) = live_env::require_mysql_admin_url("interleave_mysql")?;
        let port = Opts::from_url(&admin).unwrap().get_tcp_port();
        let db = Self {
            name: format!("t{}_{test}", std::process::id()),
            proxy: PgProxy::start_for(DatabaseKind::Mysql, "127.0.0.1", port, None).unwrap(),
            admin,
            _alone: alone,
        };
        let mut conn = db.direct();
        for sql in [
            format!("CREATE DATABASE {}", db.name),
            format!("USE {}", db.name),
            "CREATE TABLE wallet (id INT PRIMARY KEY, balance INT NOT NULL) ENGINE=InnoDB".into(),
            "INSERT INTO wallet VALUES (1, 0), (2, 0)".into(),
        ] {
            conn.query_drop(sql).unwrap();
        }
        Some(db)
    }

    /// A connection that does not go through the proxy.
    fn direct(&self) -> Conn {
        Conn::new(Opts::from_url(&self.admin).unwrap()).unwrap()
    }

    fn through_proxy(&self) -> Conn {
        let opts = OptsBuilder::from_opts(Opts::from_url(&self.admin).unwrap())
            .prefer_socket(false)
            .ip_or_hostname(Some("127.0.0.1"))
            .tcp_port(self.proxy.port())
            .read_timeout(Some(Duration::from_secs(20)))
            .db_name(Some(self.name.clone()));
        Conn::new(opts).unwrap()
    }

    fn balance(&self) -> i64 {
        let sql = format!("SELECT balance FROM {}.wallet WHERE id = 1", self.name);
        self.direct().query_first(sql).unwrap().unwrap()
    }

    /// Runs `work` as two requests, each on its own connection, in the order of `plan`. Without a
    /// plan the order is left to chance.
    fn race(&self, plan: Option<Plan>, work: Work) -> (Vec<Result<(), String>>, BurstReport) {
        let reset = format!("UPDATE {}.wallet SET balance = 0", self.name);
        self.direct().query_drop(reset).unwrap();
        self.race_kept(plan, work)
    }

    /// The same, with the rows as they are.
    fn race_kept(&self, plan: Option<Plan>, work: Work) -> (Vec<Result<(), String>>, BurstReport) {
        // As a pool does, before the requests come.
        self.race_on([self.through_proxy(), self.through_proxy()], plan, work)
    }

    fn race_on(
        &self,
        conns: [Conn; 2],
        plan: Option<Plan>,
        work: Work,
    ) -> (Vec<Result<(), String>>, BurstReport) {
        let burst = self.proxy.begin(2);
        std::thread::scope(|scope| {
            let requests: Vec<_> = (1..=2)
                .zip(conns)
                .map(|(k, mut conn)| {
                    let (burst, wait) = (&burst, plan.is_some());
                    scope.spawn(move || {
                        if wait {
                            burst.wait_launch(k);
                        }
                        let done = work(&mut conn).map_err(|e| e.to_string());
                        burst.finished(k);
                        done
                    })
                })
                .collect();
            let plan = plan.unwrap_or(Plan::Follow(Vec::new()));
            let report = burst.drive(plan, &self.admin);
            let answers = requests.into_iter().map(|r| r.join().unwrap());
            (answers.collect(), report)
        })
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self
            .direct()
            .query_drop(format!("DROP DATABASE IF EXISTS {}", self.name));
    }
}

type Work = fn(&mut Conn) -> mysql::Result<()>;

/// Adds one to what it read, without a lock.
fn read_and_write(conn: &mut Conn) -> mysql::Result<()> {
    let sql = "SELECT balance FROM wallet WHERE id = ?";
    let balance: Option<i64> = conn.exec_first(sql, (1,))?;
    let next = balance.unwrap_or_default() + 1;
    conn.exec_drop("UPDATE wallet SET balance = ? WHERE id = ?", (next, 1))
}

/// The same with a lock, which is correct.
fn lock_read_and_write(conn: &mut Conn) -> mysql::Result<()> {
    conn.query_drop("START TRANSACTION")?;
    let sql = "SELECT balance FROM wallet WHERE id = 1 FOR UPDATE";
    let balance: Option<i64> = conn.query_first(sql)?;
    let next = balance.unwrap_or_default() + 1;
    conn.exec_drop("UPDATE wallet SET balance = ? WHERE id = 1", (next,))?;
    conn.query_drop("COMMIT")
}

/// Many commands while the other request waits.
fn lock_and_work(conn: &mut Conn) -> mysql::Result<()> {
    conn.query_drop("START TRANSACTION")?;
    conn.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
    for _ in 0..20 {
        conn.query_drop("SELECT balance FROM wallet WHERE id = 2")?;
    }
    conn.query_drop("COMMIT")
}

fn named_lock(conn: &mut Conn) -> mysql::Result<()> {
    conn.query_drop("SELECT GET_LOCK('wallet', 10)")?;
    read_and_write(conn)?;
    conn.query_drop("SELECT RELEASE_LOCK('wallet')")
}

fn switch_at(position: usize) -> Plan {
    Plan::Switch {
        start: 1,
        switches: vec![(position, 2)],
    }
}

/// The same order gives the same answer every time.
#[test]
fn a_lost_update_is_found_by_its_order() {
    let Some(db) = Db::create("lost") else { return };
    for (order, balance) in [
        (vec![1, 2, 1, 2], 1),
        (vec![1, 2, 2, 1], 1),
        (vec![1, 1, 2, 2], 2),
    ] {
        for _ in 0..20 {
            let (answers, report) = db.race(Some(Plan::Follow(order.clone())), read_and_write);
            assert_eq!(answers, [Ok(()), Ok(())]);
            assert_eq!(report.uncontrolled, None);
            assert_eq!(report.order, order);
            assert_eq!(db.balance(), balance, "{order:?}");
        }
    }
}

/// A request that waits for a lock lets the other one go on, and nothing is lost.
#[test]
fn a_command_that_waits_for_a_lock_lets_the_other_request_go() {
    let Some(db) = Db::create("wait") else { return };
    let mut times = Vec::new();
    for _ in 0..20 {
        let started = Instant::now();
        let (answers, report) = db.race(Some(switch_at(1)), lock_read_and_write);
        times.push(started.elapsed().as_millis());
        assert_eq!(answers, [Ok(()), Ok(())]);
        assert_eq!(report.uncontrolled, None, "{report:?}");
        assert_eq!(report.lock_waits, 1, "{report:?}");
        assert_eq!(report.order, [1, 2, 1, 1, 2, 2], "{report:?}");
        assert_eq!(db.balance(), 2);
    }
    times.sort_unstable();
    println!(
        "a burst with a lock: median {} ms, longest {} ms",
        times[10], times[19]
    );
}

/// The limit for a request that is held is of 1.5 s, and asking about locks may not use it up.
#[test]
fn a_long_transaction_with_someone_waiting_is_controlled() {
    let Some(db) = Db::create("long") else { return };
    let started = Instant::now();
    let (answers, report) = db.race(Some(switch_at(1)), lock_and_work);
    println!(
        "a long burst with a lock: {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(report.uncontrolled, None, "{report:?}");
    assert_eq!(report.lock_waits, 1, "{report:?}");
    assert_eq!(db.balance(), 2);
}

/// An `ALTER TABLE` waits for whoever read the table, and that is no lock of InnoDB.
#[test]
fn a_wait_for_the_definition_of_a_table_is_not_controlled() {
    let Some(db) = Db::create("ddl") else { return };
    let (answers, report) = db.race(Some(switch_at(1)), |conn| {
        conn.query_drop("START TRANSACTION")?;
        conn.query_drop("SELECT balance FROM wallet")?;
        conn.query_drop("ALTER TABLE wallet COMMENT = 'x'")
    });
    assert_eq!(
        answers.iter().filter(|a| a.is_ok()).count(),
        2,
        "{answers:?}"
    );
    let why = report.uncontrolled.expect("not controlled");
    assert!(why.contains("Waiting for table metadata lock"), "{why}");
    assert_eq!(report.cause, Some(Cause::Spec));
}

/// The server names the wrong connection for a wait when the row moves to make room.
#[test]
fn a_row_that_grows_while_somebody_waits_changes_nothing() {
    let Some(db) = Db::create("grows") else {
        return;
    };
    let table = format!(
        "CREATE TABLE {}.note (id INT PRIMARY KEY, text VARCHAR(200)) ENGINE=InnoDB",
        db.name
    );
    db.direct().query_drop(table).unwrap();
    db.direct()
        .query_drop(format!("INSERT INTO {}.note VALUES (1, 'a')", db.name))
        .unwrap();
    let (answers, report) = db.race(Some(switch_at(1)), |conn| {
        conn.query_drop("START TRANSACTION")?;
        conn.query_drop("SELECT text FROM note WHERE id = 1 FOR UPDATE")?;
        conn.query_drop("UPDATE note SET text = CONCAT(text, REPEAT('b', 50)) WHERE id = 1")?;
        conn.query_drop("SELECT 1")?;
        conn.query_drop("COMMIT")
    });
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!((report.uncontrolled, report.lock_waits), (None, 1));
    assert_eq!(report.order, [1, 2, 1, 1, 1, 2, 2, 2]);
}

/// The status tells the last deadlock in the words of a wait, for as long as the server runs.
#[test]
fn the_last_deadlock_is_not_a_wait_of_now() {
    let Some(db) = Db::create("deadlock") else {
        return;
    };
    let (answers, _) = db.race(Some(switch_at(2)), |conn| {
        let first: Option<i64> = conn.query_first("SELECT GET_LOCK('first', 0)")?;
        let rows = if first == Some(1) { [1, 2] } else { [2, 1] };
        conn.query_drop("START TRANSACTION")?;
        for id in rows {
            conn.query_drop(format!("UPDATE wallet SET balance = 1 WHERE id = {id}"))?;
        }
        conn.query_drop("COMMIT")
    });
    assert_eq!(
        answers.iter().filter(|a| a.is_err()).count(),
        1,
        "{answers:?}"
    );
    let status: Option<(String, String, String)> = db
        .direct()
        .query_first("SHOW ENGINE INNODB STATUS")
        .unwrap();
    assert!(status.unwrap().2.contains("LATEST DETECTED DEADLOCK"));
    let order = vec![1, 2, 1, 2];
    let (_, report) = db.race(Some(Plan::Follow(order.clone())), read_and_write);
    assert_eq!((report.uncontrolled, report.lock_waits), (None, 0));
    assert_eq!(report.order, order);
}

/// Puts the setting of the server back, also when the test fails.
struct Setting(Conn, String);

impl Setting {
    fn set(db: &Db, name: &str, value: &str) -> Self {
        let mut conn = db.direct();
        let sql = format!("SELECT CAST(@@GLOBAL.{name} AS CHAR)");
        let was: Option<String> = conn.query_first(sql).unwrap();
        conn.query_drop(format!("SET GLOBAL {name} = {value}"))
            .unwrap();
        Self(conn, format!("SET GLOBAL {name} = {}", was.unwrap()))
    }
}

impl Drop for Setting {
    fn drop(&mut self) {
        let _ = self.0.query_drop(&self.1);
    }
}

/// The status of InnoDB is cut past 1 MB, so nothing may depend on it.
#[test]
fn a_transaction_with_many_locks_changes_nothing() {
    let Some(db) = Db::create("many") else { return };
    let mut big = db.direct();
    for sql in [
        format!("USE {}", db.name),
        "CREATE TABLE big (id INT AUTO_INCREMENT PRIMARY KEY, a INT) ENGINE=InnoDB".into(),
        "INSERT INTO big (a) VALUES (1)".into(),
    ] {
        big.query_drop(sql).unwrap();
    }
    for _ in 0..14 {
        big.query_drop("INSERT INTO big (a) SELECT a FROM big")
            .unwrap();
    }
    big.query_drop("BEGIN").unwrap();
    big.query_drop("SELECT COUNT(*) FROM big FOR UPDATE")
        .unwrap();
    let _whole = Setting::set(&db, "innodb_status_output_locks", "1");
    let (answers, report) = db.race(Some(switch_at(1)), lock_read_and_write);
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!((report.uncontrolled, report.lock_waits), (None, 1));
}

/// The server tells less of a transaction that only read, whether it waits or is waited for.
#[test]
fn a_reader_that_takes_a_lock_is_followed_too() {
    let Some(db) = Db::create("reader") else {
        return;
    };
    // The second one reads with a lock while the first one has written.
    let (answers, report) = db.race(Some(switch_at(2)), |conn| {
        conn.query_drop("START TRANSACTION")?;
        let first: Option<i64> = conn.query_first("SELECT GET_LOCK('writer', 0)")?;
        if first == Some(1) {
            conn.query_drop("UPDATE wallet SET balance = 7 WHERE id = 1")?;
        } else {
            conn.query_drop("SELECT balance FROM wallet WHERE id = 1 LOCK IN SHARE MODE")?;
        }
        conn.query_drop("COMMIT")
    });
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(
        (&report.uncontrolled, report.lock_waits),
        (&None, 1),
        "{report:?}"
    );
    // The first one has read with a lock when the second one writes.
    let (answers, report) = db.race(Some(switch_at(2)), |conn| {
        conn.query_drop("START TRANSACTION")?;
        let first: Option<i64> = conn.query_first("SELECT GET_LOCK('reader', 0)")?;
        if first == Some(1) {
            conn.query_drop("SELECT balance FROM wallet WHERE id = 1 LOCK IN SHARE MODE")?;
        } else {
            conn.query_drop("UPDATE wallet SET balance = 7 WHERE id = 1")?;
        }
        conn.query_drop("COMMIT")
    });
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(
        (&report.uncontrolled, report.lock_waits),
        (&None, 1),
        "{report:?}"
    );
}

/// The same transaction waits for somebody else, and then for the other request, in the same page.
#[test]
fn a_second_wait_is_not_taken_for_the_first_one() {
    let Some(db) = Db::create("second") else {
        return;
    };
    let mut other = db.direct();
    let hold = format!("UPDATE {}.wallet SET balance = 3 WHERE id = 2", db.name);
    let other = std::thread::scope(|scope| {
        other.query_drop("BEGIN").unwrap();
        other.query_drop(hold).unwrap();
        let other = scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            other.query_drop("COMMIT").unwrap();
        });
        // Request 1 locks row 1. Request 2 waits for row 2, of somebody else, and then for row 1.
        let raced = db.race_kept(Some(switch_at(2)), |conn| {
            conn.query_drop("START TRANSACTION")?;
            let first: Option<i64> = conn.query_first("SELECT GET_LOCK('second', 0)")?;
            if first != Some(1) {
                conn.query_drop("UPDATE wallet SET balance = 5 WHERE id = 2")?;
            }
            conn.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
            conn.query_drop("COMMIT")
        });
        other.join().unwrap();
        raced
    });
    let (answers, report) = other;
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(
        (&report.uncontrolled, report.lock_waits),
        (&None, 1),
        "{report:?}"
    );
}

/// Nobody has the connection of a transaction that was prepared and left.
#[test]
fn a_lock_of_no_connection_is_waited_for() {
    let Some(db) = Db::create("xa") else { return };
    let name = format!("'{}'", db.name);
    let mut other = db.direct();
    for sql in [
        format!("XA START {name}"),
        format!("UPDATE {}.wallet SET balance = 3 WHERE id = 1", db.name),
        format!("XA END {name}"),
        format!("XA PREPARE {name}"),
    ] {
        other.query_drop(sql).unwrap();
    }
    drop(other);
    let mut later = db.direct();
    let later = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        later.query_drop(format!("XA COMMIT {name}")).unwrap();
    });
    let (answers, report) = db.race_kept(Some(Plan::Follow(vec![1, 1, 2, 2])), |conn| {
        conn.query_drop("START TRANSACTION")?;
        conn.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
        conn.query_drop("COMMIT")
    });
    later.join().unwrap();
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(
        (&report.uncontrolled, report.lock_waits),
        (&None, 0),
        "{report:?}"
    );
    assert_eq!(db.balance(), 5);
}

/// The run says what is missing before a service starts.
#[test]
fn an_administrator_that_may_not_see_the_locks_is_told() {
    let Some(db) = Db::create("limited") else {
        return;
    };
    let mut conn = db.direct();
    let is_old = conn.server_version() < (8, 0, 0);
    let name = format!("{}_admin", db.name);
    let port = Opts::from_url(&db.admin).unwrap().get_tcp_port();
    conn.query_drop(format!(
        "CREATE USER '{name}'@'%' IDENTIFIED BY 'verify-admin'"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let at = |file: &str| dir.path().join(file);
    let config = format!(
        "version: 2
services:
  api: {{ start: 'touch started; sleep 9', port: {}, healthcheck: {{ path: /health }} }}
database:
  kind: mysql
  url: '{}/{}'
  admin_url: 'mysql://{name}:verify-admin@127.0.0.1:{port}'
",
        ports::free_port(),
        db.admin,
        db.name,
    );
    std::fs::write(at("anabasis.yaml"), config).unwrap();
    let spec = "id: race
title: Two requests at once
source: interleave corpus
steps:
  - type: http_concurrent
    name: both
    interleave: { schedules: 2 }
    requests: [{ service: api, method: POST, path: /a }, { service: api, method: POST, path: /b }]
    expect: { status: 200 }
";
    std::fs::write(at("race.yaml"), spec).unwrap();
    let run = || {
        let race = at("race.yaml");
        cli::run_cli(&at("anabasis.yaml"), &["run", race.to_str().unwrap()])
    };
    let mut lacks = vec!["needs PROCESS"];
    if !is_old {
        lacks.push("needs SELECT on performance_schema");
    }
    for what in lacks {
        let (exit, _, json, log) = run();
        assert_eq!(exit, 2, "{json} {log}");
        assert_eq!(json["cause"], "spec", "{json}");
        let summary = json["summary"].as_str().unwrap_or_default();
        assert!(summary.contains(what), "{summary}");
        assert!(!at("started").exists());
        conn.query_drop(format!("GRANT PROCESS ON *.* TO '{name}'@'%'"))
            .unwrap();
    }
    conn.query_drop(format!("DROP USER '{name}'@'%'")).unwrap();
}

/// A lock of somebody else that is over soon is no reason to let the other request go.
#[test]
fn a_short_lock_of_somebody_else_is_waited_for() {
    let Some(db) = Db::create("short") else {
        return;
    };
    for _ in 0..10 {
        let mut other = db.direct();
        let hold = format!("BEGIN; UPDATE {}.wallet SET balance = 0", db.name);
        other.query_drop(hold).unwrap();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            other.query_drop("COMMIT").unwrap();
        });
        let conns = [db.through_proxy(), db.through_proxy()];
        let (answers, report) =
            db.race_on(conns, Some(Plan::Follow(vec![1, 1, 1, 2, 2, 2])), |c| {
                c.query_drop("START TRANSACTION")?;
                c.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
                c.query_drop("SELECT 1")?;
                c.query_drop("COMMIT")
            });
        other.join().unwrap();
        assert_eq!(answers, [Ok(()), Ok(())]);
        assert_eq!((report.uncontrolled, report.lock_waits), (None, 0));
        assert_eq!(report.order, [1, 1, 1, 2, 2, 2]);
    }
}

/// They commit or read without saying so, and none may go before its turn.
#[test]
fn a_command_that_commits_by_itself_is_held() {
    let Some(db) = Db::create("commits") else {
        return;
    };
    let (answers, report) = db.race(Some(switch_at(100)), |conn| {
        // What does not count for the order: SET, and BEGIN with nothing open.
        conn.query_drop("SET @n = 1")?;
        conn.query_drop("BEGIN")?;
        conn.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
        conn.query_drop("BEGIN")?;
        conn.query_drop("SET @n = (SELECT balance FROM wallet WHERE id = 1)")?;
        conn.query_drop("ROLLBACK")?;
        conn.query_drop("CREATE TABLE IF NOT EXISTS log (id INT)")?;
        conn.query_drop("SET autocommit = 0")?;
        conn.query_drop("UPDATE wallet SET balance = balance + 1 WHERE id = 1")?;
        conn.query_drop("SET autocommit = 1")
    });
    assert_eq!(answers, [Ok(()), Ok(())]);
    assert_eq!(report.uncontrolled, None);
    assert_eq!(report.before_answer, [7, 7], "{report:?}");
    assert_eq!(db.balance(), 4);
}

/// Then 5.7 never says who has a lock. Nobody waiting is another matter, which it always says.
#[test]
fn a_program_that_reads_the_locks_all_the_time_is_told() {
    let Some(db) = Db::create("noise") else {
        return;
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    let mut noisy = db.direct();
    let is_old = noisy.server_version() < (8, 0, 0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let sql = "SELECT COUNT(*) FROM information_schema.INNODB_TRX";
                let _: Option<u64> = noisy.query_first(sql).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let ends = Ends(&done);
        let (_, free) = db.race(Some(Plan::Follow(vec![1, 2, 1, 2])), read_and_write);
        let (answers, locked) = db.race(Some(switch_at(1)), lock_read_and_write);
        drop(ends);
        assert_eq!(free.uncontrolled, None);
        assert_eq!(answers, [Ok(()), Ok(())]);
        if is_old {
            let why = locked.uncontrolled.expect("not controlled");
            assert!(why.contains("INNODB_TRX all the time"), "{why}");
            assert_eq!(locked.cause, Some(Cause::Environment));
        } else {
            assert_eq!(locked.uncontrolled, None);
        }
    });
}

/// Ends the other thread also when the test fails.
struct Ends<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Who has it is not told, so the order is not controlled, and that is never green.
#[test]
fn a_wait_for_a_named_lock_is_not_controlled() {
    let Some(db) = Db::create("named") else {
        return;
    };
    let (answers, report) = db.race(Some(switch_at(1)), named_lock);
    assert_eq!(answers, [Ok(()), Ok(())]);
    let why = report.uncontrolled.expect("not controlled");
    assert!(
        why.contains("GET_LOCK") && why.contains("'User lock'"),
        "{why}"
    );
    assert_eq!(report.cause, Some(Cause::Spec));
}

/// Without a burst: whatever a driver may use.
#[test]
fn the_proxy_carries_the_whole_protocol() {
    let Some(db) = Db::create("protocol") else {
        return;
    };
    let mut conn = db.through_proxy();
    let mut direct = db.direct();
    direct.query_drop(format!("USE {}", db.name)).unwrap();
    let there: Option<u32> = conn.query_first("SELECT CONNECTION_ID()").unwrap();
    assert_eq!(there, Some(conn.connection_id()));

    // A prepared statement used twice, and closed.
    let statement = conn
        .prep("SELECT ? + 1, id FROM wallet ORDER BY id")
        .unwrap();
    for n in [1, 41] {
        let rows: Vec<(i64, i64)> = conn.exec(&statement, (n,)).unwrap();
        assert_eq!(rows, [(n + 1, 1), (n + 1, 2)]);
    }
    conn.close(statement).unwrap();

    // Several commands at once, an error in the middle, and the same connection after it.
    let count = |conn: &mut Conn, sql: &str| -> mysql::Result<Vec<usize>> {
        let mut result = conn.query_iter(sql)?;
        let mut counts = Vec::new();
        while let Some(set) = result.iter() {
            let rows: Result<Vec<_>, _> = set.collect();
            counts.push(rows?.len());
        }
        Ok(counts)
    };
    let sql = "SELECT id FROM wallet; UPDATE wallet SET balance = 5; SELECT 1";
    assert_eq!(count(&mut conn, sql).unwrap(), [2, 0, 1]);
    assert!(count(&mut conn, "SELECT 1; SELECT nothing").is_err());
    direct
        .query_drop("CREATE PROCEDURE p() BEGIN SELECT id FROM wallet; SELECT 7; END")
        .unwrap();
    assert_eq!(count(&mut conn, "CALL p()").unwrap(), [2, 1, 0]);

    // An answer larger than any buffer, and a command that is as large.
    let big: Option<String> = conn.query_first("SELECT REPEAT('x', 3000000)").unwrap();
    let big = big.unwrap();
    assert_eq!(big.len(), 3_000_000);
    let len: Option<usize> = conn.exec_first("SELECT LENGTH(?)", (big,)).unwrap();
    assert_eq!(len, Some(3_000_000));

    // A new session on the same connection takes the transaction back.
    conn.query_drop("START TRANSACTION; UPDATE wallet SET balance = 9")
        .unwrap();
    conn.reset().unwrap();
    conn.query_drop(format!("USE {}", db.name)).unwrap();
    assert_eq!(db.balance(), 5);

    // Nothing to give and nothing to take, another session, and a file of the client.
    conn.exec_drop("DO 1", ()).unwrap();
    conn.change_user(mysql::ChangeUserOpts::default()).unwrap();
    conn.query_drop(format!("USE {}", db.name)).unwrap();
    let _allowed = Setting::set(&db, "local_infile", "1");
    direct.query_drop("CREATE TABLE sent (line TEXT)").unwrap();
    conn.set_local_infile_handler(Some(mysql::LocalInfileHandler::new(|_, to| {
        use std::io::Write;
        (0..200_000).try_for_each(|n| writeln!(to, "line {n}"))
    })));
    conn.query_drop("LOAD DATA LOCAL INFILE 'any' INTO TABLE sent")
        .unwrap();
    let sent: Option<u64> = conn.query_first("SELECT COUNT(*) FROM sent").unwrap();
    assert_eq!(sent, Some(200_000));

    // Longer than one packet, both ways.
    let _longer = Setting::set(&db, "max_allowed_packet", "67108864");
    let mut long = db.through_proxy();
    let text = "x".repeat(20_000_000);
    let back: Option<String> = long.exec_first("SELECT ?", (&text,)).unwrap();
    assert!(back.as_ref() == Some(&text));
    let len: Option<usize> = long
        .query_first(format!("SELECT LENGTH('{text}')"))
        .unwrap();
    assert_eq!(len, Some(text.len()));

    // The client is told at once when the database closes the connection.
    let mut other = db.through_proxy();
    direct
        .query_drop(format!("KILL {}", other.connection_id()))
        .unwrap();
    assert!(other.query_drop("SELECT 1").is_err());
    let wrong = OptsBuilder::from_opts(Opts::from_url(&db.admin).unwrap())
        .prefer_socket(false)
        .tcp_port(db.proxy.port())
        .pass(Some("wrong"));
    let why = Conn::new(wrong).unwrap_err().to_string();
    assert!(why.contains("Access denied"), "{why}");
}

/// Not a test: the process that `services.api.start` runs.
#[test]
#[ignore = "the service the other tests start"]
fn service_process() {
    mysql_service::run();
}

/// A project whose service has the address of the database in parts, and whose runs each get the
/// database as the template has it.
struct Project {
    db: Db,
    dir: tempfile::TempDir,
    api: u16,
}

struct Ran {
    exit: i32,
    json: Value,
    log: String,
}

const THROUGH_PROXY: &str = "{{interleave.port}}";

impl Project {
    fn new(test: &str) -> Option<Self> {
        let db = Db::create(test)?;
        let mut conn = db.direct();
        let name = &db.name;
        conn.query_drop(format!("CREATE DATABASE {name}_clean"))
            .unwrap();
        conn.query_drop(format!("USE {name}_clean")).unwrap();
        for sql in mysql_service::SCHEMA
            .split(';')
            .filter(|s| !s.trim().is_empty())
        {
            conn.query_drop(sql).unwrap();
        }
        let project = Self {
            db,
            dir: tempfile::tempdir().unwrap(),
            api: ports::free_port(),
        };
        Some(project)
    }

    /// Runs two requests at once with this `interleave`.
    fn run(&self, race: &Race, fixed: bool, db_port: &str, interleave: &str) -> Ran {
        self.run_with(race, fixed, db_port, interleave, "")
    }

    fn run_with(
        &self,
        race: &Race,
        fixed: bool,
        db_port: &str,
        interleave: &str,
        lifecycle: &str,
    ) -> Ran {
        let Self { db, dir, api } = self;
        let exe = std::env::current_exe().unwrap();
        let port = Opts::from_url(&db.admin).unwrap().get_tcp_port();
        let (exe, name) = (exe.display(), &db.name);
        let config = format!(
            "version: 2
services:
  api:
    start: '{exe} service_process --exact --ignored --nocapture'
    port: {api}
    healthcheck: {{ path: /health, interval_ms: 20 }}
    env:
      DB_HOST: 127.0.0.1
      DB_PORT: '{db_port}'
      DB_NAME: {name}
      DB_USER: {name}
      DB_PASSWORD: verify-role
      FIXED: '{}'
database:
  kind: mysql
  port: {port}
  database: {name}
  template: {name}_clean
  admin_url: '{}'
  role: {{ name: {name}, password: verify-role }}
lifecycle: {{ template: 'true'{lifecycle} }}
",
            u8::from(fixed),
            db.admin,
        );
        let spec = format!(
            "id: race
title: Two requests at once
source: interleave corpus
steps:
  - type: http_concurrent
    name: both
{interleave}    requests:
      - {{ service: api, method: POST, path: {} }}
      - {{ service: api, method: POST, path: {} }}
    expect: {{ status: {{ one_of: {} }} }}
  - type: sql
    name: invariant
    query: \"{}\"
    expect: [{{ path: 0.ok, equals: 1 }}]
",
            race.paths[0], race.paths[1], race.statuses, race.invariant,
        );
        let at = |file: &str| dir.path().join(file);
        std::fs::write(at("anabasis.yaml"), config).unwrap();
        std::fs::write(at("race.yaml"), spec).unwrap();
        let race = at("race.yaml");
        let args = ["run", race.to_str().unwrap()];
        let (exit, out, json, err) = cli::run_cli(&at("anabasis.yaml"), &args);
        let log = format!("{out}{err}");
        Ran { exit, json, log }
    }

    fn search(&self, race: &Race, fixed: bool, schedules: usize) -> Ran {
        let interleave = format!("    interleave: {{ schedules: {schedules} }}\n");
        self.run(race, fixed, THROUGH_PROXY, &interleave)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let name = &self.db.name;
        let mut conn = self.db.direct();
        let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS {name}_clean"));
        let _ = conn.query_drop(format!("DROP USER IF EXISTS '{name}'@'%'"));
    }
}

impl Ran {
    fn expect(&self, exit: i32, what: &str) {
        assert_eq!(self.exit, exit, "{what}\n{}", self.log);
    }

    fn burst(&self) -> &Value {
        &self.json["interleave"]["bursts"][0]
    }
}

/// Two requests, and what has to be true after them whatever their order.
struct Race {
    paths: [&'static str; 2],
    statuses: &'static str,
    invariant: &'static str,
}

const CHARGE: Race = Race {
    paths: ["/charge", "/charge"],
    statuses: "[201, 409]",
    invariant: "SELECT COUNT(*) <= 1 AS ok FROM charges",
};
const RACES: [Race; 5] = [
    Race {
        paths: ["/charge", "/late/charge"],
        ..CHARGE
    },
    Race {
        paths: ["/deposit", "/late/deposit"],
        statuses: "[201]",
        invariant: "SELECT balance = 20 AS ok FROM accounts WHERE id = 1",
    },
    Race {
        paths: ["/leave/1", "/late/leave/2"],
        statuses: "[201, 409]",
        invariant: "SELECT COUNT(*) >= 1 AS ok FROM doctors WHERE on_call",
    },
    // A cancelled order that was charged.
    Race {
        paths: ["/cancel", "/late/charge"],
        statuses: "[201, 409]",
        invariant: "SELECT COUNT(*) = 0 AS ok FROM charges JOIN orders ON orders.id = order_id WHERE status <> 'paid'",
    },
    // The database ends a deadlock with an error, which the service answers with a 500.
    Race {
        paths: ["/transfer/1/2", "/late/transfer/2/1"],
        statuses: "[201]",
        invariant: "SELECT SUM(balance) = 0 AS ok FROM accounts",
    },
];

/// Every race is found and repeated, and no correct version raises an alarm.
fn corpus(rounds: usize) {
    let Some(project) = Project::new("corpus") else {
        return;
    };
    for race in &RACES {
        for round in 0..rounds {
            let what = format!("{:?} with the bug, round {round}", race.paths);
            let started = Instant::now();
            let found = project.search(race, false, 8);
            let took = started.elapsed();
            found.expect(1, &what);
            assert_eq!(found.burst()["uncontrolled"], Value::Null, "{}", found.log);
            assert_eq!(found.json["cause"], "product", "{}", found.log);

            let order = format!("    interleave: {{ order: {} }}\n", found.burst()["order"]);
            let again = project.run(race, false, THROUGH_PROXY, &order);
            again.expect(1, &format!("{what}, repeated"));
            assert_eq!(
                again.burst()["order"],
                found.burst()["order"],
                "{}",
                again.log
            );

            let what = format!("{:?} fixed, round {round}", race.paths);
            let repeated = project.run(race, true, THROUGH_PROXY, &order);
            repeated.expect(0, &format!("{what}, repeated"));
            let started = Instant::now();
            let searched = project.search(race, true, 8);
            searched.expect(0, &what);
            assert_eq!(searched.json["interleave"]["schedules"], 8);
            println!(
                "SEARCH {:?} found in {} ms after {} schedules, and 8 schedules of the fixed one in {} ms",
                race.paths,
                took.as_millis(),
                found.json["interleave"]["schedules"],
                started.elapsed().as_millis()
            );
        }
    }
}

#[test]
fn planted_races_are_found_and_correct_versions_pass() {
    corpus(1);
}

/// `cargo test --test interleave_mysql -- --ignored twenty`.
#[test]
#[ignore = "the corpus 20 times over"]
fn planted_races_are_found_twenty_times_out_of_twenty() {
    corpus(20);
}

/// How often the same races show up by chance.
#[test]
#[ignore = "a measurement, not a check"]
fn rate_by_chance() {
    let Some(project) = Project::new("chance") else {
        return;
    };
    for race in &RACES {
        let runs = (0..20).map(|_| project.run(race, false, THROUGH_PROXY, "").exit);
        let hits = runs.filter(|exit| *exit == 1).count();
        println!("SEARCH {:?} by chance: {hits} of 20", race.paths);
    }
}

/// How often the defect of 5.7 ends a search, when the services stay and connect again each time.
#[test]
#[ignore = "a measurement, not a check"]
fn rate_of_kept_connections() {
    let Some(project) = Project::new("rate") else {
        return;
    };
    let (mut kept, mut other, mut reused, total) = (0, 0, 0, 100);
    let started = Instant::now();
    for k in 0..total {
        let race = &RACES[k % RACES.len()];
        let interleave = "    interleave: { schedules: 8 }\n";
        let keep = ", reuse_environment: true";
        let out = project.run_with(race, true, THROUGH_PROXY, interleave, keep);
        reused += usize::from(out.json["reused_environment"] == true);
        if out.log.contains("MySQL 5.7 has this defect") {
            kept += 1;
            println!("SEARCH kept: {}", out.json["summary"]);
        } else if out.exit != 0 {
            other += 1;
            println!("SEARCH other: {}", out.json["summary"]);
        }
    }
    println!(
        "SEARCH {total} searches of 8, {reused} on kept services, {} ms each: {kept} ended by the defect, {other} by anything else",
        started.elapsed().as_millis() / total as u128
    );
}

/// The service got the port of the database, so nothing would be ordered. That is never green.
#[test]
fn a_service_that_goes_around_the_proxy_is_told_which_port_to_use() {
    let Some(project) = Project::new("around") else {
        return;
    };
    let schedules = "    interleave: { schedules: 8 }\n";
    let out = project.run(&CHARGE, true, "{{database.port}}", schedules);
    out.expect(2, "around the proxy");
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
    let summary = out.json["summary"].as_str().unwrap_or_default();
    assert!(summary.contains("controlled"), "{summary}");
    assert!(summary.contains("{{interleave.port}}"), "{summary}");
}

/// Neither version says who has it, so what comes out is not a green.
#[test]
fn a_named_lock_is_never_a_green() {
    let Some(project) = Project::new("other") else {
        return;
    };
    let paths = ["/charge-named", "/charge-named"];
    let out = project.search(&Race { paths, ..CHARGE }, true, 8);
    out.expect(2, "a named lock");
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
    let why = out.burst()["uncontrolled"].as_str().unwrap_or_default();
    assert!(why.contains("User lock"), "{}", out.log);
}
