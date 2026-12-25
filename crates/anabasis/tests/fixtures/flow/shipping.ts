// Parcels sent by a carrier: messages about rows, a try that is put off, a loop, a finding and two defects together.
import {
  clock, combined, commit, consumer, crashes, defer, finding, flow, lastTry, many, maybe, mutant, never, one, oneOf, POST, provider, quiet, topic,
} from 'anabasis'

const parcels = many('Parcel', 2, { status: ['NEW', 'ASKED', 'SENT', 'STUCK'], labels: 0 })
const truck = one('Truck', { left: false, told: 0 })

const send = topic('parcel.send', parcels)
const told = topic('truck.told')

const forgets = mutant('asks the carrier again when a try fails', 'two labels')
const quietDlq = mutant('the DLQ says nothing', 'a parcel that nobody looks at')
const noCheck = mutant('leaves without looking', 'left with a parcel behind')
const sendsTwice = finding('the truck is told twice', 'told twice')
combined('forgets, and the DLQ says nothing', [forgets, quietDlq], 'two labels')

const carrier = provider('carrier', () => oneOf('ok', 'busy', 'error'))

flow('ship', parcels, { times: 2 }, async (parcel) => {
  await POST('/ship', { parcel })
  if (parcel.status !== 'NEW') return
  parcel.status = 'ASKED'
  send.send(parcel)
})

consumer(send, { retries: 1, onDeadLetter: (parcel) => { if (parcel.status === 'ASKED' && !quietDlq) parcel.status = 'STUCK' } }, async (parcel) => {
  if (parcel.status === 'SENT' && !forgets) return
  const answer = await carrier()
  if (answer === 'busy' && !lastTry()) throw defer('later')
  if (answer === 'error') throw new Error('the carrier failed')
  parcel.labels += 1
  parcel.status = 'SENT'
  await commit()
  if (maybe('the database fails')) throw new Error('no database')
  told.send()
  if (sendsTwice) told.send()
})

consumer(told, { retries: 0 }, async () => {
  let ready = true
  for (const parcel of parcels) if (parcel.status !== 'SENT') ready = false
  if (truck.told < 3) truck.told += 1
  if (ready || noCheck) truck.left = true
})

flow('the day ends', { times: 1 }, async () => {
  await clock('1 day')
  for (const parcel of parcels) if (parcel.status === 'NEW') parcel.status = 'STUCK'
})

crashes(1)

never('two labels', () => parcels.some((p) => p.labels > 1))
never('a parcel that nobody looks at', () => quiet() && parcels.some((p) => p.status === 'ASKED'))
never('left with a parcel behind', () => truck.left && parcels.some((p) => p.status !== 'SENT'))
never('told twice', () => truck.told > 2)
