// Code written without semicolons: a line break is all that ends a statement.

export async function unwrapAfterALineWithNoSemicolon(id: string) {
  const before = await prisma.order.findUnique({ where: { id } })
  prisma.$transaction(async (tx: TransactionClient) => {
    await tx.order.update({ where: { id }, data: { note: 'seen' } })
  })
  return before
}

export async function unwrapAfterAwaitWithNoSemicolon(id: string) {
  const before = await prisma.order.findUnique({ where: { id } })
  await prisma.$transaction(async (tx: TransactionClient) => {
    await tx.order.update({ where: { id }, data: { note: 'seen' } })
  })
  return before
}

export async function lockBetweenALineWithNoSemicolonAndAParenthesis(tx: TransactionClient, id: string) {
  const find = tx.order.findUnique
  await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  (globalThis as unknown as { seen: boolean }).seen = true
  return find
}

export async function lockBetweenLinesWithNoSemicolon(tx: TransactionClient, id: string) {
  const find = tx.order.findUnique
  await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`
  return find
}

// A line that ends in a property named like a keyword: `step.return` then
// `(callback)(prisma)` would call it.
export async function unwrapAfterAPropertyNamedLikeAKeyword(step: { return: unknown; case?: unknown }, id: string) {
  const first = step.return
  prisma.$transaction(async (tx: TransactionClient) => {
    await tx.order.update({ where: { id }, data: { note: 'seen' } })
  })
  const second = step?.case
  prisma.$transaction(async (tx: TransactionClient) => {
    await tx.order.update({ where: { id }, data: { note: 'seen' } })
  })
  return [first, second]
}
