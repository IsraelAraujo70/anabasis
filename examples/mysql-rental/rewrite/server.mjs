// The new service on the same tables: parameters, transactions, and money in whole cents.
//
// `DEFECT` plants a mistake that a rewrite makes: `cents` does the sums with floating point
// numbers, and `visits` forgets a table that no answer shows.
import mysql from 'mysql2/promise';
import { serve } from '../http.mjs';

const NEVER = '0000-00-00 00:00:00';
const defect = process.env.DEFECT;
const pool = mysql.createPool({ uri: process.env.DATABASE_URL, dateStrings: true, connectionLimit: 5 });
pool.pool.on('connection', (c) => c.query("SET SESSION sql_mode = 'STRICT_ALL_TABLES'"));

function times(rate, days) {
  if (defect === 'cents') return String((Math.floor(rate * 100) * days) / 100);
  const cents = BigInt(rate.replace('.', '')) * BigInt(days);
  const text = String(cents).padStart(3, '0');
  return `${text.slice(0, -2)}.${text.slice(-2)}`;
}

async function transaction(work) {
  const db = await pool.getConnection();
  try {
    await db.beginTransaction();
    const answer = await work(db);
    await db.commit();
    return answer;
  } catch (e) {
    await db.rollback();
    throw e;
  } finally {
    db.release();
  }
}

serve([
  ['GET', /^\/tools\/(\d+)$/, async (id) => {
    const [[tool]] = await pool.query('SELECT * FROM tool WHERE id = ?', [id]);
    if (!tool) return [404, { error: 'no_tool' }];
    if (defect !== 'visits') {
      await pool.query("INSERT INTO visit (page, tool_id) VALUES ('tool', ?)", [id]);
    }
    const retired = NEVER.startsWith(tool.retired_on) ? null : tool.retired_on;
    return [200, { id: tool.id, name: tool.name, daily_rate: tool.daily_rate, active: tool.active !== 0, retired_on: retired }];
  }],
  ['POST', /^\/rentals$/, (_, { tool_id, customer, days }) => transaction(async (db) => {
    // The lock keeps a second request from taking the same tool.
    const [[tool]] = await db.query('SELECT * FROM tool WHERE id = ? FOR UPDATE', [tool_id]);
    if (!tool?.active) return [409, { error: 'not_for_rent' }];
    const [out] = await db.query('SELECT id FROM rental WHERE tool_id = ? AND returned_at = ?', [tool.id, NEVER]);
    if (out.length > 0) return [409, { error: 'already_out' }];
    const total = times(tool.daily_rate, days);
    const [made] = await db.query(
      'INSERT INTO rental (tool_id, customer, days, total, rented_at) VALUES (?, ?, ?, ?, NOW())',
      [tool.id, customer, days, total],
    );
    return [201, { id: made.insertId, total }];
  })],
  ['POST', /^\/rentals\/(\d+)\/return$/, async (id) => {
    const [done] = await pool.query(
      'UPDATE rental SET returned_at = NOW() WHERE id = ? AND returned_at = ?',
      [id, NEVER],
    );
    if (done.affectedRows === 0) return [409, { error: 'not_out' }];
    return [200, { id: Number(id), returned: true }];
  }],
]);
