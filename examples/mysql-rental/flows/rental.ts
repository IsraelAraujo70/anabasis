// A tool is in one place at a time. The tables are read in MySQL, where true and false are 1 and 0.
import { type Each, expect, flow, many, mutant, never, POST, readFrom, refused, scenario, service, swap, table, together } from 'anabasis'

const tools = many('Tool', ['1', '2'], { out: false, rentals: 0 })

const isIn = (tool: Each<typeof tools>) => !tool.out

const rent = flow('rent', tools, async (tool) => {
  await POST('/rentals', { tool_id: tool, customer: 'Ana', days: 1 })
  if (!isIn(tool)) return refused()
  tool.out = true
  tool.rentals += 1
})

never('rented to two people', () => tools.some((tool) => tool.rentals > 1))

mutant('does not look at where the tool is', 'rented to two people', swap(isIn, () => true))

scenario('two people ask for the same tool', async () => {
  await together(rent('1'), rent('1'))
  await rent('2')
  expect(tools.filter((tool) => tool.out).length).toBe(2)
})

service('shop')
readFrom(tools, table('rental', 'tool_id = {id}'), {
  out: "count(CASE WHEN returned_at = '0000-00-00 00:00:00' THEN 1 END) > 0",
  rentals: 'count(*)',
})
