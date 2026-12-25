use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::chaos::{self, MAX_CHAOS_DELAY_MS, MAX_DUPLICATE_TIMES, MIN_DUPLICATE_TIMES};
use crate::env_guard;
use crate::json_match;

use super::sql::validate_single_sql_statement;
use super::validate::{validate_observe, validate_saves};
use super::{
    Actor, ChaosAction, ClockAction, Condition, DynamodbAction, ExecJsonSource, HEADER_NAME,
    HttpRequest, MAX_BASE64_DECODED_BYTES, MAX_BODY_TEXT_BYTES, MAX_CONCURRENT_REQUESTS,
    MAX_EXEC_TIMEOUT_S, MAX_HMAC_MESSAGE_BYTES, MAX_REDIS_DELETE_KEYS, MAX_SLEEP_S,
    MAX_WAIT_TIMEOUT_S, ORIGIN_IP_HEADERS, PROVIDER_NAME, QUEUE_NAME, ReproductionSpec, Role,
    SqsAction, StatusExpect, Step, VAR_NAME, validate_refused,
};

/// What is missing from the `observe` of an `http_concurrent` step, and how to write it.
fn burst_to_write(requests: &[HttpRequest]) -> String {
    let mut text = "observe on an http_concurrent step needs burst, with one entry per request and no observe.action: without it, a request answered 200 with no effect goes unnoticed. Write\n  observe:\n    burst:".to_string();
    for (i, request) in requests.iter().enumerate() {
        text.push_str(&format!(
            "\n      - {{ action: <Action>, params: [<value>] }}  # request {}: {} {}",
            i + 1,
            format!("{:?}", request.method).to_uppercase(),
            request.path
        ));
    }
    text + "\nand use null as the entry of a request that is no action of the model, such as a read."
}

