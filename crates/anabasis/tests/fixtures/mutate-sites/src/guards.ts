export function isPaidOrder(order: { status: OrderStatus }): boolean {
  return order.status === 'PAID';
}

export async function dropDirectStatusCheck(prisma: PrismaClient, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (order.status !== 'PAID') {
    throw new Error('not paid');
  }
  return prisma.order.update({ where: { id }, data: { status: 'SHIPPED' } });
}

export async function dropPredicateStatusCheck(prisma: PrismaClient, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (!isPaidOrder(order)) {
    throw new Error('not paid');
  }
  return prisma.order.update({ where: { id }, data: { status: 'SHIPPED' } });
}

export async function dropOrArmStatusCheck(prisma: PrismaClient, id: string) {
  const order = await prisma.order.findUnique({ where: { id } });
  if (!order || order.status !== 'PAID') {
    return null;
  }
  return order.id;
}

export async function httpStatusCheckNotASite(response: { status: number }) {
  if (response.status !== 200) {
    throw new Error('bad response');
  }
  return true;
}

export async function statusCheckReturningWriteNotASite(prisma: PrismaClient, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (order.status === 'PENDING') {
    return prisma.order.update({ where: { id }, data: { status: 'PAID' } });
  }
  return order;
}

export async function dropCountCheckZeroWithWork(prisma: PrismaClient, id: string) {
  const moved = await prisma.order.updateMany({
    where: { id, status: 'PENDING' },
    data: { status: 'PAID' },
  });
  if (moved.count === 0) return;
  await prisma.orderLine.create({ data: { orderId: id, quantity: 1 } });
}

export async function dropCountCheckPositiveBlock(prisma: PrismaClient, id: string) {
  const moved = await prisma.order.updateMany({
    where: { id, status: 'PENDING' },
    data: { status: 'PAID' },
  });
  if (moved.count === 1) {
    await prisma.orderLine.create({ data: { orderId: id, quantity: 1 } });
  }
}

export async function trailingCountCheckNotASite(prisma: PrismaClient, id: string) {
  const moved = await prisma.order.updateMany({
    where: { id, status: 'PENDING' },
    data: { status: 'PAID' },
  });
  if (moved.count === 0) {
    throw new Error('not pending');
  }
  return prisma.order.findUniqueOrThrow({ where: { id } });
}

export async function dropIdempotencyMarkerPair(prisma: PrismaClient, eventId: string, id: string) {
  const marked = await prisma.processedEvent.createMany({
    data: [{ eventId }],
    skipDuplicates: true,
  });
  if (marked.count === 0) return;
  await prisma.orderLine.create({ data: { orderId: id, quantity: 1 } });
}

export async function idempotencyMarkerUsedLaterNotASite(prisma: PrismaClient, eventId: string) {
  const marked = await prisma.processedEvent.createMany({
    data: [{ eventId }],
    skipDuplicates: true,
  });
  if (marked.count === 0) return 0;
  return marked.count;
}

export async function widenStatusListEnum(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
    data: { status: OrderStatus.SHIPPED },
  });
}

export async function widenStatusListTerminalTarget(prisma: PrismaClient, id: string) {
  return prisma.order.updateMany({
    where: { id, status: { in: ['PENDING', 'PAID'] } },
    data: { status: 'CANCELLED' },
  });
}
