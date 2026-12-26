use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::*;
use crate::config::ProjectConfig;

const TRANSFER_FORMAL_SPEC: &str = r#"
id: transfer-concurrent-debit
title: Concurrent transfers never overdraw the wallet and conform to Transfer.tla
source: formal/transfer/Transfer.tla AvailableNeverNegative
requires:
  services: [shop-api]
  env:
    PAYMENT_PROVIDER_ENABLED: "true"
  fixtures:
    - name: funded wallet
      sql: INSERT INTO "AccountWallet" (id, available) VALUES ('w1', 5);
formal:
  spec: formal/transfer/Transfer.tla
  cfg: formal/transfer/Transfer.cfg
  constants:
    InitialBalance: 5
    Amount: 1
    Fee: 1
  hidden: 4
  hidden_actions: [InternalStep]
  stutter: true
  limit: 100000
  probes:
    wallet:
      type: sql
      query: SELECT available::int AS available FROM "AccountWallet" WHERE id = 'w1'
    tx:
      type: sql
      query: SELECT status::text AS status FROM "Transaction" WHERE id = '{{tx_id}}'
  initial:
    probes: [wallet]
    state:
      available: { from: probe.wallet.0.available, as: int }
      status: { t1: "NONE", "...": 0 }
steps:
  - type: http
    name: submit transfer request
    service: shop-api
    method: POST
    path: /v1/transfers
    persona: customerA
    body: { amount: 1 }
    expect:
      status: 201
      body:
        - { path: status, equals: PROCESSING }
        - { path: deletedAt, equals: null }
    save:
      tx_id: id
    observe:
      action: OpenAndDebit
      params: ["t1"]
      probes: [wallet, tx]
      state:
        available: { from: probe.wallet.0.available, as: int }
        status:
          t1: { from: probe.tx.0.status, default: "NONE" }
          "...": 0
  - type: compute
    name: encode webhook basic header
    basic: { username: "qa-hook", password: "qa-password" }
    save: hook_auth
"#;

#[test]
fn parses_reproduction_with_formal_block_and_partial_state() {
    let spec = ReproductionSpec::parse_str(TRANSFER_FORMAL_SPEC).unwrap();
    assert_eq!(spec.id, "transfer-concurrent-debit");
    let formal = spec.formal.as_ref().unwrap();
    assert_eq!(formal.spec, "formal/transfer/Transfer.tla");
    assert_eq!(formal.hidden, Some(4));
    assert_eq!(formal.hidden_actions, ["InternalStep"]);
    assert_eq!(formal.stutter, Some(true));
    assert_eq!(formal.probes.len(), 2);
    let init_state = &formal.initial.as_ref().unwrap().state;
    assert!(
        init_state["status"]
            .get(everystate::conform::REST_KEY)
            .is_some()
    );

    // Verify `equals: null` deserialized as Some(Value::Null), not None.
    let Step::Http(http) = &spec.steps[0] else {
        panic!("expected http step");
    };
    assert_eq!(http.expect.body[1].equals, Some(serde_json::Value::Null));
    assert_eq!(
        http.observe.as_ref().unwrap().action.as_deref(),
        Some("OpenAndDebit")
    );
}

#[test]
fn rejects_invalid_formal_and_observe_blocks() {
    // Observe without top-level formal:
    let no_formal = r#"
id: missing-formal
title: Bad observe
source: test
steps:
  - type: sql
    name: check
    query: SELECT 1
    expect: [{ path: 0.x, exists: true }]
    observe:
      action: Step
"#;
    assert!(ReproductionSpec::parse_str(no_formal).is_err());

    // Observe referencing undeclared probe:
    let bad_probe = r#"
id: bad-probe
title: Bad probe
source: test
formal:
  spec: Spec.tla
steps:
  - type: sql
    name: check
    query: SELECT 1
    observe:
      probes: [missing]
      state: { x: 1 }
"#;
    assert!(ReproductionSpec::parse_str(bad_probe).is_err());

    // Observe params without action:
    let params_without_action = r#"
id: bad-params
title: Params without action
source: test
formal:
  spec: Spec.tla
steps:
  - type: sql
    name: check
    query: SELECT 1
    observe:
      params: ["t1"]
      state: { x: 1 }
"#;
    assert!(ReproductionSpec::parse_str(params_without_action).is_err());
}

#[test]
fn rejects_pt_br_aliases_and_unknown_fields() {
    let with_unknown_root = r#"
id: legacy-pt
title: Valid title
source: unit-test
titulo: Em portugues
steps:
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect: { status: 200 }
"#;
    let err = format!(
        "{:#}",
        ReproductionSpec::parse_str(with_unknown_root).unwrap_err()
    );
    assert!(
        err.contains("unknown field `titulo`"),
        "expected unknown root field error, got: {err}"
    );
}

