use super::*;

const CONFIG: &str = r#"
version: 2
redis: { url: "redis://127.0.0.1:6390" }
services:
  shop: { start: "true", port: 18100, healthcheck: { path: /health }, log_file: shop.log }
  office: { start: "true", port: 18101, healthcheck: { path: /health } }
personas:
  ana: { service: shop, auth: { type: bearer, token: verify-ana } }
  boss: { service: office, auth: { type: bearer, token: verify-boss } }
"#;

fn specs(text: &str) -> Result<Vec<ReproductionSpec>> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("orders.ts");
    let words = [WORDS, SHARED].concat().join(", ");
    let head = format!("import {{ {words} }} from 'anabasis'\nservice('shop', 'office')\n");
    std::fs::write(&file, format!("{head}{text}")).unwrap();
    assert!(is_api_test(&file));
    load(&file, &ProjectConfig::parse_str(CONFIG).unwrap())
}

fn steps(body: &str) -> Vec<Step> {
    let text = format!("test('it', async () => {{\n{body}\n}})");
    specs(&text).unwrap().remove(0).steps
}

#[track_caller]
fn refused(body: &str, line: usize, says: &str) {
    let text = format!("test('it', async () => {{\n{body}\n}})");
    let err = format!("{:#}", specs(&text).unwrap_err());
    assert!(err.contains(says), "{err}");
    assert!(err.contains(&format!("orders.ts:{line}:")), "{err}");
}

/// The steps of a YAML, without the names, which a file of tests takes from its lines.
#[track_caller]
fn same_as(body: &str, yaml: &str) {
    // A test compares as TypeScript does, and keeps the type of what it saves whole.
    fn plain(v: Json) -> Json {
        match v {
            Json::Object(mut o) => {
                if let Some(Json::Array(mut all)) = o.remove("same") {
                    match all.len() {
                        1 => o.insert("equals".into(), all.remove(0)),
                        _ => o.insert("one_of".into(), Json::Array(all)),
                    };
                }
                if let Some(i) = o.remove("includes") {
                    let item = plain(i["item"].clone());
                    match (&i["not"], &i["times"]) {
                        (Json::Bool(true), _) => o.insert("not_contains".into(), item),
                        (_, Json::Null) => o.insert("contains".into(), item),
                        (_, n) => {
                            o.insert("occurrences".into(), json!({ "needle": item, "count": n }))
                        }
                    };
                }
                if let (3, Some(path)) = (o.len(), o.get("whole")) {
                    return match &o["piece"] {
                        Json::Null => path.clone(),
                        piece => json!({ "path": path, "regex": piece }),
                    };
                }
                o.into_iter().map(|(k, v)| (k, plain(v))).collect()
            }
            Json::Array(all) => all.into_iter().map(plain).collect(),
            Json::String(s) => json!(s.replace("{{=", "{{")),
            v => v,
        }
    }
    let unnamed = |steps: Vec<Step>| -> Vec<Json> {
        let mut all: Vec<Json> = (steps.iter())
            .map(|s| plain(serde_json::to_value(s).unwrap()))
            .collect();
        for s in &mut all {
            s["name"] = json!("");
            if s["step"].is_object() {
                s["step"]["name"] = json!("");
            }
        }
        all
    };
    let yaml: Vec<Step> = serde_yaml::from_str(yaml).unwrap();
    assert_eq!(unnamed(steps(body)), unnamed(yaml));
}

