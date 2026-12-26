//! MySQL against a real server, 5.7 or 8: the clean database of each run, and what an old one has.
//! `ANABASIS_TEST_MYSQL_ADMIN_URL=mysql://root:password@127.0.0.1:3306` turns these on.

#[path = "support/cli.rs"]
mod cli;
#[path = "support/live_env.rs"]
mod live_env;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anabasis::cause::Cause;
use anabasis::config::ProjectConfig;
use anabasis::lifecycle::{SlotContext, Workbench};
use anabasis::runner::{self, Outcome, RunResult, RunTarget};
use anabasis::spec::ReproductionSpec;
use mysql::prelude::Queryable;
use mysql::{Conn, Opts};
use serde_json::{Value, json};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// What two decades leave in a database.
const OLD_SHOP: &str = r"
CREATE TABLE customer (
  id INT(11) NOT NULL AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(60) CHARACTER SET latin1 NOT NULL,
  note VARCHAR(60) CHARACTER SET utf8mb4 NOT NULL DEFAULT '',
  city VARCHAR(60) CHARACTER SET utf8mb3 NOT NULL DEFAULT 'São Tomé',
  active INT(1) NOT NULL DEFAULT 1,
  born DATE NOT NULL DEFAULT '0000-00-00',
  left_at DATETIME NOT NULL DEFAULT '0000-00-00 00:00:00',
  flags BIT(3) NOT NULL DEFAULT b'101',
  photo BLOB
) ENGINE=InnoDB DEFAULT CHARSET=latin1;
CREATE TABLE sale (
  id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
  customer_id INT NOT NULL,
  total DECIMAL(16,2) NOT NULL,
  tax DECIMAL(16,2) GENERATED ALWAYS AS (total * 0.1) STORED,
  made_at DATETIME(3) NULL,
  KEY by_customer (customer_id),
  CONSTRAINT sale_customer FOREIGN KEY (customer_id) REFERENCES customer (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
CREATE TABLE import_line (code VARCHAR(10), amount DECIMAL(10,2)) ENGINE=InnoDB DEFAULT CHARSET=latin1;
CREATE TABLE audit (what VARCHAR(40) NOT NULL) ENGINE=MyISAM DEFAULT CHARSET=latin1;
CREATE VIEW a_total AS SELECT customer_id, total FROM sale;
";

/// The views are made in an order that the names do not follow.
const PROGRAMS: [&str; 5] = [
    "CREATE FUNCTION with_tax(n DECIMAL(16,2)) RETURNS DECIMAL(16,2) DETERMINISTIC RETURN n * 1.1",
    "CREATE PROCEDURE note_it(IN t VARCHAR(40)) BEGIN INSERT INTO audit VALUES (t); INSERT INTO audit VALUES (CONCAT(t, ';')); END",
    "CREATE TRIGGER sale_made AFTER INSERT ON sale FOR EACH ROW BEGIN INSERT INTO audit VALUES (CONCAT('sale ', NEW.id)); END",
    "CREATE FUNCTION noted() RETURNS INT BEGIN INSERT INTO audit VALUES ('noted'); RETURN 1; END",
    "CREATE TRIGGER sale_gone AFTER DELETE ON sale FOR EACH ROW INSERT INTO audit VALUES ('gone')",
];

const ROWS: &str = r"
INSERT INTO customer (id, name, note, active, born, left_at, photo) VALUES
  (3, 'José Conceição', 'café ☕ 🎉', 1, '0000-00-00', '0000-00-00 00:00:00', x'00FF10'),
  (4, 'Ana', '', 0, '1980-02-29', '2020-01-02 03:04:05', NULL);
INSERT INTO sale (customer_id, total, made_at) VALUES (3, 99999999999999.99, '2024-05-06 07:08:09.120'), (3, 0.10, NULL);
INSERT INTO import_line VALUES ('A', 1.10), ('A', 1.10), (NULL, 2.20);
ALTER TABLE sale AUTO_INCREMENT = 50;
";

struct Server {
    admin: String,
    port: u16,
    _alone: std::sync::MutexGuard<'static, ()>,
}

fn server() -> Option<Server> {
    let (admin, alone) = live_env::require_mysql_admin_url("live_mysql")?;
    let port = Opts::from_url(&admin).unwrap().get_tcp_port();
    Some(Server {
        admin,
        port,
        _alone: alone,
    })
}

/// A database of one test, its template and its role. All of it goes when the test ends.
struct Shop {
    admin: String,
    name: String,
    dir: tempfile::TempDir,
    bench: Workbench,
    ctx: SlotContext,
}

impl Drop for Shop {
    fn drop(&mut self) {
        let mut conn = self.conn();
        let Self { name, .. } = self;
        for sql in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("DROP DATABASE IF EXISTS {name}_clean"),
            format!("DROP USER IF EXISTS '{name}_qa'@'%'"),
        ] {
            let _ = conn.query_drop(sql);
        }
    }
}

impl Shop {
    fn new(server: &Server, test: &str, sql: &[&str]) -> Self {
        let name = format!("t{}_{test}", std::process::id());
        let yaml = format!(
            r#"
services: {{ api: {{ url: "http://127.0.0.1:19090" }} }}
lifecycle: {{ up: "true" }}
database:
  kind: mysql
  port: {}
  database: {name}
  template: {name}_clean
  admin_url: "{}"
  role: {{ name: {name}_qa, password: "verify-p@ss'w\\rd" }}
"#,
            server.port, server.admin
        );
        let config = ProjectConfig::parse_str(&yaml).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("anabasis.yaml"), yaml).unwrap();
        let root = dir.path().to_path_buf();
        let ctx = SlotContext::new(&config, 0, SHA, root.join("work"), root.clone()).unwrap();
        let bench = Workbench::from_config(config, root, None, None, None).unwrap();
        let shop = Self {
            admin: server.admin.clone(),
            name,
            dir,
            bench,
            ctx,
        };
        let mut conn = shop.conn();
        conn.query_drop(format!("DROP DATABASE IF EXISTS {}", shop.name))
            .unwrap();
        conn.query_drop(format!(
            "CREATE DATABASE {} CHARACTER SET latin1",
            shop.name
        ))
        .unwrap();
        let mut conn = shop.conn_to(&shop.name);
        for sql in sql {
            all(&mut conn, sql);
        }
        shop
    }

    fn conn(&self) -> Conn {
        let mut conn = Conn::new(Opts::from_url(&self.admin).unwrap()).unwrap();
        conn.query_drop("SET NAMES utf8mb4, SESSION sql_mode = ''")
            .unwrap();
        conn
    }

    fn conn_to(&self, database: &str) -> Conn {
        let mut conn = self.conn();
        conn.query_drop(format!("USE {database}")).unwrap();
        conn
    }

    fn make_template(&self) -> anyhow::Result<Option<String>> {
        self.bench.ensure_template(&self.ctx, &[], true)
    }

    fn clone_it(&self) {
        self.bench.clone_from_template(&self.ctx).unwrap();
    }

    /// Whether it was put back. The defect of 5.7 is the one error that it may answer, and only there.
    fn clone_beside_others(&self) -> bool {
        let Err(why) = self.bench.clone_from_template(&self.ctx) else {
            return true;
        };
        let is_defect = why.to_string().contains("MySQL 5.7 has this defect");
        assert!(is_defect && is_5_7(&mut self.conn()), "{why:#}");
        eprintln!("{why:#}");
        false
    }

    /// Runs the steps, as the role of the configuration.
    fn run(&self, id: &str, fixtures: &[&str], steps: Value) -> RunResult {
        let fixtures: Vec<Value> = (fixtures.iter().enumerate())
            .map(|(i, sql)| json!({ "name": format!("fixture {i}"), "sql": sql }))
            .collect();
        let spec = json!({
            "id": id, "title": id, "source": "test",
            "requires": { "fixtures": fixtures }, "steps": steps,
        });
        let spec = ReproductionSpec::parse_str(&spec.to_string()).unwrap();
        let config = &self.bench.config;
        spec.validate_against_config(config).unwrap();
        let target = RunTarget {
            root_dir: self.dir.path().to_path_buf(),
            config_dir: self.dir.path().to_path_buf(),
            spec_dir: None,
            services: Default::default(),
            database_url: self.ctx.database_url(config).unwrap(),
            redis: None,
            aws: None,
            runtime_templates: Default::default(),
            providers: Vec::new(),
            chaos_providers: Default::default(),
            applied_flags: Default::default(),
            applied_env: Default::default(),
            sha: None,
            slot: 0,
            require_git_tracked_files: false,
            skip_formal: true,
            stand_ins: Default::default(),
            pg_proxy: None,
        };
        runner::execute(&spec, config, &target, &self.dir.path().join(id)).unwrap()
    }

    /// The rows of one query, as a step sees them.
    fn rows(&self, query: &str) -> Value {
        let run = self.run("read", &[], json!([sql(query)]));
        assert_eq!(run.outcome, Outcome::Pass, "{query}: {}", run.summary);
        last_line(&run.steps_file)["received"]["rows"].clone()
    }

    /// Why a query is not one, and that the spec is to blame.
    fn refused(&self, query: &str) -> String {
        let run = self.run("refused", &[], json!([sql(query)]));
        assert_eq!(run.outcome, Outcome::Inconclusive, "{query}");
        assert_eq!(run.cause, Some(Cause::Spec), "{query}: {}", run.summary);
        run.summary
    }
}

