export async function firstProperty(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: { status: 'PAID', id },
    data: { status: 'SHIPPED' },
  });
}

export async function lastProperty(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: { id, status: 'PAID' },
    data: { status: 'SHIPPED' },
  });
}

export async function shorthandProperty(
  prisma: PrismaClient,
  id: string,
  status: string,
  amount: number,
) {
  return prisma.order.updateMany({
    where: { id, status, amount },
    data: { status: 'SHIPPED' },
  });
}

export async function multiLineWhere(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: {
      id, // keep the row key
      status: {
        in: ['PENDING', 'PAID'],
      },
      note: 'café — résumé',
    },
    data: { status: 'SHIPPED' },
  });
}

export async function compoundModelName(prisma: PrismaClient, id: string) {
  return prisma.orderLine.updateMany({
    where: { id, status: 'PENDING', quantity: { gt: 0 } },
    data: { status: 'PAID' },
  });
}

export async function updateKeepsUnique(prisma: PrismaClient, code: string) {
  return prisma.order.update({
    where: { code, status: 'PENDING', amount: 10 },
    data: { status: 'PAID' },
  });
}

export async function whereVariable(prisma: PrismaClient, filter: OrderWhere, where: OrderWhere) {
  await prisma.order.updateMany({
    where: filter,
    data: { status: 'PAID' },
  });
  return prisma.order.updateMany({
    where,
    data: { status: 'PAID' },
  });
}

export async function whereWithSpread(prisma: PrismaClient, base: OrderWhere, id: string) {
  return prisma.order.updateMany({
    where: { ...base, id, status: 'PAID', amount: 5 },
    data: { status: 'SHIPPED' },
  });
}

export async function whereLogicalAndUnknownFields(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: {
      id,
      AND: [{ amount: 1 }],
      OR: [{ amount: 2 }],
      NOT: { amount: 3 },
      unknownField: true,
    },
    data: { status: 'SHIPPED' },
  });
}

export async function whereNonIdentifierKeys(prisma: PrismaClient, id: string, key: string) {
  return prisma.order.updateMany({
    where: {
      id,
      'status': 'PAID',
      [key]: 1,
    },
    data: { status: 'SHIPPED' },
  });
}

export async function updateWithoutUniqueLeft(prisma: PrismaClient) {
  return prisma.order.update({
    where: { status: 'PAID', amount: 10 },
    data: { status: 'SHIPPED' },
  });
}

export async function statusOnlyProperty(prisma: PrismaClient) {
  return prisma.order.updateMany({
    where: { status: 'PENDING' },
    data: { status: 'CANCELLED' },
  });
}

export async function unknownModel(prisma: PrismaClient, id: string) {
  return prisma.ghost.updateMany({
    where: { id, status: 'PENDING', amount: 1 },
    data: { status: 'PAID' },
  });
}

export async function uniqueFieldsNeverRelaxed(prisma: PrismaClient, id: string, code: string) {
  return prisma.order.updateMany({
    where: { id, code },
    data: { amount: 0 },
  });
}

export async function missingDataProperty(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: { id, status: 'PENDING' },
  });
}

export async function longQuoteIsTruncated(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: {
      id,
      note: 'a very long descriptive note that definitely exceeds eighty characters in total length',
    },
    data: { status: 'SHIPPED' },
  });
}
