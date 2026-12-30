// What the commands printed, in examples/python-wallet with anabasis 6.2.0. Lines are left out, never changed.

export const check = `ok      double-click: the \`never\` does not happen (4 states, 5ms)
ok      double-click.does_not_look_at_whether_it_is_new: breaks 'debited twice', as it must (4 states, 1ms)
ok      double-click.a_double_click_debits_once: the design gets to its end, and every \`expect\` holds in every order (6 states, 3ms)`;

export const run = `✓ a double click debits once — passed  (anabasis/flows/double-click.ts:22)
    read wallet.available = 6
    1 of 1 \`never\` held
rules, over all the scenarios
✓ never 'debited twice' — held  (scenarios: held 1)`;

export const race = `✗ a double click debits once — FAILED  (anabasis/flows/double-click.ts:22)
    anabasis/flows/double-click.ts:23  await together(open('t1'), open('t1'))
    never 'debited twice' (anabasis/flows/double-click.ts:18) happened
      txs[t1].debits = 2  ← GET /state → debits.t1
      txs[t2].debits = 0  ← GET /state → debits.t2
    replay: double-click.a_double_click_debits_once/replay.html
rules, over all the scenarios
✗ never 'debited twice' — BROKEN  (scenarios: broken 1)`;

export const tests = `| Spec | Verdict | Duration |
| open.a-transaction-opens-once-and-debits-once | Pass | 431ms |
| open.of-two-that-open-at-the-same-time-one-is-refused | Pass | 353ms |
| open.what-was-not-opened-is-not-approved | Pass | 236ms |`;