fn sql(query: &str) -> Value {
    json!({ "type": "sql", "name": "read", "query": query })
}

fn all(conn: &mut Conn, sql: &str) {
    let mut result = conn.query_iter(sql).unwrap();
    while let Some(set) = result.iter() {
        set.for_each(|row| drop(row.unwrap()));
    }
}

fn last_line(steps: &Path) -> Value {
    let text = std::fs::read_to_string(steps).unwrap();
    serde_json::from_str(text.lines().last().unwrap()).unwrap()
}

/// Everything of a database that a client can see, without the name of the database.
fn dump(shop: &Shop, database: &str) -> Vec<String> {
    let mut conn = shop.conn_to(database);
    let mut out: Vec<String> = Vec::new();
    let of_schema: Vec<(String, String)> = conn
        .exec(
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
             FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            (database,),
        )
        .unwrap();
    out.push(format!("{of_schema:?}"));
    let names = |conn: &mut Conn, kind: &str| -> Vec<String> {
        let sql = match kind {
            "TABLE" => {
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? \
                 AND TABLE_NAME <> 'anabasis_template' ORDER BY 1"
            }
            "TRIGGER" => {
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? ORDER BY 1"
            }
            _ => {
                "SELECT CONCAT(ROUTINE_TYPE, ' ', ROUTINE_NAME) FROM information_schema.ROUTINES \
                 WHERE ROUTINE_SCHEMA = ? ORDER BY 1"
            }
        };
        conn.exec(sql, (database,)).unwrap()
    };
    for name in names(&mut conn, "TABLE") {
        let made: mysql::Row = conn
            .query_first(format!("SHOW CREATE TABLE `{name}`"))
            .unwrap()
            .unwrap();
        out.push(made.get(1).unwrap());
        let rows: Vec<mysql::Row> = conn.query(format!("SELECT * FROM `{name}`")).unwrap();
        out.extend(rows.into_iter().map(|r| format!("{name} {:?}", r.unwrap())));
    }
    let triggers = names(&mut conn, "TRIGGER").into_iter();
    let triggers = triggers.map(|t| format!("TRIGGER {t}"));
    for name in triggers.chain(names(&mut conn, "ROUTINE")) {
        let made: mysql::Row = conn
            .query_first(format!("SHOW CREATE {name}"))
            .unwrap()
            .unwrap();
        let (mode, sql): (String, String) = (made.get(1).unwrap(), made.get(2).unwrap());
        out.push(format!("{mode} {sql}"));
    }
    out
}

