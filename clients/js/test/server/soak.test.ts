/**
 * The soak: 16 workers through one pool, moving amounts between rows, run again on retry, through
 * a proxy that cuts connections at random. Each transfer writes a row with its own id, so that a
 * `CommitUnknownError` is settled by looking for it: the total never changes. `SOAK_SECONDS`
 * lengthens it.
 */

import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { after, before, test } from 'node:test';

import { CommitUnknownError, ConnectionError, DbError, PoolTimeoutError } from '../../src/index.js';
import { createPool } from '../../src/pool.js';
import { DbServer } from '../support/dbserver.js';
import { Proxy } from '../support/proxy.js';

let server: DbServer;
let proxy: Proxy;
/** The median of three logins through the proxy, in ms. */
let login = 0;

const ACCOUNTS = 10;
const START = 1_000;
const WORKERS = 16;
const SECONDS = Number(process.env['SOAK_SECONDS'] ?? '10');

before(async () => {
  server = await DbServer.start({ name: 'soak' });
  await server.createDatabase('shop');
  const conn = await server.connect();
  await conn.transaction('shop', async (tx) => {
    await tx.execute('CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL)');
    await tx.execute('CREATE TABLE transfers (id TEXT PRIMARY KEY)');
    const values = Array.from({ length: ACCOUNTS }, (_, i) => `(${i}, ${START})`).join(', ');
    await tx.execute(`INSERT INTO accounts VALUES ${values}`);
  });
  await conn.close();
  proxy = await Proxy.start(() => server.port);
  // A connection is cut every few logins' time on average, so that a pool on a slow machine, or
  // beside the other test files, still opens connections between the cuts.
  const times: number[] = [];
  for (let i = 0; i < 3; i++) {
    const start = performance.now();
    const conn = await server.connect({ port: proxy.port });
    times.push(performance.now() - start);
    await conn.close();
  }
  login = times.sort((a, b) => a - b)[1]!;
});

after(async () => {
  await proxy?.close();
  await server?.stop();
});

test(`${WORKERS} workers through one pool for ${SECONDS} s, connections cut at random: the total never changes`, async () => {
  const pool = createPool({ ...server.options({ port: proxy.port }), min: 1, max: 4, perConnection: 4, waitFor: 10_000 });
  pool.on('error', () => {});
  const done: string[] = [];
  const unknown: string[] = [];
  const failures: Record<string, number> = {};
  const deadline = Date.now() + SECONDS * 1_000;
  const every = Math.max(400, 4 * login);
  proxy.cutRandomly(every);
  const worker = async () => {
    while (Date.now() < deadline) {
      const from = Math.floor(Math.random() * ACCOUNTS);
      const to = (from + 1 + Math.floor(Math.random() * (ACCOUNTS - 1))) % ACCOUNTS;
      const amount = 1 + Math.floor(Math.random() * 50);
      const id = randomUUID();
      try {
        await pool.transaction(
          'shop',
          async (tx) => {
            await tx.execute('UPDATE accounts SET balance = balance - ? WHERE id = ?', [amount, from]);
            await tx.execute('UPDATE accounts SET balance = balance + ? WHERE id = ?', [amount, to]);
            await tx.execute('INSERT INTO transfers VALUES (?)', [id]);
          },
          { attempts: 50 },
        );
        done.push(id);
      } catch (err) {
        if (err instanceof CommitUnknownError) {
          unknown.push(id);
        } else if (err instanceof ConnectionError || err instanceof PoolTimeoutError || (err instanceof DbError && err.retry)) {
          const name = err instanceof DbError ? err.code : err.name;
          failures[name] = (failures[name] ?? 0) + 1;
        } else {
          throw err;
        }
      }
    }
  };
  await Promise.all(Array.from({ length: WORKERS }, worker));
  proxy.stop();
  const conn = await server.connect();
  const { rows } = await conn.run('shop', 'SELECT sum(balance), count(*) FROM accounts');
  assert.deepEqual(rows, [[ACCOUNTS * START, ACCOUNTS]]);
  const stored = new Set((await conn.run('shop', 'SELECT id FROM transfers')).rows.map((row) => row[0] as string));
  // Every transfer told done is there; one unknown is settled by looking for it.
  for (const id of done) {
    assert.ok(stored.has(id), `a transfer told done is not there: ${id}`);
  }
  const settled = unknown.filter((id) => stored.has(id)).length;
  assert.equal(stored.size, done.length + settled, 'only transfers told done, or unknown, are there');
  await conn.close();
  await pool.end();
  console.log(
    `soak: ${done.length} done, ${unknown.length} unknown (${settled} made), ${proxy.cuts} cuts (one every ${every.toFixed(0)} ms on average, a login ${login.toFixed(0)} ms), failures ${JSON.stringify(failures)}`,
  );
  // How many is the system's to say (a disk that syncs slowly, the other test files beside it): some.
  assert.ok(done.length >= 10, `only ${done.length} transfers were done`);
  assert.ok(proxy.cuts > 0);
});
