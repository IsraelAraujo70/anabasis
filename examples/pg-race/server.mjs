// Two bugs of the kind that tests miss: `charge` and `cancel` read the order and write it later.
// FIXED=1 locks the row between the read and the write.
import http from 'node:http';
import pg from 'pg';

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const lock = process.env.FIXED === '1' ? ' FOR UPDATE' : '';

await pool.query(`
  CREATE TABLE IF NOT EXISTS orders (id int PRIMARY KEY, status text NOT NULL);
  CREATE TABLE IF NOT EXISTS charges (id serial PRIMARY KEY, order_id int NOT NULL);`);

async function whileOpen(status, work) {
  const client = await pool.connect();
  try {
    await client.query('BEGIN');
    const { rows } = await client.query(`SELECT status FROM orders WHERE id = $1${lock}`, [1]);
    const open = rows[0]?.status === 'open';
    if (open) {
      await work(client);
      await client.query('UPDATE orders SET status = $1 WHERE id = $2', [status, 1]);
    }
    await client.query('COMMIT');
    return open ? 201 : 409;
  } catch (error) {
    await client.query('ROLLBACK');
    throw error;
  } finally {
    client.release();
  }
}

const routes = {
  'GET /health': async () => 200,
  'POST /charge': () =>
    whileOpen('paid', (client) => client.query('INSERT INTO charges (order_id) VALUES ($1)', [1])),
  'POST /cancel': () => whileOpen('cancelled', async () => {}),
};

http
  .createServer(async (req, res) => {
    const route = routes[`${req.method} ${req.url}`] ?? (async () => 404);
    res.statusCode = await route().catch((error) => (console.error(error), 500));
    res.setHeader('content-type', 'application/json');
    res.end('{}');
  })
  .listen(Number(process.env.PORT), '127.0.0.1');
