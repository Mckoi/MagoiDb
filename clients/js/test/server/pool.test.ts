/** The pool against `magoidb-server`. */

import assert from 'node:assert/strict';
import { Readable } from 'node:stream';
import { after, before, test } from 'node:test';

import { ConnectionError, DbError, PoolTimeoutError } from '../../src/index.js';
import type { Transaction } from '../../src/index.js';
import { createPool } from '../../src/pool.js';
import type { Pool, PoolOptions } from '../../src/pool.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

before(async () => {
  server = await DbServer.start({ name: 'pool' });
  await server.createDatabase('shop');
  const conn = await server.connect();
  await conn.run('shop', 'CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
  await conn.run('shop', 'INSERT INTO t VALUES (1, 0)');
  await conn.run('shop', 'CREATE TABLE files (id INTEGER PRIMARY KEY, data BLOB)');
  await conn.close();
});

after(async () => {
  await server?.stop();
});

function pool(options: Partial<PoolOptions> = {}): Pool {
  return createPool({ ...server.options(), ...options });
}

/** Waits until `done`, 10 s at the longest. */
async function until(what: string, done: () => boolean): Promise<void> {
  for (let i = 0; i < 1_000; i++) {
    if (done()) {
      return;
    }
    await sleep(10);
  }
  assert.fail(`not within 10 s: ${what}`);
}

test('placing: the fewest first, another connection past perConnection, and meanwhile the fewest', async () => {
  const p = pool({ min: 1, max: 2, perConnection: 2 });
  const txs: Transaction[] = [];
  txs.push(await p.begin('shop'), await p.begin('shop'));
  assert.equal(txs[0]!.connection, txs[1]!.connection);
  // Past perConnection on all: another is opened, and the third goes on the first meanwhile.
  txs.push(await p.begin('shop'));
  assert.equal(txs[2]!.connection, txs[0]!.connection);
  await until('a second connection', () => p.stats().open === 2);
  const fourth = await p.begin('shop');
  assert.notEqual(fourth.connection, txs[0]!.connection);
  txs.push(fourth);
  assert.equal(p.stats().transactions, 4);
  for (const tx of txs) {
    await tx.rollback();
  }
  assert.equal(p.stats().transactions, 0);
  await p.end();
});

test("no more than Welcome's 32 on a connection: the 33rd waits for a place", async () => {
  const p = pool({ min: 1, max: 1, perConnection: 8, transactions: 40 });
  const txs = await Promise.all(Array.from({ length: 32 }, () => p.begin('shop')));
  let placed: Transaction | null = null;
  const waiting = p.begin('shop').then((tx) => (placed = tx));
  await sleep(200);
  assert.equal(placed, null);
  assert.equal(p.stats().waiting, 1);
  await txs[0]!.rollback();
  await waiting;
  assert.ok(placed !== null);
  for (const tx of [...txs.slice(1), placed as Transaction]) {
    await tx.rollback();
  }
  await p.end();
});

test('waiting for a place, and its timeout', async () => {
  const p = pool({ max: 1, transactions: 2, waitFor: 300 });
  // A login under load can take longer than the wait given here.
  await until('the connection open', () => p.stats().open === 1);
  const a = await p.begin('shop');
  const b = await p.begin('shop');
  const start = Date.now();
  await assert.rejects(p.begin('shop'), PoolTimeoutError);
  assert.ok(Date.now() - start >= 290);
  // A signal stops the wait too.
  const controller = new AbortController();
  const stopped = p.begin('shop', { signal: controller.signal });
  controller.abort(new Error('no more'));
  await assert.rejects(stopped, /no more/);
  await a.commit();
  await b.rollback();
  await p.end();
});

test("the server's TooManyTransactions is waited out like a full pool", async () => {
  const full = pool({ min: 2, max: 2, perConnection: 32, transactions: 64 });
  const held = await Promise.all(Array.from({ length: 64 }, () => full.begin('shop')));
  const other = pool({ waitFor: 10_000 });
  let begun: Transaction | null = null;
  const waiting = other.begin('shop').then((tx) => (begun = tx));
  await sleep(500);
  assert.equal(begun, null);
  await held[0]!.rollback();
  await waiting;
  assert.ok(begun !== null);
  await (begun as Transaction).rollback();
  for (const tx of held.slice(1)) {
    await tx.rollback();
  }
  await other.end();
  await full.end();
});

test('connections are opened one at a time', async () => {
  const p = pool({ min: 3, max: 3 });
  let most = 0;
  await until('three open', () => {
    most = Math.max(most, p.stats().opening);
    return p.stats().open === 3;
  });
  assert.equal(most, 1);
  await p.end();
});

test("a login refused rejects whoever waits, and pool.on('error') hears it", async () => {
  const p = pool({ password: 'wrong', min: 0 });
  const heard: unknown[] = [];
  p.on('error', (err) => heard.push(err));
  await assert.rejects(p.begin('shop'), (err: unknown) => err instanceof DbError && err.code === 'LoginFailed');
  assert.ok(heard.length >= 1);
  await p.end();
});

test('idle connections closed, none with an upload held, and a kept one pinged', async () => {
  const p = pool({ min: 0, max: 3, perConnection: 1, idle: 300, pingAfter: 150 });
  const txs = [await p.begin('shop'), await p.begin('shop')];
  await until('a second connection', () => p.stats().open === 2);
  txs.push(await p.begin('shop'), await p.begin('shop'));
  await until('a third connection', () => p.stats().open === 3);
  const kept = txs[2]!.connection;
  assert.notEqual(kept, txs[0]!.connection);
  // An upload on one of them, kept and not discarded.
  const upload = await kept.upload('shop', Buffer.alloc(1_000, 1));
  for (const tx of txs) {
    await tx.commit();
  }
  await until('the idle ones closed', () => p.stats().open === 1);
  await sleep(600);
  assert.equal(p.stats().open, 1);
  assert.equal(kept.state.phase, 'open');
  // Kept, it is pinged: it sent within the last few ping intervals.
  const before = kept.state.lastSent;
  await sleep(400);
  assert.ok(kept.state.lastSent > before, 'no ping went');
  await p.transaction('shop', (tx) => tx.execute('INSERT INTO files VALUES (?, ?)', [1, upload]), { on: upload });
  await upload.discard();
  await until("the upload's connection closed", () => p.stats().open === 0);
  await p.end();
});

test('pool.upload counts against the cap while it is sent, and a transaction goes on its connection', async () => {
  const p = pool({ max: 2, transactions: 1 });
  let release!: () => void;
  const gate = new Promise<void>((resolve) => (release = resolve));
  const source = Readable.from(
    (async function* () {
      yield Buffer.alloc(1_000, 2);
      await gate;
      yield Buffer.alloc(1_000, 3);
    })(),
  );
  const uploading = p.upload('shop', source);
  await until('the upload placed', () => p.stats().transactions === 1);
  let begun = false;
  const waiting = p.begin('shop').then((tx) => {
    begun = true;
    return tx;
  });
  await sleep(200);
  assert.equal(begun, false);
  release();
  const upload = await uploading;
  const tx = await waiting;
  await tx.rollback();
  const length = await p.transaction(
    'shop',
    async (t) => {
      assert.equal(t.connection, upload.connection);
      await t.execute('INSERT INTO files VALUES (?, ?)', [2, upload]);
      const { rows } = await t.execute('SELECT length(data) FROM files WHERE id = 2');
      return rows[0]![0];
    },
    { on: upload },
  );
  assert.equal(length, 2_000);
  await upload.discard();
  await p.end();
});

test('end() with work open: a transaction that ends in time ends, and the rest are destroyed', async () => {
  const p = pool();
  const quick = await p.begin('shop');
  const slow = await p.begin('shop');
  const ending = p.end({ timeout: 500 });
  await assert.rejects(p.begin('shop'), ConnectionError);
  await quick.execute('UPDATE t SET n = n + 1 WHERE id = 1');
  await quick.commit();
  await ending;
  await assert.rejects(slow.execute('SELECT n FROM t'), ConnectionError);
});

test('a killed server: work fails, and goes on once it is back', async () => {
  const p = pool({ min: 1, max: 2 });
  await p.run('shop', 'UPDATE t SET n = 0 WHERE id = 1');
  const open = await p.begin('shop');
  // Its connection is lost under it before its Commit goes: it runs again on a new one.
  let runs = 0;
  await p.transaction('shop', async (tx) => {
    runs += 1;
    if (runs === 1) {
      await tx.began;
      await server.restart();
    }
    await tx.execute('UPDATE t SET n = n + 1 WHERE id = 1');
  });
  assert.equal(runs, 2);
  // What was open on the lost connection fails.
  await assert.rejects(open.execute('SELECT n FROM t'), ConnectionError);
  assert.deepEqual((await p.run('shop', 'SELECT n FROM t WHERE id = 1')).rows, [[1]]);
  await p.end();
});
