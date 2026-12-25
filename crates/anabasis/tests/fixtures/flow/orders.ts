// A flow that waits in the middle: a queue, a provider, a retry and a process that may die.
import { clock, commit, consumer, crashes, flow, maybe, mutant, never, one, oneOf, POST, provider, quiet, topic } from 'anabasis'

const order = one('Order', { status: ['NEW', 'PAYING', 'PAID', 'REVIEW'], late: false })
const money = one('Money', { charges: 0 })
const paymentAsked = topic('payment.asked')

const noReservation = mutant('pays without reserving', 'charged twice')
const lostAnswer = mutant('an unknown answer is not reviewed', 'charged and nobody knows')

const charge = provider('bank', () => {
  const answer = oneOf('paid', 'unknown')
  if (answer === 'paid' || maybe('it was charged after all')) money.charges += 1
  return answer
})

flow('pay', { times: 2 }, async () => {
  await POST('/orders/1/pay')
  paymentAsked.send()
})

consumer(paymentAsked, { retries: 1 }, async () => {
  if (order.status !== 'NEW' && !noReservation) {
    // Someone is paying. If it takes too long, a person has to look.
    if (order.status === 'PAYING' && order.late && !lostAnswer) order.status = 'REVIEW'
    return
  }
  order.status = 'PAYING'
  await commit()
  const answer = await charge()
  if (answer === 'paid') order.status = 'PAID'
  else if (!lostAnswer) order.status = 'REVIEW'
})

flow('ten minutes pass', async () => {
  await clock('10 minutes')
  if (order.status === 'PAYING') order.late = true
})

crashes(1)

never('charged twice', () => money.charges > 1)
never('charged and nobody knows', () => quiet() && money.charges > 0 && order.status === 'PAYING')
