// Plain tests of the API: calls, and what is expected of them, without a model.
// `anabasis run anabasis/tests/open.ts` makes each one from a clean state.
import { expect, GET, given, POST, service, test, together } from 'anabasis'

service('wallet')

const open = (tx: string) => POST('/tx/open', { tx })
const approve = (tx: string) => POST('/tx/approve', { tx })

test('a transaction opens once, and debits once', { tags: ['wallet'] }, async () => {
  const first = expect(await open('t1')).toAnswer(200, { status: { t1: 'PROCESSING' } })
  // the second time says why it did not open
  const again = await open('t1')
  expect(again).toAnswer(409, { tx: 't1' })
  expect(again.body.error).toContain('already opened')
  expect(await GET('/state')).toAnswer(200, { available: first.body.available, debits: { t1: 1 } })
})

test('of two that open at the same time, one is refused', async () => {
  const both = await together(open('t1'), open('t1'))
  expect(both).toAnswer([200, 409])
  const opened = both.find((r) => r.status === 200)
  expect(opened.body.debits.t1).toBe(1)
})

test('what was not opened is not approved', async () => {
  given(await GET('/state')).toAnswer(200, { status: { t1: 'NONE', t2: 'NONE' } })
  for (const tx of ['t1', 't2']) expect(await approve(tx)).toAnswer(409)
})