fn old_shop(server: &Server, test: &str) -> Shop {
    let views = "CREATE VIEW z_last AS SELECT id, total FROM sale; \
                 CREATE OR REPLACE VIEW a_total AS SELECT SUM(total) AS total FROM z_last";
    let mut sql = vec![OLD_SHOP, views];
    sql.extend(PROGRAMS);
    sql.push(ROWS);
    Shop::new(server, test, &sql)
}

#[test]
fn each_run_gets_the_database_as_the_template_has_it() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "clone");
    let clean = dump(&shop, &shop.name);
    assert!(clean.iter().any(|l| l.contains("AUTO_INCREMENT=50")));

    let refused = shop.bench.ensure_template(&shop.ctx, &[], false);
    let why = refused.unwrap_err().to_string();
    assert!(why.contains("allow_create = false"), "{why}");
    assert!(shop.make_template().unwrap().is_some());
    assert_eq!(dump(&shop, &format!("{}_clean", shop.name)), clean);
    // It is of this commit, and of no other.
    let again = shop.bench.ensure_template(&shop.ctx, &[], false).unwrap();
    assert!(again.is_none());
    let mut other = shop.ctx.clone();
    other.sha = "b".repeat(40);
    assert!(shop.bench.ensure_template(&other, &[], false).is_err());

    // A service that never closes its connection, and that changed everything.
    let mut service = shop.conn_to(&shop.name);
    all(
        &mut service,
        "INSERT INTO sale (customer_id, total) VALUES (3, 1); DELETE FROM sale WHERE id > 1; \
         INSERT INTO import_line VALUES ('B', 1); DROP VIEW a_total; DROP PROCEDURE note_it; \
         ALTER TABLE customer ADD extra INT; START TRANSACTION; UPDATE customer SET active = 9",
    );
    assert_ne!(dump(&shop, &shop.name), clean);
    shop.clone_it();
    assert_eq!(dump(&shop, &shop.name), clean);
    assert!(service.query_drop("SELECT 1").is_err(), "it was closed");

    // Only rows are different now, so the tables stay, and the triggers do not run.
    let mut conn = shop.conn_to(&shop.name);
    let made = |conn: &mut Conn| -> Vec<(String, u64)> {
        let id = "SELECT NAME, TABLE_ID FROM information_schema.INNODB_TABLES WHERE NAME LIKE ? ORDER BY 1";
        let old = id.replace("INNODB_TABLES", "INNODB_SYS_TABLES");
        let name = format!("{}/%", shop.name);
        conn.exec(id, (&name,))
            .or_else(|_| conn.exec(old, (&name,)))
            .unwrap()
    };
    let before = made(&mut conn);
    assert_eq!(before.len(), 3);
    for change in [
        "INSERT INTO sale (customer_id, total) VALUES (4, 1), (4, 2)",
        "DELETE FROM sale; DELETE FROM customer; DELETE FROM import_line",
        "UPDATE customer SET note = 'x', active = 1 - active; TRUNCATE audit",
        "SELECT 1",
    ] {
        let mut service = shop.conn_to(&shop.name);
        all(&mut service, "START TRANSACTION");
        all(&mut service, change);
        all(
            &mut service,
            "COMMIT; START TRANSACTION; UPDATE customer SET note = 'held'",
        );
        shop.clone_it();
        assert_eq!(dump(&shop, &shop.name), clean, "{change}");
    }
    assert_eq!(made(&mut shop.conn_to(&shop.name)), before);
}

