//! Live integration tests against real Postgres and Redis instances.
//!
//! Postgres tests activate when `ANABASIS_TEST_PG_ADMIN_URL` is set. Redis tests
//! spawn an isolated `redis-server` on a free loopback port when `redis-server` is
//! on `PATH`, falling back to `ANABASIS_TEST_REDIS_PORT` (and optional
//! `ANABASIS_TEST_REDIS_PASSWORD`). When dependencies are absent, live tests print
//! a skip notice and exit cleanly unless `ANABASIS_TEST_REQUIRE_LIVE` is set;
//! schema validation of the embedded specs always runs.

#[path = "support/http_server.rs"]
mod http_server;
#[path = "support/live_env.rs"]
mod live_env;
#[path = "support/ports.rs"]
mod ports;
#[path = "support/redis_server.rs"]
mod redis_server;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anabasis::config::ProjectConfig;
use anabasis::lifecycle::{SlotContext, Workbench};
use anabasis::redis::RedisEndpoint;
use anabasis::runner::{self, Outcome, RunTarget};
use anabasis::spec::ReproductionSpec;
use serde_json::Value;

const LIVE_PG_SPEC_YAML: &str = r#"id: live-pg-sql-flow
title: Real Postgres fixtures, sql_write, and read-only sql proof under unprivileged role
source: live_pg_redis
requires:
  fixtures:
    - name: seed-second-row
      sql: "INSERT INTO ledger_items (id, label, amount) VALUES (2, 'from-fixture', 250)"
steps:
  - type: sql_write
    name: insert-third-row
    role: setup
    statement: "INSERT INTO ledger_items (id, label, amount) VALUES (3, 'from-sql-write', 500)"
    rows: 1

  - type: sql
    name: verify-clean-cloned-plus-writes
    role: proof
    query: "SELECT id, label, amount FROM ledger_items ORDER BY id"
    expect:
      - path: ""
        length: 3
      - path: 0.label
        equals: from-template
      - path: 1.label
        equals: from-fixture
      - path: 2.amount
        equals: 500
    save:
      third_label: 2.label
"#;

const LIVE_PG_RO_SPEC_YAML: &str = r#"id: live-pg-readonly-guard
title: sql step enforces READ ONLY transaction
source: live_pg_redis
steps:
  - type: sql
    name: illegal-write-in-sql-step
    role: proof
    query: "INSERT INTO ledger_items (id, label, amount) VALUES (4, 'nope', 1)"
    expect:
      - path: ""
        length: 0
"#;

const LIVE_PG_DDL_REFUSED_SPEC_YAML: &str = r#"id: live-pg-unprivileged-ddl-refused
title: unprivileged role cannot run DDL in public schema
source: live_pg_redis
steps:
  - type: sql_write
    name: attempt-create-table
    role: setup
    statement: "CREATE TABLE unauthorized_ddl (id INT)"
  - type: sql
    name: unreachable-proof
    role: proof
    query: "SELECT 1 AS ok"
    expect:
      - path: 0.ok
        equals: 1
"#;

const LIVE_REDIS_SPEC_YAML: &str = r#"id: live-redis-full-flow
title: Real Redis requires.redis, redis_write (set/hset/delete/delete_pattern), and redis (key/keys/queue)
source: live_pg_redis
requires:
  redis:
    - key: "anabasis:seed:token"
      value: "verify-secret-seed-99"
      ttl_s: 60
    - key: "anabasis:seed:dropme"
      value: "ephemeral"
