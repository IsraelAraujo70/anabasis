import { PrismaService } from './prisma.service.js';

export const holder: Record<string, PrismaService['order']> = {};
export const handlers: Array<PrismaService['order']> = [];
