use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::database::override_pg_dbname;
use super::*;
use crate::config::{HookSpec, ProjectConfig};

fn level2_config() -> ProjectConfig {
    ProjectConfig::parse_str(
        r#"
version: 2
repo: ./repo
workdir: .anabasis
services:
  shop-api:
    port: 18080
    log_file: logs/public.log
    pid_file: pids/public.pid
  admin-api:
    port: 18081
    log_file: logs/admin.log
database:
  kind: postgres
  port: 55432
  database: app_verify
  template: app_clean
  admin_url: "host=127.0.0.1 port={{database.port}} user=postgres password=postgres dbname=postgres"
  role:
    name: app_repro
    password: qa-password
redis:
  port: 56379
  password: verify
  flush_on_reset: true
providers:
  port_base: 59993
  max_per_run: 6
slots:
  default: 3
  max: 8
  port_offset: { base: 2000, step: 100 }
  ports:
    kafka: 59092
    mock_gw: 59990
  env:
    SLOT_ID: "{{slot}}"
    COMMIT_SHA: "{{sha}}"
    ROOT_DIR: "{{worktree}}"
    WORK_DIR: "{{workdir}}"
    PUBLIC_PORT: "{{services.shop-api.port}}"
    PG_PORT: "{{database.port}}"
    REDIS_PORT: "{{redis.port}}"
    KAFKA_PORT: "{{ports.kafka}}"
    ENC_KEY_A: "{{random_hex_32}}"
    ENC_KEY_B: "{{random_hex_32}}"
lifecycle:
  up: "echo up {{services}} {{env_file}}"
  down: "echo down"
"#,
    )
    .unwrap()
}

fn fake_sha(ch: char) -> String {
    ch.to_string().repeat(40)
}

