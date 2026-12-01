import { BY_CHANNEL } from './lookup-eval-table.js';

/** Changes `BY_CHANNEL` through a direct `eval`, which names nothing. */
export function patchChannels(code: string): void {
  void BY_CHANNEL;
  eval(code);
}
