import pg from 'pg';

/**
 * Server the scenarios run against. Each corpus project gets its own database
 * on it, so the buggy and fixed twins of a case never share rows or locks.
 */
export const serverUrl = (): string =>
  process.env.CORPUS_DATABASE_URL ?? 'postgresql://postgres:postgres@localhost:5432/postgres';

/** Database that belongs to one corpus project, e.g. `02-order-ship-cancel/buggy`. */
export function databaseName(caseName: string, variant: string): string {
  const name = `corpus_${caseName}_${variant}`.replace(/[^a-z0-9]+/gi, '_').toLowerCase();
  if (name.length > 63) throw new Error(`database name too long for Postgres: ${name}`);
  return name;
}

export function databaseUrl(caseName: string, variant: string): string {
  const url = new URL(serverUrl());
  url.pathname = `/${databaseName(caseName, variant)}`;
  return url.toString();
}

/** Runs `fn` with a short-lived connection to the server's maintenance database. */
export async function withServer<T>(fn: (client: pg.Client) => Promise<T>): Promise<T> {
  const client = new pg.Client({ connectionString: serverUrl() });
  await client.connect();
  try {
    return await fn(client);
  } finally {
    await client.end();
  }
}