impl ReproductionSpec {
    pub(super) fn validate_step(&self, step: &Step) -> Result<()> {
        let ctx = || format!("step '{}'", step.name());
        if step.name().trim().is_empty() {
            bail!("step name cannot be empty");
        }
        if let Some(obs) = step.observe() {
            let Some(formal) = &self.formal else {
                bail!("{}: observe requires top-level formal: block", ctx());
            };
            if let Step::HttpConcurrent(s) = step
                && (obs.burst.len() != s.requests.len() || obs.action.is_some())
            {
                bail!("{}: {}", ctx(), burst_to_write(&s.requests));
            }
            if !obs.burst.is_empty()
                && !matches!(step, Step::HttpConcurrent(_))
                && !(matches!(step, Step::Http(_)) && obs.burst.len() == 1)
            {
                bail!(
                    "{}: observe.burst has {} entries, one per request; only an http_concurrent step, or an http step with one entry, may have it",
                    ctx(),
                    obs.burst.len()
                );
            }
            if let (Step::Http(http), Some(action)) = (step, &obs.action)
                && http.expect.status.leaves_it_open()
                && step.actors() == [Actor::Service]
            {
                let params = obs.params.as_ref();
                let params = params.map_or(String::new(), |p| format!(", params: {p}"));
                let open = match http.expect.status.is_mixed() {
                    true => "a 2xx and another status",
                    false => "a 5xx, which does not tell",
                };
                bail!(
                    "{}: expect accepts {open}, and observe.action says that \
                     {action} happened whatever the answer. To let the answer say it, write observe: \
                     {{ burst: [{{ action: {action}{params} }}] }} (a 4xx means it did not happen, or \
                     only the statuses in refused)",
                    ctx()
                );
            }
            for entry in obs.burst.iter().flatten() {
                validate_refused(entry.refused.as_deref())
                    .with_context(|| format!("{}: observe.burst", ctx()))?;
            }
            validate_observe(obs, formal).with_context(|| format!("{}: observe", ctx()))?;
        }

        let conditions: &[Condition] = match step {
            Step::Look(_) | Step::Provider(_) => &[],
            Step::Send(s) => {
                for request in s.requests() {
                    self.validate_http_request(request).with_context(ctx)?;
                }
                &[]
            }
            Step::Http(h) => {
                self.validate_http_request(&h.as_request())
                    .with_context(ctx)?;
                h.expect.status.validate().with_context(ctx)?;
                validate_saves(&h.save, true).with_context(ctx)?;
                for c in &h.expect.headers {
                    c.operator().with_context(ctx)?;
                    if !HEADER_NAME.is_match(&c.path) {
                        bail!(
                            "{}: expect.headers '{}': header name must be lowercase ASCII, digits, and '-'",
                            ctx(),
                            c.path
                        );
                    }
                }
                if let Some(raw) = &h.expect.raw {
                    if raw.min_bytes.is_none()
                        && raw.starts_with.is_none()
                        && raw.integrity.is_none()
                    {
                        bail!("{}: expect.raw must specify at least one check", ctx());
                    }
                    if let Some(integrity) = &raw.integrity
                        && !is_valid_integrity_or_var(integrity)
                    {
                        bail!(
                            "{}: expect.raw.integrity must be <sha256|sha384|sha512>-<base64> or a single {{{{var}}}}",
                            ctx()
                        );
                    }
                    if let Some(sw) = &raw.starts_with
                        && (sw.is_empty()
                            || sw.len() > 64
                            || !sw.chars().all(|c| (' '..='~').contains(&c)))
                    {
                        bail!(
                            "{}: expect.raw.starts_with must be 1..=64 printable ASCII chars",
                            ctx()
                        );
                    }
                }
                &h.expect.body
            }
            Step::HttpConcurrent(s) => {
                if !(2..=MAX_CONCURRENT_REQUESTS).contains(&s.requests.len()) {
                    bail!(
                        "{}: requests must contain 2..={MAX_CONCURRENT_REQUESTS} items",
                        ctx()
                    );
                }
                for (i, req) in s.requests.iter().enumerate() {
                    self.validate_http_request(req)
                        .with_context(|| format!("{}: request {}", ctx(), i + 1))?;
                }
                s.expect.status.validate().with_context(ctx)?;
                if let Some(interleave) = &s.interleave {
                    interleave.validate(s.requests.len()).with_context(ctx)?;
                }
                let mut total = 0usize;
                for (&st, &n) in &s.expect.counts {
                    if !s.expect.status.accepts(st) {
                        bail!(
                            "{}: expect.counts status {st} is not accepted by expect.status",
                            ctx()
                        );
                    }
                    total = total.saturating_add(n);
                }
                if total > s.requests.len() {
                    bail!(
                        "{}: expect.counts sum ({total}) exceeds requests.len() ({})",
                        ctx(),
                        s.requests.len()
                    );
                }
                for (i, g) in s.expect.responses.iter().enumerate() {
                    let gctx = || format!("{}: expect.responses[{i}]", ctx());
                    if g.body.is_empty() {
                        bail!("{}: body conditions must be non-empty", gctx());
                    }
                    if g.count == 0 || g.count > s.requests.len() {
                        bail!("{}: count must be 1..={}", gctx(), s.requests.len());
                    }
                    if let Some(st) = &g.status {
                        st.validate().with_context(gctx)?;
                        let group_statuses: &[u16] = match st {
                            StatusExpect::Single(code) => std::slice::from_ref(code),
                            StatusExpect::OneOf(l) => &l.one_of,
                        };
                        if let Some(bad) = group_statuses
                            .iter()
                            .find(|code| !s.expect.status.accepts(**code))
                        {
                            bail!(
                                "{}: status {bad} is not accepted by outer expect.status",
                                gctx()
                            );
                        }
                    }
                    for c in &g.body {
                        c.operator().with_context(gctx)?;
                    }
                    if !g.save.is_empty() && g.count != 1 {
                        bail!("{}: save is only allowed when count == 1", gctx());
                    }
                    validate_saves(&g.save, false).with_context(gctx)?;
                }
                &s.expect.body
            }
            Step::Sql(s) => {
                validate_single_sql_statement(
                    &s.query,
                    "query cannot be empty",
                    "sql",
                    "SQL query per step",
                    "split into separate sql steps",
                )
                .with_context(ctx)?;
                validate_saves(&s.save, false).with_context(ctx)?;
                &s.expect
            }
            Step::SqlWrite(s) => {
                if s.role != Role::Setup {
                    bail!("{}: sql_write requires role: setup", ctx());
                }
                validate_single_sql_statement(
                    &s.statement,
                    "statement cannot be empty",
                    "sql_write",
                    "SQL command per step",
                    "split into separate sql_write steps",
                )
                .with_context(ctx)?;
                &[]
            }
            Step::Redis(r) => {
                let sources = usize::from(r.key.is_some())
                    + usize::from(r.keys.is_some())
                    + usize::from(r.queue.is_some());
                if sources != 1 {
                    bail!(
                        "{}: redis requires exactly one of key, keys, or queue",
                        ctx()
                    );
                }
                if let Some(k) = &r.key
                    && !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false)
                {
                    bail!("{}: invalid redis key '{k}'", ctx());
                }
                if let Some(p) = &r.keys
                    && !env_guard::is_valid_redis_key(&json_match::strip_vars(p), true)
                {
                    bail!("{}: invalid redis keys pattern '{p}'", ctx());
                }
                if let Some(q) = &r.queue
                    && !QUEUE_NAME.is_match(q)
                {
                    bail!(
                        "{}: queue '{q}': only lowercase ASCII, digits, and '-'",
                        ctx()
                    );
                }
                if !r.filter.is_empty() && r.queue.is_none() {
                    bail!("{}: filter is only valid with queue", ctx());
                }
                if r.expect.is_empty() && r.save.is_empty() {
                    bail!("{}: redis requires at least one expect or save", ctx());
                }
                for c in &r.filter {
                    c.operator().with_context(ctx)?;
                }
                validate_saves(&r.save, false).with_context(ctx)?;
                &r.expect
            }
            Step::RedisWrite(e) => {
                if e.role != Role::Setup {
                    bail!("{}: redis_write requires role: setup", ctx());
                }
                let ops = usize::from(e.delete.is_some())
                    + usize::from(e.delete_pattern.is_some())
                    + usize::from(e.set.is_some())
                    + usize::from(e.hset.is_some());
                if ops != 1 {
                    bail!(
                        "{}: redis_write requires exactly one of delete, delete_pattern, set, or hset",
                        ctx()
                    );
                }
                if let Some(keys) = &e.delete {
                    if keys.is_empty() || keys.len() > MAX_REDIS_DELETE_KEYS {
                        bail!(
                            "{}: delete requires 1..={MAX_REDIS_DELETE_KEYS} keys",
                            ctx()
                        );
                    }
                    if let Some(bad) = keys
                        .iter()
                        .find(|k| !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false))
                    {
                        bail!("{}: invalid redis delete key '{bad}'", ctx());
                    }
                }
                if let Some(pat) = &e.delete_pattern
                    && !env_guard::is_valid_delete_pattern(&json_match::strip_vars(pat))
                {
                    bail!(
                        "{}: delete_pattern '{pat}' must contain '*' with a non-empty prefix before it",
                        ctx()
                    );
                }
                if let Some(set) = &e.set {
                    if !env_guard::is_valid_redis_key(&json_match::strip_vars(&set.key), false) {
                        bail!("{}: invalid redis set key '{}'", ctx(), set.key);
                    }
                    env_guard::validate_redis_value(&env_guard::redis_value_text(&set.value))
                        .with_context(|| format!("{}: set '{}'", ctx(), set.key))?;
                    if set.ttl_ms == Some(0) {
                        bail!("{}: set.ttl_ms must be >= 1", ctx());
                    }
                }
                if let Some(hset) = &e.hset {
                    if !env_guard::is_valid_redis_key(&json_match::strip_vars(&hset.key), false)
                        || !env_guard::is_valid_redis_key(
                            &json_match::strip_vars(&hset.field),
                            false,
                        )
                    {
                        bail!(
                            "{}: invalid redis hset key '{}' or field '{}'",
                            ctx(),
                            hset.key,
                            hset.field
                        );
                    }
                    env_guard::validate_redis_value(&env_guard::redis_value_text(&hset.value))
                        .with_context(|| format!("{}: hset '{}'", ctx(), hset.key))?;
                }
                if e.deleted.is_some() && e.delete.is_none() && e.delete_pattern.is_none() {
                    bail!(
                        "{}: deleted is only valid with delete or delete_pattern",
                        ctx()
                    );
                }
                &[]
            }
            Step::Compute(c) => {
                if !VAR_NAME.is_match(&c.save) {
                    bail!("{}: save '{}' is not a valid variable name", ctx(), c.save);
                }
                let ops = usize::from(c.hmac.is_some())
                    + usize::from(c.totp.is_some())
                    + usize::from(c.basic.is_some());
                if ops != 1 {
                    bail!(
                        "{}: compute requires exactly one of hmac, totp, or basic",
                        ctx()
                    );
                }
                if let Some(h) = &c.hmac
                    && (h.message.is_empty() || h.message.len() > MAX_HMAC_MESSAGE_BYTES)
                {
                    bail!(
                        "{}: hmac.message must be 1..={MAX_HMAC_MESSAGE_BYTES} bytes",
                        ctx()
                    );
                }
                if let Some(t) = &c.totp
                    && !env_guard::is_single_var(&t.secret)
                {
                    bail!("{}: totp.secret must be a single {{{{var}}}}", ctx());
                }
                if let Some(b) = &c.basic
                    && (b.username.is_empty() || b.password.is_empty())
                {
                    bail!("{}: basic requires non-empty username and password", ctx());
                }
                &[]
            }
            Step::Log(l) => {
                if l.service.trim().is_empty() {
                    bail!("{}: log.service cannot be empty", ctx());
                }
                match (&l.contains, &l.not_contains) {
                    (Some(t), None) | (None, Some(t)) if !t.is_empty() => {}
                    _ => bail!(
                        "{}: log requires exactly one non-empty contains or not_contains",
                        ctx()
                    ),
                }
                &[]
            }
            Step::Sleep(s) => {
                if !(1..=MAX_SLEEP_S).contains(&s.seconds) {
                    bail!("{}: seconds must be 1..={MAX_SLEEP_S}", ctx());
                }
                &[]
            }
            Step::WaitUntil(w) => {
                if w.timeout_s == 0 || w.timeout_s > MAX_WAIT_TIMEOUT_S {
                    bail!("{}: timeout_s must be 1..={MAX_WAIT_TIMEOUT_S}", ctx());
                }
                if w.interval_s == 0 || w.interval_s > w.timeout_s {
                    bail!("{}: interval_s must be 1..=timeout_s", ctx());
                }
                let allowed_inner = match w.step.as_ref() {
                    Step::Http(_) | Step::Sql(_) | Step::Log(_) | Step::Redis(_) => true,
                    Step::Dynamodb(d) => matches!(
                        d.action,
                        DynamodbAction::GetItem | DynamodbAction::Query | DynamodbAction::Scan
                    ),
                    Step::Sqs(s) => matches!(
                        s.action,
                        SqsAction::GetQueueUrl
                            | SqsAction::GetQueueAttributes
                            | SqsAction::ReceiveMessage
                    ),
                    Step::Chaos(c) => c.action == ChaosAction::Inspect,
                    _ => false,
                };
                if !allowed_inner {
                    bail!(
                        "{}: wait_until only wraps http, sql, log, redis, chaos inspect, or read-only dynamodb/sqs steps",
                        ctx()
                    );
                }
                return self.validate_step(&w.step).with_context(ctx);
            }
            Step::Exec(e) => {
                if e.command.trim().is_empty() {
                    bail!("{}: exec command cannot be empty", ctx());
                }
                if let Some(cwd) = &e.cwd
                    && cwd.trim().is_empty()
                {
                    bail!("{}: exec cwd cannot be empty", ctx());
                }
                if !(1..=MAX_EXEC_TIMEOUT_S).contains(&e.timeout_s) {
                    bail!("{}: exec timeout_s must be 1..={MAX_EXEC_TIMEOUT_S}", ctx());
                }
                for key in &e.inherit_env {
                    let lower = key.to_ascii_lowercase();
                    if key.trim().is_empty()
                        || key.contains('=')
                        || key.chars().any(char::is_whitespace)
                    {
                        bail!("{}: invalid inherit_env entry '{key}'", ctx());
                    }
                    if lower.ends_with("_proxy") || lower == "proxy" {
                        bail!(
                            "{}: inherit_env cannot include proxy variable '{key}'",
                            ctx()
                        );
                    }
                }
                if let ExecJsonSource::File(path) = &e.parse_json
                    && (path.trim().is_empty()
                        || Path::new(path).is_absolute()
                        || path.split(['/', '\\']).any(|seg| seg == ".."))
                {
                    bail!(
                        "{}: parse_json.file '{path}' must be a non-empty relative path free of '..'",
                        ctx()
                    );
                }
                if e.parse_json == ExecJsonSource::None && !e.expect.json.is_empty() {
                    bail!(
                        "{}: expect.json requires parse_json: stdout or parse_json: {{ file: ... }}",
                        ctx()
                    );
                }
                for needle in e
                    .expect
                    .stdout_contains
                    .iter()
                    .chain(&e.expect.stdout_not_contains)
                {
                    if needle.is_empty() {
                        bail!(
                            "{}: stdout_contains/stdout_not_contains cannot contain empty string",
                            ctx()
                        );
                    }
                }
                validate_saves(&e.save, false).with_context(ctx)?;
                &e.expect.json
            }
            Step::Dynamodb(d) => {
                if d.table.trim().is_empty() {
                    bail!("{}: dynamodb table cannot be empty", ctx());
                }
                if !d.payload.is_object() {
                    bail!("{}: dynamodb payload must be a JSON object", ctx());
                }
                validate_saves(&d.save, false).with_context(ctx)?;
                &d.expect
            }
            Step::Sqs(s) => {
                if !s.payload.is_object() {
                    bail!("{}: sqs payload must be a JSON object", ctx());
                }
                if s.queue.is_some() && s.queue_url.is_some() {
                    bail!(
                        "{}: sqs step cannot specify both queue and queue_url",
                        ctx()
                    );
                }
                match s.action {
                    SqsAction::GetQueueUrl => {
                        let has_name = s.queue.as_deref().is_some_and(|q| !q.trim().is_empty())
                            || s.payload.get("QueueName").is_some();
                        if !has_name {
                            bail!(
                                "{}: sqs get_queue_url requires queue or payload.QueueName",
                                ctx()
                            );
                        }
                    }
                    SqsAction::GetQueueAttributes
                    | SqsAction::SendMessage
                    | SqsAction::ReceiveMessage
                    | SqsAction::PurgeQueue => {
                        let has_target = s.queue.as_deref().is_some_and(|q| !q.trim().is_empty())
                            || s.queue_url.as_deref().is_some_and(|u| !u.trim().is_empty())
                            || s.payload.get("QueueUrl").is_some();
                        if !has_target {
                            bail!(
                                "{}: sqs step requires queue, queue_url, or payload.QueueUrl",
                                ctx()
                            );
                        }
                    }
                }
                validate_saves(&s.save, false).with_context(ctx)?;
                &s.expect
            }
            Step::Chaos(c) => {
                if !chaos::is_valid_chaos_name(&c.provider) {
                    bail!(
                        "{}: chaos provider '{}' must match ^[a-z0-9][a-z0-9-]{{0,63}}$",
                        ctx(),
                        c.provider
                    );
                }
                let has_deliver_opts = c.callback.is_some()
                    || !c.callbacks.is_empty()
                    || c.duplicate.is_some()
                    || c.delay_between_ms.is_some()
                    || c.reorder
                    || c.order.is_some();
                let has_fault_opts = c.fault.is_some()
                    || c.route_path.is_some()
                    || c.skip_calls > 0
                    || c.for_calls.is_some();

                match c.action {
                    ChaosAction::SetFault => {
                        let Some(fault) = &c.fault else {
                            bail!("{}: chaos action 'set_fault' requires 'fault'", ctx());
                        };
                        chaos::validate_chaos_fault(fault).with_context(ctx)?;
                        if let Some(rp) = &c.route_path {
                            chaos::validate_route_pattern(rp).with_context(ctx)?;
                        }
                        if c.for_calls == Some(0) {
                            bail!("{}: for_calls must be >= 1 when set", ctx());
                        }
                        if c.clear_calls
                            || has_deliver_opts
                            || !c.expect.is_empty()
                            || !c.save.is_empty()
                        {
                            bail!(
                                "{}: chaos action 'set_fault' does not accept clear_calls, deliver options, expect, or save",
                                ctx()
                            );
                        }
                    }
                    ChaosAction::Reset => {
                        if has_fault_opts
                            || has_deliver_opts
                            || !c.expect.is_empty()
                            || !c.save.is_empty()
                        {
                            bail!("{}: chaos action 'reset' only accepts clear_calls", ctx());
                        }
                    }
                    ChaosAction::Flush => {
                        if has_fault_opts || c.clear_calls || has_deliver_opts {
                            bail!(
                                "{}: chaos action 'flush' only accepts expect, save, and observe",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                    ChaosAction::Deliver => {
                        if has_fault_opts || c.clear_calls {
                            bail!(
                                "{}: chaos action 'deliver' does not accept set_fault/reset fields",
                                ctx()
                            );
                        }
                        match (&c.callback, c.callbacks.is_empty()) {
                            (Some(cb), true) => {
                                chaos::validate_chaos_callback(cb).with_context(ctx)?;
                                if c.reorder || c.order.is_some() {
                                    bail!(
                                        "{}: reorder/order on deliver requires 'callbacks' list (>= 2 items)",
                                        ctx()
                                    );
                                }
                            }
                            (None, false) => {
                                for (i, cb) in c.callbacks.iter().enumerate() {
                                    chaos::validate_chaos_callback(cb)
                                        .with_context(|| format!("{}: callbacks[{i}]", ctx()))?;
                                }
                                if c.reorder && c.order.is_some() {
                                    bail!("{}: reorder and order are mutually exclusive", ctx());
                                }
                                if c.reorder && c.callbacks.len() < 2 {
                                    bail!("{}: reorder requires at least 2 callbacks", ctx());
                                }
                                if let Some(ord) = &c.order {
                                    if c.callbacks.len() < 2 {
                                        bail!("{}: order requires at least 2 callbacks", ctx());
                                    }
                                    chaos::validate_reorder_permutation(ord, c.callbacks.len())
                                        .with_context(ctx)?;
                                }
                            }
                            _ => bail!(
                                "{}: chaos action 'deliver' requires exactly one of 'callback' or non-empty 'callbacks'",
                                ctx()
                            ),
                        }
                        if let Some(times) = c.duplicate
                            && !(MIN_DUPLICATE_TIMES..=MAX_DUPLICATE_TIMES).contains(&times)
                        {
                            bail!(
                                "{}: duplicate must be {MIN_DUPLICATE_TIMES}..={MAX_DUPLICATE_TIMES}, got {times}",
                                ctx()
                            );
                        }
                        if let Some(ms) = c.delay_between_ms
                            && ms > MAX_CHAOS_DELAY_MS
                        {
                            bail!(
                                "{}: delay_between_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {ms}",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                    ChaosAction::Inspect => {
                        if has_fault_opts || c.clear_calls || has_deliver_opts {
                            bail!(
                                "{}: chaos action 'inspect' only accepts expect, save, and observe",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                }
                &c.expect
            }
            Step::Clock(c) => {
                match c.action {
                    ClockAction::Advance { seconds } => {
                        if seconds.checked_mul(1000).is_none() {
                            bail!("{}: clock advance seconds overflows milliseconds", ctx());
                        }
                    }
                    ClockAction::Set { epoch_ms } => {
                        if epoch_ms < 0 {
                            bail!("{}: clock set epoch_ms must be >= 0", ctx());
                        }
                    }
                    ClockAction::Reset => {}
                }
                &[]
            }
        };

        for c in conditions {
            c.operator().with_context(ctx)?;
        }
        Ok(())
    }

    fn validate_http_request(&self, r: &HttpRequest) -> Result<()> {
        if !r.path.starts_with('/') {
            bail!("path '{}' must start with '/'", r.path);
        }
        match (&r.service, &r.provider) {
            (Some(svc), None) if !svc.trim().is_empty() => {}
            (None, Some(prov)) => {
                if !PROVIDER_NAME.is_match(prov) {
                    bail!("provider '{prov}': name must match ^[a-z0-9][a-z0-9-]{{0,63}}$");
                }
                if r.persona.is_some() {
                    bail!("provider requests cannot specify persona");
                }
            }
            _ => bail!("declare exactly one of service or provider"),
        }
        for (name, value) in &r.headers {
            if self.requires.forge_origin_ip && ORIGIN_IP_HEADERS.contains(&name.as_str()) {
                env_guard::validate_origin_ip_header(name, value)?;
            } else if !self.requires.forge_origin_ip && ORIGIN_IP_HEADERS.contains(&name.as_str()) {
                bail!("header '{name}' requires requires.forge_origin_ip: true");
            } else {
                env_guard::validate_header_structure(name, value)?;
            }
        }
        let body_kinds = usize::from(r.body.is_some())
            + usize::from(r.body_text.is_some())
            + usize::from(r.multipart.is_some());
        if body_kinds > 1 {
            bail!("body, body_text, and multipart are mutually exclusive");
        }
        if let Some(bt) = &r.body_text
            && (bt.is_empty() || bt.len() > MAX_BODY_TEXT_BYTES)
        {
            bail!("body_text must be 1..={MAX_BODY_TEXT_BYTES} bytes");
        }
        if r.persona.is_some() && r.headers.contains_key("authorization") {
            bail!("persona already sets the authorization header");
        }
        if r.basic.is_some() && (r.persona.is_some() || r.headers.contains_key("authorization")) {
            bail!("basic cannot be combined with persona or headers.authorization");
        }
        if let Some(parts) = &r.multipart {
            if parts.is_empty() {
                bail!("multipart must contain at least one part");
            }
            if r.headers.contains_key("content-type") {
                bail!("do not set content-type header when using multipart");
            }
            for p in parts {
                let sources = usize::from(p.value.is_some())
                    + usize::from(p.content.is_some())
                    + usize::from(p.content_base64.is_some())
                    + usize::from(p.file.is_some());
                if sources != 1 {
                    bail!(
                        "multipart field '{}': declare exactly one of value, content, content_base64, or file",
                        p.field
                    );
                }
                if p.value.is_some() && (p.filename.is_some() || p.content_type.is_some()) {
                    bail!(
                        "multipart field '{}': filename and content_type only apply to file parts",
                        p.field
                    );
                }
                if let Some(f) = &p.file
                    && (f.starts_with('/')
                        || f.split('/')
                            .any(|seg| seg.is_empty() || seg == ".." || seg.starts_with('.')))
                {
                    bail!(
                        "multipart field '{}': file '{f}' must be a relative path without '..' or hidden components",
                        p.field
                    );
                }
                if let Some(b64) = &p.content_base64
                    && b64.len() > 2 * MAX_BASE64_DECODED_BYTES
                {
                    bail!(
                        "multipart field '{}': content_base64 exceeds maximum size",
                        p.field
                    );
                }
            }
        }
        Ok(())
    }
}

fn is_valid_integrity_or_var(s: &str) -> bool {
    if env_guard::is_single_var(s) {
        return true;
    }
    let Some((alg, b64)) = s.split_once('-') else {
        return false;
    };
    let expected_len = match alg {
        "sha256" => 44,
        "sha384" => 64,
        "sha512" => 88,
        _ => return false,
    };
    b64.len() == expected_len
        && b64
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}
