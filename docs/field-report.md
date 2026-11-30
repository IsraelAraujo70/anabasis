# Field report: v0.6, first contact with real code

anabasis was written against a corpus we wrote. This report runs it on four
public NestJS + Prisma backends it had never seen, at the commit of
2026-11-30 (`c3f99c0` plus `check --entity`), and triages every finding.
Everything here is reproducible from [`field-test/`](field-test/): the
projects at exact commits, the `anabasis.toml` written for each, the scripts
that ran them, and the triage of every finding in
[`field-test/triage.tsv`](field-test/triage.tsv). No project code is in this
repository.

## In short

- **The shipped check gives no verdict on real code.** With 120 s per
  entity, `anabasis check` finished on 0 of 57 entities, in all four
  projects. Extraction is fast (under 0.1 s per project); the model checker
  is what never ends. [The long run](#the-long-run) gave the smallest entity
  of each project 15 minutes, with 2 and with 1 concurrent run per process:
  LONG_RESULT.
- **The cause is havoc, not size.** 93% of the (entity, process) pairs in
  the slices (2,071 of 2,235) are processes whose only statements on the
  entity are havocs, code the extractor did not follow; 18 of the 57
  entities have nothing else. A slice of 24 such processes and nothing
  else does not finish in 120 s. The contract holds (nothing is dropped
  silently), but it is paid for with every verdict.
- **On the code anabasis does model, it is precise.** A diagnostic check,
  which leaves out the havoc-only processes (and so is not a verdict, see
  [how](#the-diagnostic)), finished on 52 of 57 entities. Its 98 findings on
  modeled code are 84 real bugs (43 distinct writes), 14 false alarms where
  the code does what anabasis flags on purpose, and **0 false alarms made by
  the abstraction**: a false-alarm rate of 14.3%, all of it from built-in
  promises or our terminal guesses not fitting the project's intent.
- **The bugs are real and mostly the same bug.** 36 of the 43 are a status
  read, tested, then written by `id` alone (check-then-act under READ
  COMMITTED), corpus case 02's pattern; the other 7 are endpoints that test
  the wrong thing or nothing (a cancelled purchase order can be received)
  and a webhook that overwrites a paid link (corpus case 01's pattern). They are
  [drafts](#draft-bug-reports), sent nowhere.
- **What to fix first** is in [the issues](#unsupported-patterns): nine
  patterns, led by opaque nested writes (#57, 107 locations), GraphQL
  resolvers (#58, all of one project), a property-name rule that makes every
  status test opaque (#65), deletes (#64) and havoc-only processes in the
  model (#61).

## The projects

Picked on 2026-11-30 from a GitHub search for Prisma schemas with status
enums in NestJS projects, by these criteria (issue #12): a permissive
licence, status enums in Prisma, more than one writer of those statuses
that can run concurrently, an upstream with commits in 2026, and nothing
from private code.

| Slug | Repository | Commit | Licence | Project dir | Why |
|---|---|---|---|---|---|
| podkrepi | [podkrepi-bg/api](https://github.com/podkrepi-bg/api) | `f112a31849c8d2b5fc65358af2fd8eefff836169` | MIT | `.` (schema at the root, copied to `prisma/`) | A donations platform in production: payments, refunds and recurring donations written by admin routes, a refund route and Stripe webhooks, which Stripe delivers concurrently and out of order. 102 stars, pushed 2026-10-28. |
| billku | [ribato22/BillKu](https://github.com/ribato22/BillKu) | `5b715df30a4e44e1d74038ff8caf7143dfed1702` | MIT | `.` | Invoicing for small businesses: invoices, payment links paid through a provider webhook, quotations, sales and purchase orders, payroll, two crons. Small (8 stars) but active (pushed 2026-11-14), with the patterns of a typical CRUD backend. |
| vieterp-tpm | [nclamvn/Viet-ERP](https://github.com/nclamvn/Viet-ERP), `apps/TPM-api-nestjs` | `40970cc8847439ab08e7212ce70915afb38c6140` | MIT | `apps/TPM-api-nestjs` | Trade-promotion management: 31 status enums (claims, settlements, deductions, disputes, cheques, journals, approvals), each moved by several routes. 568 stars, pushed 2026-04-01. |
| amplication | [amplication/amplication](https://github.com/amplication/amplication), `packages/amplication-server` | `7656495d27f0dceff89657590c3f14149e45c7a6` | Apache-2.0 (outside `ee/`) | `packages/amplication-server` (schema from `packages/amplication-prisma-db`, copied to `prisma/`) | A large GraphQL backend: builds, deployments and action steps updated from Kafka events and resolvers. 16k stars, pushed 2026-06-30. |

Considered and left out: `rahataid/rahat-platform` (MPL-2.0, weak copyleft
rather than permissive), `toeverything/AFFiNE` (its backend is under an
enterprise licence), `hoppscotch/hoppscotch` (no status enum in its
schema), `abinauv/dental-erp` (not NestJS). Every project's `anabasis.toml`
([`field-test/<slug>/anabasis.toml`](field-test/)) names the terminal
statuses, written from the enum names (and Stripe's semantics for
podkrepi) before the first check, and not changed after it.

## How it was run

```sh
cargo build --release -p anabasis --bin anabasis --example check_ir
docs/field-test/run.sh target/release/anabasis target/release/examples/check_ir /tmp/work /tmp/results 120 4
docs/field-test/long.sh target/release/anabasis /tmp/work /tmp/long 900
python3 -I docs/field-test/findings.py /tmp/results > findings.tsv
python3 -I docs/field-test/triage.py findings.tsv docs/field-test/judgments.tsv > docs/field-test/triage.tsv
python3 -I docs/field-test/summarize.py /tmp/results docs/field-test/triage.tsv
```

On a Boat sandbox with 8 vCPU and 16 GB, four checks at a time, with
everystate 0.4.4 and the default bounds (2 concurrent runs per process,
values -2..2). Each entity is checked on its own with
`anabasis check --entity` (added for this: a whole project's check gives no
partial result), within 120 s.

### The diagnostic

Because no full check finished, every finding below comes from a
diagnostic: the IR of each entity with the processes left out whose every
statement on it is a havoc (`field-test/diagnose.py`), checked by
`examples/check_ir`. Leaving processes out drops behaviours, which the
contract forbids, so the diagnostic is **not a verdict on the project**.
What it does say:

- A finding of `terminal-is-final`, `no-stale-transition` or
  `follows-transition-table` in the diagnostic is a finding of the full
  model too (fewer behaviours cannot add a violation), so it can be triaged
  as one. `transition-is-guarded` is decided write by write on the code, the
  same in both.
- The full model may have more findings at modeled writes (a havoc may put
  the row in a status a modeled write then overwrites), and has a finding at
  every havoc. Those are unsupported patterns by construction.
- `no-dead-state` is left out of the diagnostic: leaving processes out can
  make a status dead, so it says nothing there.

## Results per project

| Project | Entities | Processes | Not covered (entries / locations) | Extract | Full check finished | Diagnostic finished |
|---|---|---|---|---|---|---|
| podkrepi | 8 | 230 | 601 / 176 | 0.04 s | 0 of 8 | 7 of 8 |
| billku | 13 | 204 | 409 / 76 | 0.04 s | 0 of 13 | 11 of 13 |
| vieterp-tpm | 31 | 334 | 597 / 53 | 0.04 s | 0 of 31 | 30 of 31 |
| amplication | 5 | 15 | 303 / 259 | 0.06 s | 0 of 5 | 4 of 5 |

Per entity, with the share of havoc-only processes and what the diagnostic
needed:

| Project | Entity | Processes on it | Only havoc it | Full check | Diagnostic: processes kept, states, time |
|---|---|---|---|---|---|
| amplication | ActionStep | 7 | 7 (100%) | budget ran out | 0, 4 states, 0.0 s |
| amplication | Build | 7 | 7 (100%) | budget ran out | 0, 6 states, 0.0 s |
| amplication | OutdatedVersionAlert | 7 | 7 (100%) | budget ran out | 0, 4 states, 0.0 s |
| amplication | Deployment | 7 | 7 (100%) | budget ran out | 0, 4 states, 0.0 s |
| amplication | Subscription | 7 | 6 (85%) | budget ran out | budget ran out |
| billku | Invoice | 46 | 27 (58%) | budget ran out | budget ran out |
| billku | DeleteRequest | 36 | 34 (94%) | budget ran out | 2, 84 states, 0.6 s |
| billku | ReminderLog | 36 | 34 (94%) | budget ran out | 2, 6 states, 0.2 s |
| billku | PaymentLink | 39 | 34 (87%) | budget ran out | 5, 4100 states, 1.2 s |
| billku | Quotation | 36 | 29 (80%) | budget ran out | budget ran out |
| billku | SalesOrder | 35 | 31 (88%) | budget ran out | 4, 233280 states, 11.8 s |
| billku | CreditNote | 36 | 32 (88%) | budget ran out | 4, 25920 states, 2.2 s |
| billku | PurchaseOrder | 36 | 32 (88%) | budget ran out | 4, 58320 states, 4.3 s |
| billku | Employee | 37 | 33 (89%) | budget ran out | 4, 2304 states, 0.5 s |
| billku | Payroll | 37 | 34 (91%) | budget ran out | 3, 784 states, 0.3 s |
| billku | Attendance | 35 | 34 (97%) | budget ran out | 1, 6 states, 0.7 s |
| billku | MeteraiRequest | 35 | 34 (97%) | budget ran out | 1, 8 states, 0.1 s |
| billku | MarketplaceOrder | 36 | 34 (94%) | budget ran out | 2, 72 states, 1.5 s |
| podkrepi | Affiliate | 113 | 111 (98%) | budget ran out | 2, 17 states, 0.2 s |
| podkrepi | Irregularity | 111 | 107 (96%) | budget ran out | 4, 104976 states, 4.4 s |
| podkrepi | Payment | 113 | 104 (92%) | budget ran out | budget ran out |
| podkrepi | RecurringDonation | 113 | 110 (97%) | budget ran out | 3, 648 states, 3.9 s |
| podkrepi | Transfer | 111 | 111 (100%) | budget ran out | 0, 6 states, 0.0 s |
| podkrepi | Withdrawal | 111 | 111 (100%) | budget ran out | 0, 6 states, 0.0 s |
| podkrepi | BankAccount | 112 | 110 (98%) | budget ran out | 2, 864 states, 1.5 s |
| podkrepi | Expense | 112 | 112 (100%) | budget ran out | 0, 3 states, 0.0 s |
| vieterp-tpm | Promotion | 33 | 23 (69%) | budget ran out | budget ran out |
| vieterp-tpm | Claim | 33 | 23 (69%) | budget ran out | 10, 374976 states, 54.8 s |
| vieterp-tpm | POA | 27 | 24 (88%) | budget ran out | 3, 196 states, 0.1 s |
| vieterp-tpm | POP | 27 | 24 (88%) | budget ran out | 3, 196 states, 0.1 s |
| vieterp-tpm | FiscalPeriod | 27 | 24 (88%) | budget ran out | 3, 49 states, 0.2 s |
| vieterp-tpm | AccrualEntry | 27 | 24 (88%) | budget ran out | 3, 109 states, 0.1 s |
| vieterp-tpm | GLJournal | 25 | 22 (88%) | budget ran out | 3, 7776 states, 1.7 s |
| vieterp-tpm | Deduction | 32 | 24 (75%) | budget ran out | 8, 28673 states, 2.4 s |
| vieterp-tpm | DeductionDispute | 27 | 24 (88%) | budget ran out | 3, 97 states, 0.6 s |
| vieterp-tpm | DeductionImportBatch | 26 | 24 (92%) | budget ran out | 2, 9 states, 0.1 s |
| vieterp-tpm | MFAChallenge | 24 | 24 (100%) | budget ran out | 0, 4 states, 0.0 s |
| vieterp-tpm | SOXControl | 26 | 24 (92%) | budget ran out | 2, 13 states, 0.2 s |
| vieterp-tpm | UserSession | 24 | 24 (100%) | budget ran out | 0, 3 states, 0.0 s |
| vieterp-tpm | ERPConnection | 28 | 24 (85%) | budget ran out | 4, 720 states, 0.4 s |
| vieterp-tpm | SyncJob | 25 | 24 (96%) | budget ran out | 1, 2 states, 0.0 s |
| vieterp-tpm | APIKey | 24 | 24 (100%) | budget ran out | 0, 4 states, 0.0 s |
| vieterp-tpm | WebhookDelivery | 24 | 24 (100%) | budget ran out | 0, 5 states, 0.1 s |
| vieterp-tpm | Notification | 30 | 24 (80%) | budget ran out | 6, 2880 states, 0.5 s |
| vieterp-tpm | OfflineSyncQueue | 24 | 24 (100%) | budget ran out | 0, 5 states, 0.0 s |
| vieterp-tpm | PromotionClash | 24 | 24 (100%) | budget ran out | 0, 4 states, 0.0 s |
| vieterp-tpm | ChequebookEntry | 28 | 24 (85%) | budget ran out | 4, 1028 states, 0.3 s |
| vieterp-tpm | Scenario | 29 | 24 (82%) | budget ran out | 5, 2880 states, 0.6 s |
| vieterp-tpm | DeliveryOrder | 24 | 24 (100%) | budget ran out | 0, 12 states, 0.0 s |
| vieterp-tpm | DeliveryLine | 24 | 24 (100%) | budget ran out | 0, 8 states, 0.0 s |
| vieterp-tpm | VoiceCommand | 24 | 24 (100%) | budget ran out | 0, 5 states, 0.0 s |
| vieterp-tpm | BudgetAllocation | 26 | 23 (88%) | budget ran out | 3, 216 states, 1.1 s |
| vieterp-tpm | BudgetApproval | 30 | 24 (80%) | budget ran out | 6, 3076 states, 0.5 s |
| vieterp-tpm | TargetAllocation | 25 | 24 (96%) | budget ran out | 1, 25 states, 0.1 s |
| vieterp-tpm | PromotionDelivery | 24 | 24 (100%) | budget ran out | 0, 12 states, 0.0 s |
| vieterp-tpm | VolumeContract | 29 | 24 (82%) | budget ran out | 5, 2880 states, 0.7 s |
| vieterp-tpm | PromoSuggestion | 24 | 24 (100%) | budget ran out | 0, 6 states, 0.0 s |

### Not covered, by pattern

Each location counted once per pattern:

| Pattern | amplication | billku | podkrepi | vieterp-tpm | Total |
|---|---|---|---|---|---|
| GraphQL resolver (`@Mutation`, `@Query`, `@ResolveField`, `@Subscription`) not read as an entry point | 215 | 0 | 0 | 0 | 215 |
| opaque nested write (data the extractor cannot see into) | 10 | 25 | 54 | 18 | 107 |
| database work not awaited | 7 | 22 | 34 | 4 | 67 |
| try/catch around database work | 5 | 9 | 29 | 2 | 45 |
| client handed to code the extractor cannot read | 5 | 6 | 27 | 4 | 42 |
| status the extractor cannot evaluate | 1 | 13 | 17 | 6 | 37 |
| write no entry point reaches (seeds, scripts, unread entry points) | 8 | 0 | 9 | 7 | 24 |
| module-level code (scripts, seeds, client setup) | 9 | 1 | 7 | 2 | 19 |
| delete / deleteMany | 0 | 6 | 6 | 7 | 19 |
| code chosen at run time | 0 | 18 | 1 | 0 | 19 |
| batch $transaction([...]) | 2 | 0 | 13 | 0 | 15 |
| Promise.all over database work | 0 | 1 | 7 | 7 | 15 |
| other decorator or lifecycle hook not read as an entry point (`@StripeWebhookHandler`, `onModuleInit`) | 0 | 0 | 10 | 0 | 10 |
| loop the extractor does not model | 1 | 3 | 1 | 0 | 5 |
| raw SQL | 0 | 0 | 4 | 0 | 4 |
| statement outside its transaction | 0 | 0 | 1 | 0 | 1 |
| transaction inside a transaction | 0 | 0 | 1 | 0 | 1 |

## Triage

Every finding is in [`field-test/triage.tsv`](field-test/triage.tsv), one per
(entity, promise, location), as `check` reports it. Its class:

- **Real bug**: the behaviour happens on Postgres and the project would not
  want it. Each was read against the code (the location, the test before it,
  and the trace anabasis gave); the reason is in
  [`field-test/judgments.tsv`](field-test/judgments.tsv).
- **False alarm, intended**: the behaviour happens, but the code means it (an
  admin endpoint that sets any status, a sync that mirrors a provider, an
  undo); the built-in promise or our terminal guess does not fit.
- **False alarm, model**: the behaviour cannot happen; the abstraction made
  it.
- **Unsupported pattern**: the finding is at a havoc, code anabasis does not
  follow; it is named by the havoc's reason.

| Project | Findings | Real bug | False alarm (intended) | False alarm (model) | Unsupported pattern | Writes (modeled code) |
|---|---|---|---|---|---|---|
| podkrepi | 23 | 0 | 3 | 0 | 20 | 2 |
| billku | 58 | 15 | 3 | 0 | 40 | 10 |
| vieterp-tpm | 103 | 69 | 8 | 0 | 26 | 42 |
| amplication | 0 | 0 | 0 | 0 | 0 | 0 |
| all | 184 | 84 | 14 | 0 | 86 | 54 |

- **False-alarm rate**, among findings on modeled code: 14 of 98, **14.3%**.
  Made by the abstraction: 0.
- **Noise**, what a user reads that is not a bug: false alarms plus
  unsupported patterns, 100 of 184, 54.3%; and that is with the havoc-only
  processes left out. In the full model every havoc location of an entity
  would add findings.
- By promise: the real bugs are 39 `terminal-is-final`, 43
  `transition-is-guarded` and 2 `no-stale-transition` findings. The last is
  low because every status test in those projects is opaque (#65): the
  races show as terminal overwrites instead.
- The unsupported findings (86) come from opaque nested writes (55),
  deletes (26), `try`/`catch` (3) and `Promise.all` (2), in processes that
  also have modeled statements.

The rate is measured on 98 findings in three projects, from a diagnostic,
by one triager, and cross-reviewed (see below); read it as a first number,
not a property of anabasis.

### The target

Decided from this run (issue #33):

- **False alarms**, among findings on modeled code, at most **15%** on the
  field projects, and **none made by the abstraction**: each such false
  alarm is a bug in the model or the extractor, to fix with a corpus case
  first, as on the corpus.
- **Verdicts**: the target this run misses, and the one that matters more.
  The next field run (after #57, #61, #64 and #65) should give a full-check
  verdict, within 120 s on the same machine, on at least **half the
  entities**, with unsupported findings at most **25%** of all findings.

## Unsupported patterns

Ranked by how much they cost on these projects. Each issue starts with a
corpus case (numbered 10 to 19 while 20 to 42 are reserved).

| Pattern | Where | Issue |
|---|---|---|
| A nested write whose payload spreads a request DTO havocs every entity reachable through relations | 107 locations, 3 of 4 projects; 55 findings | #57 |
| GraphQL resolvers (`@Mutation`, `@Query`, `@ResolveField`) are not entry points | 215 methods, all of amplication's writers | #58 |
| Entry points from library decorators (`@StripeWebhookHandler`) | podkrepi's 9 Stripe webhooks, the most concurrent writers of Payment, are missing from its model | #59 |
| Read-only constructs still havoc: a batch `$transaction([findMany, count])`, a `try`/`catch` or `Promise.all` that only reads | 15 batch transactions, part of 45 try/catch and 15 Promise.all locations | #60 |
| Havoc-only processes make up 93% of slices and the state space | every entity of every project | #61 |
| A status computed by a helper that returns literals | billku's webhook (where the default is the bug) | #62 |
| A reassigned variable holding a query's result is taken for the client | 18 locations of pure string code in billku, inside the invoice transaction | #63 |
| `delete` / `deleteMany` are havocs, reported as status overwrites | 19 locations; 26 findings | #64 |
| An in-memory write to a filter's `status` (`where.status = s`) makes every status test in the project opaque | all three projects with modeled writes | #65 |

Not filed: database work not awaited (67 locations) and a client handed to
code the extractor cannot read (42) need a closer look first: in billku most
of the first are #63's false taint, and in podkrepi many sit in rxjs
callbacks of the Keycloak client.

## Draft bug reports

Not sent anywhere: a person confirms each before anything leaves this
repository (the rule in issue #13). Each line names the write; the
reasoning is in [`field-test/judgments.tsv`](field-test/judgments.tsv).

**billku** (ribato22/BillKu at `5b715df`):

1. A paid payment link can be cancelled: `cancelPaymentLink` never reads the
   status (`src/payment-gateway/payment-gateway.service.ts:242`).
2. The provider webhook writes its status with no guard, and a status it
   does not know maps to ACTIVE, so a late or repeated event turns a PAID
   link back to ACTIVE or EXPIRED (`payment-gateway.service.ts:281`,
   `mapWebhookStatus`).
3. A cancelled purchase order can be received, and two concurrent receives
   add the stock twice (`src/purchase-orders/purchase-orders.service.ts:167`;
   the double stock is outside what the built-in promises see).
4. A cancelled sales order can be converted to an invoice
   (`src/sales-orders/sales-orders.service.ts:195`).
5. A cancelled credit note can be applied, and two concurrent applies both
   pass (`src/credit-notes/credit-notes.service.ts:140`).
6. Payroll approval and payment, and delete-request review, test the status
   on a read and write by id: concurrent requests both land
   (`src/hr/hr.service.ts:179`, `:187`,
   `src/delete-requests/delete-requests.service.ts:180`).

**vieterp-tpm** (nclamvn/Viet-ERP at `40970cc`, `apps/TPM-api-nestjs`):

1. Thirty-one state-changing endpoints test the status on a read and write by id
   alone, so two concurrent requests both pass and the last one wins (a
   voided cheque cleared, a rejected claim approved or settled, a hard-closed
   fiscal period reopened): approvals, budgets, cheques, claims, contracts,
   deductions, documents (POA and POP), operations, planning,
   reconciliation and settlements. One fix fits all: put the tested status
   in the update's `where` (`updateMany` and check the count), or lock the
   row. The locations are the `bug` rows of `judgments.tsv`.
2. Reversing an accrual or a journal twice concurrently creates two
   reversal entries (`src/modules/reconciliation/reconciliation.service.ts:202`,
   `:430`).
3. A dispute can be opened on a RESOLVED or WRITTEN_OFF deduction
   (`src/modules/deductions/deductions.service.ts:658`), and resolving the
   last dispute moves the deduction back to UNDER_REVIEW whatever its status
   (`:780`).

podkrepi and amplication: none. In podkrepi the writers most likely to race
(Stripe webhooks, guarded by a `shouldAllowStatusChange` helper) are not in
the model (#59); in amplication no writer is (#58).

## The long run

LONG_SECTION

## Cross-review

CROSS_REVIEW

## Limits of this report

- No full check finished, so no verdict here is anabasis's: the findings
  come from a diagnostic that drops behaviours. A full check might report
  more at modeled writes; it cannot report fewer.
- Real bugs are judged from the code and the trace, not reproduced on a
  database. The check-then-act races are corpus case 02's pattern, which the
  corpus reproduces on Postgres; the sequential ones (a cancelled order
  received) need no race.
- `no-dead-state` was not measured (no full check finished, and the
  diagnostic cannot say).
- One triager, cross-reviewed once by another model family. "Intended"
  is a judgment about what the project wants, made without its authors.
- Terminal statuses are our guess from the enum names; one guess was wrong
  (a settled claim can go back to approved when its settlement is deleted),
  and is counted as an intended false alarm, not corrected.
- Four projects, one stack, one day: the numbers move with every project
  added.
