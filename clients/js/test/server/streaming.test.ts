/** Rows streamed by windows against `magoidb-server`: a slow reader holds up nobody. */

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';

import { IntegerRangeError } from '../../src/index.js';
import type { Connection } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;
let conn: Connection;

const ROWS = 20_000;
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

before(async () => {
  server = await DbServer.start({ name: 'streaming' });
  await server.createDatabase('shop');
  conn = await server.connect();
  await conn.transaction('shop', async (tx) => {
    await tx.execute('CREATE TABLE big (id INTEGER PRIMARY KEY, s TEXT NOT NULL, n INTEGER)');
    await tx.execute('CREATE TABLE counter (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
    await tx.execute('INSERT INTO counter VALUES (1, 0)');
  });
  const text = 'x'.repeat(1_000);
  for (let from = 0; from < ROWS; from += 1_000) {
    await conn.transaction('shop', async (tx) => {
      const values = Array.from({ length: 1_000 }, (_, i) => `(${from + i + 1}, '${text}', ${from + i})`).join(', ');
      await tx.execute(`INSERT INTO big VALUES ${values}`);
    });
  }
});

after(async () => {
  await conn?.close();
  await server?.stop();
});

test("a result read slowly for longer than the server's 30 s write limit, another transaction committing beside it", async () => {
  const reader = conn.begin('shop');
  let read = 0;
  let commits = 0;
  let reading = true;
  const beside = (async () => {
    while (reading) {
      await conn.transaction('shop', (tx) => tx.execute('UPDATE counter SET n = n + 1 WHERE id = 1'));
      commits += 1;
      await sleep(500);
    }
  })();
  const start = Date.now();
  let during = 0;
  for await (const row of reader.query('SELECT id, s FROM big ORDER BY id', [], { window: 256 << 10 })) {
    read += 1;
    assert.equal(row[0], read);
    if (read === 1_000) {
      // The reader stops taking rows for longer than a write may wait at the server.
      const before = commits;
      await sleep(35_000);
      during = commits - before;
    } else if (read % 20 === 0) {
      await sleep(1);
    }
  }
  reading = false;
  await beside;
  const took = Date.now() - start;
  assert.equal(read, ROWS);
  assert.ok(took > 35_000, `read in ${took} ms`);
  assert.ok(during > 30, `${during} commits beside it while the reader stopped`);
  await reader.commit();
  assert.equal(conn.state.phase, 'open');
  assert.equal(conn.state.held, 0);
});

test('a streamed query that meets an INTEGER past 2^53 - 1 while paused ends with the error, and lets go of the rest', async () => {
  await conn.run('shop', 'UPDATE big SET n = ? WHERE id = 5000', [1n << 60n]);
  const tx = conn.begin('shop');
  const rows = tx.query('SELECT id, n FROM big ORDER BY id', [], { window: 64 << 10 });
  let read = 0;
  await assert.rejects(
    (async () => {
      for await (const row of rows) {
        read += 1;
        assert.equal(row[0], read);
      }
    })(),
    (err: unknown) => {
      assert.ok(err instanceof IntegerRangeError, String(err));
      assert.equal(err.column, 'n');
      assert.equal(err.row, 4999);
      return true;
    },
  );
  assert.equal(read, 4999);
  // The paused result is let go of by the library: nobody else knows it is there.
  for (let i = 0; i < 500 && conn.state.held > 0; i++) {
    await sleep(10);
  }
  assert.equal(conn.state.held, 0);
  await rows.discard();
  // The transaction goes on: the library refused the value, the server did not.
  assert.deepEqual((await tx.execute('SELECT count(*) FROM big')).rows, [[ROWS]]);
  // With bigints it is read.
  let big: unknown;
  for await (const row of tx.query('SELECT n FROM big WHERE id = 5000', [], { integers: 'bigint' })) {
    big = row[0];
  }
  assert.equal(big, 1n << 60n);
  await tx.rollback();
});

test('leaving the loop early lets go of the paused result, and columns and changed are given', async () => {
  const tx = conn.begin('shop');
  const rows = tx.query('SELECT id FROM big ORDER BY id', [], { window: 4096 });
  assert.deepEqual(await rows.columns, [{ name: 'id', type: 'INTEGER' }]);
  let read = 0;
  for await (const _ of rows) {
    read += 1;
    if (read === 1_000) {
      break;
    }
  }
  assert.equal(conn.state.held, 0);
  const all = tx.query('SELECT id FROM big WHERE id <= 10', [], { window: 1 });
  let count = 0;
  for await (const _ of all) {
    count += 1;
  }
  assert.equal(count, 10);
  assert.equal(all.changed, 0);
  const update = tx.query('UPDATE big SET n = 0 WHERE id <= 3');
  for await (const _ of update) {
    assert.fail('an update has no rows');
  }
  assert.equal(update.changed, 3);
  assert.deepEqual(await update.columns, []);
  await tx.rollback();
});
