import { flow, GET, readFrom, many, mutant, never, one, POST, refused, regression, scenario, service, together } from 'anabasis'

const noGuard = mutant('debit without looking at the balance', 'negative balance')

const wallet = one('Wallet', { available: noGuard ? 5 : 10 })
const txs = many('Tx', ['t1', 't2'], {
  status: ['NONE', 'PROCESSING', 'APPROVED', 'FAILED', 'REFUNDED'],
  debits: 0,
  refunds: 0,
})

const open = flow('open', txs, async (tx) => {
  await POST('/tx/open', { tx })
  if (tx.status !== 'NONE') return refused()
  if (wallet.available < 4 && !noGuard) return refused()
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

never('negative balance', () => wallet.available < 0)
never('debited twice', () => txs.some((tx) => tx.debits > 1))
never('refunded twice', () => txs.some((tx) => tx.refunds > 1))

scenario('open and approve', async () => {
  await open('t1')
  await approve('t1')
})

scenario('a failure gives the money back', async () => {
  await open('t1')
  await fail('t1')
})

regression('two debits of the same transaction', async () => {
  await together(open('t1'), open('t1'))
  await approve('t1')
  await refund('t1')
})

// Where it is in the service
service('wallet')
readFrom(wallet, GET('/state'))
readFrom(txs, GET('/state'), '{field}.{id}')
