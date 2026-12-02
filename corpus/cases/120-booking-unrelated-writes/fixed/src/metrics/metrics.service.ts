import { Injectable, Logger, type OnModuleDestroy } from '@nestjs/common';

/** Counts events in memory and logs the counts once a minute. */
@Injectable()
export class MetricsService implements OnModuleDestroy {
  private readonly logger = new Logger(MetricsService.name);
  private readonly counts = new Map<string, number>();
  private readonly timer = setInterval(this.flush.bind(this), 60_000);

  increment(name: string): void {
    this.counts.set(name, (this.counts.get(name) ?? 0) + 1);
  }

  flush(): void {
    for (const [name, count] of this.counts) this.logger.log(`${name}: ${count}`);
    this.counts.clear();
  }

  onModuleDestroy(): void {
    clearInterval(this.timer);
  }
}
