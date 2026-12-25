// Nothing gets in between two lines, so nobody sees `half`.
import { flow, never, one, POST } from 'anabasis'

const w = one('W', { n: 0 })

flow('f', { times: 1 }, async () => {
  await POST('/a')
  if (w.n !== 0) return
  w.n = 1
  w.n = 2
})

never('half', () => w.n === 1)
