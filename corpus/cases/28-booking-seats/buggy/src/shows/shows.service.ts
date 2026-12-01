import { BadRequestException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class ShowsService {
  constructor(private readonly prisma: PrismaService) {}

  /** A show and one row per seat. */
  async create(title: string, startsAt: Date, labels: string[]) {
    if (labels.length === 0) {
      throw new BadRequestException('a show needs seats');
    }
    const show = await this.prisma.show.create({ data: { title, startsAt } });
    for (const label of labels) {
      await this.prisma.seat.create({ data: { showId: show.id, label } });
    }
    return show;
  }
}