/// 5.7 keeps one in some tens of the connections that are killed while four clients come and go, with
/// what it had locked. 8.0 wakes it. The error is of the environment: nothing was tested.
#[test]
fn a_killed_connection_that_the_server_keeps_is_an_error() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "kept");
    let mut admin = shop.conn();
    let steps = [sql("SELECT COUNT(*) AS n FROM customer")];
    let spec = json!({ "id": "kept", "title": "kept", "source": "test", "steps": steps });
    let file = shop.dir.path().join("kept.yaml");
    std::fs::write(&file, spec.to_string()).unwrap();
    // Without a repository the template is made of the database again, which waits for the lock.
    shop.make_template().unwrap();
    let config = shop.dir.path().join("anabasis.yaml");
    let yaml = std::fs::read_to_string(&config).unwrap();
    let up = r#"up: "true""#;
    let yaml = yaml.replace(up, &format!(r#"{up}, template: "true""#));
    std::fs::write(&config, yaml).unwrap();
    let run = || {
        let (code, _, result, log) = cli::run_cli(&config, &["run", file.to_str().unwrap()]);
        (code, result, log)
    };
    let (code, result, log) = run();
    assert_eq!(code, 0, "{result} {log}");
    if !is_5_7(&mut admin) {
        return;
    }
    // Only rows are put back, and then the tables too.
    for (change, holds) in [
        ("SELECT 1", "SELECT GET_LOCK('nightly', 0)"),
        (
            "ALTER TABLE customer ADD extra INT",
            "START TRANSACTION; UPDATE customer SET note = 'held'",
        ),
    ] {
        all(&mut shop.conn_to(&shop.name), change);
        let (id, _holder) = kept_connection(&shop, &mut admin, holds);
        let (code, result, log) = run();
        assert_eq!(code, 2, "{result} {log}");
        assert_eq!(result["outcome"], "inconclusive", "{result}");
        assert_eq!(result["cause"], "environment", "{result}");
        let why = result["summary"].as_str().unwrap();
        let who = format!("connection {id} of the user 'root' was closed, and MySQL still has it");
        assert!(why.contains(&who), "{why}");
        assert!(why.contains("restart MySQL"), "{why}");
        // Its wait_timeout.
        let since = Instant::now();
        while is_listed(&mut admin, id) {
            assert!(since.elapsed() < Duration::from_secs(60), "it never ended");
            std::thread::sleep(Duration::from_millis(100));
        }
        let (code, result, log) = run();
        assert_eq!(code, 0, "{result} {log}");
    }
}

fn is_5_7(conn: &mut Conn) -> bool {
    let version: Option<String> = conn.query_first("SELECT VERSION()").unwrap();
    version.unwrap().starts_with("5.7")
}

fn is_listed(admin: &mut Conn, id: u32) -> bool {
    let sql = "SELECT 1 FROM information_schema.PROCESSLIST WHERE ID = ?";
    admin.exec_first::<u8, _, _>(sql, (id,)).unwrap().is_some()
}

/// Kills services that have something locked, while others connect, until the server keeps one.
fn kept_connection(shop: &Shop, admin: &mut Conn, holds: &str) -> (u32, Conn) {
    let began = Instant::now();
    let done = AtomicBool::new(false);
    let is_done = || done.load(Relaxed) || began.elapsed() > Duration::from_secs(60);
    let kept = std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut open = VecDeque::new();
                while !is_done() {
                    open.push_back(shop.conn());
                    if open.len() > 8 {
                        open.pop_front();
                    }
                }
            });
        }
        while !is_done() {
            let mut holder = shop.conn_to(&shop.name);
            let id = holder.connection_id();
            all(&mut holder, "SET SESSION wait_timeout = 20");
            all(&mut holder, holds);
            std::thread::sleep(Duration::from_millis(5));
            admin.query_drop(format!("KILL {id}")).unwrap();
            let killed = Instant::now();
            while is_listed(admin, id) {
                if killed.elapsed() > Duration::from_millis(300) {
                    done.store(true, Relaxed);
                    return Some((id, holder));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        None
    });
    kept.expect("the server ended every one")
}

