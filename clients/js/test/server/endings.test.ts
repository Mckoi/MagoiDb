/** Endings against `magoidb-server`: the server stopped with work open, killed and started again. */

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';

import { CommitUnknownError, ConnectionError, DbError } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;

const ENDLESS =
  'SELECT count(*) FROM t a, t b, t c, t d, t e, t f, t g, t h WHERE a.id + b.id + c.id + d.id + e.id + f.id + g.id + h.id < 0';

before(async () => {
  server = await DbServer.start({ name: 'endings' });
  await server.createDatabase('shop');
  const conn = await server.connect();
  await conn.transaction('shop', async (tx) => {
    await tx.execute('CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)');
    const values = Array.from({ length: 200 }, (_, i) => `(${i + 1}, 0)`).join(', ');
    await tx.execute(`INSERT INTO t VALUES ${values}`);
  });
  await conn.close();
});

after(async () => {
  await server?.stop();
});

test('killed with work open: what waited fails, a commit in flight is unknown, and after a restart what was committed is there', async () => {
  const conn = await server.connect();
  await conn.run('shop', 'INSERT INTO t VALUES (1000, 1)');
  const running = conn.begin('shop');
  const endless = running.execute(ENDLESS);
  const open = conn.begin('shop');
  await open.execute('INSERT INTO t VALUES (1001, 1)');
  await new Promise((resolve) => setTimeout(resolve, 200));
  // A commit behind the endless statement: sent, and waiting.
  const committing = running.commit();
  await new Promise((resolve) => setTimeout(resolve, 100));
  const is = (kind: string, klass: new (...args: never[]) => Error) => (err: unknown) => {
    assert.ok(err instanceof klass, `${kind}: ${String(err)}`);
    return true;
  };
  // Handled before the kill: a rejection nobody handles yet fails a test.
  const failed = [assert.rejects(endless, is('the statement', ConnectionError)), assert.rejects(committing, is('the commit', CommitUnknownError))];
  await server.restart();
  await Promise.all(failed);
  await assert.rejects(open.execute('SELECT 1 FROM t'), is('a statement after', ConnectionError));
  assert.ok((await conn.closed) instanceof ConnectionError);
  const again = await server.connect();
  const { rows } = await again.run('shop', 'SELECT id FROM t WHERE id >= 1000 ORDER BY id');
  assert.deepEqual(rows, [[1000]]);
  await again.close();
});

test('the server stopped with work open: what is open ends, and the Goodbye says Closing', async () => {
  const conn = await server.connect();
  const admin = await server.connect();
  const tx = conn.begin('shop');
  await tx.execute('INSERT INTO t VALUES (2000, 1)');
  const endless = assert.rejects(conn.begin('shop').execute(ENDLESS), (err: unknown) => (err instanceof DbError && err.code === 'Closing') || err instanceof ConnectionError);
  await admin.admin.stop();
  // A transaction open may still commit while the server waits for it.
  await tx.commit();
  // A new one is refused.
  await assert.rejects(conn.begin('shop').began, (err: unknown) => err instanceof DbError && err.code === 'Closing');
  await endless;
  const why = await conn.closed;
  assert.ok(why instanceof ConnectionError);
  assert.equal(why.failure?.code, 'Closing');
  assert.equal(await server.exited, 0);
  await admin.closed;
  // Started again: the commit made while it stopped is there.
  await server.serve(server.port);
  const again = await server.connect();
  assert.deepEqual((await again.run('shop', 'SELECT n FROM t WHERE id = 2000')).rows, [[1]]);
  await again.close();
});

test('close() waits for the last answer before the socket ends, and destroy() does not', async () => {
  const conn = await server.connect();
  const tx = conn.begin('shop');
  const slow = assert.rejects(tx.execute(ENDLESS, [], { timeout: 500 }), (err: unknown) => err instanceof DbError && err.code === 'TimedOut');
  const closing = conn.close();
  await slow;
  await closing;
  assert.equal(await conn.closed, undefined);
  // On a connection closed, a call is refused with that.
  await assert.rejects(tx.execute('SELECT 1 FROM t'), ConnectionError);
  const second = await server.connect();
  const lost = assert.rejects(second.begin('shop').execute(ENDLESS), ConnectionError);
  second.destroy();
  await lost;
});