#[test]
fn a_test_is_the_same_plan_as_a_yaml() {
    same_as(
        r#"
        const ana = as('ana')
        const made = given(await ana.POST('/orders', { item: 'book', price: 2.5 })).toAnswer(201)
        expect(await as('boss').PUT(`/orders/${made.body.data.id}`, { note: null })).toAnswer(403, { error: { code: 'NOT_YOURS' } })
        expect(await sql(`SELECT count(*) AS n FROM orders WHERE id = '${made.body.data.id}'`)).toEqual([{ n: 1 }])
        await sql('DELETE FROM orders', { rows: 1 })
        await sleep('2s')
        const list = await ana.GET('/orders')
        expect(list).toAnswer(200)
        expect(list.headers['X-Total']).toBe('0')
        expect(list.body.data).toHaveLength(0)
        expect(list.body).not.toContain('book')
        "#,
        r#"
        - { type: http, name: a, role: setup, service: shop, persona: ana, method: POST, path: /orders,
            body: { item: book, price: 2.5 }, expect: { status: 201 }, save: { v_id_1: data.id } }
        - { type: http, name: b, service: office, persona: boss, method: PUT, path: "/orders/{{v_id_1}}",
            body: { note: null }, expect: { status: 403, body: [{ path: error.code, equals: NOT_YOURS }] } }
        - { type: sql, name: c, query: "SELECT count(*) AS n FROM orders WHERE id = '{{v_id_1}}'",
            expect: [{ path: "", equals: [{ n: 1 }] }] }
        - { type: sql_write, name: d, role: setup, statement: DELETE FROM orders, rows: 1 }
        - { type: sleep, name: e, seconds: 2 }
        - { type: http, name: f, service: shop, persona: ana, method: GET, path: /orders, expect: { status: 200,
            headers: [{ path: x-total, equals: "0" }],
            body: [{ path: data, length: 0 }, { path: "", not_contains: book }] } }
        "#,
    );
}

#[test]
fn answers_of_a_together_are_found_by_their_status() {
    same_as(
        r#"
        const both = await together(POST('/orders', { key: 1 }), POST('/orders', { key: 1 }))
        expect(both).toAnswer([201, 200])
        const made = both.find((r) => r.status === 201)
        const again = both.find((r) => r.status === 200)
        expect(made.body.id).toBe(again.body.id)
        "#,
        r#"
        - type: http_concurrent
          name: a
          requests:
            - { service: shop, method: POST, path: /orders, body: { key: 1 } }
            - { service: shop, method: POST, path: /orders, body: { key: 1 } }
          expect:
            status: { one_of: [200, 201] }
            counts: { 200: 1, 201: 1 }
            responses:
              - { status: 201, count: 1, body: [{ path: id, exists: true }], save: { v_id_1: id } }
              - { status: 200, count: 1, body: [{ path: id, equals: "{{v_id_1}}" }] }
        "#,
    );
}

/// What has no `expect` prepares, and a preparation that fails says nothing of the service.
#[test]
fn only_an_expect_proves() {
    let all = steps(
        "await POST('/a')\n given(await GET('/b')).toAnswer(200)\n expect(await GET('/c')).toAnswer(200)\n\
         await until(() => GET('/d'), { within: '5m' }).toAnswer(200)\n\
         await expect(until(() => GET('/e'))).toAnswer(200)",
    );
    let roles: Vec<Role> = all.iter().map(Step::role).collect();
    let (setup, proof) = (Role::Setup, Role::Proof);
    assert_eq!(roles, [setup, setup, proof, setup, proof]);
    let Step::Http(first) = &all[0] else { panic!() };
    assert!(first.expect.status.accepts(204) && !first.expect.status.accepts(302));
    let waits = |s: &Step| match s {
        Step::WaitUntil(w) => (w.timeout_s, w.step.role()),
        _ => panic!(),
    };
    assert_eq!(waits(&all[3]), (300, setup));
    assert_eq!(waits(&all[4]), (30, proof));
}

