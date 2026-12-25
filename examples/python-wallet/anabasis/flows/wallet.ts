// The requests of `server.py`: what each request does, and what must never happen.
// `anabasis check anabasis/flows/wallet.ts` tries every order of the requests, and
// `anabasis run anabasis/flows/wallet.ts` makes the scenarios against the service.
import { expect, flow, GET, many, mutant, never, one, POST, readFrom, refused, regression, scenario, service, setup, swap, together } from 'anabasis'

// Less than two debits, so that the second one has to be refused.
const opening = 7

const wallet = one('Wallet', { available: opening })
const txs = many('Tx', ['t1', 't2'], {
  status: ['NONE', 'PROCESSING', 'APPROVED', 'FAILED', 'REFUNDED'],
  debits: 0,
  refunds: 0,
})

const enoughMoney = () => wallet.available >= 4

const open = flow('open', txs, async (tx) => {
  await POST('/tx/open', { tx })
  if (tx.status !== 'NONE') return refused()
  if (!enoughMoney()) return refused()
  wallet.available -= 4
  tx.status = 'PROCESSING'
  tx.debits += 1
})

const approve = flow('approve', txs, async (tx) => {
  await POST('/tx/approve', { tx })
  if (tx.status !== 'PROCESSING') return refused()
  tx.status = 'APPROVED'
})

const fail = flow('fail', txs, async (tx) => {
  await POST('/tx/fail', { tx })
  if (tx.status !== 'PROCESSING') return refused()
  tx.status = 'FAILED'
  wallet.available += 4
})

const refund = flow('refund', txs, async (tx) => {
  await POST('/tx/refund', { tx })
  if (tx.status !== 'APPROVED') return refused()
  tx.status = 'REFUNDED'
  tx.refunds += 1
  wallet.available += 3 // the fee stays
})

// ---- What must never happen ----

never('negative balance', () => wallet.available < 0)
never('debited twice', () => txs.some((tx) => tx.debits > 1))
never('refunded twice', () => txs.some((tx) => tx.refunds > 1))

// ---- Defects that the rules have to catch ----

mutant('debit without looking at the balance', 'negative balance', swap(enoughMoney, () => true))

// ---- Paths for the service ----

scenario('open and approve', async () => {
  await open('t1')
  await approve('t1')
  expect(wallet.available).toBe(opening - 4)
})

scenario('a failure gives the money back', async () => {
  await open('t1')
  await fail('t1')
  expect(wallet.available).toBe(opening)
})

scenario('a refund keeps the fee', async () => {
  await open('t1')
  await approve('t1')
  await refund('t1')
  expect(wallet.available).toBe(opening - 1)
})

// With `anabasis-buggy.yaml` both requests see the money before any of them takes it.
regression('a double click debits once', async () => {
  await together(open('t1'), open('t1'))
  expect(wallet.available).toBe(opening - 4)
})

// ---- Where things are in the service ----

service('wallet')
setup('wallet.setup.yaml')
readFrom(wallet, GET('/state'))
readFrom(txs, GET('/state'), '{field}.{id}')
