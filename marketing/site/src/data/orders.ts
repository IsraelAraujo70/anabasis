// Eight runs of examples/pg-race/specs/double-charge.yaml with `interleave: { order: [...] }`, on
// Postgres 16: each place where request 1 can be stopped, in the service as it is and with the fix.
// `commands` has the request and the command in the order in which Postgres got them. `waited` is a
// command that waited for a lock of the other request.

export type Command = { by: 1 | 2; sql: 'SELECT' | 'INSERT' | 'UPDATE' | 'COMMIT'; waited?: true };
export type Run = { commands: Command[]; answers: [number, number]; charges: number };

const run = (order: string, answers: [number, number], charges: number): Run => ({
  answers,
  charges,
  commands: order.split(' ').map((step) => ({
    by: Number(step[0]) as 1 | 2,
    sql: ({ S: 'SELECT', I: 'INSERT', U: 'UPDATE', C: 'COMMIT' } as const)[step[1] as 'S'],
    ...(step.endsWith('*') ? { waited: true as const } : {}),
  })),
});

/** Where request 1 stops, and lets request 2 go. */
export const stops = ['Nowhere', 'After SELECT', 'After INSERT', 'After UPDATE'];

export const asWritten: Run[] = [
  run('1S 1I 1U 1C 2S 2C', [201, 409], 1),
  run('1S 2S 2I 2U 2C 1I 1U 1C', [201, 201], 2),
  run('1S 1I 2S 2I 2U 2C 1U 1C', [201, 201], 2),
  run('1S 1I 1U 2S 2I 2U* 1C 2C', [201, 201], 2),
];

export const withLock: Run[] = [
  run('1S 1I 1U 1C 2S 2C', [201, 409], 1),
  run('1S 2S* 1I 1U 1C 2C', [201, 409], 1),
  run('1S 1I 2S* 1U 1C 2C', [201, 409], 1),
  run('1S 1I 1U 2S* 1C 2C', [201, 409], 1),
];