/// Retries `try_lock_slot` briefly after a local `drop(lock)`: when sibling tests in the
/// same process are between `fork` and `exec`, a child briefly inherits the fd until `exec`
/// closes `O_CLOEXEC` descriptors.
fn wait_lock_slot(wb: &Workbench, slot: u8) -> File {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(f) = wb.try_lock_slot(slot).unwrap() {
            return f;
        }
        assert!(
            Instant::now() < deadline,
            "slot {slot} lock did not release within 2s after drop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn unlock_and_drop(f: File) {
    let _ = f.unlock();
    drop(f);
}

fn wait_reserve_slots(wb: &Workbench, shas: &[&str]) -> Vec<Arc<SlotReservation>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(rs) = wb.try_reserve_slots(shas).unwrap() {
            return rs;
        }
        assert!(
            Instant::now() < deadline,
            "slots did not become free within 2s after drop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn init_git_repo(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]).unwrap();
    std::fs::write(dir.join("app.txt"), "v1\n").unwrap();
    git(dir, &["add", "."]).unwrap();
    git(
        dir,
        &[
            "-c",
            "user.email=test@example.test",
            "-c",
            "user.name=test",
            "commit",
            "-q",
            "-m",
            "commit 1",
        ],
    )
    .unwrap();
    let sha1 = git(dir, &["rev-parse", "HEAD"]).unwrap();

    std::fs::write(dir.join("app.txt"), "v2\n").unwrap();
    git(dir, &["add", "."]).unwrap();
    git(
        dir,
        &[
            "-c",
            "user.email=test@example.test",
            "-c",
            "user.name=test",
            "commit",
            "-q",
            "-m",
            "commit 2",
        ],
    )
    .unwrap();
    let sha2 = git(dir, &["rev-parse", "HEAD"]).unwrap();
    (sha1, sha2)
}

fn test_workbench(dir: &Path, repo: Option<PathBuf>, slots: u8) -> Workbench {
    let cfg = level2_config();
    Workbench::from_config(
        cfg,
        dir.to_path_buf(),
        Some(dir.join(".anabasis")),
        repo,
        Some(slots),
    )
    .unwrap()
}

#[test]
fn slot_context_computes_deterministic_ports_and_renders_env_templates() {
    let cfg = level2_config();
    let workdir = std::env::temp_dir().join("anabasis-test-wd");
    let worktree = std::env::temp_dir().join("anabasis-test-wt");
    let sha = fake_sha('a');

    let ctx0 = SlotContext::new(&cfg, 0, &sha, workdir.clone(), worktree.clone()).unwrap();
    // What a run knows, and what the readers of a map take for known, are the same names.
    let known = ctx0.runtime_templates(None);
    for name in [
        "slot",
        "run_id",
        "random_uuid",
        "workdir",
        "worktree",
        "sha",
        "sha7",
    ] {
        assert!(known.contains_key(name), "{name}");
    }
    assert!(
        known.keys().all(|name| super::is_run_name(name)),
        "{known:?}"
    );
    for name in [
        "run_di",
        "order.id",
        "database.url",
        "aws.regin",
        "containers.db",
    ] {
        assert!(!super::is_run_name(name), "{name}");
    }
    assert_eq!(ctx0.offset, 0);
    assert_eq!(ctx0.service_ports["shop-api"], 18080);
    assert_eq!(ctx0.service_ports["admin-api"], 18081);
    assert_eq!(ctx0.database_port, Some(55432));
    assert_eq!(ctx0.redis_port, Some(56379));
    assert_eq!(ctx0.provider_port_base, 59993);
    assert_eq!(ctx0.provider_port(2).unwrap(), 59995);
    assert_eq!(ctx0.aux_ports["kafka"], 59092);

    let ctx2 = SlotContext::new(&cfg, 2, &sha, workdir.clone(), worktree.clone()).unwrap();
    // offset = 2000 + 100 * 2 = 2200
    assert_eq!(ctx2.offset, 2200);
    assert_eq!(ctx2.service_ports["shop-api"], 20280);
    assert_eq!(ctx2.service_ports["admin-api"], 20281);
    assert_eq!(ctx2.database_port, Some(57632));
    assert_eq!(ctx2.redis_port, Some(58579));
    assert_eq!(ctx2.provider_port_base, 62193);
    assert_eq!(ctx2.aux_ports["kafka"], 61292);

    let env = ctx2.render_slot_env(&cfg).unwrap();
    assert_eq!(env["SLOT_ID"], "2");
    assert_eq!(env["COMMIT_SHA"], sha);
    assert_eq!(env["ROOT_DIR"], worktree.display().to_string());
    assert_eq!(env["WORK_DIR"], workdir.display().to_string());
    assert_eq!(env["PUBLIC_PORT"], "20280");
    assert_eq!(env["PG_PORT"], "57632");
    assert_eq!(env["REDIS_PORT"], "58579");
    assert_eq!(env["KAFKA_PORT"], "61292");
    assert_eq!(env["ENC_KEY_A"].len(), 64);
    assert!(env["ENC_KEY_A"].chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        env["ENC_KEY_A"], env["ENC_KEY_B"],
        "same random_hex_32 must be shared within one render_slot_env call"
    );
    // Without `lifecycle.up`, each service has its environment made apart.
    assert_eq!(ctx2.render_slot_env(&cfg).unwrap(), env);
    let next = ctx2.fresh_run().render_slot_env(&cfg).unwrap();
    assert_ne!(next["ENC_KEY_A"], env["ENC_KEY_A"]);

    let admin = ctx2.database_admin_url(&cfg).unwrap().unwrap();
    assert!(admin.contains("port=57632"), "{admin}");
    let target_admin = ctx2
        .database_admin_url_for_db(&cfg, "app_verify")
        .unwrap()
        .unwrap();
    assert!(target_admin.contains("dbname=app_verify"), "{target_admin}");
    assert!(target_admin.contains("port=57632"), "{target_admin}");

    // What a template hides from the validation of the file is looked at once it is filled in.
    let mut remote = cfg.clone();
    let db = remote.database.as_mut().unwrap();
    db.admin_url = Some("host=db.example.com port={{database.port}} user=postgres".into());
    db.url = Some("postgres://u:p@127.0.0.1:{{database.port}}/shop?host=db.example.com".into());
    for refused in [ctx2.database_admin_url(&remote), ctx2.database_url(&remote)] {
        let why = format!("{:#}", refused.unwrap_err());
        assert!(why.contains("loopback"), "{why}");
    }

    let mut admin_url = |address: &str| {
        remote.database.as_mut().unwrap().admin_url = Some(address.into());
        remote.clone()
    };
    // The client here reads 127.0.0.1 in this one, and `psql` reads 10.0.0.7.
    let two_readings = admin_url("postgres://10.0.0.7:5432/x@127.0.0.1/postgres?user=admin");
    let why = ctx2.database_admin_url(&two_readings).unwrap_err();
    assert!(format!("{why:#}").contains("%40"), "{why:#}");
    // The text of one that was looked at, with another database, may be of another host.
    let quoted = admin_url(
        "host=127.0.0.1 user=postgres dbname='postgres hostaddr=10.0.0.7 application_name=x'",
    );
    ctx2.database_admin_url(&quoted).unwrap();
    let why = ctx2.database_admin_url_for_db(&quoted, "shop");
    let why = format!("{:#}", why.unwrap_err());
    assert!(why.contains("loopback"), "{why}");

    // Unknown placeholder fails, Go-template `{{.State}}` passes through untouched.
    let empty = BTreeMap::new();
    assert!(
        ctx2.render_template("{{ports.missing}}", "", &empty)
            .is_err()
    );
    assert_eq!(
        ctx2.render_template(
            "docker inspect --format '{{.State.Status}}' {{slot}}",
            "",
            &empty
        )
        .unwrap(),
        "docker inspect --format '{{.State.Status}}' 2"
    );
}

#[test]
fn concurrent_slot_locking_prevents_double_allocation_and_reuses_released_slots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let wb = test_workbench(&root, None, 2);
    let (a, b, c) = (fake_sha('a'), fake_sha('b'), fake_sha('c'));

    // Reserve slot 0 for SHA a.
    let r1 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
    assert_eq!(r1[0].instance.slot, 0);
    wb.write_slot_instance(&r1[0].instance).unwrap();

    // Reserve second slot for same SHA a -> gets slot 1 while slot 0 is locked.
    let r2 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
    assert_eq!(r2[0].instance.slot, 1);
    wb.write_slot_instance(&r2[0].instance).unwrap();

    // Both slots are locked -> third caller gets None (must wait).
    assert!(wb.try_reserve_slots(&[&b]).unwrap().is_none());
    assert!(wb.try_reserve_slots(&[&a]).unwrap().is_none());

    // More distinct SHAs than total slots -> immediate error, never waits.
    assert!(wb.try_reserve_slots(&[&a, &b, &c]).is_err());

    // Same SHA repeated shares one slot (fits in 1 free slot).
    drop(r2);
    let r3 = wait_reserve_slots(&wb, &[&a, &a]);
    assert_eq!(r3.len(), 2);
    assert_eq!(r3[0].instance.slot, 1);
    assert_eq!(r3[1].instance.slot, 1);

    // Concurrent thread cannot lock slot 0 or slot 1 while held here.
    let wb_clone = wb.clone();
    let blocked = std::thread::spawn(move || {
        (
            wb_clone.try_lock_slot(0).unwrap().is_none(),
            wb_clone.try_lock_slot(1).unwrap().is_none(),
        )
    })
    .join()
    .unwrap();
    assert_eq!(blocked, (true, true));

    drop(r1);
    drop(r3);
}