steps:
  - type: redis
    name: read-seeded-key
    role: proof
    key: "anabasis:seed:token"
    expect:
      - path: exists
        equals: true
      - path: kind
        equals: string
      - path: value
        equals: "verify-secret-seed-99"
    save:
      seeded_token: value

  - type: redis_write
    name: write-alpha
    role: setup
    set:
      key: "anabasis:live:alpha"
      value: "v1"
      ttl_ms: 60000

  - type: redis_write
    name: write-beta
    role: setup
    set:
      key: "anabasis:live:beta"
      value: "v2"
      ttl_ms: 60000

  - type: redis
    name: list-live-keys
    role: proof
    keys: "anabasis:live:*"
    expect:
      - path: count
        equals: 2
      - path: keys.0
        equals: "anabasis:live:alpha"
      - path: keys.1
        equals: "anabasis:live:beta"

  - type: redis_write
    name: bull-job-101-name
    role: setup
    hset:
      key: "bull:payouts:101"
      field: name
      value: "process-payout"

  - type: redis_write
    name: bull-job-101-data
    role: setup
    hset:
      key: "bull:payouts:101"
      field: data
      value: '{"tx":"tx-1","amount":100}'

  - type: redis_write
    name: bull-job-101-atm
    role: setup
    hset:
      key: "bull:payouts:101"
      field: atm
      value: "1"

  - type: redis_write
    name: bull-job-102-name
    role: setup
    hset:
      key: "bull:payouts:102"
      field: name
      value: "process-payout"

  - type: redis_write
    name: bull-job-102-data
    role: setup
    hset:
      key: "bull:payouts:102"
      field: data
      value: '{"tx":"tx-2","amount":250}'

  - type: redis_write
    name: bull-job-102-atm
    role: setup
    hset:
      key: "bull:payouts:102"
      field: atm
      value: "2"

  - type: redis_write
    name: bull-job-102-failed
    role: setup
    hset:
      key: "bull:payouts:102"
      field: failedReason
      value: "upstream-timeout"

  - type: redis
    name: read-bullmq-queue-filtered
    role: proof
    queue: payouts
    filter:
      - path: data.tx
        equals: "tx-2"
    expect:
      - path: count
        equals: 1
      - path: jobs.0.id
        equals: "102"
      - path: jobs.0.name
        equals: "process-payout"
      - path: jobs.0.attempts
        equals: 2
      - path: jobs.0.failed_reason
        equals: "upstream-timeout"

  - type: redis_write
    name: delete-single-key
    role: setup
    delete:
      - "anabasis:seed:dropme"
    deleted: 1

  - type: redis_write
    name: delete-pattern-keys
    role: setup
    delete_pattern: "anabasis:live:*"
    deleted: 2

  - type: redis
    name: confirm-pattern-deleted
    role: proof
    key: "anabasis:live:alpha"
    expect:
      - path: exists
        equals: false
"#;

struct LivePg {
    pg_admin_url: String,
    pg_port: u16,
}

fn load_live_pg() -> Option<LivePg> {
    let pg_admin_url = std::env::var("ANABASIS_TEST_PG_ADMIN_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(pg_admin_url) = pg_admin_url else {
        live_env::skip_or_fail(
            &["postgres"],
            "live_pg_redis Postgres test: set ANABASIS_TEST_PG_ADMIN_URL to enable",
        );
        return None;
    };
    let pg_port = extract_pg_port(&pg_admin_url).unwrap_or(5432);
    Some(LivePg {
        pg_admin_url,
        pg_port,
    })
}

fn load_live_redis() -> Option<redis_server::LiveRedis> {
    let password = std::env::var("ANABASIS_TEST_REDIS_PASSWORD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let redis = redis_server::start_or_env(ports::free_port, password);
    if redis.is_none() {
        live_env::skip_or_fail(
            &["redis"],
            "live_pg_redis Redis test: install redis-server or set ANABASIS_TEST_REDIS_PORT to enable",
        );
    }
    redis
}

fn extract_pg_port(conn: &str) -> Option<u16> {
    if let Some((_, rest)) = conn.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        if let Some((_, port_str)) = host_port.rsplit_once(':')
            && let Ok(port) = port_str.parse::<u16>()
        {
            return Some(port);
        }
        return None;
    }
    for tok in conn.split_whitespace() {
        if let Some(port_str) = tok.strip_prefix("port=")
            && let Ok(port) = port_str.parse::<u16>()
        {
            return Some(port);
        }
    }
    None
}

fn override_dbname(conn: &str, dbname: &str) -> String {
    if let Some((prefix, rest)) = conn.split_once("://") {
        let (before_query, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let authority = match before_query.split_once('/') {
            Some((auth, _)) => auth,
            None => before_query,
        };
        return match query {
            Some(q) => format!("{prefix}://{authority}/{dbname}?{q}"),
            None => format!("{prefix}://{authority}/{dbname}"),
        };
    }

    let mut replaced = false;
    let mut parts = Vec::new();
    for tok in conn.split_whitespace() {
        if tok.starts_with("dbname=") {
            parts.push(format!("dbname={dbname}"));
            replaced = true;
        } else {
            parts.push(tok.to_string());
        }
    }
    if !replaced {
        parts.push(format!("dbname={dbname}"));
    }
    parts.join(" ")
}

struct PgCleanup {
    admin_url: String,
    db: String,
    template: String,
    role: String,
}

impl Drop for PgCleanup {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.admin_url, postgres::NoTls) {
            let _ =
                admin.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.db));
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.template
            ));
            let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.role));
        }
    }
}

