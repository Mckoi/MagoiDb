/** The pool against a scripted server: what a real one will not do on demand. */

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { ConnectionError, connect } from '../../src/index.js';
import { createPool } from '../../src/pool.js';
import { Scripted } from '../support/script.js';
import type { Peer } from '../support/script.js';

const IN_DOUBT = { code: 403, ended: true, text: 'the commit may have been made' };

test('the pool closes no connection with a commit in doubt', async () => {
  let endedWhileInDoubt = false;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Error', failure: IN_DOUBT }, commit.request, commit.transaction);
    const start = Date.now();
    for (;;) {
      const resume = await peer.maybe(3_000);
      if (resume === null) {
        endedWhileInDoubt = true;
        return;
      }
      assert.equal(resume.message.kind, 'Resume');
      if (Date.now() - start > 1_500) {
        peer.send({ kind: 'Committed', index: 5n }, resume.request, resume.transaction);
        break;
      }
      peer.send({ kind: 'Error', failure: IN_DOUBT }, resume.request, resume.transaction);
    }
    await peer.rest();
  });
  const pool = createPool({ ...server.options, min: 0, max: 1, idle: 100 });
  let settled = false;
  const committing = pool.transaction('shop', async () => {}).finally(() => (settled = true));
  // Idle past its time, with nothing open on it but the commit in doubt: it is not closed.
  let closing = 0;
  while (!settled) {
    closing = Math.max(closing, pool.stats().closing);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  await committing;
  assert.equal(closing, 0, 'the pool began closing the connection');
  assert.equal(endedWhileInDoubt, false);
  await pool.end();
  await server.done();
});

test("the pool places no more on a connection than Welcome's transactions", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 2 });
    await peer.rest();
  });
  const pool = createPool({ ...server.options, min: 1, max: 1, perConnection: 1, waitFor: 300 });
  while (pool.stats().open === 0) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  const a = await pool.begin('shop');
  const b = await pool.begin('shop');
  assert.equal(a.connection, b.connection);
  // The third waits in the pool, not on the connection: it times out there.
  const third = pool.begin('shop').then(
    () => 'begun',
    (err: unknown) => (err as Error).name,
  );
  const outcome = await Promise.race([third, new Promise((resolve) => setTimeout(() => resolve('held on the connection'), 2_000))]);
  assert.equal(outcome, 'PoolTimeoutError');
  await a.rollback();
  await b.rollback();
  await pool.end();
  await server.done();
});

/** Answers uploads as well as what `rest` answers. */
async function serveAll(peer: Peer): Promise<void> {
  for (;;) {
    let frame;
    try {
      frame = await peer.next(60_000);
    } catch {
      return;
    }
    const { kind } = frame.message;
    if (kind === 'Finish') {
      peer.send({ kind: 'Uploaded', length: 3n }, frame.request);
    } else if (kind === 'Begin') {
      peer.send({ kind: 'Began' }, frame.request, frame.transaction);
    } else if (kind === 'Execute') {
      peer.send({ kind: 'Done', changed: 1n }, frame.request, frame.transaction);
    } else if (kind === 'Commit') {
      peer.send({ kind: 'Committed', index: 1n }, frame.request, frame.transaction);
    } else if (kind !== 'Upload' && kind !== 'Data' && kind !== 'Cancel') {
      peer.ok(frame);
    }
  }
}

test("a transaction on an upload's connection that can never take it is refused at once", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await serveAll(peer);
  });
  const pool = createPool({ ...server.options, min: 1, max: 1, waitFor: 10_000 });
  const outside = await connect(server.options);
  const upload = await outside.upload('shop', new Uint8Array([1, 2, 3]));
  const start = Date.now();
  await assert.rejects(
    pool.transaction('shop', (tx) => tx.execute('INSERT INTO f VALUES (?)', [upload]), { on: upload }),
    (err: unknown) => err instanceof ConnectionError && /not one of the pool's/.test(err.message),
  );
  outside.destroy();
  await assert.rejects(
    pool.transaction('shop', (tx) => tx.execute('INSERT INTO f VALUES (?)', [upload]), { on: upload }),
    (err: unknown) => err instanceof ConnectionError && /lost/.test(err.message),
  );
  assert.ok(Date.now() - start < 2_000, 'waited for a place');
  await pool.end();
  await server.done();
});

test("an upload's connection past maxLifetime still takes the transactions pinned to it", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await serveAll(peer);
  });
  const pool = createPool({ ...server.options, min: 1, max: 1, maxLifetime: 200, waitFor: 2_000 });
  const upload = await pool.upload('shop', new Uint8Array([1, 2, 3]));
  await new Promise((resolve) => setTimeout(resolve, 400));
  const on = await pool.transaction(
    'shop',
    async (tx) => {
      await tx.execute('INSERT INTO f VALUES (?)', [upload]);
      return tx.connection;
    },
    { on: upload },
  );
  assert.equal(on, upload.connection);
  await upload.discard();
  await pool.end();
  await server.done();
});

test('end() called twice waits with the first, and for the callers of withConnection', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await serveAll(peer);
  });
  const pool = createPool({ ...server.options, min: 1, max: 1 });
  const order: string[] = [];
  let lent!: () => void;
  const inside = new Promise<void>((resolve) => (lent = resolve));
  const using = pool.withConnection(async (conn) => {
    lent();
    await new Promise((resolve) => setTimeout(resolve, 300));
    // The connection is still open to it.
    await conn.ping();
    order.push('used');
  });
  await inside;
  const first = pool.end().then(() => order.push('first'));
  const second = pool.end().then(() => order.push('second'));
  await Promise.all([using, first, second]);
  assert.deepEqual(order, ['used', 'first', 'second']);
  await server.done();
});

test("a transaction on an upload's connection is not run again elsewhere when that connection is lost", async () => {
  const server = await Scripted.start(async (peer, index) => {
    await peer.handshake();
    if (index === 0) {
      const upload = await peer.expect('Upload');
      await peer.expect('Data');
      await peer.expect('Finish');
      peer.send({ kind: 'Uploaded', length: 3n }, upload.request);
      await peer.expect('Begin');
      // Lost before its Commit went.
      peer.cut();
      return;
    }
    await serveAll(peer);
  });
  const pool = createPool({ ...server.options, min: 1, max: 2 });
  const upload = await pool.upload('shop', new Uint8Array([1, 2, 3]));
  let runs = 0;
  await assert.rejects(
    pool.transaction(
      'shop',
      async (tx) => {
        runs += 1;
        await tx.execute('INSERT INTO f VALUES (?)', [upload]);
      },
      { on: upload },
    ),
    // The loss itself, not the pool's refusal of a second attempt.
    (err: unknown) => err instanceof ConnectionError && !/upload's connection/.test(err.message),
  );
  assert.equal(runs, 1);
  await pool.end();
  await server.done();
});

test('a connection past maxLifetime takes no more, and is closed once empty', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await serveAll(peer);
  });
  const pool = createPool({ ...server.options, min: 1, max: 2, maxLifetime: 200 });
  const first = await pool.begin('shop');
  await new Promise((resolve) => setTimeout(resolve, 400));
  // Retired while a transaction is on it: it stays open for it.
  assert.equal(first.connection.state.phase, 'open');
  const second = await pool.begin('shop');
  assert.notEqual(second.connection, first.connection);
  await first.commit();
  await first.connection.closed;
  await second.commit();
  assert.equal(server.peers.length, 2);
  await pool.end();
  await server.done();
});
