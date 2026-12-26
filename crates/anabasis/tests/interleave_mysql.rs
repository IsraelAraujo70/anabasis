//! `interleave:` against a real MySQL, 5.7 or 8, activated as `live_mysql.rs` is.

#[path = "support/live_env.rs"]
mod live_env;

use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use anabasis::cause::Cause;
use anabasis::config::DatabaseKind;
use anabasis::interleave::{BurstReport, PgProxy, Plan};
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder};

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
            proxy: PgProxy::start_for(DatabaseKind::Mysql, "127.0.0.1", port).unwrap(),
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
