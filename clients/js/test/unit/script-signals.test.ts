/** Signals against a scripted server: one aborted already sends nothing, a batch is cancelled as a
 * statement is, and nothing stays listening once the work has ended. */

import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { test } from 'node:test';

import { BatchError, DbError, connect } from '../../src/index.js';
import { Scripted } from '../support/script.js';

const cancelled = (err: unknown) => err instanceof DbError && err.code === 'Cancelled';

test('a signal aborted already sends nothing', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    // No statement, no batch, and no Begin of a batch's own comes: frames come in order, and the
    // next is the Commit sent after them all.
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Committed', index: 1n }, commit.request, commit.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const signal = AbortSignal.abort();
  const tx = conn.begin('shop');
  await assert.rejects(tx.execute('DELETE FROM t', [], { signal }), cancelled);
  await assert.rejects(tx.query('DELETE FROM t', [], { signal }).next(), cancelled);
  await assert.rejects(tx.batch([{ sql: 'DELETE FROM t' }], { commit: true, signal }), cancelled);
  await assert.rejects(conn.batch('shop', [{ sql: 'DELETE FROM t' }], { signal }), cancelled);
  await assert.rejects(conn.run('shop', 'DELETE FROM t', [], { signal }), cancelled);
  assert.equal(tx.ending, null);
  await tx.commit();
  await conn.close();
  await server.done();
});

test("a batch's signal sends Cancel for it once sent, and takes it back while it is held", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ requests: 1 });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    // A batch sent, then cancelled: its part fails Cancelled.
    const batch = await peer.expect('Batch');
    const cancel = await peer.expect('Cancel');
    assert.equal(cancel.message.kind === 'Cancel' && cancel.message.of, batch.request);
    peer.send({ kind: 'Error', failure: { code: 500, text: 'cancelled', details: [['part', '0']] } }, batch.request, batch.transaction);
    // A statement sent, and a committing batch held behind it, then taken back unsent.
    const statement = await peer.expect('Execute');
    assert.equal(await peer.maybe(300), null);
    peer.send({ kind: 'Done', changed: 0n }, statement.request, statement.transaction);
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Committed', index: 1n }, commit.request, commit.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  const controller = new AbortController();
  const running = tx.batch([{ sql: 'UPDATE t SET n = 1' }], { signal: controller.signal });
  setTimeout(() => controller.abort(), 100);
  await assert.rejects(running, (err: unknown) => err instanceof BatchError && err.code === 'Cancelled' && err.part === 0);
  const statement = tx.execute('UPDATE t SET n = 2');
  const held = new AbortController();
  const committing = tx.batch([{ sql: 'UPDATE t SET n = 3' }], { commit: true, signal: held.signal });
  assert.equal(tx.ending, 'commit');
  await new Promise((resolve) => setTimeout(resolve, 50));
  held.abort();
  await assert.rejects(committing, cancelled);
  // Taken back before it went: the transaction goes on.
  assert.equal(tx.ending, null);
  await statement;
  await tx.commit();
  await conn.close();
  await server.done();
});

test('a signal is listened to only while its work runs', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    for (;;) {
      const frame = await peer.maybe(2_000);
      if (frame === null) {
        break;
      }
      const { kind } = frame.message;
      if (kind === 'Cancel') {
        // A stream left before its Done came: a Cancel is answered by nothing of its own.
        continue;
      }
      if (kind === 'Begin') {
        peer.send({ kind: 'Began' }, frame.request, frame.transaction);
      } else if (kind === 'Execute' && frame.message.statement.window > 0) {
        // A streamed result: a window, then the end.
        peer.send({ kind: 'Columns', columns: [['n', 1]] }, frame.request, frame.transaction);
        peer.send({ kind: 'Rows', rows: [[{ int: 1n }]] }, frame.request, frame.transaction);
        peer.send({ kind: 'Done', changed: 0n }, frame.request, frame.transaction);
      } else if (kind === 'Execute') {
        peer.send({ kind: 'Done', changed: 0n }, frame.request, frame.transaction);
      } else if (kind === 'Batch') {
        peer.send({ kind: 'Done', changed: 0n }, frame.request, frame.transaction);
      } else if (kind === 'Commit') {
        peer.send({ kind: 'Committed', index: 1n }, frame.request, frame.transaction);
      } else {
        peer.ok(frame);
      }
    }
    await peer.rest();
  });
  const conn = await connect(server.options);
  const signal = new AbortController().signal;
  const listening = () => getEventListeners(signal, 'abort').length;
  const tx = conn.begin('shop');
  await tx.execute('UPDATE t SET n = 1', [], { signal });
  assert.equal(listening(), 0, 'execute');
  const rows = [];
  for await (const row of tx.query('SELECT n FROM t', [], { signal })) {
    rows.push(row);
  }
  assert.equal(rows.length, 1);
  assert.equal(listening(), 0, 'query');
  // A query left early is let go of.
  for await (const _ of tx.query('SELECT n FROM t', [], { signal })) {
    break;
  }
  assert.equal(listening(), 0, 'query left early');
  await tx.batch([{ sql: 'UPDATE t SET n = 2' }], { signal });
  assert.equal(listening(), 0, 'batch');
  await tx.commit();
  await conn.close();
  await server.done();
});
