use std::collections::{BTreeMap, BTreeSet};

use super::*;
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
readFrom(txs, table('tx', \"id = '{id}'\"), { status: 'upper(state)', paid: 'paid_at IS NOT NULL' })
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

fn look(body: serde_json::Value, rows: serde_json::Value) -> Result<Vec<Verdict>, String> {
    let (_dir, file) = file();
    let look = Look {
        file,
        scenario: 0,
        asks: Asks::Start,
    };
    let came = look.asks().into_iter().map(|ask| {
        let body = match &ask {
            Ask::Route { .. } => &body,
            Ask::Tables(_) => &rows,
        };
        (ask, Came::Body(body.clone()))
    });
    let picture = look.picture(&came.collect()).map_err(|why| why.0)?;
    Ok(look.see(&picture).rules.iter().map(|r| r.verdict).collect())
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
    let asks = look.asks();
    let queries: Vec<_> = (asks.iter())
        .filter_map(|a| match a {
            Ask::Tables(query) => Some(query.as_str()),
            Ask::Route { .. } => None,
        })
        .collect();
    assert_eq!(
        queries,
        [
            "SELECT\n  (SELECT to_jsonb(r) FROM (SELECT upper(state) AS f0, paid_at IS NOT NULL AS f1 \
             FROM \"tx\" WHERE id = 'a') r) AS r1_0,\n  \
             (SELECT to_jsonb(r) FROM (SELECT upper(state) AS f0, paid_at IS NOT NULL AS f1 \
             FROM \"tx\" WHERE id = 'b') r) AS r1_1"
        ]
    );
}
