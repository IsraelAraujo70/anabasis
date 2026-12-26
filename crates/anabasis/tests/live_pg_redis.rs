//! Live integration tests against real Postgres and Redis instances.
//!
//! Activated when both `ANABASIS_TEST_PG_ADMIN_URL` and `ANABASIS_TEST_REDIS_PORT`
//! (and optional `ANABASIS_TEST_REDIS_PASSWORD`) are set in the environment.
//! When absent (e.g. local runs without containers), live tests print a skip
//! notice and exit cleanly unless `ANABASIS_TEST_REQUIRE_LIVE` is set (which turns
//! missing dependencies into a hard test failure); schema validation of the embedded
//! specs always runs.

#[path = "support/live_env.rs"]
mod live_env;

use std::collections::BTreeMap;

use anabasis::config::ProjectConfig;
use anabasis::lifecycle::{SlotContext, Workbench};
use anabasis::redis::RedisEndpoint;
use anabasis::runner::{self, Outcome, RunTarget};
use anabasis::spec::ReproductionSpec;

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

struct LiveEnv {
    pg_admin_url: String,
    pg_port: u16,
    redis_port: u16,
    redis_password: Option<String>,
}

fn load_live_env() -> Option<LiveEnv> {
    let pg_admin_url = std::env::var("ANABASIS_TEST_PG_ADMIN_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let redis_port = std::env::var("ANABASIS_TEST_REDIS_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok());

    match (pg_admin_url, redis_port) {
        (Some(pg_admin_url), Some(redis_port)) => {
            let pg_port = extract_pg_port(&pg_admin_url).unwrap_or(5432);
            let redis_password = std::env::var("ANABASIS_TEST_REDIS_PASSWORD")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Some(LiveEnv {
                pg_admin_url,
                pg_port,
                redis_port,
                redis_password,
            })
        }
        (pg, redis) => {
            let mut missing = Vec::new();
            if pg.is_none() {
                missing.push("postgres");
            }
            if redis.is_none() {
                missing.push("redis");
            }
            live_env::skip_or_fail(
                &missing,
                "live_pg_redis integration test: set ANABASIS_TEST_PG_ADMIN_URL and ANABASIS_TEST_REDIS_PORT to enable",
            );
            None
        }
    }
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
    let Some(env) = load_live_env() else {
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

#[test]
fn live_redis_seed_read_write_bullmq_queue_and_flushall() {
    let Some(env) = load_live_env() else {
        return;
    };

    let endpoint = RedisEndpoint::loopback(env.redis_port, env.redis_password.clone());

    // 1. Verify FLUSHALL wipes pre-existing keys cleanly.
    endpoint
        .set_ex("anabasis:pre_flush:sentinel", "stale", Some(60))
        .expect("seed sentinel before FLUSHALL");
    endpoint.flushall().expect("FLUSHALL on live Redis");
    let after_flush = endpoint.read_key("anabasis:pre_flush:sentinel").unwrap();
    assert_eq!(after_flush["exists"], false);

    let cfg_yaml = match &env.redis_password {
        Some(pw) => format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:19091\nredis:\n  port: {}\n  password: {pw}\n  flush_on_reset: true\n",
            env.redis_port
        ),
        None => format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:19091\nredis:\n  port: {}\n  flush_on_reset: true\n",
            env.redis_port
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
