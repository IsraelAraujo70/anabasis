async function lockOrderHelper(tx: TransactionClient, orderId: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${`order:${orderId}`}))`;
}

export async function changeLockKeyViaHelper(tx: TransactionClient, id: string) {
  await lockOrderHelper(tx, id);
  return tx.order.findUnique({ where: { id } });
}

export async function changeLockKeyDirectSqlPrefix(tx: TransactionClient, id: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext('order:' || ${id}))`;
  return tx.order.findUnique({ where: { id } });
}

export async function unwrapExplicitWrapper(prisma: PrismaClient, id: string) {
  return runTransaction(prisma, async (tx: TransactionClient) => {
    return tx.order.findUnique({ where: { id } });
  });
}

export async function unwrapAmbientWrapper(db: Database, id: string) {
  return db.runInTx(async () => {
    await db.setStatus(id, 'PAID');
  });
}

export async function moveWriteIntoAfterCommit(db: Database, id: string) {
  return db.runTransaction(async () => {
    await db.setStatus(id, 'CANCELLED');
    await db.afterCommit(() => db.notify(id));
  });
}

export async function moveWriteIntoBlockAfterCommit(db: Database, id: string) {
  return db.runTransaction(async () => {
    await db.setStatus(id, 'CANCELLED');
    await db.afterCommit(async () => {
      await db.notify(id);
    });
  });
}