#[test]
fn live_specs_parse_and_validate_without_containers() {
    let pg_cfg = ProjectConfig::parse_str(
        r#"version: 2
services:
  api:
    url: http://127.0.0.1:19090
database:
  kind: postgres
  host: 127.0.0.1
  port: 5432
  database: anabasis_live_db
  template: anabasis_live_tpl
  admin_url: "host=127.0.0.1 port=5432 user=postgres password=postgres dbname=postgres connect_timeout=5"
  role:
    name: anabasis_live_role
    password: verify-live-role-pw
"#,
    )
    .expect("valid PG config");
    for raw in [
        LIVE_PG_SPEC_YAML,
        LIVE_PG_RO_SPEC_YAML,
        LIVE_PG_DDL_REFUSED_SPEC_YAML,
    ] {
        let spec = ReproductionSpec::parse_str(raw).expect("valid PG spec");
        spec.validate_against_config(&pg_cfg)
            .expect("PG spec matches PG config");
    }

    let redis_cfg = ProjectConfig::parse_str(
        r#"version: 2
services:
  api:
    url: http://127.0.0.1:19091
redis:
  port: 6379
  flush_on_reset: true
"#,
    )
    .expect("valid Redis config");
    let redis_spec = ReproductionSpec::parse_str(LIVE_REDIS_SPEC_YAML).expect("valid Redis spec");
    redis_spec
        .validate_against_config(&redis_cfg)
        .expect("Redis spec matches Redis config");
}

