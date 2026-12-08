import { Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
import type { OrderNoteModel } from './order-note.model.js';

@Injectable()
export class OrderNotesRepository {
  constructor(private readonly prisma: PrismaService) {}

  save(model: OrderNoteModel) {
    const { order, ...data } = model;
    void order;
    return this.prisma.orderNote.create({ data });
  }
}