/// As two projects do on one server. Each one reads the triggers of the server, and closes who is in
/// its own database.
#[test]
fn two_databases_are_put_back_at_the_same_time() {
    const ROUNDS: usize = 60;
    let Some(server) = server() else { return };
    let shops = ["one", "two"].map(|test| old_shop(&server, test));
    let rounds = std::thread::scope(|scope| {
        let both = shops.each_ref().map(|shop| {
            scope.spawn(|| {
                shop.make_template().unwrap();
                if !shop.clone_beside_others() {
                    return 0;
                }
                let clean = dump(shop, &shop.name);
                for round in 0..ROUNDS {
                    let mut service = shop.conn_to(&shop.name);
                    all(&mut service, "INSERT INTO import_line VALUES ('B', 1)");
                    if !shop.clone_beside_others() {
                        return round;
                    }
                    assert!(service.query_drop("SELECT 1").is_err(), "it was closed");
                }
                assert_eq!(dump(shop, &shop.name), clean);
                ROUNDS
            })
        });
        both.map(|shop| shop.join().unwrap())
    });
    let stopped = rounds.iter().filter(|done| **done < ROUNDS).count();
    println!("stopped by the defect of 5.7: {stopped} of 2, after {rounds:?} rounds");
    // Or the error could hide that nothing was put back.
    assert!(rounds.iter().any(|done| *done >= ROUNDS / 2), "{rounds:?}");
}

