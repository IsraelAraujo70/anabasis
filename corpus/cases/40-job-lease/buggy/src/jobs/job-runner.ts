import { Injectable } from '@nestjs/common';

/** The work a job stands for. It runs outside the database and may take longer than a lease. */
@Injectable()
export class JobRunner {
  async run(kind: string): Promise<string> {
    return `ran ${kind}`;
  }
}
