use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::config::DatabaseKind;
use crate::flow::look::{Ask, Asks, Came, Look, Verdict};

const FLOW: &str = "import { flow, GET, many, never, one, POST, quiet, readFrom, refused, scenario, service, table, together } from 'anabasis'
const wallet = one('Wallet', { available: 7, held: 0 })
const txs = many('Tx', ['a', 'b'], { status: ['NONE', 'PAID'], paid: false })
const pay = flow('pay', txs, async (tx) => {
  await POST('/pay', { tx })
  if (tx.status !== 'NONE') return
  if (wallet.available < 4) return refused()
  wallet.available -= 4
  tx.status = 'PAID'
})
never('negative', () => wallet.available < 0)
never('held', () => wallet.held > 0)
never('held and negative', () => wallet.held > 0 && wallet.available < 0)
never('left over', () => quiet() && wallet.available === 5)
never('both', () => txs.every((t) => t.status === 'PAID'))
scenario('one', async () => {
  await pay('a')
  await pay('a')
})
scenario('two', async () => {
  await together(pay('a'), pay('b'), pay('b'))
})
service('api')
readFrom(wallet, GET('/state'), { available: 'data.available' })
readFrom(txs, table('tx', 'id = {id}'), { status: 'upper(state)', paid: 'paid_at IS NOT NULL' })
";

fn file() -> (tempfile::TempDir, Arc<FlowFile>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pay.ts");
    std::fs::write(&path, FLOW).unwrap();
    let file = FlowFile::load(&path, "pay.ts").unwrap();
    (dir, Arc::new(file))
}

#[test]
fn the_design_says_which_calls_it_accepts() {
    let (_dir, file) = file();
    let set = |all: &[&[bool]]| all.iter().map(|a| a.to_vec()).collect::<BTreeSet<_>>();
    // The second call changes nothing, and it is not refused.
    let known = answers(&file, 0).unwrap();
    assert_eq!(
        known,
        BTreeMap::from([(0, set(&[&[true]])), (1, set(&[&[true]]))])
    );
    // There is money for one of the two. The double click of the one that paid is accepted.
    let known = answers(&file, 1).unwrap();
    let ways = set(&[&[true, false, false], &[false, true, true]]);
    assert_eq!(known, BTreeMap::from([(0, ways)]));
}

#[test]
fn a_429_of_the_clock_is_not_of_the_design() {
    let (_dir, file) = file();
    let warnings = |line: serde_json::Value| {
        let mut run = ScenarioRun::new(&file, "pay", 0);
        run.steps[0].calls = report::calls_of(&line);
        assert_eq!(run.steps[0].calls[0].status, Some(429));
        run.tell_of_limits(false);
        run.warnings
    };
    let received = serde_json::json!({ "status": 429, "body": {} });
    let of_the_clock = serde_json::json!({
        "type": "clock",
        "sent": { "action": { "advance": { "seconds": 60 } } },
        "received": received,
    });
    assert!(warnings(of_the_clock).is_empty());
    let of_the_flow = serde_json::json!({
        "type": "http",
        "sent": { "method": "POST", "path": "/pay" },
        "received": received,
    });
    let said = warnings(of_the_flow);
    assert!(said.len() == 1 && said[0].contains("POST /pay was answered 429"));
}

fn look(body: serde_json::Value, rows: serde_json::Value) -> Result<Vec<Verdict>, String> {
    let (_dir, file) = file();
    let look = Look {
        file,
        scenario: 0,
        asks: Asks::Start,
    };
    let came = look.asks(DatabaseKind::Postgres).into_iter().map(|ask| {
        let body = match &ask {
            Ask::Route { .. } => &body,
            _ => &rows,
        };
        (ask, Came::Body(body.clone()))
    });
    let picture = look.picture(&came.collect()).map_err(|why| why.0)?;
    Ok(look
        .see(&picture, &[])
        .rules
        .iter()
        .map(|r| r.verdict)
        .collect())
}