#[test]
fn a_value_of_an_old_database_is_read_as_it_is() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "values");
    shop.make_template().unwrap();
    shop.clone_it();
    assert_eq!(
        shop.rows("SELECT * FROM customer ORDER BY id"),
        json!([
            {
                "id": 3, "name": "José Conceição", "note": "café ☕ 🎉",
                "city": "São Tomé", "active": 1,
                "born": "0000-00-00", "left_at": "0000-00-00 00:00:00", "flags": 5,
                "photo": "0x00FF10",
            },
            {
                "id": 4, "name": "Ana", "note": "", "city": "São Tomé", "active": 0,
                "born": "1980-02-29", "left_at": "2020-01-02 03:04:05", "flags": 5,
                "photo": null,
            },
        ])
    );
    // Not one cent less: as a floating point number the first is 100000000000000.
    assert_eq!(
        shop.rows("SELECT total, tax, made_at FROM sale ORDER BY id"),
        json!([
            {
                "total": "99999999999999.99", "tax": "10000000000000.00",
                "made_at": "2024-05-06 07:08:09.120",
            },
            { "total": "0.10", "tax": "0.01", "made_at": null },
        ])
    );
    assert_eq!(
        shop.rows(
            "SELECT count(*) AS n, sum(active) AS active, sum(id) > 5 AS more, \
             CAST(1.5 AS JSON) AS j, 0.1e0 AS f, with_tax(1) AS w FROM customer"
        ),
        json!([{ "n": 2, "active": 1, "more": 1, "j": 1.5, "f": 0.1, "w": "1.10" }])
    );
    // Rows that nothing tells apart.
    assert_eq!(
        shop.rows("SELECT code, amount FROM import_line ORDER BY code, amount"),
        json!([
            { "code": null, "amount": "2.20" },
            { "code": "A", "amount": "1.10" },
            { "code": "A", "amount": "1.10" },
        ])
    );
    let zero = "SELECT id FROM customer WHERE left_at = '0000-00-00 00:00:00' -- it's; here";
    assert_eq!(shop.rows(zero), json!([{ "id": 3 }]));
    // UTF-8 that an old program wrote through a connection in latin1.
    let shown = "CONVERT(CAST(CONVERT(_utf8mb4'JosÃ©' USING latin1) AS BINARY) USING utf8mb4)";
    assert_eq!(
        shop.rows(&format!("SELECT {shown} AS name")),
        json!([{ "name": "José" }])
    );
    let quotes = r"SELECT 'it\'s; one' AS `a;b` # and; this";
    assert_eq!(shop.rows(quotes), json!([{ "a;b": "it's; one" }]));
    assert_eq!(
        shop.rows("SELECT id FROM customer WHERE id = 99"),
        json!([])
    );
    assert_eq!(
        shop.rows("SHOW TABLES LIKE 'sale'")
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_query_only_reads_and_what_is_not_one_says_so() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "reads");
    shop.make_template().unwrap();
    shop.clone_it();
    let before = dump(&shop, &shop.name);
    // The session only reads, and a table without transactions would keep what this writes.
    let why = shop.refused("SELECT noted()");
    assert!(why.contains("READ ONLY"), "{why}");
    for write in [
        "UPDATE customer SET active = 9",
        "INSERT INTO audit VALUES ('x')",
        "CALL note_it('x')",
        "/*! CALL note_it('x') */",
        "/*!50000*/ CALL note_it('x')",
        "SET @a = 1",
    ] {
        let why = shop.refused(write);
        assert!(why.contains("`sql_write`"), "{why}");
    }
    let why = shop.refused("SELECT c.id, s.id FROM customer c JOIN sale s ON s.customer_id = c.id");
    assert!(why.contains("two columns are called 'id'"), "{why}");
    let why = shop.refused("SELECT * FROM nothing_here");
    assert!(why.contains("1146"), "{why}");
    shop.refused("SELECT ? AS a");
    shop.refused("SELECT :name AS a");
    assert_eq!(dump(&shop, &shop.name), before);
}