#[test]
fn git_worktree_create_reuse_prune_after_delete_and_refuse_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let (sha1, sha2) = init_git_repo(&repo);
    let wb = test_workbench(&root, Some(repo.clone()), 2);

    let wt = wb.clean_worktree_candidates(&sha1)[0].clone();
    assert!(wt.starts_with(wb.worktrees_dir()));

    // 1. Create clean worktree at sha1.
    wb.ensure_worktree(&sha1, &wt).unwrap();
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);
    assert_eq!(std::fs::read_to_string(wt.join("app.txt")).unwrap(), "v1\n");
    verify_clean_worktree(&wt).unwrap();

    // 2. Reuse existing worktree without error.
    wb.ensure_worktree(&sha1, &wt).unwrap();

    // 3. Refuse dirty worktree (tracked edit or untracked file).
    std::fs::write(wt.join("untracked.txt"), "dirty").unwrap();
    let dirty_err = verify_clean_worktree(&wt).unwrap_err().to_string();
    assert!(dirty_err.contains("untracked.txt"), "{dirty_err}");
    std::fs::remove_file(wt.join("untracked.txt")).unwrap();
    verify_clean_worktree(&wt).unwrap();

    // 4. Simulate interrupted worktree creation (missing `.git`, leftover junk) -> prune & recreate.
    std::fs::remove_file(wt.join(".git")).unwrap();
    std::fs::write(wt.join("junk"), "leftover").unwrap();
    wb.ensure_worktree(&sha1, &wt).unwrap();
    assert!(!wt.join("junk").exists());
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);

    // 5. Manually deleted worktree dir -> prune & recreate.
    std::fs::remove_dir_all(&wt).unwrap();
    wb.ensure_worktree(&sha1, &wt).unwrap();
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);

    // 6. Second SHA gets its own worktree path.
    let wt2 = wb.clean_worktree_candidates(&sha2)[0].clone();
    assert_ne!(wt, wt2);
    wb.ensure_worktree(&sha2, &wt2).unwrap();
    assert_eq!(
        std::fs::read_to_string(wt2.join("app.txt")).unwrap(),
        "v2\n"
    );
}

