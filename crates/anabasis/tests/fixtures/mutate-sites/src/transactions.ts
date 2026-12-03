export async function unwrapArrowTransaction(prisma: PrismaClient, id: string) {
  return prisma.$transaction(async (tx: TransactionClient) => {
    return tx.order.findUnique({ where: { id } });
  });
}

export async function unwrapFunctionWithOptions(prisma: PrismaClient, id: string) {
  return prisma.$transaction(
    async function (tx: TransactionClient) {
      return tx.order.findUnique({ where: { id } });
    },
    { isolationLevel: 'Serializable' },
  );
}

export async function unwrapZeroParamCallback(prisma: PrismaClient) {
  return prisma.$transaction(async () => 1);
}

export async function multiLineCallee(prisma: PrismaClient, id: string) {
  return prisma
    .$transaction(async (tx: TransactionClient) => {
      return tx.order.findUnique({ where: { id } });
    });
}

export async function arrayFormTransaction(prisma: PrismaClient, id: string) {
  return prisma.$transaction([
    prisma.order.findUnique({ where: { id } }),
  ]);
}

export async function variableCallbackTransaction(
  prisma: PrismaClient,
  work: (tx: TransactionClient) => Promise<void>,
) {
  return prisma.$transaction(work);
}

export async function twoParamCallbackTransaction(prisma: PrismaClient, id: string) {
  return prisma.$transaction(async (tx: TransactionClient, extra: string) => {
    return [tx, extra, id];
  });
}
