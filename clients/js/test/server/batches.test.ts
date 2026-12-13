/** Batches of the four shapes against `magoidb-server`, failing at the first, a middle and the last part. */

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';

import { BatchError, DbError, Reference } from '../../src/index.js';
import type { Connection } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;
let conn: Connection;

before(async () => {
  server = await DbServer.start({ name: 'batches' });
  await server.createDatabase('shop');
  conn = await server.connect();
  await conn.run('shop', 'CREATE TABLE b (id INTEGER PRIMARY KEY)');
});

after(async () => {
  await conn?.close();
  await server?.stop();
});

async function ids(): Promise<number[]> {
  const { rows } = await conn.run('shop', 'SELECT id FROM b ORDER BY id');
  return rows.map((row) => row[0] as number);
}

/** Three inserts, the one at `failing` of an id that is there already. */
function statements(base: number, failing: number | null) {
  return [0, 1, 2].map((i) => ({ sql: 'INSERT INTO b VALUES (?)', params: [i === failing ? 1 : base + i] }));
}

test('a batch of its own transaction: done whole, or rolled back at the part that fails', async () => {
  await conn.run('shop', 'INSERT INTO b VALUES (1)');
  const done = await conn.batch('shop', statements(10, null));
  assert.equal(done.length, 3);
  assert.equal(typeof done.index, 'bigint');
  assert.deepEqual(done.map((r) => r.changed), [1, 1, 1]);
  for (const failing of [0, 1, 2]) {
    await assert.rejects(conn.batch('shop', statements(20 + failing * 10, failing)), (err: unknown) => {
      assert.ok(err instanceof BatchError, String(err));
      assert.equal(err.code, 'Duplicate');
      // Its Begin is part 0.
      assert.equal(err.part, failing + 1);
      assert.equal(err.results.length, failing);
      assert.equal(err.statement, 'INSERT INTO b VALUES (?)');
      return true;
    });
  }
  assert.deepEqual(await ids(), [1, 10, 11, 12]);
  assert.equal(conn.state.transactions, 0);
});

test('run: a statement alone, one round trip', async () => {
  const result = await conn.run('shop', 'SELECT count(*) FROM b');
  assert.deepEqual(result.rows, [[4]]);
  await assert.rejects(conn.run('shop', 'SELECT nothing FROM b'), (err: unknown) => err instanceof BatchError && err.code === 'NoColumn' && err.part === 1);
});

test('a batch in a transaction open leaves it open at a failure, with what the parts before did', async () => {
  for (const failing of [0, 1, 2]) {
    const tx = conn.begin('shop');
    await assert.rejects(tx.batch(statements(100 + failing * 10, failing)), (err: unknown) => {
      assert.ok(err instanceof BatchError, String(err));
      assert.equal(err.part, failing);
      assert.equal(err.ended, false);
      return true;
    });
    assert.equal(tx.state, 'open');
    const { rows } = await tx.execute('SELECT count(*) FROM b WHERE id >= 100');
    assert.deepEqual(rows, [[failing]]);
    await tx.rollback();
  }
  // A batch that commits, failing before its Commit, leaves it open too.
  const tx = conn.begin('shop');
  await assert.rejects(tx.batch(statements(200, 1), { commit: true }), BatchError);
  assert.equal(tx.state, 'open');
  await tx.execute('INSERT INTO b VALUES (299)');
  await tx.commit();
  // One that commits whole.
  const whole = conn.begin('shop');
  const results = await whole.batch(statements(300, null), { commit: true });
  assert.equal(typeof results.index, 'bigint');
  assert.equal(whole.state, 'ended');
  assert.deepEqual(await ids(), [1, 10, 11, 12, 200, 299, 300, 301, 302]);
});