#[test]
fn orphan_mutant_guard_drops_on_early_error_and_recovers_after_crash() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let down_log = root.join("down-invocations.txt");
    let down_cmd = format!(
        "node -e \"require('fs').appendFileSync('{}', 'down\\n')\"",
        down_log.display().to_string().replace('\\', "/")
    );
    let down_yaml = serde_json::to_string(&down_cmd).unwrap();

    let cfg = ProjectConfig::parse_str(&format!(
        r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
slots: {{ default: 2, max: 4 }}
lifecycle:
  up: "echo up"
  down: {down_yaml}
"#
    ))
    .unwrap();
    let wb = Workbench::from_config(
        cfg,
        root.clone(),
        Some(root.join(".anabasis")),
        None,
        Some(2),
    )
    .unwrap();

    let sha = fake_sha('a');
    let mutant_wt = wb.mutant_worktree_path(&sha, "0123456789ab");
    std::fs::create_dir_all(&mutant_wt).unwrap();
    let lock_name = Workbench::mutant_lock_name(&sha, "0123456789ab");

    // 1. Early error path: Drop runs `lifecycle.down` and removes the slot marker.
    let early_err = || -> Result<()> {
        let _guard = wb.register_mutant_on_slot(0, &mutant_wt, &sha, &lock_name)?;
        assert!(wb.mutant_marker_path(0)?.exists());
        bail!("simulated failure mid-run")
    };
    assert!(early_err().is_err());
    assert!(
        !wb.mutant_marker_path(0).unwrap().exists(),
        "Drop should remove mutant marker after teardown"
    );
    assert_eq!(
        std::fs::read_to_string(&down_log).unwrap().lines().count(),
        1
    );

    // 2. Crash without Drop (std::mem::forget): marker remains on slot 0.
    {
        let guard = wb
            .register_mutant_on_slot(0, &mutant_wt, &sha, &lock_name)
            .unwrap();
        std::mem::forget(guard);
    }
    assert!(wb.mutant_marker_path(0).unwrap().exists());

    // While another mutant process holds the mutant lock, slot 0 is treated as busy.
    let (mutant_lock, _) = wb.lock_mutant(&sha, "0123456789ab").unwrap();
    assert!(wb.try_lock_slot(0).unwrap().is_none());
    assert!(wb.mutant_marker_path(0).unwrap().exists());
    drop(mutant_lock);

    // Once the mutant lock is free, acquiring slot 0 automatically tears down remnants & clears marker.
    let slot_lock = wait_lock_slot(&wb, 0);
    assert!(!wb.mutant_marker_path(0).unwrap().exists());
    assert_eq!(
        std::fs::read_to_string(&down_log).unwrap().lines().count(),
        2
    );
    drop(slot_lock);
}

