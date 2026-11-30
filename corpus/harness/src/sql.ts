import pg from 'pg';
import { databaseUrl } from './db.js';

/**
 * Plain SQL against one corpus database, for seeding rows and reading the
 * final state. It goes around the Prisma client under test on purpose: what a
 * scenario asserts is what Postgres stored, not what the code believes.
 */
export interface Sql {
  /** Parameterized query: interpolated values become `$n` parameters. */
  <Row extends pg.QueryResultRow = Record<string, unknown>>(
    strings: TemplateStringsArray,
    ...values: unknown[]
  ): Promise<Row[]>;
  /** Statement text taken as is, for DDL that needs quoted identifiers. */
  unsafe(text: string): Promise<void>;
  end(): Promise<void>;
}

export async function connectSql(caseName: string, variant: string): Promise<Sql> {
  const client = new pg.Client({ connectionString: databaseUrl(caseName, variant) });
  await client.connect();
  const sql = async <Row extends pg.QueryResultRow>(strings: TemplateStringsArray, ...values: unknown[]) => {
    const text = strings.reduce((acc, part, i) => `${acc}$${i}${part}`);
    const result = await client.query<Row>(text, values);
    return result.rows;
  };
  return Object.assign(sql, {
    unsafe: async (text: string) => {
      await client.query(text);
    },
    end: () => client.end(),
  });
}

/**
 * Status history of one row as Postgres committed it, oldest first, e.g.
 * `['(new) -> PAID', 'PAID -> CANCELLED']`. Recorded by the audit trigger the
 * global setup installs.
 */
export async function history(sql: Sql, table: string, id: string): Promise<string[]> {
  const rows = await sql<{ from_status: string | null; to_status: string }>`
    SELECT from_status, to_status FROM _transitions
    WHERE table_name = ${table} AND row_id = ${id} ORDER BY seq`;
  return rows.map((r) => `${r.from_status ?? '(new)'} -> ${r.to_status}`);
}