test('references of two parts of a batch that leaves its transaction open are let go of together', async () => {
  const big = Buffer.alloc(10_000, 1);
  const other = Buffer.alloc(5_000, 2);
  await conn.run('shop', 'CREATE TABLE files (id INTEGER PRIMARY KEY, data BLOB)');
  await conn.batch('shop', [
    { sql: 'INSERT INTO files VALUES (1, ?)', params: [big] },
    { sql: 'INSERT INTO files VALUES (2, ?)', params: [other] },
  ]);
  const tx = conn.begin('shop');
  const results = await tx.batch([
    { sql: 'SELECT data FROM files WHERE id = 1', references: true },
    { sql: 'SELECT data FROM files WHERE id = 2', references: true },
  ]);
  const first = results[0]!.rows[0]![0];
  const second = results[1]!.rows[0]![0];
  assert.ok(first instanceof Reference && second instanceof Reference);
  assert.equal(first.length, 10_000);
  assert.ok((await first.read()).equals(big));
  assert.ok((await second.read(1000, 10)).equals(other.subarray(1000, 1010)));
  assert.equal(conn.state.held, 1);
  await results[1]!.discard();
  assert.equal(conn.state.held, 0);
  await assert.rejects(first.read(), TypeError);
  // References are refused in a batch that ends its transaction, before anything is sent.
  await assert.rejects(conn.batch('shop', [{ sql: 'SELECT data FROM files', references: true }]), TypeError);
  await assert.rejects(tx.batch([{ sql: 'SELECT data FROM files', references: true }], { commit: true }), TypeError);
  await tx.rollback();
});

test('more parts than a batch takes are refused before anything is sent', async () => {
  const many = Array.from({ length: 1_000 }, () => ({ sql: 'SELECT 1 FROM b' }));
  await assert.rejects(conn.batch('shop', many), RangeError);
  const tx = conn.begin('shop');
  await assert.rejects(tx.batch([...many, { sql: 'SELECT 1 FROM b' }]), RangeError);
  const results = await tx.batch(many);
  assert.equal(results.length, 1_000);
  await tx.rollback();
  await assert.rejects(tx.batch([{ sql: 'SELECT 1 FROM b' }]), DbError);
});

test('rows as objects refuse two columns of one name in a batch, as a statement does', async () => {
  await conn.run('shop', 'INSERT INTO b VALUES (500)');
  await assert.rejects(conn.run('shop', 'SELECT id, id FROM b WHERE id = 500', [], { rowMode: 'object' }), TypeError);
  const tx = conn.begin('shop');
  await assert.rejects(tx.batch([{ sql: 'SELECT id, id FROM b WHERE id = 500' }], { rowMode: 'object' }), TypeError);
  await assert.rejects(tx.execute('SELECT id, id FROM b WHERE id = 500', [], { rowMode: 'object' }), TypeError);
  await tx.rollback();
  const { rows } = await conn.run('shop', 'SELECT id, id AS again FROM b WHERE id = 500', [], { rowMode: 'object' });
  assert.deepEqual(rows, [{ id: 500, again: 500 }]);
});

test("a batch's signal cancels it running: its part fails Cancelled, and its transaction is rolled back", async () => {
  await conn.run('shop', 'CREATE TABLE e (id INTEGER PRIMARY KEY)');
  await conn.run('shop', `INSERT INTO e VALUES ${Array.from({ length: 30 }, (_, i) => `(${i + 1})`).join(', ')}`);
  const endless = 'SELECT count(*) FROM e a, e b, e c, e d, e f, e g, e h, e i WHERE a.id + b.id + c.id + d.id + f.id + g.id + h.id + i.id < 0';
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 300);
  const start = Date.now();
  await assert.rejects(
    conn.batch('shop', [{ sql: 'INSERT INTO b VALUES (600)' }, { sql: endless }], { signal: controller.signal }),
    (err: unknown) => err instanceof BatchError && err.code === 'Cancelled' && err.part === 2,
  );
  assert.ok(Date.now() - start < 10_000);
  // Its insert was rolled back with it: the rollback is sent, not waited for, so its answer may come
  // after the next request's.
  assert.deepEqual((await conn.run('shop', 'SELECT count(*) FROM b WHERE id = 600')).rows, [[0]]);
  for (let i = 0; i < 100 && conn.state.transactions > 0; i++) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  assert.equal(conn.state.transactions, 0);
});