#[test]
fn what_is_not_read_is_never_taken_for_true() {
    use Verdict::{Broken, Held, NotChecked};
    let paid = serde_json::json!({ "f0": "PAID", "f1": true });
    let one = serde_json::json!([{ "r1_0": paid, "r1_1": null }]);
    let state = |n: i64| serde_json::json!({ "data": { "available": n } });
    // `held` is nowhere, and yet nothing is held and negative when it is not negative.
    let rules = look(state(3), one.clone()).unwrap();
    assert_eq!(rules, [Held, NotChecked, Held, Held, Held]);
    let rules = look(state(-1), one.clone()).unwrap();
    assert_eq!(rules, [Broken, NotChecked, NotChecked, Held, Held]);
    // Nobody outside sees whether it is quiet.
    assert_eq!(look(state(5), one.clone()).unwrap()[3], NotChecked);
    let both = serde_json::json!([{ "r1_0": paid, "r1_1": paid }]);
    assert_eq!(look(state(3), both).unwrap()[4], Broken);

    let why = look(serde_json::json!({}), one.clone()).unwrap_err();
    assert!(why.contains("there is no `wallet.available`"), "{why}");
    let half = serde_json::json!({ "data": { "available": 1.5 } });
    let why = look(half, one).unwrap_err();
    assert!(why.contains("a whole number"), "{why}");
    let null = serde_json::json!([{ "r1_0": { "f0": null, "f1": true }, "r1_1": null }]);
    let why = look(state(3), null).unwrap_err();
    assert!(why.contains("is NULL in the table tx"), "{why}");
}

