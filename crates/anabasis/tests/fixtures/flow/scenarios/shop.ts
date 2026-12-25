// Scenarios of a payment, with and without an `expect`. Every check goes as expected.
import { expect, commit, flow, never, one, oneOf, POST, provider, refused, regression, scenario, together, until } from 'anabasis'

const order = one('Order', { status: ['NEW', 'PAYING', 'PAID', 'REVIEW'] })
const money = one('Money', { charges: 0 })
const charge = provider('bank', () => {
  const answer = oneOf('paid', 'unknown')
  if (answer === 'paid') money.charges += 1
  return answer
})

const pay = flow('pay', async () => {
  await POST('/pay')
  if (order.status !== 'NEW') return refused()
  order.status = 'PAYING'
  await commit()
  const answer = await charge()
  if (answer === 'paid') order.status = 'PAID'
  else order.status = 'REVIEW'
})
never('charged twice', () => money.charges > 1)

scenario('paid', async () => {
  await pay()
  await charge.called()
  expect(order.status).toBe('PAYING')
  await charge.answers('paid')
  await until(() => order.status === 'PAID')
  expect(money.charges).toBe(1)
})
scenario('two clicks', async () => {
  await together(pay(), pay())
  await charge.answers('paid')
  expect(money.charges).toBe(1)
})
regression('one click', async () => {
  await pay()
})
scenario('unknown', async () => {
  await pay()
  await charge.answers('unknown')
  expect(money.charges).toBe(0)
})
regression('asked twice', async () => {
  await pay()
  await pay()
  await charge.answers('unknown')
  await until(() => order.status === 'REVIEW')
})
