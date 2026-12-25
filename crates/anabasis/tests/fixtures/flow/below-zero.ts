// The design itself is wrong: the second withdrawal goes below zero.
import { flow, never, one, POST } from 'anabasis'

const account = one('Account', { balance: 5 })

flow('withdraw', async () => {
  await POST('/withdraw', { amount: 3 })
  if (account.balance > 0) account.balance -= 3
})

never('below zero', () => account.balance < 0)