#[test]
fn a_write_that_does_not_fit_is_an_error_and_not_another_value() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "writes");
    shop.make_template().unwrap();
    shop.clone_it();
    let write = |id: &str, statement: &str, rows: u64| {
        let step = json!({
            "type": "sql_write", "name": "write", "role": "setup",
            "statement": statement, "rows": rows,
        });
        shop.run(id, &[], json!([step, sql("SELECT 1 AS one")]))
    };
    for (n, statement) in [
        "INSERT INTO customer (name) VALUES (REPEAT('x', 61))",
        // There is no such letter in latin1, and a lax server writes '?'.
        "UPDATE customer SET name = '🎉' WHERE id = 4",
        "UPDATE customer SET active = 'yes' WHERE id = 4",
        "UPDATE sale SET total = 1000000000000000 WHERE id = 1",
        "INSERT INTO audit VALUES (REPEAT('x', 41))",
        "INSERT INTO sale (customer_id, total) VALUES (77, 1)",
        "DROP TABLE audit",
    ]
    .into_iter()
    .enumerate()
    {
        let run = write(&format!("bad-{n}"), statement, 1);
        assert_eq!(run.outcome, Outcome::Inconclusive, "{statement}");
        assert_eq!(run.cause, Some(Cause::Spec), "{statement}: {}", run.summary);
    }
    // The rows that it found, as in Postgres, also when they already had the value.
    let run = write("same", "UPDATE customer SET active = 0 WHERE id = 4", 1);
    assert_eq!(run.outcome, Outcome::Pass, "{}", run.summary);
    let zero = "UPDATE customer SET left_at = '0000-00-00 00:00:00' WHERE id = 4";
    let run = write("zero", zero, 1);
    assert_eq!(run.outcome, Outcome::Pass, "{}", run.summary);
    let run = write("call", "CALL note_it('called')", 1);
    assert_eq!(run.outcome, Outcome::Pass, "{}", run.summary);
    assert_eq!(
        shop.rows("SELECT what FROM audit WHERE what LIKE 'called%' ORDER BY what"),
        json!([{ "what": "called" }, { "what": "called;" }])
    );
}