#[test]
fn live_postgres_template_clone_unprivileged_role_and_sql_steps() {
    let Some(env) = load_live_pg() else {
        return;
    };

    let suffix = std::process::id();
    let db_name = format!("anabasis_live_db_{suffix}");
    let tpl_name = format!("anabasis_live_tpl_{suffix}");
    let role_name = format!("anabasis_live_role_{suffix}");
    let role_password = "verify-live-role-pw";
    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let _cleanup = PgCleanup {
        admin_url: env.pg_admin_url.clone(),
        db: db_name.clone(),
        template: tpl_name.clone(),
        role: role_name.clone(),
    };

    // Ensure clean slate before starting.
    let mut admin = postgres::Client::connect(&env.pg_admin_url, postgres::NoTls)
        .expect("connect to live Postgres admin DB");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {db_name} WITH (FORCE)"))
        .unwrap();
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {tpl_name} WITH (FORCE)"))
        .unwrap();
    admin
        .batch_execute(&format!("DROP ROLE IF EXISTS {role_name}"))
        .unwrap();

    let cfg_yaml = format!(
        r#"version: 2
services:
  api:
    url: http://127.0.0.1:19090
database:
  kind: postgres
  host: 127.0.0.1
  port: {}
  database: {db_name}
  template: {tpl_name}
  admin_url: "{}"
  role:
    name: {role_name}
    password: {role_password}
"#,
        env.pg_port,
        env.pg_admin_url.replace('"', "\\\""),
    );
    let config = ProjectConfig::parse_str(&cfg_yaml).expect("valid live Postgres config");

    let tmp = tempfile::tempdir().unwrap();
    let workdir = tmp.path().join("workdir");
    let worktree = tmp.path().join("worktree");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();

    let workbench = Workbench::from_config(
        config.clone(),
        tmp.path().to_path_buf(),
        Some(workdir.clone()),
        None,
        None,
    )
    .unwrap();
    let ctx = SlotContext::new(&config, 0, sha_a, workdir.clone(), worktree.clone()).unwrap();

    // 1. Missing template with allow_create = false MUST be refused.
    let err = workbench
        .ensure_template(&ctx, &["api".to_string()], false)
        .expect_err("expected missing template with allow_create=false to fail");
    assert!(
        err.to_string().contains("allow_create = false"),
        "unexpected error: {err:#}"
    );

    // 2. Create source database + table + seed row, then snapshot template with allow_create = true.
    admin
        .batch_execute(&format!("CREATE DATABASE {db_name}"))
        .unwrap();
    {
        let db_admin_url = override_dbname(&env.pg_admin_url, &db_name);
        let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls).unwrap();
        db_admin
            .batch_execute(
                "CREATE TABLE ledger_items (id INT PRIMARY KEY, label TEXT NOT NULL, amount INT NOT NULL);
                 INSERT INTO ledger_items (id, label, amount) VALUES (1, 'from-template', 100);",
            )
            .unwrap();
        let _ = db_admin.close();
    }
    drop(admin);

    let created_msg = workbench
        .ensure_template(&ctx, &["api".to_string()], true)
        .expect("ensure_template(allow_create=true) should succeed");
    assert!(
        created_msg.is_some(),
        "expected template creation status message"
    );

    // 3. Verify unprivileged role flags in pg_roles.
    {
        let mut admin = postgres::Client::connect(&env.pg_admin_url, postgres::NoTls).unwrap();
        let row = admin
            .query_one(
                "SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication, rolbypassrls
                 FROM pg_roles WHERE rolname = $1",
                &[&role_name],
            )
            .expect("unprivileged role exists in pg_roles");
        assert!(row.get::<_, bool>(0), "role must have LOGIN");
        assert!(!row.get::<_, bool>(1), "role must be NOSUPERUSER");
        assert!(!row.get::<_, bool>(2), "role must be NOCREATEDB");
        assert!(!row.get::<_, bool>(3), "role must be NOCREATEROLE");
        assert!(!row.get::<_, bool>(4), "role must be NOREPLICATION");
        assert!(!row.get::<_, bool>(5), "role must be NOBYPASSRLS");
    }

    // 4. Matching SHA with allow_create = false succeeds as a no-op; mismatched SHA refuses.
    assert!(
        workbench
            .ensure_template(&ctx, &["api".to_string()], false)
            .expect("matching template should pass with allow_create=false")
            .is_none()
    );
    let ctx_stale = SlotContext::new(&config, 0, sha_b, workdir.clone(), worktree.clone()).unwrap();
    assert!(
        workbench
            .ensure_template(&ctx_stale, &["api".to_string()], false)
            .is_err(),
        "stale template must fail when allow_create=false"
    );

    // 5. Dirty target DB, then clone_from_template must restore clean template state.
    {
        let db_admin_url = override_dbname(&env.pg_admin_url, &db_name);
        let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls).unwrap();
        db_admin
            .batch_execute("INSERT INTO ledger_items (id, label, amount) VALUES (99, 'dirty', 0);")
            .unwrap();
        let _ = db_admin.close();
    }
    let clone_msg = workbench
        .clone_from_template(&ctx)
        .expect("clone_from_template should succeed");
    assert!(clone_msg.is_some());

    // 6. Execute a real reproduction spec using the unprivileged role DSN:
    //    `requires.fixtures` + `sql_write` + read-only `sql` proof.
    let role_dsn = ctx
        .database_url(&config)
        .unwrap()
        .expect("resolved unprivileged role DSN");

    let spec = ReproductionSpec::parse_str(LIVE_PG_SPEC_YAML).expect("valid PG spec");

    let target = RunTarget {
        root_dir: worktree.clone(),
        config_dir: tmp.path().to_path_buf(),
        spec_dir: None,
        services: BTreeMap::new(),
        database_url: Some(role_dsn.clone()),
        redis: None,
        aws: None,
        runtime_templates: BTreeMap::new(),
        providers: Vec::new(),
        chaos_providers: BTreeMap::new(),
        applied_flags: BTreeMap::new(),
        applied_env: BTreeMap::new(),
        sha: Some(sha_a.to_string()),
        slot: 0,
        require_git_tracked_files: false,
        skip_formal: true,
        stand_ins: BTreeMap::new(),
        pg_proxy: None,
    };

    let evidence_dir = tmp.path().join("evidence-pg-pass");
    let res = runner::execute(&spec, &config, &target, &evidence_dir).unwrap();
    assert_eq!(
        res.outcome,
        Outcome::Pass,
        "PG spec failed: {}",
        res.summary
    );

    // 7. Prove `sql` step runs in a READ ONLY transaction (write attempt -> Inconclusive).
    let ro_spec = ReproductionSpec::parse_str(LIVE_PG_RO_SPEC_YAML).unwrap();
    let ro_res = runner::execute(
        &ro_spec,
        &config,
        &target,
        &tmp.path().join("evidence-pg-ro"),
    )
    .unwrap();
    assert_eq!(
        ro_res.outcome,
        Outcome::Inconclusive,
        "expected READ ONLY transaction error, got {:?}: {}",
        ro_res.outcome,
        ro_res.summary
    );

    // 8. Prove unprivileged role cannot execute DDL in public schema -> Inconclusive.
    let ddl_spec = ReproductionSpec::parse_str(LIVE_PG_DDL_REFUSED_SPEC_YAML).unwrap();
    let ddl_res = runner::execute(
        &ddl_spec,
        &config,
        &target,
        &tmp.path().join("evidence-pg-ddl"),
    )
    .unwrap();
    assert_eq!(
        ddl_res.outcome,
        Outcome::Inconclusive,
        "expected unprivileged DDL permission error, got {:?}: {}",
        ddl_res.outcome,
        ddl_res.summary
    );

    // 9. Without a repository there is no commit, and the template is made once by each process.
    let ctx_no_repo = SlotContext::new(&config, 0, "", workdir.clone(), worktree.clone()).unwrap();
    let made = workbench.ensure_template(&ctx_no_repo, &[], true).unwrap();
    assert!(made.is_some());
    workbench.clone_from_template(&ctx_no_repo).unwrap();
    let again = workbench.ensure_template(&ctx_no_repo, &[], false).unwrap();
    assert!(again.is_none());
}

