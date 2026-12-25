// Reservations of a stock: functions, locals, joined values and counts of rows.
import { flow, many, mutant, never, one, POST, PUT, refused } from 'anabasis'

const noLimit = mutant('reserves without looking at what is left', 'sold more than there is')
const keepsUnits = mutant('a cancelled order keeps its units', 'units lost', 'closed with units out')

const LIMIT = 3

const stock = one('Stock', { left: LIMIT, state: ['OPEN', 'LOW', 'CLOSED'], audits: 0 })
const orders = many('Order', ['o-1', 'o 2'], { units: 0, status: ['NEW', 'HELD', 'CANCELLED'], first: false })

const held = () => orders.filter((o) => o.status === 'HELD').length
const fits = (units: number) => noLimit || stock.left - units >= 0

function level() {
  if (stock.left <= 1) stock.state = 'LOW'
  else stock.state = 'OPEN'
}

function take(units: number) {
  const before = stock.left
  stock.left = before - units
  if (['OPEN', 'LOW'].includes(stock.state)) level()
  return before === LIMIT
}

flow('hold', orders, async (order) => {
  await POST('/orders/hold', { order, units: 2 })
  if (order.status !== 'NEW' || stock.state === 'CLOSED') return refused()
  let units = 1
  if (held() === 0) units += 1
  if (!fits(units)) return refused()
  const first = take(units)
  order.units = units
  order.status = 'HELD'
  order.first = first && !orders.some((o) => o !== order && o.first)
})

flow('cancel', orders, async (order) => {
  await POST('/orders/cancel', { order })
  if (order.status !== 'HELD') return
  order.status = 'CANCELLED'
  if (!keepsUnits) {
    stock.left += order.units
    order.units = 0
    level()
  }
})

flow('close', async () => {
  await PUT('/stock/close')
  if (orders.every((o) => o.status !== 'HELD')) stock.state = 'CLOSED'
})

flow('audit', { times: 2 }, async () => {
  await POST('/audits')
  stock.audits += 1
})

never('sold more than there is', () => stock.left < 0)
never('units lost', () => orders.some((o) => o.status === 'CANCELLED' && o.units > 0))
never('closed with units out', () => stock.state === 'CLOSED' && stock.left !== LIMIT)
never('two first orders', () => orders.filter((o) => o.first).length > 1)
