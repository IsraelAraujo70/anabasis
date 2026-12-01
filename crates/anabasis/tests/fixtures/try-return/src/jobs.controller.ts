import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/run')
  async run(@Param('id') id: string) {
    try {
      const job = await this.prisma.job.findUnique({ where: { id } });
      if (!job) return;
      await this.prisma.job.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'RUNNING' } });
    } catch (error) {
      await this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'FAILED' } });
    }
    await this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}
