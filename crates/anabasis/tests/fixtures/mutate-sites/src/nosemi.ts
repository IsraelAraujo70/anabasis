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