#[test]
fn validates_cross_references_against_project_config() {
    let cfg = ProjectConfig::parse_str(
        r#"
services:
  shop-api: { url: http://127.0.0.1:18080 }
  admin-api: { url: http://127.0.0.1:18081 }
personas:
  customerA:
    service: shop-api
    auth: { type: bearer, token: qa-tok }
"#,
    )
    .unwrap();

    let spec = ReproductionSpec::parse_str(TRANSFER_FORMAL_SPEC).unwrap();
    spec.validate_against_config(&cfg).unwrap();

    // Persona belonging to shop-api used on admin-api is rejected.
    let wrong_service = TRANSFER_FORMAL_SPEC
        .replace("services: [shop-api]", "services: [admin-api]")
        .replace("service: shop-api", "service: admin-api");
    let spec_wrong = ReproductionSpec::parse_str(&wrong_service).unwrap();
    assert!(spec_wrong.validate_against_config(&cfg).is_err());
}

#[test]
fn enforces_origin_ip_flag_and_concurrent_group_status_subset() {
    let missing_flag = r#"
id: unflagged-ip
title: Uses x-forwarded-for without opt-in
source: test
steps:
  - type: http
    name: send forged ip
    service: shop-api
    method: GET
    path: /ping
    headers: { x-forwarded-for: "198.51.100.1" }
    expect: { status: 200 }
"#;
    assert!(ReproductionSpec::parse_str(missing_flag).is_err());

    let bad_group_status = r#"
id: bad-concurrent-group
title: Group status outside outer status
source: test
steps:
  - type: http_concurrent
    name: race
    requests:
      - { service: shop-api, method: POST, path: /x }
      - { service: shop-api, method: POST, path: /x }
    expect:
      status: { one_of: [201, 409] }
      responses:
        - { status: 500, body: [{ path: err, exists: true }], count: 1 }
"#;
    assert!(ReproductionSpec::parse_str(bad_group_status).is_err());
}

#[test]
fn enforces_env_guard_headers_forged_ip_redis_and_secrets_in_spec() {
    let cfg = ProjectConfig::parse_str(
        r#"
services:
  shop-api: { url: http://127.0.0.1:18080 }
env_guard:
  flag_prefix: VERIFY_
  synthetic_prefixes: [qa-, verify-]
"#,
    )
    .unwrap();

    // Valid forged IP (RFC 5737) + valid flag + valid secret header passes.
    let good = r#"
id: valid-forged-ip
title: Valid forged IP and headers
source: test
requires:
  forge_origin_ip: true
  flags: { VERIFY_MODE: "true" }
  env: { PAYMENT_TOKEN: "qa-tok" }
  redis:
    - { key: "cache:1", value: { ok: true }, ttl_s: 30 }
steps:
  - type: http
    name: send
    service: shop-api
    method: GET
    path: /ping
    headers:
      x-forwarded-for: "192.0.2.1, 2001:db8::1"
      x-api-key: "verify-key"
    expect: { status: 200 }
"#;
    let spec = ReproductionSpec::parse_str(good).unwrap();
    spec.validate_against_config(&cfg).unwrap();

    // Public IP in x-forwarded-for is rejected even with forge_origin_ip: true.
    let bad_ip = good.replace("192.0.2.1, 2001:db8::1", "8.8.8.8");
    assert!(ReproductionSpec::parse_str(&bad_ip).is_err());

    // Forbidden proxy header (x-forwarded-host) is rejected unconditionally.
    let bad_hdr = good.replace(
        "x-api-key: \"verify-key\"",
        "x-forwarded-host: \"evil.test\"",
    );
    assert!(ReproductionSpec::parse_str(&bad_hdr).is_err());

    // URL inside requires.redis value is rejected.
    let bad_redis = good.replace("{ ok: true }", "{ url: \"http://127.0.0.1:9\" }");
    assert!(ReproductionSpec::parse_str(&bad_redis).is_err());

    // Non-synthetic secret header fails validate_against_config.
    let bad_secret_hdr = good.replace("verify-key", "real-secret-key");
    let spec_bad_hdr = ReproductionSpec::parse_str(&bad_secret_hdr).unwrap();
    assert!(spec_bad_hdr.validate_against_config(&cfg).is_err());

    // Protected env var (DATABASE_URL) fails validate_against_config.
    let bad_env = good.replace(
        "PAYMENT_TOKEN: \"qa-tok\"",
        "DATABASE_URL: \"http://127.0.0.1:1\"",
    );
    let spec_bad_env = ReproductionSpec::parse_str(&bad_env).unwrap();
    assert!(spec_bad_env.validate_against_config(&cfg).is_err());

    // Flag missing flag_prefix fails validate_against_config.
    let bad_flag = good.replace("VERIFY_MODE: \"true\"", "PLAIN_MODE: \"true\"");
    let spec_bad_flag = ReproductionSpec::parse_str(&bad_flag).unwrap();
    assert!(spec_bad_flag.validate_against_config(&cfg).is_err());
}

#[test]
fn parses_and_validates_tags_exec_dynamodb_sqs_and_new_probes() {
    let cfg = ProjectConfig::parse_str(
        r#"
version: 2
containers:
  localstack:
    image: localstack/localstack:3.8.1
    port: 4566
    pull: never
aws:
  endpoint: "{{containers.localstack.url}}"
  region: us-east-1
"#,
    )
    .unwrap();

    let yaml = r#"
id: aws-exec-flow
title: Exec plus DynamoDB and SQS steps with tags and probes
source: v2.1-test
tags: [auctions, smoke_1]
formal:
  spec: WalletLedger.tla
  probes:
    ddb_wallet:
      type: dynamodb
      action: get_item
      table: wallets
      payload:
        Key: { id: { S: "w1" } }
    sqs_depth:
      type: sqs
      queue: auctions.fifo
    cli_state:
      type: exec
      command: node
      args: ["-e", "console.log('{}')"]
steps:
  - type: exec
    name: run vitest suite
    command: node
    args: ["-e", "console.log(JSON.stringify({numPassedTests:2,numFailedTests:0}))"]
    env:
      APP_MODE: test
      LOCAL_ENDPOINT: "{{containers.localstack.url}}"
    parse_json: stdout
    expect:
      exit_code: 0
      json:
        - { path: numPassedTests, gte: 1 }
        - { path: numFailedTests, equals: 0 }
  - type: exec
    name: parse json report file
    command: "echo ok"
    parse_json: { file: "reports/vitest.json" }
    expect:
      json:
        - { path: total, gt: 0 }
  - type: dynamodb
    name: read wallet item
    action: get_item
    table: wallets
    payload:
      Key: { id: { S: "w1" } }
    expect:
      - { path: Item.available, gte: 0 }
  - type: sqs
    name: send fifo event
    action: send_message
    queue: auctions.fifo
    payload:
      MessageBody: '{"event":"bid"}'
      MessageGroupId: auction-1
      MessageDeduplicationId: dedup-1
    expect:
      - { path: MessageId, exists: true }
"#;
    let spec = ReproductionSpec::parse_str(yaml).unwrap();
    spec.validate_against_config(&cfg).unwrap();
    assert_eq!(spec.tags, vec!["auctions", "smoke_1"]);
    assert_eq!(spec.steps.len(), 4);

    // Invalid tag (uppercase) rejected.
    let bad_tag = yaml.replace("auctions", "BadTag");
    assert!(ReproductionSpec::parse_str(&bad_tag).is_err());

    // Duplicate tag rejected.
    let dup_tag = yaml.replace("smoke_1", "auctions");
    assert!(ReproductionSpec::parse_str(&dup_tag).is_err());

    // expect.json without parse_json rejected.
    let bad_exec_json = r#"
id: bad-exec
title: Bad exec json
source: test
steps:
  - type: exec
    name: check
    command: echo hi
    expect:
      json:
        - { path: ok, equals: true }
"#;
    assert!(ReproductionSpec::parse_str(bad_exec_json).is_err());

    // Proxy var in inherit_env rejected.
    let bad_inherit = r#"
id: bad-inherit
title: Proxy inherit rejected
source: test
steps:
  - type: exec
    name: check
    command: echo hi
    inherit_env: [PATH, HTTPS_PROXY]
"#;
    assert!(ReproductionSpec::parse_str(bad_inherit).is_err());

    // DynamoDB step fails validate_against_config when config.aws is absent.
    let no_aws_cfg =
        ProjectConfig::parse_str("version: 2\nservices:\n  api: { url: http://127.0.0.1:3000 }\n")
            .unwrap();
    assert!(spec.validate_against_config(&no_aws_cfg).is_err());
}

#[test]
fn http_concurrent_counts_accepts_integer_and_numeric_string_keys_and_rejects_invalid() {
    let make_yaml = |counts_yaml: &str| {
        format!(
            r#"
id: concurrent-counts-test
title: Concurrent status counts format test
source: unit-test
steps:
  - type: http_concurrent
    name: race
    requests:
      - service: api
        method: POST
        path: /orders
      - service: api
        method: POST
        path: /orders
    expect:
      status: {{ one_of: [201, 409] }}
      counts:
{counts_yaml}
"#
        )
    };

    // Integer keys
    let int_spec =
        ReproductionSpec::parse_str(&make_yaml("        201: 1\n        409: 1")).unwrap();
    let Step::HttpConcurrent(int_step) = &int_spec.steps[0] else {
        panic!("expected http_concurrent");
    };
    assert_eq!(
        int_step.expect.counts,
        BTreeMap::from([(201u16, 1usize), (409u16, 1usize)])
    );

    // Numeric string keys
    let str_spec =
        ReproductionSpec::parse_str(&make_yaml("        \"201\": 1\n        \"409\": 1")).unwrap();
    let Step::HttpConcurrent(str_step) = &str_spec.steps[0] else {
        panic!("expected http_concurrent");
    };
    assert_eq!(str_step.expect.counts, int_step.expect.counts);

    // Mixed integer + numeric string keys for distinct statuses
    let mixed_spec =
        ReproductionSpec::parse_str(&make_yaml("        201: 1\n        \"409\": 1")).unwrap();
    let Step::HttpConcurrent(mixed_step) = &mixed_spec.steps[0] else {
        panic!("expected http_concurrent");
    };
    assert_eq!(mixed_step.expect.counts, int_step.expect.counts);

    // Invalid keys rejected: non-numeric, signed, out of 100..=599, duplicate int+string
    for bad in [
        "        \"abc\": 1",
        "        \"+201\": 1",
        "        \"99\": 1",
        "        \"600\": 1",
        "        99: 1",
        "        600: 1",
        "        201: 1\n        \"201\": 1",
    ] {
        assert!(
            ReproductionSpec::parse_str(&make_yaml(bad)).is_err(),
            "should reject counts:\n{bad}"
        );
    }
}

#[test]
fn parses_and_validates_chaos_and_clock_steps() {
    let cfg = ProjectConfig::parse_str(
        r#"
version: 2
services:
  app:
    url: http://127.0.0.1:3100
chaos_providers:
  - name: gateway
    env_var: GATEWAY_URL
    routes:
      - method: POST
        path: /pay
        status: 200
        body: { ok: true }
clock:
  kind: file
  path: clock.json
"#,
    )
    .unwrap();

    let yaml = r#"
id: chaos-and-clock-unit
title: Validate chaos and clock schema and default roles
source: unit-test
steps:
  - type: chaos
    name: set 429 fault
    provider: gateway
    action: set_fault
    fault:
      type: status
      status: 429
      body: { error: rate_limited }
    for_calls: 1
  - type: clock
    name: advance 5 minutes
    action:
      advance:
        seconds: 300
  - type: clock
    name: reset clock
    action: reset
  - type: http
    name: call gateway directly
    provider: gateway
    method: POST
    path: /pay
    expect:
      status: 429
  - type: chaos
    name: inspect gateway calls
    provider: gateway
    action: inspect
    expect:
      - { path: count, equals: 1 }
  - type: chaos
    name: deliver duplicate webhook
    provider: gateway
    action: deliver
    callback:
      service: app
      path: /webhooks/pay
      body: { ok: true }
    duplicate: 2
    expect:
      - { path: delivered, equals: 2 }
  - type: chaos
    name: reset gateway
    provider: gateway
    action: reset
    clear_calls: true
"#;
    let spec = ReproductionSpec::parse_str(yaml).unwrap();
    spec.validate_against_config(&cfg).unwrap();

    // Verify role defaults: set_fault/reset/clock -> Setup; inspect & deliver with expect -> Proof.
    assert_eq!(spec.steps[0].role(), Role::Setup);
    assert_eq!(spec.steps[1].role(), Role::Setup);
    assert_eq!(spec.steps[2].role(), Role::Setup);
    assert_eq!(spec.steps[3].role(), Role::Proof);
    assert_eq!(spec.steps[4].role(), Role::Proof);
    assert_eq!(spec.steps[5].role(), Role::Proof);
    assert_eq!(spec.steps[6].role(), Role::Setup);

    // Missing clock config fails validate_against_config.
    let no_clock_cfg = ProjectConfig::parse_str(
        "services:\n  app: { url: http://127.0.0.1:3100 }\nchaos_providers:\n  - name: gateway\n",
    )
    .unwrap();
    assert!(spec.validate_against_config(&no_clock_cfg).is_err());

    // Unknown chaos provider fails validate_against_config.
    let no_gw_cfg = ProjectConfig::parse_str(
            "services:\n  app: { url: http://127.0.0.1:3100 }\nclock:\n  kind: file\n  path: clock.json\n",
        )
        .unwrap();
    assert!(spec.validate_against_config(&no_gw_cfg).is_err());
}

#[test]
fn observe_resolve_with_defaults_inheritance_nested_override_descriptor_replace_and_probe_dedup() {
    let defaults: ObserveDefaults = serde_yaml::from_str(
        r#"
probes: [wallet_state, audit_log]
state:
  available:
    from: probe.wallet_state.available
    as: int
    default: 0
    divide_by: 100
  status:
    t1: { from: probe.wallet_state.status.t1 }
    t2: { from: probe.wallet_state.status.t2 }
    "...": 0
  tags: [a, b]
  edge:
    from: CREATED
    to: OPEN
"#,
    )
    .unwrap();

    // 1. Full inheritance (e.g. `initial: {}` or `observe: { action: ..., params: [...] }`).
    let empty_initial = ObserveSpec::default();
    let resolved_initial = empty_initial.resolve_with_defaults(Some(&defaults));
    assert_eq!(resolved_initial.action, None);
    assert_eq!(resolved_initial.params, None);
    assert_eq!(resolved_initial.probes, vec!["wallet_state", "audit_log"]);
    assert_eq!(resolved_initial.state, defaults.state);

    let action_only: ObserveSpec = serde_yaml::from_str(
        r#"
action: OpenAndDebit
params: [t1]
"#,
    )
    .unwrap();
    let resolved_action = action_only.resolve_with_defaults(Some(&defaults));
    assert_eq!(resolved_action.action.as_deref(), Some("OpenAndDebit"));
    assert_eq!(resolved_action.params, Some(serde_json::json!(["t1"])));
    assert_eq!(resolved_action.probes, vec!["wallet_state", "audit_log"]);
    assert_eq!(resolved_action.state, defaults.state);

    // 2. Nested key override + descriptor replacement + array replacement + probe dedup/order.
    let override_obs: ObserveSpec = serde_yaml::from_str(
        r#"
action: Approve
params: [t1]
probes: [audit_log, extra_probe, wallet_state]
state:
  available:
    from: step.available
    as: int
  status:
    t1: "APPROVED"
  tags: [c]
  edge:
    to: CLOSED
  extra_var: 99
"#,
    )
    .unwrap();
    let resolved = override_obs.resolve_with_defaults(Some(&defaults));
    assert_eq!(
        resolved.probes,
        vec!["wallet_state", "audit_log", "extra_probe"]
    );
    // Descriptor leaf was replaced wholesale (stale `default` / `divide_by` NOT leaked).
    assert_eq!(
        resolved.state["available"],
        serde_json::json!({ "from": "step.available", "as": "int" })
    );
    // Nested plain map merged key-by-key: only `status.t1` changed; `t2` and `"..."` intact.
    assert_eq!(
        resolved.state["status"],
        serde_json::json!({
            "t1": "APPROVED",
            "t2": { "from": "probe.wallet_state.status.t2" },
            "...": 0
        })
    );
    // Arrays are replaced rather than concatenated.
    assert_eq!(resolved.state["tags"], serde_json::json!(["c"]));
    // Non-descriptor map with literal `from` key merges cleanly.
    assert_eq!(
        resolved.state["edge"],
        serde_json::json!({ "from": "CREATED", "to": "CLOSED" })
    );
    assert_eq!(resolved.state["extra_var"], serde_json::json!(99));

    // 3. Descriptor replacing an entire default map.
    let map_to_desc: ObserveSpec = serde_yaml::from_str(
        r#"
state:
  status:
    from: probe.wallet_state.status
"#,
    )
    .unwrap();
    let resolved_desc = map_to_desc.resolve_with_defaults(Some(&defaults));
    assert_eq!(
        resolved_desc.state["status"],
        serde_json::json!({ "from": "probe.wallet_state.status" })
    );

    // 4. `None` defaults returns an exact clone.
    assert_eq!(override_obs.resolve_with_defaults(None), override_obs);

    // 5. `compact_against_defaults` preserves exact resolved semantics.
    for sample in [&empty_initial, &action_only, &override_obs, &map_to_desc] {
        let compacted = sample.compact_against_defaults(&defaults);
        assert_eq!(
            compacted.resolve_with_defaults(Some(&defaults)),
            sample.resolve_with_defaults(Some(&defaults))
        );
    }
    // Full redundant copy compacts probes and state to empty.
    let redundant = ObserveSpec {
        action: Some("Approve".to_string()),
        params: Some(serde_json::json!(["t1"])),
        burst: Vec::new(),
        probes: defaults.probes.clone(),
        state: defaults.state.clone(),
    };
    let compacted_redundant = redundant.compact_against_defaults(&defaults);
    assert!(compacted_redundant.probes.is_empty());
    assert!(compacted_redundant.state.is_empty());
    assert_eq!(compacted_redundant.action.as_deref(), Some("Approve"));
    assert_eq!(
        compacted_redundant.resolve_with_defaults(Some(&defaults)),
        redundant.resolve_with_defaults(Some(&defaults))
    );
}

#[test]
fn validates_observe_defaults_and_rejects_invalid_combinations() {
    // Valid DRY spec with `observe_defaults`, `initial: {}`, and concise step observes.
    let valid_yaml = r#"
id: dry-wallet
title: DRY formal spec using observe_defaults
source: unit-test
formal:
  spec: WalletLedger.tla
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status: { t1: { from: probe.wallet_state.status.t1 }, "...": 0 }
  initial: {}
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
    observe:
      action: OpenAndDebit
      params: [t1]
  - type: http
    name: check-state-only
    service: wallet
    method: GET
    path: /state
    expect: { status: 200 }
    observe: {}
"#;
    let spec = ReproductionSpec::parse_str(valid_yaml).unwrap();
    let formal = spec.formal.as_ref().unwrap();
    let init_resolved = formal.resolve_observe(formal.initial.as_ref().unwrap());
    assert_eq!(init_resolved.probes, vec!["wallet_state"]);
    assert!(init_resolved.state.contains_key("available"));

    // Reject unknown probe in `observe_defaults.probes`.
    let unknown_default_probe = valid_yaml.replace("probes: [wallet_state]", "probes: [ghost]");
    let err = ReproductionSpec::parse_str(&unknown_default_probe).unwrap_err();
    assert!(
        format!("{err:#}").contains("unknown probe 'ghost'"),
        "unexpected error: {err:#}"
    );

    // Reject `observe: {}` when no `observe_defaults` is declared.
    let empty_obs_no_defaults = r#"
id: empty-obs
title: Empty observe without defaults
source: unit-test
formal:
  spec: WalletLedger.tla
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
    observe: {}
"#;
    assert!(ReproductionSpec::parse_str(empty_obs_no_defaults).is_err());

    // Reject `initial: {}` when `observe_defaults` declares only `probes` (no state).
    let probes_only_defaults = r#"
id: probes-only-defaults
title: Empty initial with probes-only defaults
source: unit-test
formal:
  spec: WalletLedger.tla
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
  initial: {}
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
"#;
    assert!(ReproductionSpec::parse_str(probes_only_defaults).is_err());

    // Reject `null` literal inside `observe_defaults.state`.
    let null_default_state = valid_yaml.replace(
        "available: { from: probe.wallet_state.available, as: int }",
        "available: null",
    );
    assert!(ReproductionSpec::parse_str(&null_default_state).is_err());

    // Reject unknown field inside `observe_defaults` (`deny_unknown_fields`).
    let unknown_field = valid_yaml.replace(
        "  observe_defaults:\n    probes: [wallet_state]",
        "  observe_defaults:\n    action: NotAllowed\n    probes: [wallet_state]",
    );
    assert!(ReproductionSpec::parse_str(&unknown_field).is_err());
}

#[test]
fn counts_postgres_sql_statements_across_lexical_edge_cases() {
    // Empty, whitespace-only, comment-only, and semicolon-only inputs.
    assert_eq!(count_sql_statements(""), 0);
    assert_eq!(count_sql_statements("   \n\t  "), 0);
    assert_eq!(count_sql_statements(";"), 0);
    assert_eq!(count_sql_statements(" ; ; \n "), 0);
    assert_eq!(count_sql_statements("-- just a comment"), 0);
    assert_eq!(count_sql_statements("/* block ; comment */"), 0);
    assert_eq!(
        count_sql_statements("/* outer /* inner ; */ still comment */"),
        0
    );

    // Single statements (with/without trailing semicolon and trailing comments).
    assert_eq!(count_sql_statements("SELECT 1"), 1);
    assert_eq!(count_sql_statements("SELECT 1;"), 1);
    assert_eq!(
        count_sql_statements("SELECT 1;   \n -- trailing comment\n /* block */ "),
        1
    );
    assert_eq!(
        count_sql_statements(
            "WITH a AS (DELETE FROM t RETURNING *) INSERT INTO u SELECT * FROM a;"
        ),
        1
    );

    // Multiple statements.
    assert_eq!(count_sql_statements("SELECT 1; SELECT 2"), 2);
    assert_eq!(count_sql_statements("SELECT 1;SELECT 2;"), 2);
    assert_eq!(
        count_sql_statements(
            r#"
            INSERT INTO "Provider" (id, code) VALUES ('a1', 'SANDBOX');
            DELETE FROM "AccountLink" WHERE "accountId" = 'acc1';
            INSERT INTO "AccountLink" (id, "accountId") VALUES ('ap1', 'acc1');
            "#
        ),
        3
    );

    // Semicolons inside single-quoted string literals (including escaped '').
    assert_eq!(count_sql_statements("SELECT 'a;b;c';"), 1);
    assert_eq!(count_sql_statements("SELECT 'it''s; still; one';"), 1);
    assert_eq!(count_sql_statements("SELECT 'a'''; SELECT 2"), 2);
    // Standard conforming strings: backslash is literal inside plain '...'.
    assert_eq!(count_sql_statements(r"SELECT 'foo\'; SELECT 2"), 2);

    // C-style escape string literals E'...' and e'...'.
    assert_eq!(count_sql_statements(r"SELECT E'it\';s still one';"), 1);
    assert_eq!(count_sql_statements(r"SELECT e'it\';s still one';"), 1);
    assert_eq!(count_sql_statements(r"SELECT E'it''s; still one';"), 1);
    assert_eq!(count_sql_statements(r"SELECT E'\\'; SELECT 2"), 2);
    assert_eq!(count_sql_statements(r"SELECT E'\''; SELECT 2"), 2);
    assert_eq!(count_sql_statements("SELECT E'\\é;x'"), 1);
    // Identifier ending in `e` followed by string is NOT an E'...' literal.
    assert_eq!(count_sql_statements(r"SELECT CASE'foo\'; SELECT 2"), 2);
    assert_eq!(count_sql_statements(r"SELECT my_e'foo\'; SELECT 2"), 2);

    // Semicolons inside double-quoted identifiers (including escaped "").
    assert_eq!(count_sql_statements(r#"SELECT "a;b" FROM "tbl;1";"#), 1);
    assert_eq!(count_sql_statements(r#"SELECT "a""b;c" FROM t;"#), 1);
    assert_eq!(count_sql_statements(r#"SELECT "a"""; SELECT 2"#), 2);

    // Dollar-quoted strings: $$...$$ and $tag$...$tag$.
    assert_eq!(count_sql_statements("SELECT $$a;b;c$$;"), 1);
    assert_eq!(count_sql_statements("SELECT $tag$a;b;$$;c$tag$;"), 1);
    assert_eq!(count_sql_statements("SELECT $a$ $b$; $a$"), 1);
    assert_eq!(
        count_sql_statements(
            "DO $$ BEGIN INSERT INTO t VALUES (1); DELETE FROM u WHERE id = 1; END $$;"
        ),
        1
    );
    assert_eq!(count_sql_statements("SELECT $$a$$; SELECT $$b$$"), 2);
    assert_eq!(count_sql_statements("SELECT $tag$a$tag$; SELECT 2"), 2);
    // Positional parameters ($1) and identifiers containing `$` are not dollar quotes.
    assert_eq!(count_sql_statements("SELECT $1; SELECT $2"), 2);
    assert_eq!(count_sql_statements("SELECT foo$bar$baz; SELECT 2"), 2);
    assert_eq!(count_sql_statements("SELECT $unterminated; SELECT 2"), 2);

    // Line comments and nested block comments.
    assert_eq!(count_sql_statements("SELECT 1 -- ; SELECT 2\n;"), 1);
    assert_eq!(count_sql_statements("SELECT 1; -- trailing ; comment"), 1);
    assert_eq!(count_sql_statements("SELECT 1 -- comment\n; SELECT 2"), 2);
    assert_eq!(
        count_sql_statements("/* ; SELECT 2 */ SELECT 1 /* ; SELECT 3 */;"),
        1
    );
    assert_eq!(
        count_sql_statements("/* outer /* inner ; */ ; still comment */ SELECT 1"),
        1
    );
    assert_eq!(
        count_sql_statements("/*/ ; still inside comment */ SELECT 1"),
        1
    );
    assert_eq!(count_sql_statements("SELECT 1/*c*/;SELECT 2"), 2);
    // Unclosed block comment after a statement does not invent a second statement.
    assert_eq!(count_sql_statements("SELECT 1; /* unclosed ; SELECT 2"), 1);

    // UTF-8 characters across strings, comments, and identifiers.
    assert_eq!(
        count_sql_statements("SELECT 'ação; café' AS \"descrição;1\" -- comentário;\n;"),
        1
    );
}

#[test]
fn rejects_multi_statement_sql_in_prepared_steps_and_probes_but_allows_fixtures() {
    // Multi-statement `sql_write` (exact PR #1566 pattern) is rejected.
    let multi_sql_write = r#"
id: multi-sql-write
title: Multi-statement sql_write should be rejected
source: test
steps:
  - type: sql_write
    name: customerA with SANDBOX provider for CARD_TRANSFER
    role: setup
    statement: |
      INSERT INTO "Provider" (id, code) VALUES ('a1', 'SANDBOX');
      DELETE FROM "AccountLink" WHERE "accountId" = 'acc1';
      INSERT INTO "AccountLink" (id, "accountId") VALUES ('ap1', 'acc1');
  - type: http
    name: check
    service: shop-api
    method: GET
    path: /health
    expect: { status: 200 }
"#;
    let err = ReproductionSpec::parse_str(multi_sql_write).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sql_write")
            && msg.contains("prepared statement")
            && msg.contains("found 3")
            && msg.contains("separate sql_write steps"),
        "unexpected error: {msg}"
    );

    // Comment-only `sql_write` is rejected as empty.
    let comment_only_write = r#"
id: comment-only-write
title: Comment-only sql_write
source: test
steps:
  - type: sql_write
    name: empty write
    role: setup
    statement: "-- only a comment ;"
  - type: http
    name: check
    service: shop-api
    method: GET
    path: /health
    expect: { status: 200 }
"#;
    let err = ReproductionSpec::parse_str(comment_only_write).unwrap_err();
    assert!(
        format!("{err:#}").contains("statement cannot be empty"),
        "unexpected error: {err:#}"
    );

    // Multi-statement `sql` step is rejected.
    let multi_sql = r#"
id: multi-sql
title: Multi-statement sql step
source: test
steps:
  - type: sql
    name: check two tables
    query: |
      SELECT 1 AS a;
      SELECT 2 AS b;
    expect:
      - { path: 0.a, equals: 1 }
"#;
    let err = ReproductionSpec::parse_str(multi_sql).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sql executes via a prepared statement")
            && msg.contains("found 2")
            && msg.contains("separate sql steps"),
        "unexpected error: {msg}"
    );

    // Multi-statement `sql` wrapped in `wait_until` is also rejected.
    let multi_wait_sql = r#"
id: multi-wait-sql
title: Multi-statement sql inside wait_until
source: test
steps:
  - type: wait_until
    name: wait for row
    timeout_s: 10
    interval_s: 1
    step:
      type: sql
      name: inner sql
      query: "SELECT 1; SELECT 2;"
      expect:
        - { path: 0.a, equals: 1 }
"#;
    let err = ReproductionSpec::parse_str(multi_wait_sql).unwrap_err();
    assert!(
        format!("{err:#}").contains("found 2"),
        "unexpected error: {err:#}"
    );

    // Multi-statement SQL formal probe is rejected.
    let multi_probe = r#"
id: multi-probe-sql
title: Multi-statement formal sql probe
source: test
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: sql
      query: |
        SELECT 1 AS a;
        SELECT 2 AS b;
steps:
  - type: http
    name: check
    service: shop-api
    method: GET
    path: /health
    expect: { status: 200 }
"#;
    let err = ReproductionSpec::parse_str(multi_probe).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("formal.probes.wallet")
            && msg.contains("sql probe executes via a prepared statement")
            && msg.contains("found 2")
            && msg.contains("separate sql probes"),
        "unexpected error: {msg}"
    );

    // Valid: multi-statement `requires.fixtures[].sql` (uses batch_execute), plus
    // single-statement `sql_write` (with trailing `;`, string `;`, and `DO $$ ... $$`),
    // single-statement `sql`, and single-statement SQL formal probe.
    let valid_spec = r#"
id: valid-sql-variants
title: Valid fixtures and single-statement SQL steps
source: test
requires:
  fixtures:
    - name: multi-statement fixture
      sql: |
        INSERT INTO "Provider" (id, code) VALUES ('a1', 'SANDBOX');
        DELETE FROM "AccountLink" WHERE "accountId" = 'acc1';
        INSERT INTO "AccountLink" (id, "accountId") VALUES ('ap1', 'acc1');
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: sql
      query: |
        -- single query with semicolon in literal and trailing semicolon
        SELECT 'a;b' AS tag FROM "AccountWallet" WHERE id = 'w1';
steps:
  - type: sql_write
    name: single write with literal semicolon and trailing comment
    role: setup
    statement: |
      UPDATE "Account" SET label = 'foo; bar' WHERE id = 'a1'; -- ok
  - type: sql_write
    name: single DO block
    role: setup
    statement: |
      DO $$
      BEGIN
        UPDATE "Account" SET label = 'x' WHERE id = 'a1';
        UPDATE "Account" SET label = 'y' WHERE id = 'a2';
      END
      $$;
  - type: sql
    name: single read query
    query: |
      /* nested /* comment ; */ still comment */
      SELECT "col;name" FROM "Account" WHERE label = E'it\';s ok';
    expect:
      - { path: "0", exists: true }
"#;
    ReproductionSpec::parse_str(valid_spec).unwrap();
}

#[test]
fn sleep_step_gives_clear_error_on_role_field() {
    let sleep_with_role = r#"
id: sleep-with-role
title: Sleep with explicit role
source: test
steps:
  - type: sleep
    name: wait briefly
    role: setup
    seconds: 1
  - type: http
    name: check
    service: shop-api
    method: GET
    path: /health
    expect: { status: 200 }
"#;
    let err = ReproductionSpec::parse_str(sleep_with_role).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sleep step does not accept 'role'"),
        "expected clear sleep role error, got: {msg}"
    );

    // Other unknown fields on sleep still report unknown_field accurately.
    let sleep_with_unknown = sleep_with_role.replace("role: setup", "bogus: 123");
    let err = ReproductionSpec::parse_str(&sleep_with_unknown).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("unknown field `bogus`")
            && msg.contains("`name`")
            && msg.contains("`seconds`"),
        "expected standard unknown_field error, got: {msg}"
    );

    // Valid sleep step still parses normally.
    let valid_sleep = sleep_with_role.replace("    role: setup\n", "");
    let spec = ReproductionSpec::parse_str(&valid_sleep).unwrap();
    assert_eq!(spec.steps[0].role(), Role::Setup);
}

#[test]
fn observe_burst_is_one_action_per_concurrent_request() {
    let parse = |step: &str, observe: &str| {
        ReproductionSpec::parse_str(&format!(
            "id: x\ntitle: x\nsource: x\nrequires: {{ services: [api] }}\nformal: {{ spec: M.tla }}\nsteps:\n  - {{ {step}, name: s, expect: {{ status: 200 }}, observe: {observe} }}\n"
        ))
        .map_err(|e| format!("{e:#}"))
    };
    let request = "{ service: api, method: POST, path: /a }";
    let concurrent = format!("type: http_concurrent, requests: [{request}, {request}]");
    let two = "burst: [{ action: A }, { action: B, params: [1] }]";
    parse(&concurrent, &format!("{{ {two}, state: {{ x: 1 }} }}")).unwrap();

    let one = "burst: [{ action: A }]";
    parse(
        "type: http, service: api, method: POST, path: /a",
        &format!("{{ {one} }}"),
    )
    .unwrap();
    parse(&concurrent, "{ burst: [null, { action: A }] }").unwrap();
    parse(&concurrent, "{ burst: [null, null] }").unwrap();

    let refused = [
        (&*concurrent, "state: { x: 1 }", "needs burst"),
        (&concurrent, "action: A", "needs burst"),
        (&concurrent, one, "needs burst"),
        (
            &concurrent,
            "burst: [{ action: A }, { action: A }, { action: A }]",
            "needs burst",
        ),
        (
            &concurrent,
            "action: A, burst: [{ action: A }, { action: B }]",
            "no observe.action",
        ),
        (
            "type: http, service: api, method: POST, path: /a",
            two,
            "has 2 entries",
        ),
        (
            &concurrent,
            "burst: [{ action: A, params: 1 }, null]",
            "an array or an object",
        ),
        (
            &concurrent,
            "burst: [{ action: A, refused: [200] }, null]",
            "effect_optional: true",
        ),
    ];
    for (step, observe, message) in refused {
        let err = parse(step, &format!("{{ {observe} }}")).unwrap_err();
        assert!(err.contains(message), "{observe}: {err}");
    }
    let err = parse(&concurrent, "{ state: { x: 1 } }").unwrap_err();
    let entry = "- { action: <Action>, params: [<value>] }  # request 2: POST /a";
    assert!(err.contains(entry) && err.contains("use null"), "{err}");
}

#[test]
fn an_answer_says_whether_its_action_happened() {
    let entry = |yaml: &str| serde_yaml::from_str::<BurstAction>(yaml).unwrap();
    let plain = entry("{ action: A }");
    let answers = |e: &BurstAction, statuses: [u16; 6]| statuses.map(|s| e.happened(s));
    let statuses = [200, 202, 302, 409, 451, 503];
    let (yes, no) = (Some(true), Some(false));
    assert_eq!(answers(&plain, statuses), [yes, yes, None, no, no, None]);
    // A refusal stays a refusal when a success may come without the effect.
    let optional = entry("{ action: A, effect_optional: true }");
    assert_eq!(
        answers(&optional, statuses),
        [None, None, None, no, no, None]
    );
    let declared = entry("{ action: A, refused: [409, 5xx] }");
    assert_eq!(answers(&declared, statuses), [yes, yes, None, no, None, no]);
}

#[test]
fn a_status_list_reads_and_writes_whole_classes() {
    let parse = |yaml: &str| serde_yaml::from_str::<StatusExpect>(yaml);
    let list = parse("{ one_of: [201, 4xx, 503] }").unwrap();
    assert!([201, 400, 451, 499, 503].iter().all(|s| list.accepts(*s)));
    assert!([200, 399, 500].iter().all(|s| !list.accepts(*s)));
    let yaml = serde_yaml::to_string(&list).unwrap();
    assert_eq!(yaml, "one_of:\n- 201\n- 4xx\n- 503\n");
    assert_eq!(parse(&yaml).unwrap(), list);
    for bad in ["{ one_of: [6xx] }", "{ one_of: [4XX] }", "{ one_of: [ok] }"] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

/// What a step read may be in a variable, and a constant is no reading.
#[test]
fn a_spec_has_to_read_something_after_its_steps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.yaml");
    let load = |initial: &str, state: &str| {
        let yaml = format!(
            "id: x\ntitle: x\nsource: x\nformal:\n  spec: M.tla\n  probes: {{ s: {{ type: http, service: api, path: /s }} }}\n  initial: {{ state: {{ x: {initial} }} }}\nsteps:\n  - {{ type: http, name: first, service: api, method: POST, path: /a, expect: {{ status: 200 }}, save: {{ v: x }}, observe: {{ action: A{state} }} }}\n"
        );
        std::fs::write(&path, yaml).unwrap();
        ReproductionSpec::load(&path).map_err(|e| format!("{e:#}"))
    };
    let probe = "{ from: probe.s.x }";
    for read in [probe, "\"{{v}}\"", "{ k: \"{{v}}\" }", "[{ from: step.x }]"] {
        load("0", &format!(", state: {{ x: {read} }}")).unwrap();
    }
    let keyed = ", state: { x: { \"{{v}}\": 1 } }";
    for (initial, state) in [
        ("0", ""),
        (probe, ""),
        (probe, ", state: { x: 1 }"),
        (probe, keyed),
    ] {
        let error = load(initial, state).unwrap_err();
        assert!(
            error.contains("nothing reads the state of the service after 'first'"),
            "{error}"
        );
    }
}

#[test]
fn counts_mysql_statements_by_its_own_rules() {
    let count = count_mysql_statements;
    for (sql, statements) in [
        ("", 0),
        ("-- a ; b\n# c ; d\n/* e ; f */ ;", 0),
        ("SELECT 1; -- done", 1),
        ("SELECT 1; SELECT 2", 2),
        (r"SELECT 'it\'s; one'", 1),
        ("SELECT 'it''s; one'", 1),
        (r#"SELECT "a\"; b""#, 1),
        (r"SELECT 'a\\'; SELECT 2", 2),
        ("SELECT `a;b` FROM `c``;d`", 1),
        ("SELECT 1 # ; SELECT 2", 1),
        // Without a space after it, `--` is two signs: 1 - (-2).
        ("SELECT 1--2; SELECT 3", 2),
        ("SELECT 1 --\n; SELECT 2", 2),
        // Comments do not nest, and what is in this one runs.
        ("/* a /* b */ SELECT 1; SELECT 2", 2),
        ("/*!40101 SET NAMES utf8 */; SELECT 1", 2),
        ("SELECT $$a;b$$", 2),
        ("SELECT 'açã;o' AS ação", 1),
        ("SELECT 'open ; ", 1),
        ("SELECT 1 /* open ; ", 1),
    ] {
        assert_eq!(count(sql), statements, "{sql}");
    }
    assert_eq!(first_mysql_word(" /* x */ -- y\n call it()"), "call");
    assert_ne!(first_mysql_word("/*! SELECT 1 */"), "SELECT");
}

#[test]
fn each_database_takes_its_own_sql() {
    let config = |database: &str| {
        ProjectConfig::parse_str(&format!(
            "services: {{ api: {{ url: 'http://127.0.0.1:1' }} }}\ndatabase: {database}"
        ))
        .unwrap()
    };
    let mysql = config("{ kind: mysql, url: 'mysql://a:b@127.0.0.1/shop' }");
    let postgres = config("{ url: 'postgres://a:b@127.0.0.1/shop' }");
    let spec = |step: Value| {
        let spec = json!({ "id": "s", "title": "s", "source": "s", "steps": [step] });
        ReproductionSpec::parse_str(&spec.to_string())
    };
    let query = |sql: &str| spec(json!({ "type": "sql", "name": "q", "query": sql }));

    let of_mysql = query(r"SELECT 'it\'s; one'").unwrap();
    of_mysql.validate_against_config(&mysql).unwrap();
    let why = of_mysql.validate_against_config(&postgres).unwrap_err();
    assert!(
        format!("{why:#}").contains("accepts only 1 SQL query"),
        "{why:#}"
    );
    let of_postgres = query("SELECT $$a;b$$").unwrap();
    of_postgres.validate_against_config(&postgres).unwrap();
    assert!(of_postgres.validate_against_config(&mysql).is_err());
    assert!(query("SELECT 1; SELECT 2").is_err());

    let request = json!({ "service": "api", "method": "POST", "path": "/" });
    let race = json!({
        "type": "http_concurrent", "name": "race", "interleave": { "schedules": 2 },
        "requests": [request, request], "expect": { "status": 200 },
    });
    let race = spec(race).unwrap();
    race.validate_against_config(&postgres).unwrap();
    let why = race
        .validate_against_config(&mysql)
        .unwrap_err()
        .to_string();
    assert!(why.contains("set database.admin_url"), "{why}");
    let with_admin =
        "{ kind: mysql, url: 'mysql://a:b@127.0.0.1/shop', admin_url: 'mysql://root:c@127.0.0.1' }";
    race.validate_against_config(&config(with_admin)).unwrap();
}