/// Two tests empty the Redis, which is one for all where `redis-server` is not installed.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[test]
fn live_redis_seed_read_write_bullmq_queue_and_flushall() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(redis) = load_live_redis() else {
        return;
    };

    let endpoint = RedisEndpoint::loopback(redis.port, redis.password.clone());

    // 1. Verify FLUSHALL wipes pre-existing keys cleanly.
    endpoint
        .set_ex("anabasis:pre_flush:sentinel", "stale", Some(60))
        .expect("seed sentinel before FLUSHALL");
    endpoint.flushall().expect("FLUSHALL on live Redis");
    let after_flush = endpoint.read_key("anabasis:pre_flush:sentinel").unwrap();
    assert_eq!(after_flush["exists"], false);

    let cfg_yaml = match &redis.password {
        Some(pw) => format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:19091\nredis:\n  port: {}\n  password: {pw}\n  flush_on_reset: true\n",
            redis.port
        ),
        None => format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:19091\nredis:\n  port: {}\n  flush_on_reset: true\n",
            redis.port
        ),
    };
    let config = ProjectConfig::parse_str(&cfg_yaml).expect("valid live Redis config");
    let spec = ReproductionSpec::parse_str(LIVE_REDIS_SPEC_YAML).expect("valid Redis spec");

    let tmp = tempfile::tempdir().unwrap();
    let target = RunTarget {
        root_dir: tmp.path().to_path_buf(),
        config_dir: tmp.path().to_path_buf(),
        spec_dir: None,
        services: BTreeMap::new(),
        database_url: None,
        redis: Some(endpoint.clone()),
        aws: None,
        runtime_templates: BTreeMap::new(),
        providers: Vec::new(),
        chaos_providers: BTreeMap::new(),
        applied_flags: BTreeMap::new(),
        applied_env: BTreeMap::new(),
        sha: None,
        slot: 0,
        require_git_tracked_files: false,
        skip_formal: true,
        stand_ins: BTreeMap::new(),
        pg_proxy: None,
    };

    let evidence_dir = tmp.path().join("evidence-redis");
    let res = runner::execute(&spec, &config, &target, &evidence_dir).unwrap();
    assert_eq!(
        res.outcome,
        Outcome::Pass,
        "Redis spec failed: {}",
        res.summary
    );

    // Raw Redis read values must never leak into steps.jsonl.
    let steps_raw = std::fs::read_to_string(&res.steps_file).unwrap();
    assert!(
        !steps_raw.contains("verify-secret-seed-99"),
        "Redis value leaked into steps.jsonl!"
    );

    // Final FLUSHALL cleanup leaves Redis empty.
    endpoint.flushall().expect("final FLUSHALL");
    let remaining = endpoint.read_keys("bull:payouts:*").unwrap();
    assert_eq!(remaining["count"], 0);
}

/// A service that counts in Redis under `name`, as many do: 3 requests in a second to each route,
/// and more to some.
fn limited_service(redis: RedisEndpoint, name: String) -> http_server::HttpTestServer {
    let one_at_a_time = Mutex::new(());
    http_server::HttpTestServer::start(move |method, path, _headers, _body| {
        let _alone = one_at_a_time.lock().unwrap();
        let mut redis = redis.connect().unwrap();
        let mut int = |args: &[&str]| {
            let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
            redis.command(&args).unwrap().as_int().unwrap()
        };
        // For how long the count that refuses goes on.
        let mut left = 0;
        let mut over = |max: i64, ms: &str| {
            let key = format!("{name}:{{{method}{path}:127.0.0.1}}:{ms}");
            let n = int(&["INCR", &key]);
            if n == 1 {
                int(&["PEXPIRE", &key, ms]);
            }
            if n > max {
                left = left.max(int(&["PTTL", &key]));
            }
            n > max
        };
        let refused = match path.split('/').nth(1).unwrap() {
            "strict" => over(1, "1000"),
            "long" => over(3, "1000") | over(5, "3000"),
            "minute" => over(3, "1000") | over(12, "60000"),
            // Who goes over is refused for 5 seconds.
            "block" => {
                let refused = over(3, "1000");
                let key = format!("{name}:{path}:block");
                let blocked = int(&["PTTL", &key]);
                if refused && blocked < 0 {
                    int(&["INCR", &key]);
                    int(&["PEXPIRE", &key, "5000"]);
                }
                left = left.max(blocked);
                refused || blocked >= 0
            }
            // The last second, whenever it began.
            "sliding" => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let (now, key) = (now.as_micros() as u64, format!("{name}:{path}"));
                int(&[
                    "ZREMRANGEBYSCORE",
                    &key,
                    "0",
                    &(now - 1_000_000).to_string(),
                ]);
                let refused = int(&["ZCARD", &key]) >= 3;
                if !refused {
                    let now = now.to_string();
                    int(&["ZADD", &key, &now, &now]);
                    int(&["PEXPIRE", &key, "1000"]);
                }
                refused
            }
            _ => over(3, "1000"),
        };
        let status = if refused { 429 } else { 200 };
        (status, format!("{{\"left\":{left}}}"))
    })
}

