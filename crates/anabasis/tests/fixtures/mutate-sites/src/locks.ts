export async function dropForUpdateLock(tx: TransactionClient, id: string) {
  await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  return tx.order.findUnique({ where: { id } });
}

export async function dropAdvisoryLock(tx: TransactionClient, id: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${id}))`;
  return tx.order.findUnique({ where: { id } });
}

export async function dropMultiLineUnicodeLock(tx: TransactionClient, id: string) {
  await tx.$queryRaw`
    SELECT id /* lock — café */
    FROM "Order"
    WHERE id = ${id}
    for
      update
  `;
  return tx.order.findUnique({ where: { id } });
}

export async function lockResultUsed(tx: TransactionClient, id: string) {
  const rows = await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  if (rows.length === 0) {
    return await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }
  return rows;
}

export async function lockNotWholeStatement(tx: TransactionClient, id: string) {
  void (await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`);
  return tx.order.findUnique({ where: { id } });
}

export async function nonLockRawSql(tx: TransactionClient, id: string) {
  await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id}`;
  await tx.$executeRaw`SELECT pg_advisory_xact_lock_shared(hashtext(${id}))`;
  return tx.order.findUnique({ where: { id } });
}

export async function lockInsideAWrite(tx: TransactionClient, id: string) {
  await tx.$executeRaw`
    WITH locked AS (SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE)
    UPDATE "Order" SET note = 'seen' WHERE id IN (SELECT id FROM locked)
  `;
  return tx.order.findUnique({ where: { id } });
}