#[test]
fn functions_and_loops_are_followed() {
    let all = steps(
        "for (let i = 1; i <= 3; i++) expect(await see(i)).toAnswer(404)\n\
         for (const one of ['a', 'b']) expect(await see(one)).toAnswer(404)\n\
         let last = await make('x')\n last = await make(last)\n expect(await see(last)).toAnswer(200)\n\
         }) \n const see = (id: string) => GET(`/orders/${id}`)\n\
         async function make(from: string) { const made = await POST('/orders', { from }); return made.body.id }\n\
         test('other', async () => { expect(await see('z')).toAnswer(200)",
    );
    let paths = all.iter().filter_map(|s| match s {
        Step::Http(h) => Some(h.path.as_str()),
        _ => None,
    });
    let expected = [
        "/orders/1",
        "/orders/2",
        "/orders/3",
        "/orders/a",
        "/orders/b",
        "/orders",
        "/orders",
        "/orders/{{v_id_7}}",
    ];
    assert_eq!(paths.collect::<Vec<_>>(), expected);
    assert_eq!(
        all[0].name(),
        "line 4: for (let i = 1; i <= 3; i++) expect(await see(i)).toAnswer(404)"
    );
}

#[test]
fn a_comment_right_above_is_the_name_of_the_step() {
    let all = steps("// nobody else sees it\nexpect(await GET('/a')).toAnswer(404)");
    assert_eq!(all[0].name(), "line 5: nobody else sees it");
}

#[test]
fn what_is_prepared_before_goes_in_requires() {
    let spec = specs(
        "env({ BANK_ON: 'true' })\nprovider('bank', command('bank.mjs', '{port}'), { standsFor: 'BANK_URL' })\n\
         setup(sql(`INSERT INTO a VALUES (1);\nINSERT INTO b VALUES (2);`))\n\
         test('it', { tags: ['money'], fresh: true, keepRateLimit: true }, async () => {\n\
         expect(await as({ to: 'bank' }).GET('/calls')).toAnswer(200, { count: 0 })\n})",
    );
    let spec = spec.unwrap().remove(0);
    let requires = &spec.requires;
    assert_eq!(
        (spec.tags.as_slice(), requires.fresh_environment),
        (&["money".to_string()][..], true)
    );
    assert!(requires.keep_rate_limit);
    assert!(
        !specs("test('it', async () => {\nexpect(await GET('/a')).toAnswer(200)\n})").unwrap()[0]
            .requires
            .keep_rate_limit
    );
    assert_eq!(requires.env["BANK_ON"], "true");
    assert_eq!(requires.providers[0].env_var.as_deref(), Some("BANK_URL"));
    assert_eq!(requires.fixtures.len(), 1);
    assert!(matches!(&spec.steps[0], Step::Http(h) if h.provider.as_deref() == Some("bank")));
}

#[test]
fn what_would_not_do_what_it_says_is_refused() {
    refused("POST('/a')", 4, "needs an `await`");
    refused("expect(GET('/a')).toAnswer(200)", 4, "needs an `await`");
    refused("expect(await GET('/a'))", 4, "say what it has to be");
    refused("await until(() => GET('/a'))", 4, "say what it waits for");
    refused("expect(1).toBe(1)", 4, "proves nothing");
    refused("if (1) await GET('/a')", 4, "one path");
    refused("await GET('/a/{{id}}')", 4, "`${...}`");
    refused(
        "await as({ to: 'bank' }).POST('/mail')",
        4,
        "no service nor provider 'bank'",
    );
    refused("await sql('SELECT 1')", 4, "nothing looks");
    refused(
        "const a = await GET('/a')\ngiven(a).toAnswer(200)\nexpect(a.body.x).toBe(1)",
        6,
        "either prepares or proves",
    );
    refused(
        "const a = await GET('/a')\nexpect(a.body.x).toBe(a.body.y)",
        5,
        "of the same answer",
    );
    refused(
        "const both = await together(GET('/a'), GET('/a'))\nexpect(both).toAnswer([200])",
        5,
        "2 requests",
    );
}