#[test]
fn template_status_and_allow_create_false_refuses_to_recreate() {
    assert_eq!(
        TemplateStatus::from_comment(Some("abc"), "abc"),
        TemplateStatus::MatchesSha
    );
    assert_eq!(
        TemplateStatus::from_comment(None, "abc"),
        TemplateStatus::Missing
    );
    assert_eq!(
        TemplateStatus::from_comment(Some("def"), "abc"),
        TemplateStatus::DifferentSha("def".into())
    );
    assert_eq!(
        TemplateStatus::from_comment(Some(""), "abc"),
        TemplateStatus::DifferentSha(String::new())
    );

    // With allow_create = false and no running Postgres, ensure_template MUST refuse
    // without running teardown or up hooks (Lesson U4).
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let teardown_marker = root.join("teardown-ran");
    let teardown_cmd = format!(
        "node -e \"require('fs').writeFileSync('{}', 'boom')\"",
        teardown_marker.display().to_string().replace('\\', "/")
    );
    let teardown_yaml = serde_json::to_string(&teardown_cmd).unwrap();
    let cfg = ProjectConfig::parse_str(&format!(
        r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
database:
  kind: postgres
  port: 1
  database: app_verify
  template: app_clean
slots: {{ default: 1, max: 2 }}
lifecycle:
  up: "echo should-not-run"
  teardown: {teardown_yaml}
"#
    ))
    .unwrap();
    let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
    let ctx = SlotContext::new(
        &wb.config,
        0,
        fake_sha('b'),
        wb.workdir.clone(),
        root.clone(),
    )
    .unwrap();

    let err = wb
        .ensure_template(&ctx, &["api".to_string()], false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("allow_create = false"), "{err}");
    assert!(
        !teardown_marker.exists(),
        "allow_create = false must never run teardown/up"
    );
}

#[test]
fn hook_enforces_precedence_timeout_and_redacts_secrets_in_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cfg = ProjectConfig::parse_str(
        r#"
version: 2
workdir: .anabasis
services:
  api: { port: 18080 }
env_guard:
  dead_proxy: http://127.0.0.1:9
  flag_prefix: VERIFY_
slots:
  default: 1
  max: 2
  env:
    SLOT_OVERRIDE: "from-slot-{{slot}}"
lifecycle:
  up: "echo ok"
"#,
    )
    .unwrap();
    let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
    let ctx = SlotContext::new(
        &wb.config,
        0,
        fake_sha('c'),
        wb.workdir.clone(),
        root.clone(),
    )
    .unwrap();

    // 1. Slot env and dead_proxy override conflicting reproduction env/flags.
    let print_hook = HookSpec::Command(
            "node -e \"console.log(JSON.stringify({slotVar:process.env.SLOT_OVERRIDE,proxy:process.env.HTTPS_PROXY,flag:process.env.VERIFY_OK}))\"".into(),
        );
    let flags = BTreeMap::from([("VERIFY_OK".into(), "true".into())]);
    let extra = BTreeMap::from([("SLOT_OVERRIDE".into(), "from-repro".into())]);
    let out = wb
        .run_hook(
            "check",
            &print_hook,
            &ctx,
            &flags,
            &extra,
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["slotVar"], "from-slot-0");
    assert_eq!(parsed["proxy"], "http://127.0.0.1:9");
    assert_eq!(parsed["flag"], "true");

    // 2. Failing hook output scrubs JWTs and runtime secrets.
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
    let fail_hook = HookSpec::Command(format!(
        "node -e \"console.error('leaked {jwt} and super-secret-999'); process.exit(1)\""
    ));
    let err = wb
        .run_hook(
            "fail",
            &fail_hook,
            &ctx,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &["super-secret-999".to_string()],
        )
        .unwrap_err()
        .to_string();
    assert!(!err.contains(jwt), "JWT leaked in hook error: {err}");
    assert!(!err.contains("super-secret-999"), "secret leaked: {err}");
    assert!(err.contains("<redacted-jwt>"), "{err}");
    assert!(err.contains("<redacted>"), "{err}");

    // 3. Timeout kills slow hook.
    let slow_hook = HookSpec::Detailed(crate::config::HookDetail {
        command: "node -e \"setTimeout(() => {}, 15000)\"".into(),
        cwd: None,
        timeout_s: Some(1),
        env: BTreeMap::new(),
    });
    let err = wb
        .run_hook(
            "slow",
            &slow_hook,
            &ctx,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        )
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("timed out"),
        "expected timeout error, got: {err:#}"
    );
}

