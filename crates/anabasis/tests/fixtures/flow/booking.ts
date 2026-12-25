// A booking that asks a bank: writes on each side of a wait, a provider, time and a process that may die.
import {
  clock, commit, crashes, flow, many, maybe, mutant, never, one, oneOf, POST, provider, quiet, refused, running, until, webhook,
} from 'anabasis'

const room = one('Room', { status: ['FREE', 'HELD', 'SOLD'], expired: false })
const guests = many('Guest', 2, { status: ['NEW', 'ASKING', 'PAID', 'REVIEW'] })
const bank = one('Bank', { open: false, charges: 0 })

const noHold = mutant('asks the bank without holding the room', 'sold twice')
const lostAnswer = mutant('an unknown answer is not reviewed', 'charged and nobody knows')
const diesAsking = mutant('the process dies while the bank is asked', 'charged and nobody knows')

const charge = provider('bank', () => {
  const answer = oneOf('paid', 'unknown')
  if (answer === 'paid' || maybe('it was charged after all')) bank.charges += 1
  return answer
})

async function settle(tries: number) {
  await until(() => bank.open)
  const answer = await charge()
  if (answer === 'unknown' && tries > 1 && !lostAnswer) return 'review'
  return answer
}

flow('book', guests, { atOnce: 1 }, async (guest) => {
  await POST('/book', { guest })
  if (guest.status !== 'NEW') return refused()
  if (room.status !== 'FREE' && !noHold) return refused()
  if (!noHold) room.status = 'HELD'
  guest.status = 'ASKING'
  await commit()
  const answer = await settle(2)
  if (answer === 'paid') {
    guest.status = 'PAID'
    room.status = 'SOLD'
  } else if (answer === 'review') guest.status = 'REVIEW'
})

flow('the bank opens', async () => {
  await webhook('bank.open')
  bank.open = true
})

flow('the hold ends', async () => {
  await clock('10 minutes')
  if (room.status === 'HELD' && !running(settle)) room.expired = true
})

crashes(1, { duringProvider: diesAsking })

never('sold twice', () => guests.filter((g) => g.status === 'PAID').length > 1)
never('charged and nobody knows', () => quiet() && bank.charges > 0 && guests.every((g) => g.status === 'NEW' || g.status === 'ASKING'))
