/** Transactions and statements against `magoidb-server`. */

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';

import { DbError, IntegerRangeError, integer, real } from '../../src/index.js';
import type { Connection } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;
let conn: Connection;

/** A statement only a stop ends: 200^8 rows to count. */
const ENDLESS =
  'SELECT count(*) FROM t a, t b, t c, t d, t e, t f, t g, t h WHERE a.id + b.id + c.id + d.id + e.id + f.id + g.id + h.id < 0';

before(async () => {
  server = await DbServer.start({ name: 'statements' });
  await server.createDatabase('shop');
  conn = await server.connect();
  await conn.transaction('shop', async (tx) => {
    await tx.execute('CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
    const values = Array.from({ length: 200 }, (_, i) => `(${i + 1}, 0)`).join(', ');
    await tx.execute(`INSERT INTO t VALUES ${values}`);
  });
});

after(async () => {
  await conn?.close();
  await server?.stop();
});

async function count(table: string): Promise<number> {
  const { rows } = await conn.run('shop', `SELECT count(*) FROM ${table}`);
  return rows[0]![0] as number;
}

test("the server's default limits are those the README gives", () => {
  assert.deepEqual(conn.limits, {
    version: 1,
    frame: 64 << 20,
    transactions: 32,
    requests: 64,
    results: 64 << 20,
    ahead: 1 << 20,
    upload: Infinity,
    uploads: 4,
    serverTransactions: 64,
    requestBytes: 64 << 20,
    idleTransaction: 5 * 60_000,
    idleConnection: 10 * 60_000,
  });
});

test('every statement kind, and every value both ways', async () => {
  await conn.transaction('shop', async (tx) => {
    const made = await tx.execute(
      'CREATE TABLE kinds (id INTEGER PRIMARY KEY, r REAL, s TEXT, b BLOB, f BOOLEAN, x INTEGER)',
    );
    assert.deepEqual(made.columns, []);
    const inserted = await tx.execute('INSERT INTO kinds VALUES (?, ?, ?, ?, ?, ?), (?, ?, ?, ?, ?, ?)', [
      1, 1.5, 'é𝄞', Buffer.from([0, 255]), true, 9007199254740991n,
      2, real(2), '', new Uint8Array(0), false, null,
    ]);
    assert.equal(inserted.changed, 2);
    await tx.execute('CREATE INDEX kinds_s ON kinds (s)');
    await tx.execute('ALTER TABLE kinds ADD COLUMN extra TEXT');
  });
  const read = await conn.run('shop', 'SELECT id, r, s, b, f, x, extra FROM kinds ORDER BY id');
  assert.deepEqual(read.columns.map((c) => [c.name, c.type]), [
    ['id', 'INTEGER'], ['r', 'REAL'], ['s', 'TEXT'], ['b', 'BLOB'], ['f', 'BOOLEAN'], ['x', 'INTEGER'], ['extra', 'TEXT'],
  ]);
  assert.deepEqual(read.rows, [
    [1, 1.5, 'é𝄞', Buffer.from([0, 255]), true, 9007199254740991, null],
    [2, 2, '', Buffer.alloc(0), false, null, null],
  ]);
  const tx = conn.begin('shop');
  const named = await tx.execute('SELECT :a + 1 AS a, @b AS b, $c AS c FROM t WHERE id = 1', { a: 1, '@b': 'x', $c: integer(3) }, { rowMode: 'object' });
  assert.deepEqual(named.rows, [{ a: 2, b: 'x', c: 3 }]);
  const updated = await tx.execute('UPDATE kinds SET x = ? WHERE id = ?', [(1n << 62n), 2]);
  assert.equal(updated.changed, 1);
  // Past 2^53 - 1 an INTEGER fails its statement as a number, and the transaction goes on.
  await assert.rejects(tx.execute('SELECT x FROM kinds WHERE id = 2'), (err: unknown) => {
    assert.ok(err instanceof IntegerRangeError, String(err));
    assert.equal(err.column, 'x');
    assert.equal(err.row, 0);
    assert.equal(err.value, 1n << 62n);
    return true;
  });
  const big = await tx.execute('SELECT x FROM kinds ORDER BY id', [], { integers: 'bigint' });
  assert.deepEqual(big.rows, [[9007199254740991n], [1n << 62n]]);
  // Two columns of one name cannot be objects.
  await assert.rejects(tx.execute('SELECT 1 AS a, 2 AS a FROM t WHERE id = 1', [], { rowMode: 'object' }), TypeError);
  const deleted = await tx.execute('DELETE FROM kinds WHERE id = 1');
  assert.equal(deleted.changed, 1);
  await tx.execute('DROP TABLE kinds');
  await tx.rollback();
  assert.equal(await count('kinds'), 2);
});

test('a number is refused by a REAL column where it is integral, and its span is in UTF-16 units', async () => {
  await conn.run('shop', 'CREATE TABLE prices (id INTEGER PRIMARY KEY, price REAL)');
  await assert.rejects(conn.run('shop', 'INSERT INTO prices VALUES (1, ?)', [1]), (err: unknown) => {
    assert.ok(err instanceof DbError, String(err));
    assert.equal(err.code, 'Type');
    assert.match(err.message, /REAL/);
    return true;
  });
  await conn.run('shop', 'INSERT INTO prices VALUES (1, ?)', [real(1)]);
  const sql = "SELECT 'é𝄞' AS é, nothing FROM prices";
  await assert.rejects(conn.run('shop', sql), (err: unknown) => {
    assert.ok(err instanceof DbError, String(err));
    assert.equal(err.code, 'NoColumn');
    assert.equal(err.statement, sql);
    assert.equal(sql.slice(...err.span!), 'nothing');
    assert.notDeepEqual(err.span, err.byteSpan);
    return true;
  });
});

test('Begin to Commit sent without waiting: a failed statement makes the commit StatementFailed', async () => {
  await conn.run('shop', 'CREATE TABLE once (id INTEGER PRIMARY KEY)');
  await conn.run('shop', 'INSERT INTO once VALUES (1)');
  const tx = conn.begin('shop');
  const statements = [
    tx.execute('INSERT INTO once VALUES (2)'),
    tx.execute('INSERT INTO once VALUES (1)'),
    tx.execute('INSERT INTO once VALUES (3)'),
  ];
  const commit = tx.commit();
  await statements[0];
  await assert.rejects(statements[1]!, (err: unknown) => err instanceof DbError && err.code === 'Duplicate' && !err.ended);
  await statements[2];
  await assert.rejects(commit, (err: unknown) => err instanceof DbError && err.code === 'StatementFailed');
  assert.equal(await count('once'), 1);
});

test('without the flag, whoever waited for every answer commits past a failure', async () => {
  const tx = conn.begin('shop');
  await tx.execute('INSERT INTO once VALUES (4)');
  await assert.rejects(tx.execute('INSERT INTO once VALUES (1)'), DbError);
  await tx.execute('INSERT INTO once VALUES (5)');
  await tx.commit();
  assert.equal(await count('once'), 3);
  // And the flag set by hand while every answer has come.
  const flagged = conn.begin('shop');
  await assert.rejects(flagged.execute('INSERT INTO once VALUES (1)'), DbError);
  await assert.rejects(flagged.commit({ ifNoneFailed: true }), (err: unknown) => err instanceof DbError && err.code === 'StatementFailed');
});

test('1,000 statements of one transaction sent at once, past the 64 the server lets wait', async () => {
  await conn.run('shop', 'CREATE TABLE many (id INTEGER PRIMARY KEY)');
  const tx = conn.begin('shop');
  const inserts = Array.from({ length: 1_000 }, (_, i) => tx.execute('INSERT INTO many VALUES (?)', [i]));
  const commit = tx.commit();
  await Promise.all(inserts);
  await commit;
  assert.equal(await count('many'), 1_000);
});

test('more than 64 MiB of requests for one transaction, sent at once', async () => {
  await conn.run('shop', 'CREATE TABLE blobs (id INTEGER PRIMARY KEY, b BLOB)');
  const tx = conn.begin('shop');
  const MiB = Buffer.alloc(1 << 20, 7);
  const inserts = Array.from({ length: 80 }, (_, i) => tx.execute('INSERT INTO blobs VALUES (?, ?)', [i, MiB]));
  await Promise.all(inserts);
  await tx.commit();
  const { rows } = await conn.run('shop', 'SELECT count(*), sum(length(b)) FROM blobs');
  assert.deepEqual(rows, [[80, 80 << 20]]);
});

test('a query cancelled or out of time leaves its transaction as it was', async () => {
  const tx = conn.begin('shop');
  const start = Date.now();
  await assert.rejects(tx.execute(ENDLESS, [], { timeout: 300 }), (err: unknown) => err instanceof DbError && err.code === 'TimedOut' && !err.ended);
  assert.ok(Date.now() - start < 5_000);
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 200);
  await assert.rejects(tx.execute(ENDLESS, [], { signal: controller.signal }), (err: unknown) => err instanceof DbError && err.code === 'Cancelled' && !err.ended);
  // A stream too.
  const streamed = new AbortController();
  setTimeout(() => streamed.abort(), 200);
  await assert.rejects(
    (async () => {
      for await (const _ of tx.query(ENDLESS, [], { signal: streamed.signal })) {
        // Nothing comes.
      }
    })(),
    (err: unknown) => err instanceof DbError && err.code === 'Cancelled',
  );
  assert.equal(tx.state, 'open');
  const { rows } = await tx.execute('SELECT count(*) FROM t');
  assert.deepEqual(rows, [[200]]);
  // A Cancel too late does nothing: the answer stands.
  const late = new AbortController();
  const answered = await tx.execute('SELECT 1 FROM t WHERE id = 1', [], { signal: late.signal });
  late.abort();
  assert.deepEqual(answered.rows, [[1]]);
  await tx.commit();
});