#[test]
fn prepare_mutant_worktree_applies_patch_and_leaves_clean_worktree_intact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let (sha1, _) = init_git_repo(&repo);
    let wb = test_workbench(&root, Some(repo), 2);

    let clean_wt = wb.clean_worktree_candidates(&sha1)[0].clone();
    wb.ensure_worktree(&sha1, &clean_wt).unwrap();

    let patch = concat!(
        "diff --git a/app.txt b/app.txt\n",
        "--- a/app.txt\n",
        "+++ b/app.txt\n",
        "@@ -1 +1 @@\n",
        "-v1\n",
        "+mutated\n",
    );
    let mutant_wt = wb
        .prepare_mutant_worktree(&sha1, "deadbeef1234", patch.as_bytes(), &["app.txt".into()])
        .unwrap();
    assert!(mutant_wt.starts_with(wb.mutants_dir()));
    assert_eq!(
        std::fs::read_to_string(mutant_wt.join("app.txt")).unwrap(),
        "mutated\n"
    );
    assert_eq!(
        std::fs::read_to_string(clean_wt.join("app.txt")).unwrap(),
        "v1\n"
    );
    verify_clean_worktree(&clean_wt).unwrap();

    // Re-applying on the same mutant worktree resets cleanly and does not double-apply.
    wb.prepare_mutant_worktree(&sha1, "deadbeef1234", patch.as_bytes(), &["app.txt".into()])
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(mutant_wt.join("app.txt")).unwrap(),
        "mutated\n"
    );

    // Wrong declared file list is rejected.
    assert!(
        wb.prepare_mutant_worktree(
            &sha1,
            "deadbeef1234",
            patch.as_bytes(),
            &["other.txt".into()],
        )
        .is_err()
    );
}

#[test]
fn down_slots_tears_down_idle_slots_and_skips_locked_slots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let teardown_log = root.join("teardown.log");
    let teardown_cmd = format!(
        "node -e \"require('fs').appendFileSync('{}', 'slot=' + process.env.ANABASIS_SLOT + '\\n')\"",
        teardown_log.display().to_string().replace('\\', "/")
    );
    let teardown_yaml = serde_json::to_string(&teardown_cmd).unwrap();
    let cfg = ProjectConfig::parse_str(&format!(
        r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
slots: {{ default: 2, max: 4 }}
lifecycle:
  up: "echo up"
  down: "echo down"
  teardown: {teardown_yaml}
"#
    ))
    .unwrap();
    let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(2)).unwrap();

    let (a, b) = (fake_sha('a'), fake_sha('b'));
    let r0 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
    wb.write_slot_instance(&r0[0].instance).unwrap();
    let r1 = wb.try_reserve_slots(&[&b]).unwrap().unwrap();
    wb.write_slot_instance(&r1[0].instance).unwrap();

    // Keep slot 0 locked; release slot 1 and wait until OS lock is observable as free.
    drop(r1);
    unlock_and_drop(wait_lock_slot(&wb, 1));

    let lines = wb.down_slots(None).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("slot 0") && lines[0].contains("in use"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("slot 1") && lines[1].contains("torn down"),
        "{lines:?}"
    );

    let logged = std::fs::read_to_string(&teardown_log).unwrap();
    assert_eq!(logged.trim(), "slot=1");
    assert_eq!(wb.list_slot_instances().unwrap().len(), 1);

    // Release slot 0 and tear down specifically `--slot 0`.
    drop(r0);
    unlock_and_drop(wait_lock_slot(&wb, 0));
    let lines = wb.down_slots(Some(0)).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("slot 0") && lines[0].contains("torn down"));
    assert!(wb.list_slot_instances().unwrap().is_empty());
}