/// Each of these would pass, or say nothing, if it was read as it looks.
#[test]
fn a_test_that_looks_at_nothing_is_never_green() {
    // Nobody says what has to be so.
    refused("await POST('/a')", 3, "proves nothing");
    refused("given(await GET('/a')).toAnswer(200)", 3, "proves nothing");
    refused("", 3, "proves nothing");
    // Not sent, or not looked at.
    let ok = "expect(await GET('/a')).toAnswer(200)";
    refused(
        &format!("{ok}\nconst b = POST('/b')"),
        5,
        "needs an `await`",
    );
    refused(
        &format!("{ok}\nconst b = [1]\nsleep('1s')"),
        6,
        "needs an `await`",
    );
    refused(
        &format!("{ok}\nconst w = until(() => GET('/b')).toAnswer(200)"),
        5,
        "needs an `await`",
    );
    refused(&format!("{ok}\nreturn GET('/b')"), 3, "needs an `await`");
    refused(
        &format!("{ok}\nreturn expect(await GET('/b'))"),
        3,
        "say what",
    );
    refused(&format!("{ok}\nredis.set('a', 1)"), 5, "needs an `await`");
    refused(
        "const b = POST('/b')\nexpect(await b).toAnswer(200)\nexpect(await b).toAnswer(200)",
        6,
        "already waited",
    );
    // Nobody with this name.
    refused("await as('nobody').GET('/a')", 4, "no persona 'nobody'");
    // One argument more, which nothing would read.
    refused(
        "expect(await GET('/a')).toAnswer(200, { a: 1 }, 1)",
        4,
        "toAnswer(409",
    );
    refused(
        "expect(await together(GET('/a'), GET('/a'))).toAnswer([200, 200], { a: 1 })",
        4,
        "one status for each",
    );
    refused(
        "await ana.POST('/a', {}, { as: 'boss' })\n}) \n const ana = as('ana')\ntest('b', async () => {",
        4,
        "goes in front",
    );
    refused("await GET('/a', { as: 'ana' })", 4, "goes in front");
    let of_top = |head: &str| {
        let text = format!("{head}\ntest('it', async () => {{ {ok} }})");
        format!("{:#}", specs(&text).unwrap_err())
    };
    assert!(of_top("GET('/a')").contains("needs an `await`"));
    assert!(of_top("redis.set('a', 1)").contains("needs an `await`"));
    assert!(of_top("const a = as('nobody')").contains("no persona 'nobody'"));
}

/// In a folder, a file of tests with a mistake is an error, and is not taken for something else.
#[test]
fn a_broken_file_of_tests_is_still_one() {
    let dir = tempfile::tempdir().unwrap();
    let is = |text: &str| {
        let file = dir.path().join("a.ts");
        std::fs::write(&file, text).unwrap();
        is_api_test(&file)
    };
    assert!(is(
        "import { expect, test } from 'anabasis'\ntest('a', async () => { ("
    ));
    assert!(is("import { test as it } from 'anabasis'"));
    assert!(is("import { test, GET from 'anabasis'"));
    assert!(is(
        "import { expect, GET } from 'anabasis'\ntest('a', async () => {})"
    ));
    assert!(!is(
        "import { expect } from 'anabasis'\nimport { test } from 'other'\ntest('a', () => {})"
    ));
    std::fs::write(
        dir.path().join("b.ts"),
        b"import { test } from 'anabasis' // \xff",
    )
    .unwrap();
    assert!(is_api_test(&dir.path().join("b.ts")));
    assert!(!is_api_test(&dir.path().join("none.ts")));
    assert!(!is("import { test } from 'other'"));
    assert!(!is("import { flow, scenario } from 'anabasis'"));
    assert!(!is("import { flow } from 'anabasis'\nflow("));
}