/// What `steps` were told, those of requests sent at once in the order of their paths.
struct Told {
    outcome: Outcome,
    statuses: Vec<Vec<(String, u64)>>,
    /// For how many ms each of them would still have been refused.
    left: Vec<Vec<i64>>,
    did: anabasis::cause::RateLimitWaits,
    warning: Option<String>,
}

fn told(redis: &redis_server::LiveRedis, name: &str, limit: &str, spec: &str) -> Told {
    let endpoint = RedisEndpoint::loopback(redis.port, redis.password.clone());
    let services = [(); 2].map(|()| limited_service(endpoint.clone(), name.into()));
    let password = (redis.password.as_ref()).map_or(String::new(), |p| format!(", password: {p}"));
    let config = format!(
        "version: 2\nhttp_rate_limit: {{ max: 3, per_ms: 1000{limit} }}\nservices: {{ api: {{ url: 'http://127.0.0.1:{}' }}, office: {{ url: 'http://127.0.0.1:{}' }} }}\nredis: {{ port: {}, flush_on_reset: false{password} }}\n",
        services[0].port, services[1].port, redis.port
    );
    let dir = tempfile::tempdir().unwrap();
    let config = ProjectConfig::parse_str(&config).unwrap();
    let spec = ReproductionSpec::parse_str(spec).unwrap();
    let ran = runner::run_level1(&spec, &config, dir.path(), None, true).unwrap();
    let lines = std::fs::read_to_string(&ran.steps_file).unwrap();
    let lines = lines.lines().map(|l| serde_json::from_str(l).unwrap());
    let lines: Vec<Value> = lines
        .filter(|line: &Value| line["type"].as_str().unwrap().starts_with("http"))
        .collect();
    let all = |of: &Value| of.as_array().cloned().unwrap_or_else(|| vec![of.clone()]);
    let answers = lines.iter().map(|line| {
        let mut answers: Vec<_> = (all(&line["sent"]).iter())
            .zip(&all(&line["received"]))
            .map(|(sent, got)| {
                let status = got["status"].as_u64().unwrap();
                let left = got["body"]["left"].as_i64().unwrap();
                ((sent["path"].to_string(), status), left)
            })
            .collect();
        answers.sort();
        answers.into_iter().unzip()
    });
    let (statuses, left) = answers.unzip();
    Told {
        outcome: ran.outcome,
        statuses,
        left,
        did: ran.phases.http_rate_limit,
        warning: ran.warning,
    }
}

/// Two services share the limiter.
fn service_of(path: &str) -> &str {
    if path == "/strict" { "office" } else { "api" }
}

fn request(method: &str, path: &str, status: &str) -> String {
    let service = service_of(path);
    format!(
        "  - {{ type: http, name: a, service: {service}, method: {method}, path: {path}, expect: {{ status: {status} }} }}\n"
    )
}

fn at_once(requests: &[(&str, &str)], expect: &str) -> String {
    let each = |(method, path): &(&str, &str)| {
        let service = service_of(path);
        format!("      - {{ service: {service}, method: {method}, path: {path} }}\n")
    };
    let requests: String = requests.iter().map(each).collect();
    format!(
        "  - type: http_concurrent\n    name: at once\n    requests:\n{requests}    expect: {{ {expect} }}\n"
    )
}

fn spec_of(requires: &str, steps: &str) -> String {
    format!("id: limited\ntitle: t\nsource: s\n{requires}steps:\n{steps}")
}