#[test]
fn the_tables_are_read_in_one_statement() {
    let (_dir, file) = file();
    let look = Look {
        file,
        scenario: 0,
        asks: Asks::Start,
    };
    let asks = look.asks(DatabaseKind::Postgres);
    let queries: Vec<_> = (asks.iter())
        .filter_map(|a| match a {
            Ask::Tables { query, ids } => {
                assert_eq!(ids, &["a", "b"]);
                Some(query.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        queries,
        [
            "SELECT\n  (SELECT to_jsonb(r) FROM (SELECT upper(state) AS f0, paid_at IS NOT NULL AS f1 \
             FROM \"tx\" WHERE id = $1) r) AS r1_0,\n  \
             (SELECT to_jsonb(r) FROM (SELECT upper(state) AS f0, paid_at IS NOT NULL AS f1 \
             FROM \"tx\" WHERE id = $2) r) AS r1_1"
        ]
    );
}

/// What a look at the start says of a flow that is only data.
fn start(data: &str, came: &[(&str, serde_json::Value)]) -> Result<flow::look::Seen, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.ts");
    let text = format!(
        "import {{ flow, GET, many, never, one, POST, readFrom, scenario, service }} from 'anabasis'
{data}
flow('go', async () => {{ await POST('/go')
  x.n += 1 }})
never('n', () => x.n > 5)
service('api')
"
    );
    std::fs::write(&path, text).unwrap();
    let look = Look {
        file: Arc::new(FlowFile::load(&path, "x.ts").unwrap()),
        scenario: 0,
        asks: Asks::Start,
    };
    let came = look.asks(DatabaseKind::Postgres).into_iter().map(|ask| {
        let Ask::Route { path, .. } = &ask else {
            panic!("only routes")
        };
        let found = came.iter().find(|(p, _)| p == path);
        let body = found.map_or(Came::NoRow, |(_, body)| Came::Body(body.clone()));
        (ask, body)
    });
    let picture = look.picture(&came.collect()).map_err(|why| why.0)?;
    Ok(look.see(&picture, &[]))
}

#[test]
fn a_null_is_not_a_row_that_does_not_exist() {
    let data = "const x = one('X', { n: 0 })
const rows = many('Row', ['a', 'b'], { s: ['NONE', 'DONE'] })
readFrom(x, GET('/x'))
readFrom(rows, GET('/rows/{id}'))";
    let x = ("/x", serde_json::json!({ "n": 0 }));
    for body in [serde_json::json!({ "s": null }), serde_json::json!({})] {
        let seen = start(data, &[x.clone(), ("/rows/a", body)]).unwrap();
        assert_eq!(seen.not_read.len(), 1);
        assert_eq!(seen.not_read[0].what, "rows[a].s");
        let absent: Vec<_> = seen.reads.iter().filter(|r| r.no_row).collect();
        assert_eq!(absent.len(), 1);
        assert_eq!(absent[0].what, "rows[b].s");
    }
}

#[test]
fn a_field_without_a_place_goes_where_all_the_fields_are() {
    let data = "const x = one('X', { n: 0, held: 0 })
readFrom(x, GET('/a'), { n: 'total' })
readFrom(x, GET('/b', { headers: { 'X-Who': 'me' } }))";
    let a = serde_json::json!({ "total": 0, "held": 9 });
    let b = serde_json::json!({ "n": 9, "held": 0 });
    let seen = start(data, &[("/a", a), ("/b", b)]).unwrap();
    let from: Vec<_> = seen.reads.iter().map(|r| r.from.as_str()).collect();
    assert_eq!(from, ["GET /a → total", "GET /b → held"]);
}

#[test]
fn what_is_secret_is_not_shown() {
    let data = "const x = one('X', { n: 0, pin: 1234, code: 0 })
readFrom(x, GET('/x'), { code: 'data.token' })";
    let body = |pin: serde_json::Value, token: serde_json::Value| serde_json::json!({ "n": 0, "pin": pin, "data": { "token": token } });
    let seen = start(data, &[("/x", body(9876.into(), 0.into()))]).unwrap();
    let text = serde_json::to_string(&seen).unwrap();
    assert!(text.contains("before the first step `x.pin` is"), "{text}");
    assert!(!text.contains("9876") && !text.contains("1234"), "{text}");
    let inside = data.replace("data.token", "token.value");
    let x = serde_json::json!({ "n": 0, "pin": 1234, "token": { "value": 9876 } });
    let seen = start(&inside, &[("/x", x)]).unwrap();
    let text = serde_json::to_string(&seen).unwrap();
    assert!(
        text.contains("`x.code` is") && !text.contains("9876"),
        "{text}"
    );
    let why = start(data, &[("/x", body(1234.into(), "tk-55".into()))]).unwrap_err();
    assert!(why.contains("`x.code`") && !why.contains("tk-55"), "{why}");
}

/// Whether each way of breaking `rule` was tried, in a service that has these data after its start.
fn tried(rule: &str, body: serde_json::Value) -> Vec<bool> {
    let start = serde_json::json!({ "x": { "kept": 10, "held": 0, "on": true } });
    tried_in(rule, &[start, body])
}

/// The same, at the last of these moments.
fn tried_in(rule: &str, moments: &[serde_json::Value]) -> Vec<bool> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.ts");
    let text = format!(
        "import {{ flow, GET, many, never, one, POST, quiet, readFrom, service, type Each }} from 'anabasis'
const x = one('X', {{ kept: 10, held: 0, on: true, unread: 0 }})
const txs = many('Tx', ['a', 'b'], {{ status: ['NONE', 'PAID', 'REFUNDED'], debited: false, debits: 0 }})
flow('go', txs, async (tx) => {{ await POST('/go')
  x.held += 1
  tx.debits += 1 }})
const over = () => x.held > 1
const more = (n: number) => x.held > n
const is = (t: Each<typeof txs>, s: string) => t.status === s
never('rule', () => {rule})
service('api')
readFrom(x, GET('/x'))
readFrom(txs, GET('/tx/{{id}}'))
"
    );
    std::fs::write(&path, text).unwrap();
    let look = Look {
        file: Arc::new(FlowFile::load(&path, "x.ts").unwrap()),
        scenario: 0,
        asks: Asks::Rules,
    };
    let picture = |body: &serde_json::Value| {
        let came = look.asks(DatabaseKind::Postgres).into_iter().map(|ask| {
            let Ask::Route { path, .. } = &ask else {
                panic!("only routes")
            };
            let body = match &body[path.rsplit('/').next().unwrap()] {
                serde_json::Value::Null => Came::NoRow,
                body => Came::Body(body.clone()),
            };
            (ask, body)
        });
        look.picture(&came.collect()).map_err(|why| why.0).unwrap()
    };
    let mut earlier: Vec<_> = moments.iter().map(picture).collect();
    let last = earlier.pop().unwrap();
    look.see(&last, &earlier).rules.remove(0).tried
}

#[test]
fn a_rule_is_tried_when_one_side_alone_keeps_it_from_happening() {
    let x = |kept: i64, held: i64| serde_json::json!({ "kept": kept, "held": held, "on": true });
    let tx = |status: &str, debited: bool, debits: i64| serde_json::json!({ "status": status, "debited": debited, "debits": debits });
    let new = serde_json::json!({ "x": x(10, 0) });
    let paid = serde_json::json!({ "x": x(6, 4), "a": tx("PAID", true, 1) });
    let asked = serde_json::json!({ "x": x(10, 0), "a": tx("PAID", false, 0) });
    let refunded = serde_json::json!({ "x": x(10, 0), "a": tx("REFUNDED", true, 1) });
    // Each in its own row, so no row was close to it.
    let apart =
        serde_json::json!({ "x": x(10, 0), "a": tx("PAID", true, 1), "b": tx("PAID", false, 0) });

    let refund = "txs.some((t) => t.status === 'REFUNDED' && !t.debited)";
    for (body, close) in [
        (&new, false),
        (&paid, false),
        (&asked, false),
        (&apart, false),
        (&refunded, true),
    ] {
        assert_eq!(tried(refund, body.clone()), [close], "{body}");
    }
    // The order of the sides, and a side that is true from the start, change nothing.
    let long = "txs.some((t) => x.on && !t.debited && t.status === 'REFUNDED')";
    assert_eq!(tried(long, asked.clone()), [false]);
    assert_eq!(tried(long, refunded.clone()), [true]);
    let every = "!txs.every((t) => t.status !== 'REFUNDED' || t.debited)";
    assert_eq!(tried(every, paid.clone()), [false]);
    assert_eq!(tried(every, refunded.clone()), [true]);

    // A number that moved, alone or in a sum that has to stay the same.
    for rule in [
        "over()",
        "x.on && over()",
        "x.kept + x.held !== 10",
        "txs.some((t) => t.debits > 1)",
    ] {
        let body = match rule {
            "over()" | "x.on && over()" => serde_json::json!({ "x": x(9, 1) }),
            _ => paid.clone(),
        };
        assert_eq!(tried(rule, new.clone()), [false], "{rule}");
        assert_eq!(tried(rule, body), [true], "{rule}");
    }

    // Each side of `||` is a way of its own.
    let two =
        "txs.some((t) => t.debits > 1) || txs.some((t) => t.status === 'REFUNDED' && !t.debited)";
    assert_eq!(tried(two, paid.clone()), [true, false]);
    assert_eq!(tried(two, refunded.clone()), [true, true]);

    // With more than two sides, one alone is still one alone, however they are written.
    let three = "txs.some((t) => t.status === 'REFUNDED' && t.debits > 0 && t.debited)";
    let odd = serde_json::json!({ "x": x(10, 0), "a": tx("NONE", true, 0) });
    assert_eq!(tried(three, odd.clone()), [false]);
    assert_eq!(
        tried(
            "x.held > 0 && txs.some((t) => t.status === 'REFUNDED' && !t.debited)",
            paid.clone()
        ),
        [false]
    );
    assert_eq!(
        tried(
            "txs.every((t) => t.status === 'PAID') && x.held > 0",
            serde_json::json!({ "x": x(9, 1) })
        ),
        [false]
    );
    assert_eq!(
        tried(
            "quiet() && x.held > 0 && txs.some((t) => t.status === 'PAID')",
            asked.clone()
        ),
        [false]
    );

    // Inside a `&&` too, each side of `||` is a way of its own, in any scenario.
    let either = "txs.some((t) => (t.status === 'PAID' || t.status === 'REFUNDED') && !t.debited)";
    assert_eq!(tried(either, paid.clone()), [true, false]);
    assert_eq!(tried(either, refunded.clone()), [false, true]);
    let on = "x.on && (txs.some((t) => t.debits > 1) || x.held > 9)";
    assert_eq!(tried(on, refunded.clone()), [true, false]);

    // Functions with other values, and `? :`.
    assert_eq!(
        tried("x.on && more(1)", serde_json::json!({ "x": x(9, 1) })),
        [true]
    );
    for rule in [
        "txs.some((t) => is(t, 'REFUNDED') && !t.debited)",
        "txs.some((t) => t.status === 'REFUNDED' ? !t.debited : false)",
    ] {
        assert_eq!(tried(rule, paid.clone()), [false], "{rule}");
        assert_eq!(tried(rule, refunded.clone()), [true], "{rule}");
    }

    // A count moves when it changes, and not when something that it looks at does.
    let count = "txs.filter((t) => t.debits > 0 && t.status === 'REFUNDED').length > 1";
    assert_eq!(tried(count, paid.clone()), [false]);
    assert_eq!(tried(count, refunded.clone()), [true]);
    let sum = "txs.filter((t) => t.status === 'NONE').length + txs.filter((t) => t.status === 'PAID').length !== 2";
    assert_eq!(tried(sum, new.clone()), [false]);
    assert_eq!(tried(sum, asked.clone()), [true]);

    // What was held comes back to what it was at the start, and the refund is what tries it.
    let left = "txs.some((t) => t.status === 'REFUNDED' && x.held > 0)";
    assert_eq!(tried(left, refunded.clone()), [false]);
    assert_eq!(
        tried_in(left, &[new.clone(), paid.clone(), refunded.clone()]),
        [true]
    );

    // What nobody reads is not close to anything.
    let unread = "txs.some((t) => t.status === 'REFUNDED' && x.unread > 0)";
    assert_eq!(tried(unread, paid), [false]);
    assert_eq!(tried(unread, refunded), [false]);
}

#[test]
fn in_mysql_each_row_has_its_statement_and_true_is_one() {
    let (_dir, file) = file();
    let look = Look {
        file,
        scenario: 0,
        asks: Asks::Start,
    };
    let asks = look.asks(DatabaseKind::Mysql);
    let selects = asks.iter().find_map(|a| match a {
        Ask::Selects(all) => Some(all),
        _ => None,
    });
    let selects = selects.unwrap();
    assert_eq!(selects.len(), 2);
    assert_eq!(
        (
            selects[1].name.as_str(),
            selects[1].query.as_str(),
            &selects[1].ids[..]
        ),
        (
            "r1_1",
            "SELECT upper(state) AS f0, paid_at IS NOT NULL AS f1 FROM `tx` WHERE id = ?",
            &["b".to_string()][..],
        )
    );
    let picture = |paid: i64| {
        let came = asks.iter().map(|ask| {
            let body = match ask {
                Ask::Route { .. } => serde_json::json!({ "data": { "available": 3 } }),
                _ => serde_json::json!([{ "r1_0": { "f0": "PAID", "f1": paid }, "r1_1": null }]),
            };
            (ask.clone(), Came::Body(body))
        });
        look.picture(&came.collect()).map_err(|why| why.0)
    };
    assert!(picture(1).unwrap() != picture(0).unwrap());
    let why = picture(2).err().unwrap();
    assert!(why.contains("true or false"), "{why}");
}