#[test]
fn a_value_keeps_its_type_when_it_is_all_there_is() {
    let all = steps(
        "const a = await GET('/a')\n\
         const { total } = a.body\n\
         const body = { total, note: `of ${a.body.total}` }\n\
         expect(await POST('/b', body)).toAnswer(200, { total: a.body.total })\n\
         expect(await as({ headers: { 'x-total': body.total } }).GET(`/c/${body.total}`)).toAnswer(200)",
    );
    let [Step::Http(a), Step::Http(b), Step::Http(c)] = all.as_slice() else {
        panic!()
    };
    let saves = [false, true].map(|as_text| {
        let whole = "total".into();
        SaveSpec::Whole(WholeSave {
            whole,
            as_text,
            piece: None,
        })
    });
    assert!(saves.iter().all(|s| a.save.values().any(|x| x == s)));
    let name = |s: &SaveSpec| a.save.iter().find(|x| x.1 == s).unwrap().0.clone();
    let (whole, text) = (name(&saves[0]), name(&saves[1]));
    assert_eq!(
        b.body,
        Some(json!({ "total": format!("{{{{={whole}}}}}"), "note": format!("of {{{{{text}}}}}") }))
    );
    assert_eq!(
        b.expect.body[0].same,
        Some(vec![json!(format!("{{{{={whole}}}}}"))])
    );
    assert_eq!(c.path, format!("/c/{{{{{text}}}}}"));
    assert_eq!(c.headers["x-total"], format!("{{{{{text}}}}}"));
}

#[test]
fn queues_redis_and_logs_are_the_same_steps() {
    same_as(
        r#"
        const [mail] = await expect(until(() => queue('mail', { data: { to: 'ana' } }), { within: '10s' })).toHaveLength(1)
        const link = mail.data.link.match(/token=(.+)$/)[1]
        await redis.set('a', { b: 1 }, { ttlMs: 500 })
        await redis.hset(`k:${link}`, 'n', 5)
        await redis.delete('cart:*', { keys: 2 })
        await redis.delete(['a', 'b'])
        const kept = await redis.get('a')
        given(kept.exists).toBe(true)
        expect(await redis.keys('b*')).toHaveLength(0)
        await until(() => log('shop')).toContain('sent')
        expect(await log('shop')).not.toContain(link)
        "#,
        r#"
        - type: wait_until
          name: a
          timeout_s: 10
          interval_s: 1
          step:
            type: redis
            name: a
            queue: mail
            filter: [{ path: data.to, equals: ana }]
            expect: [{ path: jobs, length: 1 }]
            save: { v_link_1: { path: jobs.0.data.link, regex: 'token=(.+)$' } }
        - { type: redis_write, name: a, role: setup, set: { key: a, value: { b: 1 }, ttl_ms: 500 } }
        - { type: redis_write, name: a, role: setup, hset: { key: "k:{{v_link_1}}", field: n, value: 5 } }
        - { type: redis_write, name: a, role: setup, delete_pattern: "cart:*", deleted: 2 }
        - { type: redis_write, name: a, role: setup, delete: [a, b] }
        - { type: redis, name: a, role: setup, key: a, expect: [{ path: exists, equals: true }] }
        - { type: redis, name: a, keys: "b*", expect: [{ path: keys, length: 0 }] }
        - { type: wait_until, name: a, role: setup, timeout_s: 30, interval_s: 1, step: { type: log, name: a, role: setup, service: shop, contains: sent } }
        - { type: log, name: a, service: shop, not_contains: "{{v_link_1}}" }
        "#,
    );
}