#[test]
fn absolutizes_workdir_and_worktree_in_level1_and_level2() {
    // Level 1 with relative config_dir (`.`) and relative workdir (`.anabasis`)
    let l1_cfg = ProjectConfig::parse_str(
        r#"
version: 2
workdir: ./.anabasis-l1-test
services:
  api:
    url: http://127.0.0.1:3000
"#,
    )
    .unwrap();
    let l1_wb =
        Workbench::from_config(l1_cfg.clone(), PathBuf::from("."), None, None, None).unwrap();
    assert!(l1_wb.config_dir.is_absolute(), "{:?}", l1_wb.config_dir);
    assert!(l1_wb.workdir.is_absolute(), "{:?}", l1_wb.workdir);
    assert_ne!(l1_wb.config_dir, Path::new("."));

    let l1_ctx = SlotContext::new(
        &l1_cfg,
        0,
        "",
        PathBuf::from("./.anabasis-l1-test"),
        PathBuf::from("."),
    )
    .unwrap();
    let empty = BTreeMap::new();
    let l1_wd = l1_ctx.render_template("{{workdir}}", "", &empty).unwrap();
    let l1_wt = l1_ctx.render_template("{{worktree}}", "", &empty).unwrap();
    assert!(Path::new(&l1_wd).is_absolute(), "L1 workdir={l1_wd}");
    assert!(Path::new(&l1_wt).is_absolute(), "L1 worktree={l1_wt}");
    assert_ne!(l1_wt, ".");
    assert!(!l1_wd.starts_with("./"), "L1 workdir={l1_wd}");

    // Level 2 with relative config_dir, workdir, repo, and not-yet-created worktree path
    let l2_cfg = ProjectConfig::parse_str(
        r#"
version: 2
repo: .
workdir: ./.anabasis-l2-test
services:
  api:
    port: 18080
slots:
  default: 1
  max: 2
  env:
    ROOT_PATH: "{{worktree}}"
    WORK_PATH: "{{workdir}}"
lifecycle:
  up: "echo up"
"#,
    )
    .unwrap();
    let l2_wb = Workbench::from_config(
        l2_cfg.clone(),
        PathBuf::from("."),
        Some(PathBuf::from("./.anabasis-override")),
        Some(PathBuf::from(".")),
        Some(1),
    )
    .unwrap();
    assert!(l2_wb.config_dir.is_absolute());
    assert!(l2_wb.workdir.is_absolute());
    assert!(l2_wb.repo.as_ref().unwrap().is_absolute());
    assert!(!l2_wb.workdir.to_string_lossy().contains("/./"));

    let l2_ctx = SlotContext::new(
        &l2_cfg,
        0,
        fake_sha('d'),
        PathBuf::from("./.anabasis-override"),
        PathBuf::from("./.anabasis-override/worktrees/ddddddd"),
    )
    .unwrap();
    let rendered = l2_ctx.render_slot_env(&l2_cfg).unwrap();
    assert!(
        Path::new(&rendered["WORK_PATH"]).is_absolute(),
        "L2 workdir={}",
        rendered["WORK_PATH"]
    );
    assert!(
        Path::new(&rendered["ROOT_PATH"]).is_absolute(),
        "L2 worktree={}",
        rendered["ROOT_PATH"]
    );
    assert!(
        !rendered["ROOT_PATH"].starts_with("./"),
        "L2 worktree={}",
        rendered["ROOT_PATH"]
    );
}

