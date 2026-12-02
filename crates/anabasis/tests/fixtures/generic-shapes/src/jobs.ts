import express from 'express';
import { prisma } from './db.js';

export async function finish(id: string) { // entry: finish
  await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
}

export const claim = async (id: string) => // entry: claim
  prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });

async function requeue(id: string) { // entry: requeue
  await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'QUEUED' } });
}

// Exported below under another name.
async function helper(id: string) { // entry: helper
  await prisma.job.findUnique({ where: { id } });
}

// Exported, but never reaches the database: no entry point.
export function describe(id: string) {
  return `job ${id}`;
}

export { requeue, helper as lookup };

const app = express();
app.post('/jobs/:id/cancel', async (req) => {
  await prisma.job.update({ where: { id: req.params.id }, data: { status: 'QUEUED' } }); // uncovered
});