#[test]
fn a_fixture_is_all_or_nothing_except_where_there_are_no_transactions() {
    let Some(server) = server() else { return };
    let shop = old_shop(&server, "fixtures");
    shop.make_template().unwrap();
    shop.clone_it();
    let good = "INSERT INTO customer (id, name) VALUES (10, 'it''s; João');\n\
                UPDATE customer SET note = 'a;b' WHERE id = 10; -- done;";
    let run = shop.run("good", &[good], json!([sql("SELECT 1 AS one")]));
    assert_eq!(run.outcome, Outcome::Pass, "{}", run.summary);
    assert_eq!(
        shop.rows("SELECT name, note FROM customer WHERE id = 10"),
        json!([{ "name": "it's; João", "note": "a;b" }])
    );
    // Only who asks for it gets a value that was cut.
    let cut = "SET SESSION sql_mode = ''; UPDATE customer SET name = REPEAT('x', 99) WHERE id = 10";
    let run = shop.run("cut", &[cut], json!([sql("SELECT 1 AS one")]));
    assert_eq!(run.outcome, Outcome::Pass, "{}", run.summary);
    // The error is in the second statement.
    let bad = "INSERT INTO customer (id, name) VALUES (11, 'x'); INSERT INTO nowhere VALUES (1)";
    let run = shop.run("bad", &[bad], json!([sql("SELECT 1 AS one")]));
    assert_eq!(
        (run.outcome, run.cause),
        (Outcome::Inconclusive, Some(Cause::Spec))
    );
    assert!(run.summary.contains("nowhere"), "{}", run.summary);
    assert!(!run.summary.contains("MyISAM"), "{}", run.summary);
    let id_11 = "SELECT id FROM customer WHERE id = 11";
    assert_eq!(shop.rows(id_11), json!([]));

    let half = "INSERT INTO audit VALUES ('half'); INSERT INTO nowhere VALUES (1)";
    let run = shop.run("half", &[half], json!([sql("SELECT 1 AS one")]));
    assert_eq!(
        (run.outcome, run.cause),
        (Outcome::Inconclusive, Some(Cause::Spec))
    );
    assert!(run.summary.contains("MyISAM"), "{}", run.summary);
    let stays = "SELECT what FROM audit WHERE what = 'half'";
    assert_eq!(shop.rows(stays), json!([{ "what": "half" }]));
    shop.clone_it();
    assert_eq!(shop.rows(stays), json!([]));
}

#[test]
fn what_would_leave_the_database_of_a_run_is_not_cloned() {
    let Some(server) = server() else { return };
    let event = "CREATE EVENT sweep ON SCHEDULE EVERY 1 DAY DO DELETE FROM a";
    let shop = Shop::new(&server, "events", &["CREATE TABLE a (id INT)", event]);
    let why = format!("{:#}", shop.make_template().unwrap_err());
    assert!(why.contains("sweep") && why.contains("DROP EVENT"), "{why}");

    // Made by `lifecycle.template`, with the name of the template inside.
    let mut shop = Shop::new(&server, "named", &["CREATE TABLE a (id INT)"]);
    shop.bench.config.lifecycle.as_mut().unwrap().template =
        Some(serde_json::from_value(json!("true")).unwrap());
    let why = format!("{:#}", shop.make_template().unwrap_err());
    assert!(why.contains("did not create"), "{why}");
    let clean = format!("{}_clean", shop.name);
    all(&mut shop.conn(), &format!("CREATE DATABASE {clean}"));
    let mut conn = shop.conn_to(&clean);
    all(&mut conn, "CREATE TABLE a (id INT)");
    let trigger = format!("CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW DELETE FROM {clean}.a");
    all(&mut conn, &trigger);
    shop.make_template().unwrap();
    let why = format!(
        "{:#}",
        shop.bench.clone_from_template(&shop.ctx).unwrap_err()
    );
    assert!(why.contains("the trigger 't' names the template"), "{why}");
}

#[test]
fn the_role_has_only_its_database() {
    let Some(server) = server() else { return };
    let shop = Shop::new(&server, "role", &["CREATE TABLE a (id INT)"]);
    let mut conn = shop.conn();
    let user = format!("'{}_qa'@'%'", shop.name);
    all(
        &mut conn,
        &format!("CREATE USER {user} IDENTIFIED BY 'old'"),
    );
    all(
        &mut conn,
        &format!("GRANT ALL ON *.* TO {user} WITH GRANT OPTION"),
    );
    all(&mut conn, &format!("GRANT ALL ON some_other.* TO {user}"));
    shop.make_template().unwrap();
    let grants: Vec<String> = conn.query(format!("SHOW GRANTS FOR {user}")).unwrap();
    assert_eq!(grants.len(), 2, "{grants:?}");
    assert!(grants[0].starts_with("GRANT USAGE ON *.*"), "{grants:?}");
    assert!(
        !grants.iter().any(|g| g.contains("GRANT OPTION")),
        "{grants:?}"
    );
    let clean = format!("SELECT * FROM {}_clean.a", shop.name);
    assert!(shop.refused(&clean).contains("denied"));
}