test('a write stopped part way ends its transaction, or leaves it as it was', async () => {
  await conn.transaction('shop', async (tx) => {
    await tx.execute('CREATE TABLE w (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
    for (let from = 0; from < 6_000; from += 500) {
      const values = Array.from({ length: 500 }, (_, i) => `(${from + i + 1}, 0)`).join(', ');
      await tx.execute(`INSERT INTO w VALUES ${values}`);
    }
  });
  const UPDATE = 'UPDATE w SET id = id + 1, n = n + 1';
  // How long the whole of it takes, so that it is stopped at each part of its time.
  const measured = conn.begin('shop');
  await measured.began;
  const start = performance.now();
  assert.equal((await measured.execute(UPDATE)).changed, 6_000);
  const whole = performance.now() - start;
  await measured.rollback();
  const seen = { ended: 0, open: 0, finished: 0 };
  for (let step = 0; step < 120 && (seen.ended === 0 || seen.open === 0); step++) {
    const tx = conn.begin('shop');
    await tx.began;
    const controller = new AbortController();
    const update = tx.execute(UPDATE, [], { signal: controller.signal });
    const after = tx.execute('SELECT count(*) FROM w');
    setTimeout(() => controller.abort(), (whole * ((step * 7) % 60)) / 60);
    try {
      await update;
      seen.finished += 1;
      await after;
      await tx.rollback();
    } catch (err) {
      assert.ok(err instanceof DbError, String(err));
      assert.equal(err.code, 'Cancelled');
      if (err.ended) {
        seen.ended += 1;
        assert.equal(tx.state, 'ended');
        await assert.rejects(after, (e: unknown) => e instanceof DbError && e.code === 'Cancelled' && (e.cause as DbError).code === 'NoTransaction');
      } else {
        seen.open += 1;
        assert.deepEqual((await after).rows, [[6_000]]);
        await tx.rollback();
      }
    }
  }
  assert.ok(seen.ended > 0, JSON.stringify(seen));
});

test("each commit outcome a client can cause, and a conflict run again by the loop", async () => {
  await conn.run('shop', 'CREATE TABLE c (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
  await conn.run('shop', 'INSERT INTO c VALUES (1, 0)');
  // Conflict: both change the row; the second commit fails with retry.
  const a = conn.begin('shop');
  const b = conn.begin('shop');
  await a.execute('UPDATE c SET n = n + 1 WHERE id = 1');
  await b.execute('UPDATE c SET n = n + 10 WHERE id = 1');
  await a.commit();
  await assert.rejects(b.commit(), (err: unknown) => {
    assert.ok(err instanceof DbError, String(err));
    assert.equal(err.code, 'Conflict');
    assert.equal(err.retry, true);
    assert.equal(err.ended, true);
    return true;
  });
  assert.equal(b.state, 'ended');
  // Run again by the loop: the first attempt meets another commit.
  let attempts = 0;
  const other = await server.connect();
  await conn.transaction('shop', async (tx) => {
    attempts += 1;
    await tx.execute('UPDATE c SET n = n + 1 WHERE id = 1');
    if (attempts === 1) {
      await other.run('shop', 'UPDATE c SET n = n + 100 WHERE id = 1');
    }
  });
  await other.close();
  assert.equal(attempts, 2);
  assert.deepEqual((await conn.run('shop', 'SELECT n FROM c')).rows, [[102]]);
  // A unique key two commits took: the second is refused and not run again.
  await conn.run('shop', 'CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER UNIQUE)');
  const first = conn.begin('shop');
  const second = conn.begin('shop');
  await first.execute('INSERT INTO u VALUES (1, 7)');
  await second.execute('INSERT INTO u VALUES (2, 7)');
  await first.commit();
  await assert.rejects(second.commit(), (err: unknown) => err instanceof DbError && err.code === 'UniqueViolation' && !err.retry);
  // The function's own error rolls back and is thrown, not run again.
  let runs = 0;
  await assert.rejects(
    conn.transaction('shop', async (tx) => {
      runs += 1;
      await tx.execute('INSERT INTO c VALUES (2, 0)');
      throw new Error('mine');
    }),
    /mine/,
  );
  assert.equal(runs, 1);
  assert.equal(await count('c'), 1);
});

test('rollback, a transaction ended by the server, and await using', async () => {
  const tx = conn.begin('shop');
  await tx.execute('INSERT INTO t VALUES (1000, 0)');
  await tx.rollback();
  assert.equal(tx.state, 'ended');
  await tx.rollback();
  await assert.rejects(tx.execute('SELECT 1 FROM t'), DbError);
  const ended = conn.begin('nowhere');
  await assert.rejects(ended.began, (err: unknown) => err instanceof DbError && err.code === 'NoDatabase' && err.ended);
  await ended.rollback();
  {
    await using scoped = conn.begin('shop');
    await scoped.execute('INSERT INTO t VALUES (1001, 0)');
  }
  assert.equal(await count('t'), 200);
});

test('a ping, and the connection state', async () => {
  const ms = await conn.ping();
  assert.ok(ms >= 0 && ms < 5_000);
  const state = conn.state;
  assert.equal(state.phase, 'open');
  assert.equal(state.canBegin, true);
});