#[test]
fn forms_signatures_and_raw_bodies_are_the_same_steps() {
    same_as(
        r#"
        const photo = file('img/a.png', { type: 'image/png' })
        const sent = await as('ana').POST('/files', form({ kind: 'photo', n: 2, photo, note: file({ name: 'a.txt', text: 'hi' }) }))
        expect(sent).toAnswer(200)
        expect(sent.body).toStartWith('%PDF')
        expect(sent.size).toBeGreaterThanOrEqual(60)
        const secret = await POST('/mfa')
        const sign = hmac('sha256', 'verify-key', `1.${secret.body.id}`, 'base64')
        expect(await as({ headers: { 'X-Sign': sign }, to: 'office' }).POST('/hook', secret.body.raw)).toAnswer(200)
        expect(await as({ basic: ['verify-u', 'verify-p'] }).POST('/mfa', { code: totp(secret.body.key) })).toAnswer(200)
        const pre = await OPTIONS('/a')
        expect(pre.status).toBeOneOf([200, 204])
        expect(pre.body.n).toBeLessThan(3)
        "#,
        r#"
        - { type: http, name: a, service: shop, persona: ana, method: POST, path: /files, multipart: [
            { field: kind, value: photo }, { field: n, value: "2" },
            { field: photo, file: img/a.png, content_type: image/png },
            { field: note, content: hi, filename: a.txt } ],
            expect: { status: 200, raw: { min_bytes: 60, starts_with: "%PDF" }, body: [{ path: "", contains: "%PDF" }] } }
        - { type: http, name: a, role: setup, service: shop, method: POST, path: /mfa, expect: { status: { one_of: [2xx] } },
            save: { v_id_2: id, v_raw_2: raw, v_key_2: key } }
        - { type: compute, name: a, hmac: { algorithm: sha256, secret: verify-key, message: "1.{{v_id_2}}", format: base64 }, save: v_hmac_3 }
        - { type: http, name: a, service: office, method: POST, path: /hook, headers: { x-sign: "{{v_hmac_3}}" }, body_text: "{{v_raw_2}}", expect: { status: 200 } }
        - { type: compute, name: a, totp: { secret: "{{v_key_2}}" }, save: v_totp_5 }
        - { type: http, name: a, service: shop, method: POST, path: /mfa, basic: { username: verify-u, password: verify-p }, body: { code: "{{v_totp_5}}" }, expect: { status: 200 } }
        - { type: http, name: a, service: shop, method: OPTIONS, path: /a, expect: { status: { one_of: [200, 204] }, body: [{ path: n, lt: 3 }] } }
        "#,
    );
}

#[test]
fn a_file_with_requires_and_a_key_of_redis_come_before() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("rows.yaml"),
        "requires: { env: { A: 'b' }, fixtures: [{ name: rows, sql: SELECT 1 }] }",
    )
    .unwrap();
    let file = dir.path().join("a.ts");
    std::fs::write(
        &file,
        "import { expect, GET, redis, service, setup, test } from 'anabasis'\nservice('shop')\n\
         setup('rows.yaml')\nsetup(redis.set('k', { a: 1 }, { ttlMs: 60000 }))\n\
         test('it', async () => { expect(await GET('/')).toAnswer(200) })",
    )
    .unwrap();
    let requires = load(&file, &ProjectConfig::parse_str(CONFIG).unwrap())
        .unwrap()
        .remove(0)
        .requires;
    assert_eq!(
        (requires.env["A"].as_str(), requires.fixtures.len()),
        ("b", 1)
    );
    assert_eq!(requires.redis[0].ttl_s, Some(60));
}

#[test]
fn what_does_not_fit_is_refused_with_its_line() {
    for (body, line, says) in [
        (
            "expect((await GET('/a')).body).toBe(9007199254740993)",
            4,
            "does not keep a number",
        ),
        (
            "const a = await GET('/a')\nawait GET(a.body.x.match(/(a)(b)/)[1])",
            5,
            "one group",
        ),
        (
            "const a = await GET('/a')\nawait GET(a.body.x.match(/(?=a)(b)/)[1])",
            5,
            "not supported",
        ),
        (
            "const a = await GET('/a')\nawait GET(a.body.x.match(/(b)/i)[1])",
            5,
            "no flags",
        ),
        (
            "const a = await GET('/a')\nexpect(a.body.x.match(/(b)/)[1]).toBe('b')",
            5,
            "for a later call",
        ),
        ("await log('office')", 4, "`log_file`"),
        (
            "const l = await log('shop')\nexpect(l).toContain('a')\nexpect(l).not.toContain('b')",
            6,
            "one look",
        ),
        ("await redis.get('a')", 4, "nothing looks"),
        ("await log('shop')", 4, "nothing looks"),
        ("await redis.expire('a')", 4, "`redis` has"),
        (
            "await POST('/a', { code: totp('ABC') })",
            4,
            "what the service gave",
        ),
        (
            "await POST('/a', { file: file('a.png') })",
            4,
            "not a value",
        ),
        ("await as('ana', { header: {} }).GET('/a')", 4, "write `as("),
        (
            "const both = await together(GET('/a'), GET('/a'))\nexpect(both).toAnswer([200, 200])\nexpect(both.find((r) => r.status === 200).body.id).toBe(1)",
            4,
            "does not say which",
        ),
        ("expect(await GET('/a')).toAnswer(99)", 4, "toAnswer(409"),
    ] {
        // What is only refused at the end has a proof before.
        refused(
            &format!("{body}\nexpect(await GET('/z')).toAnswer(200)"),
            line,
            says,
        );
    }
}

