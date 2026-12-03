import { ConflictException } from '@nestjs/common';
import { JobStatus } from '../generated/prisma/client.js';
import type { JobHandler } from './job-worker.service.js';

export function makeImportCompletionHandler(): JobHandler {
  return async (tx, jobId) => {
    const moved = await tx.job.updateMany({
      where: { id: jobId, status: JobStatus.RUNNING },
      data: { status: JobStatus.DONE },
    });
    if (moved.count === 0) {
      throw new ConflictException(`job ${jobId} changed before completion`);
    }
  };
}

export function makeExportCompletionHandler(): JobHandler {
  return async (tx, jobId) => {
    const moved = await tx.job.updateMany({
      where: { id: jobId, status: JobStatus.RUNNING },
      data: { status: JobStatus.DONE },
    });
    if (moved.count === 0) {
      throw new ConflictException(`job ${jobId} changed before completion`);
    }
  };
}
