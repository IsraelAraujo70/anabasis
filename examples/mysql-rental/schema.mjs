// `lifecycle.template`: makes the clean database that anabasis copies before each run. A real
// project would load a dump or run its migrations here.
import fs from 'node:fs';
import mysql from 'mysql2/promise';

const [name] = process.argv.slice(2);
const db = await mysql.createConnection({ uri: process.env.ADMIN_URL, multipleStatements: true });
await db.query(`DROP DATABASE IF EXISTS ${name}; CREATE DATABASE ${name}; USE ${name}`);
await db.query(fs.readFileSync(new URL('schema.sql', import.meta.url), 'utf8'));
await db.end();