/// `undefined` of something that is not there is an error in JavaScript, and not a proof.
#[test]
fn what_is_not_there_needs_its_place() {
    let all = steps("const [row] = await sql('SELECT 1')\nexpect(row.note).toBeUndefined()");
    let Step::Sql(s) = &all[0] else { panic!() };
    let look = &s.expect[0];
    assert_eq!((look.path.as_str(), look.undefined), ("0.note", Some(true)));
}

/// What the review of this reader found: each one was read, and passed, as something else.
#[test]
fn what_would_be_read_as_something_else_is_refused() {
    let two = "const a = await GET('/a'); const b = await GET('/b')\n";
    let both = "const both = await together(GET('/a'), GET('/a'))\n";
    let until = "const u = await expect(until(() => GET('/u'))).toAnswer(200)\n";
    for (body, line, says) in [
        // The other side of a comparison is not in a body, or is a piece of it.
        (format!("{two}expect(a.body.code).toBe(b.status)"), 5, "only what is in the body"),
        (format!("{two}expect(a.body.code).toBe(b.size)"), 5, "only what is in the body"),
        (format!("{two}expect(a.body.code).toBe(b.body.raw.match(/id=(.+)/)[1])"), 5, "comes after it"),
        // Two answers may have this status, and nobody said how many.
        (format!("{both}expect(both.find((r) => r.status === 200).body.ok).toBe(true)"), 4, "say which answers"),
        (format!("{both}expect(both.find((r) => r.status === 200.5).body.ok).toBe(true)"), 5, "answers.find"),
        // Nothing would say what these are.
        ("let x = 0\nx = expect(await GET('/a'))".into(), 5, "say what it has to be"),
        ("let x = 0\nx = until(() => GET('/a'))".into(), 5, "say what it waits for"),
        ("const {} = expect(await GET('/a'))".into(), 4, "say what it has to be"),
        ("const [] = until(() => GET('/a'))".into(), 4, "say what it waits for"),
        // JavaScript sends each one at its call.
        ("const p = POST('/a')\nconst q = POST('/a')\nexpect(await p).toAnswer(200)\nexpect(await q).toAnswer(409)".into(), 7, "something else happened"),
        ("const before = GET('/a')\nawait POST('/b')\nexpect(await before).toAnswer(200)".into(), 6, "something else happened"),
        ("const p = GET('/a')\nawait sleep('1s')\nawait together(p, GET('/b'))".into(), 6, "something else happened"),
        // It would be waited for, and not only looked at.
        (format!("{until}expect(u.body.status).toBe('PAID')"), 5, "say it in the `until`"),
        (format!("{until}expect(u.size).toBeGreaterThanOrEqual(1)"), 5, "say it in the `until`"),
        (format!("{until}expect(u.headers.a).toBe('1')"), 5, "say it in the `until`"),
        ("expect((await GET('/a')).headers.foo.bar).toBe('1')".into(), 4, "a header is a text"),
        ("expect((await GET('/a')).body.x).not.not.toContain('e')".into(), 4, "`not` goes once"),
        ("const a = await GET('/a')\nawait until(() => { const code = totp(a.body.s); return POST('/b', { code }) }).toAnswer(200)".into(), 5, "repeats only its request"),
        ("expect((await GET('/a')).body['']).toBe(1)".into(), 4, "without a name"),
        ("expect(await GET('/a')).toAnswer(200, { '': 1 })".into(), 4, "without a name"),
        // These go as they are written, so the name of a value would go too.
        ("const a = await GET('/a')\nawait POST('/f', form({ f: file('a.png', { name: `${a.body.id}.png` }) }))".into(), 5, "of this file"),
        ("const a = await GET('/a')\nexpect((await GET('/pdf')).body).toStartWith(`${a.body.x}`)".into(), 5, "of this file"),
        ("const a = await GET('/a')\nexpect(a.body[`${a.body.x}`]).toBe(1)".into(), 5, "of this file"),
        ("const open = '{'\nawait POST('/x', { text: `${open}{=v_id_1}}` })".into(), 5, "cannot have `{{`"),
    ] {
        refused(&format!("{body}\nexpect(await GET('/z')).toAnswer(200)"), line, says);
    }
    let top = |head: &str| {
        let text =
            format!("{head}\ntest('it', async () => {{ expect(await GET('/')).toAnswer(200) }})");
        format!("{:#}", specs(&text).unwrap_err())
    };
    assert!(top("let n = 0").contains("use `const`"));
}

