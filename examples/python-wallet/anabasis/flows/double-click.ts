import { type Each, expect, flow, GET, many, mutant, never, one, POST, readFrom, refused, regression, service, swap, together } from 'anabasis'

// What there is, and how it starts.
const wallet = one('Wallet', { available: 10 })
const txs = many('Tx', ['t1', 't2'], { status: ['NONE', 'PROCESSING'], debits: 0 })
const isNew = (tx: Each<typeof txs>) => tx.status === 'NONE'

// What a request does.
const open = flow('open', txs, async (tx) => {
  await POST('/tx/open', { tx })
  if (!isNew(tx) || wallet.available < 4) return refused()
  wallet.available -= 4
  tx.status = 'PROCESSING'
  tx.debits += 1
})

// What must never happen, and a defect that this rule has to catch.
never('debited twice', () => txs.some((tx) => tx.debits > 1))
mutant('does not look at whether it is new', 'debited twice', swap(isNew, () => true))

// A path to make against the service.
regression('a double click debits once', async () => {
  await together(open('t1'), open('t1'))
  expect(wallet.available).toBe(6)
})

// Where to read these fields in the service.
service('wallet')
readFrom(wallet, GET('/state'))
readFrom(txs, GET('/state'), '{field}.{id}')