#[test]
fn clearing_the_rate_limit_changes_no_answer() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(redis) = load_live_redis() else {
        return;
    };
    let endpoint = RedisEndpoint::loopback(redis.port, redis.password.clone());
    endpoint.flushall().unwrap();
    const CLEAR: &str = ", clear: { redis: 'throttle:*' }";
    let run = |limit: &str, spec: &str| {
        // A Redis with nothing in it, as after `flush_on_reset`.
        endpoint.flushall().unwrap();
        let told = told(&redis, "throttle", limit, spec);
        assert_eq!(told.outcome, Outcome::Pass, "{limit}: {:?}", told.statuses);
        told
    };
    let gets = |path: &str, statuses: &[u16]| -> String {
        (statuses.iter())
            .map(|status| request("GET", path, &status.to_string()))
            .collect()
    };

    let burst = at_once(
        &[("GET", "/burst"); 5],
        "status: { one_of: [200, 429] }, counts: { 200: 3, 429: 2 }",
    );
    // What a second long limit refuses, and what it takes again once its time went by.
    let long = gets("/long", &[200, 200, 200, 200, 200, 429])
        + "  - { type: sleep, name: until it takes more, seconds: 3 }\n"
        + &gets("/long", &[200]);
    // The count of `/strict` begins after the first wait, and is not of it.
    let strict = |status| request("POST", "/strict", status);
    let strict = gets("/a", &[200; 4]) + &strict("200") + &gets("/a", &[200]) + &strict("429");
    for (name, steps) in [
        (
            "one after a full window",
            gets("/burst", &[200, 200]) + &burst + &gets("/burst", &[200]),
        ),
        ("many in a row", gets("/a", &[200; 10])),
        ("a longer window", long),
        ("a count that began after a wait", strict),
    ] {
        let slept = run("", &spec_of("", &steps));
        assert!(slept.did.waits > 0 && slept.did.cleared == 0, "{name}");
        let cleared = run(CLEAR, &spec_of("", &steps));
        assert_eq!(cleared.statuses, slept.statuses, "{name}");
        let (before, after) = (slept.did.waited_ms, cleared.did.waited_ms);
        assert!(cleared.did.cleared > 0 && after < before / 2, "{name}");
        assert_eq!((slept.warning, cleared.warning), (None, None), "{name}");

        let keep = "requires: { keep_rate_limit: true }\n";
        let kept = run(CLEAR, &spec_of(keep, &steps));
        assert_eq!(kept.statuses, slept.statuses, "{name}");
        assert!(kept.did.waits > 0 && kept.did.cleared == 0, "{name}");
        assert_eq!(kept.warning, None, "{name}");
    }

    // The list of a sliding window has the times in it: it waits.
    let told = run(CLEAR, &spec_of("", &gets("/sliding", &[200; 7])));
    assert!(told.did.waits > 0 && told.did.cleared == 0);
    let warning = told.warning.unwrap();
    assert!(warning.contains("not a count"), "{warning}");

    // A name that no key has.
    let other = ", clear: { redis: 'limiter:*' }";
    let told = run(other, &spec_of("", &gets("/b", &[200; 5])));
    assert!(told.did.waits > 0 && told.did.cleared == 0);
    let warning = told.warning.unwrap();
    assert!(
        warning.contains("no key") && warning.contains("limiter:*"),
        "{warning}"
    );
    endpoint.flushall().unwrap();
}

/// A spec made by chance out of `seed`: routes of every kind, bursts and pauses.
fn by_chance(seed: u64, steps: usize) -> String {
    const ROUTES: [(&str, &str); 7] = [
        ("GET", "/a"),
        ("GET", "/b"),
        ("POST", "/strict"),
        ("POST", "/c"),
        ("PUT", "/long/x"),
        ("GET", "/minute/x"),
        ("POST", "/block/x"),
    ];
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut below = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % n
    };
    // Half of the requests go to one route, so that its longer limits are reached.
    let often = ROUTES[below(7) as usize];
    let any = "status: { one_of: [200, 429] }";
    let mut out = String::new();
    for _ in 0..steps {
        let mut route = || match below(2) {
            0 => often,
            _ => ROUTES[below(7) as usize],
        };
        let (one, two) = (route(), route());
        out += &match below(10) {
            0 => format!(
                "  - {{ type: sleep, name: s, seconds: {} }}\n",
                1 + below(3)
            ),
            1 => at_once(&vec![one; 2 + below(4) as usize], any),
            2 => at_once(&[one, two, one, two], any),
            _ => request(one.0, one.1, "{ one_of: [200, 429] }"),
        };
    }
    spec_of("", &out)
}

