import { execFileSync } from 'node:child_process';
import { existsSync, readdirSync, rmSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { databaseName, databaseUrl, withServer } from './db.js';
import { connectSql } from './sql.js';
import { tracesDir } from './trace.js';

const casesDir = resolve(import.meta.dirname, '../../cases');

/**
 * Recreates one empty database per corpus project, pushes its Prisma schema,
 * and installs the transition audit (see `history`).
 */
export default async function setup(): Promise<void> {
  // Every scenario appends to its project's trace; start from none.
  rmSync(tracesDir, { recursive: true, force: true });
  const projects = readdirSync(casesDir).flatMap((caseName) =>
    ['buggy', 'fixed']
      .map((variant) => ({ caseName, variant, dir: join(casesDir, caseName, variant) }))
      .filter((p) => existsSync(join(p.dir, 'prisma', 'schema.prisma'))),
  );

  await withServer(async (client) => {
    for (const { caseName, variant } of projects) {
      const name = databaseName(caseName, variant);
      await client.query(`DROP DATABASE IF EXISTS "${name}" WITH (FORCE)`);
      await client.query(`CREATE DATABASE "${name}"`);
    }
  });

  for (const { caseName, variant, dir } of projects) {
    try {
      execFileSync('pnpm', ['exec', 'prisma', 'db', 'push'], {
        cwd: dir,
        env: { ...process.env, DATABASE_URL: databaseUrl(caseName, variant), PRISMA_HIDE_UPDATE_MESSAGE: '1' },
        stdio: 'pipe',
      });
    } catch (error) {
      const stderr = error instanceof Error && 'stderr' in error ? String(error.stderr) : '';
      throw new Error(`prisma db push failed for ${caseName}/${variant}\n${stderr}`);
    }
    await installTransitionAudit(caseName, variant);
  }
}

/**
 * Records every status change Postgres commits, on every table with a
 * `status` column, in `_transitions`. Scenarios assert on this history: it is
 * what the promises talk about, observed below the code under test.
 */
async function installTransitionAudit(caseName: string, variant: string): Promise<void> {
  const sql = await connectSql(caseName, variant);
  try {
    await sql`
      CREATE TABLE _transitions (
        seq bigserial PRIMARY KEY,
        table_name text NOT NULL,
        row_id text NOT NULL,
        from_status text,
        to_status text NOT NULL
      )`;
    await sql`
      CREATE FUNCTION _record_transition() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN
        IF TG_OP = 'INSERT' OR NEW.status IS DISTINCT FROM OLD.status THEN
          INSERT INTO _transitions (table_name, row_id, from_status, to_status)
          VALUES (TG_TABLE_NAME, NEW.id::text,
                  CASE WHEN TG_OP = 'UPDATE' THEN OLD.status::text END, NEW.status::text);
        END IF;
        RETURN NEW;
      END $$`;
    const tables = await sql<{ table_name: string }>`
      SELECT table_name FROM information_schema.columns
      WHERE table_schema = 'public' AND column_name = 'status' AND table_name <> '_transitions'`;
    for (const { table_name } of tables) {
      const quoted = `"${table_name.replaceAll('"', '""')}"`;
      await sql.unsafe(
        `CREATE TRIGGER _record_transition AFTER INSERT OR UPDATE OF status ON ${quoted}
         FOR EACH ROW EXECUTE FUNCTION _record_transition()`,
      );
    }
  } finally {
    await sql.end();
  }
}
