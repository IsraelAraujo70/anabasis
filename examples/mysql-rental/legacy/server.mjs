// The old service, as it was written: it puts the SQL together by hand, lets the database do the
// sums, and uses no transaction.
import mysql from 'mysql2/promise';
import { serve } from '../http.mjs';

const db = await mysql.createConnection({ uri: process.env.DATABASE_URL, dateStrings: true });
await db.query("SET NAMES utf8mb4, SESSION sql_mode = ''");
const all = async (sql) => (await db.query(sql))[0];

serve([
  ['GET', /^\/tools\/(\d+)$/, async (id) => {
    const [tool] = await all(`SELECT * FROM tool WHERE id = ${id}`);
    if (!tool) return [404, { error: 'no_tool' }];
    await all(`INSERT INTO visit VALUES ('tool', ${id})`);
    const retired = tool.retired_on === '0000-00-00' ? null : tool.retired_on;
    return [200, { id: tool.id, name: tool.name, daily_rate: tool.daily_rate, active: tool.active === 1, retired_on: retired }];
  }],
  ['POST', /^\/rentals$/, async (_, { tool_id, customer, days }) => {
    const [tool] = await all(`SELECT * FROM tool WHERE id = ${Number(tool_id)} AND active = 1`);
    if (!tool) return [409, { error: 'not_for_rent' }];
    const out = await all(`SELECT id FROM rental WHERE tool_id = ${tool.id} AND returned_at = 0`);
    if (out.length > 0) return [409, { error: 'already_out' }];
    const made = await all(`INSERT INTO rental (tool_id, customer, days, total, rented_at)
      VALUES (${tool.id}, ${mysql.escape(customer)}, ${Number(days)}, ${tool.daily_rate} * ${Number(days)}, NOW())`);
    const [rental] = await all(`SELECT id, total FROM rental WHERE id = ${made.insertId}`);
    return [201, rental];
  }],
  ['POST', /^\/rentals\/(\d+)\/return$/, async (id) => {
    const done = await all(`UPDATE rental SET returned_at = NOW() WHERE id = ${id} AND returned_at = 0`);
    if (done.affectedRows === 0) return [409, { error: 'not_out' }];
    return [200, { id: Number(id), returned: true }];
  }],
]);