#[test]
fn what_is_close_to_what_is_refused_still_goes() {
    let all = steps(
        "const key = 'verify-k'\nconst a = await GET('/a')\n\
         const both = await together(as({ headers: { s: hmac('sha1', key, `${a.body.t}`) } }).GET('/a'), as({ headers: { s: hmac('sha1', key, 'x') } }).GET('/a'))\n\
         expect(both).toAnswer([200, 200])\n\
         await until(() => log('shop')).not.toContain('error')\n\
         expect(await POST('/x', { id: 9007199254740991, text: `{${a.body.id}}` })).toAnswer(200)",
    );
    assert!(matches!(&all[4], Step::WaitUntil(w) if w.role == Role::Setup));
    let Step::Http(last) = &all[5] else { panic!() };
    let body = last.body.as_ref().unwrap();
    assert_eq!(body["id"], json!(9007199254740991_i64));
    assert!(
        body["text"].as_str().unwrap().starts_with("{{{v_id_"),
        "{body}"
    );
}

#[test]
fn a_json_as_text_is_only_looked_at() {
    let of = "const a = await GET('/a')\n";
    for line in [
        "await POST('/b', JSON.stringify(a.body))",
        "await POST('/b', { x: JSON.stringify(a.body) })",
        "await GET(`/b/${JSON.stringify(a.body)}`)",
        "expect(JSON.stringify(a.body)).toBe('{}')",
        "expect(JSON.stringify(a.body)).toHaveLength(2)",
        "expect(JSON.stringify({ x: 1 })).toContain('x')",
        "expect(JSON.stringify(a)).toContain('x')",
        "expect(JSON.parse(a.body.x)).toContain('x')",
        "expect(a.body.x).toBe(JSON.stringify(a.body))",
    ] {
        refused(
            &format!("{of}{line}\nexpect(await GET('/z')).toAnswer(200)"),
            5,
            "`JSON.stringify` only goes",
        );
    }
    refused(
        &format!("{of}expect(a.body.x).toContain('')"),
        5,
        "an empty one",
    );
    refused(
        &format!("{of}expect(a.body.x).toContain('a', {{ times: 0 }})"),
        5,
        "not.toContain",
    );
    refused(
        "expect(await GET('/a')).toAnswer(200, {})",
        4,
        "leave it out",
    );
    let both = "const b = await together(GET('/a'), POST('/a'))\nexpect(b).toAnswer([200, 201])\n";
    let all = steps(&format!(
        "{both}expect(JSON.stringify(b.find((r) => r.status === 200).body)).toContain('x')"
    ));
    let Step::HttpConcurrent(s) = &all[0] else {
        panic!()
    };
    assert!(
        s.expect.responses[0].body[0]
            .includes
            .as_ref()
            .unwrap()
            .in_json
    );
}