/// `ANABASIS_TEST_SEQUENCES=<how many>x<steps>+<first seed>` for more than the ones of each change.
#[test]
fn by_chance_no_answer_changes_when_the_rate_limit_is_cleared() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(redis) = load_live_redis() else {
        return;
    };
    let wanted = std::env::var("ANABASIS_TEST_SEQUENCES").unwrap_or("32x25+1".into());
    let wanted: Vec<u64> = (wanted.split(['x', '+']))
        .map(|n| n.parse().unwrap())
        .collect();
    let [many, steps, first] = wanted[..] else {
        panic!("ANABASIS_TEST_SEQUENCES=<how many>x<steps>+<first seed>")
    };
    let endpoint = RedisEndpoint::loopback(redis.port, redis.password.clone());
    endpoint.flushall().unwrap();
    let run = |seed: u64, turn: &str, clears: bool| {
        let name = format!("limit-{seed}-{turn}");
        let clear = format!(", clear: {{ redis: '{name}:*' }}");
        let spec = by_chance(seed, steps as usize);
        let clear = if clears { clear.as_str() } else { "" };
        told(&redis, &name, clear, &spec)
    };
    let next = std::sync::atomic::AtomicU64::new(first);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..many.min(16) {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if seed >= first + many {
                        break;
                    }
                    let (slept, cleared) = std::thread::scope(|both| {
                        let slept = both.spawn(|| run(seed, "slept", false));
                        let cleared = run(seed, "cleared", true);
                        (slept.join().unwrap(), cleared)
                    });
                    results.lock().unwrap().push((seed, slept, cleared));
                }
            });
        }
    });
    let results = results.into_inner().unwrap();
    let (mut asked, mut refused, mut before, mut after) = (0, 0, 0, 0);
    let (mut edge, mut wrong) = (0, 0);
    for (seed, slept, cleared) in &results {
        let all = slept.statuses.iter().flatten();
        refused += all.clone().filter(|(_, status)| *status == 429).count();
        asked += all.count();
        before += slept.did.waited_ms;
        after += cleared.did.waited_ms;
        // From the first difference on, the two services counted something else.
        let mut both = slept.statuses.iter().zip(&cleared.statuses);
        if let Some(at) = both.position(|(slept, cleared)| slept != cleared) {
            // Whoever was refused would have been let in some ms later, and on a busy machine the two
            // are not at that moment together. A wrong clock is wrong by a whole wait: 900 ms and more.
            let left = (0..slept.statuses[at].len())
                .filter(|i| slept.statuses[at][*i] != cleared.statuses[at][*i])
                .map(|i| slept.left[at][i].max(cleared.left[at][i]));
            let left = left.max().unwrap();
            let by_chance = left <= 200;
            edge += usize::from(by_chance);
            wrong += usize::from(!by_chance);
            println!(
                "seed {seed}, request step {at}, {left} ms before the end: {:?} without `clear`, {:?} with it",
                slept.statuses[at], cleared.statuses[at]
            );
        }
    }
    println!(
        "{} sequences of {steps} steps from seed {first}: {asked} requests, {refused} refused, waited {before} ms without `clear` and {after} ms with it, {wrong} different, {edge} on the edge of a window",
        results.len()
    );
    assert_eq!(wrong, 0);
    assert!(
        edge * 10 <= results.len(),
        "too many on an edge to say anything"
    );
    assert!(refused > 0 && after * 2 < before);
    endpoint.flushall().unwrap();
}

#[test]
fn live_env_gate_parses_values_and_rejects_unknown_tokens() {
    for off in [
        None,
        Some(""),
        Some("  "),
        Some("0"),
        Some("false"),
        Some("FALSE"),
    ] {
        assert!(!live_env::require_live_from(off, "postgres"), "{off:?}");
        assert!(!live_env::require_live_from(off, "mysql"), "{off:?}");
        assert!(!live_env::require_live_from(off, "redis"), "{off:?}");
        assert!(!live_env::require_live_from(off, "python3"), "{off:?}");
    }
    for all in [
        Some("1"),
        Some("true"),
        Some("TRUE"),
        Some("all"),
        Some(" ALL "),
    ] {
        assert!(live_env::require_live_from(all, "postgres"), "{all:?}");
        assert!(live_env::require_live_from(all, "mysql"), "{all:?}");
        assert!(live_env::require_live_from(all, "redis"), "{all:?}");
        assert!(live_env::require_live_from(all, "python3"), "{all:?}");
    }
    assert!(live_env::require_live_from(Some("python3"), "python3"));
    assert!(!live_env::require_live_from(Some("python3"), "postgres"));
    assert!(live_env::require_live_from(Some("mysql"), "mysql"));
    assert!(!live_env::require_live_from(Some("mysql"), "redis"));
    assert!(live_env::require_live_from(
        Some("postgres, redis"),
        "postgres"
    ));
    assert!(live_env::require_live_from(
        Some("postgres, redis"),
        "redis"
    ));
    assert!(!live_env::require_live_from(
        Some("postgres, redis"),
        "python3"
    ));

    assert!(
        std::panic::catch_unwind(|| live_env::require_live_from(Some("postgress"), "postgres"))
            .is_err(),
        "unknown token must panic instead of silently skipping"
    );
}