#[test]
fn prepare_hook_omits_dead_proxy_while_build_and_up_enforce_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cfg = ProjectConfig::parse_str(
        r#"
version: 2
services:
  api:
    port: 18080
env_guard:
  dead_proxy: http://127.0.0.1:9
lifecycle:
  up: "echo up"
"#,
    )
    .unwrap();
    let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
    let ctx = SlotContext::new(&wb.config, 0, fake_sha('e'), wb.workdir.clone(), root).unwrap();

    #[cfg(unix)]
    let print_proxy = HookSpec::Command(
        "printf 'HTTP=%s|HTTPS=%s' \"${HTTP_PROXY:-}\" \"${HTTPS_PROXY:-}\"".to_string(),
    );
    #[cfg(windows)]
    let print_proxy = HookSpec::Command("echo HTTP=%HTTP_PROXY%^|HTTPS=%HTTPS_PROXY%".to_string());

    let prep_out = wb
        .run_hook(
            "prepare",
            &print_proxy,
            &ctx,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
    assert!(
        !prep_out.contains("http://127.0.0.1:9"),
        "lifecycle.prepare must not receive dead_proxy: {prep_out}"
    );

    for hook_name in ["build", "up", "reset"] {
        let out = wb
            .run_hook(
                hook_name,
                &print_proxy,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
            .unwrap();
        assert!(
            out.contains("HTTP=http://127.0.0.1:9") && out.contains("HTTPS=http://127.0.0.1:9"),
            "lifecycle.{hook_name} must enforce dead_proxy: {out}"
        );
    }
}

/// The number in a `pid_file` that was left behind may be of another process by now.
#[cfg(unix)]
#[test]
fn down_stops_the_process_of_the_pid_file_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("api.pid");
    let down = |file_age: Duration| {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(&pid_file, child.id().to_string()).unwrap();
        let file = File::options().write(true).open(&pid_file).unwrap();
        file.set_modified(std::time::SystemTime::now() - file_age)
            .unwrap();
        let config = "services: { api: { url: 'http://127.0.0.1:1', pid_file: api.pid } }";
        let config = ProjectConfig::parse_str(config).unwrap();
        let bench = Workbench::from_config(config, dir.path().to_path_buf(), None, None, None);
        let lines = std::thread::scope(|scope| {
            let down = scope.spawn(|| bench.unwrap().down_slots(None).unwrap());
            while !down.is_finished() {
                // Whoever starts a process has to ask how it ended, or its number stays taken.
                let _ = child.try_wait();
                std::thread::sleep(Duration::from_millis(10));
            }
            down.join().unwrap()
        });
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(!pid_file.exists());
        (alive, lines.join("\n"))
    };

    let (alive, said) = down(Duration::ZERO);
    assert!(!alive && said.contains("'api' stopped"), "{said}");
    let (alive, said) = down(Duration::from_secs(3600));
    assert!(alive && said.contains("left alone"), "{said}");
}

/// A name of the configuration is only a name, whatever is in it.
#[test]
fn a_name_does_not_add_options_to_the_address_of_the_database() {
    let config = "services: { api: { url: 'http://127.0.0.1:1' } }\ndatabase:\n  port: 5432\n  \
                  database: 'shop hostaddr=10.0.0.7'\n  \
                  role: { name: 'a host=db.example.com', password: \"it's hostaddr=10.0.0.7\" }\n";
    let config = ProjectConfig::parse_str(config).unwrap();
    let dsn = postgres_dsn(config.database.as_ref().unwrap(), 5432).unwrap();
    let read: postgres::Config = dsn.parse().unwrap();
    assert_eq!(
        read.get_hosts(),
        [postgres::config::Host::Tcp("127.0.0.1".into())]
    );
    assert!(read.get_hostaddrs().is_empty());
    assert_eq!(read.get_dbname(), Some("shop hostaddr=10.0.0.7"));
    assert_eq!(read.get_user(), Some("a host=db.example.com"));
    assert_eq!(read.get_password(), Some(&b"it's hostaddr=10.0.0.7"[..]));
}

/// The address with another database is made from one that was already looked at.
#[test]
fn another_database_name_never_changes_the_host() {
    for address in [
        "postgres://u:p@127.0.0.1:5432/shop",
        "postgres://u:p@localhost?host=127.0.0.1&hostaddr=127.0.0.1",
        "host=localhost port=5432 user=u password='a b' dbname=shop",
        "host=/var/run/postgresql,localhost user=u",
    ] {
        let read = |address: &str| address.parse::<postgres::Config>().unwrap();
        let (before, after) = (read(address), read(&override_pg_dbname(address, "other")));
        assert_eq!(after.get_dbname(), Some("other"), "{address}");
        assert_eq!(after.get_hosts(), before.get_hosts(), "{address}");
        assert_eq!(after.get_hostaddrs(), before.get_hostaddrs(), "{address}");
        assert_eq!(after.get_ports(), before.get_ports(), "{address}");
    }
}
