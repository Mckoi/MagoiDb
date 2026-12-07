/** Commits against a scripted server: doubt, resumed; connections cut while a commit waits. */

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { BatchError, CommitUnknownError, ConnectionError, DbError, IntegerRangeError, connect } from '../../src/index.js';
import { Scripted } from '../support/script.js';

const IN_DOUBT = { code: 403, ended: true, text: 'the commit may have been made: `Resume` asks again' };

test('a commit in doubt is resumed, again after TooManyRequests, until it has an outcome', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    const insert = await peer.expect('Execute');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    peer.send({ kind: 'Done', changed: 1n }, insert.request, insert.transaction);
    const commit = await peer.expect('Commit');
    // Every statement was answered when commit() was called: no flag.
    assert.equal(commit.message.unlessFailed, false);
    peer.send({ kind: 'Error', failure: IN_DOUBT }, commit.request, commit.transaction);
    const first = await peer.expect('Resume');
    assert.equal(first.transaction, begin.transaction);
    peer.error(first, 506, 'too many requests at once');
    const second = await peer.expect('Resume');
    assert.equal(second.transaction, begin.transaction);
    peer.send({ kind: 'Error', failure: IN_DOUBT }, second.request, second.transaction);
    const third = await peer.expect('Resume');
    peer.send({ kind: 'Committed', index: 42n }, third.request, third.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.execute('INSERT INTO t VALUES (1)');
  const committing = tx.commit();
  // The connection is not closed while the commit is in doubt.
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(conn.state.inDoubt, 1);
  const closing = conn.close();
  assert.deepEqual(await committing, { index: 42n });
  await closing;
  await server.done();
});

test("the commit's flag is set where a statement had no answer yet", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    await peer.expect('Execute');
    const commit = await peer.expect('Commit');
    assert.equal(commit.message.unlessFailed, true);
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    peer.error(await Promise.resolve(peer.received[peer.received.length - 2]!), 331, 'a unique key another row holds');
    peer.send({ kind: 'Error', failure: { code: 405, ended: true, text: 'a statement failed' } }, commit.request, commit.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  const insert = tx.execute('INSERT INTO t VALUES (1)');
  const commit = tx.commit();
  await assert.rejects(insert, (err: unknown) => err instanceof DbError && err.code === 'Duplicate');
  await assert.rejects(commit, (err: unknown) => err instanceof DbError && err.code === 'StatementFailed');
  await conn.close();
  await server.done();
});

test('the connection cut while a Commit waits is CommitUnknownError, never run again', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    await peer.expect('Commit');
    peer.cut();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  await assert.rejects(tx.commit(), (err: unknown) => {
    assert.ok(err instanceof CommitUnknownError, String(err));
    assert.ok(err.cause instanceof ConnectionError);
    assert.match(err.message, /id of the client's own/);
    return true;
  });
  await server.done();
});

test('the loop does not run again a transaction whose commit is unknown', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await peer.expect('Begin');
    await peer.expect('Execute');
    await peer.expect('Commit');
    peer.cut();
  });
  const conn = await connect(server.options);
  let runs = 0;
  await assert.rejects(
    conn.transaction('shop', async (tx) => {
      runs += 1;
      void tx.execute('INSERT INTO t VALUES (1)').catch(() => {});
    }),
    CommitUnknownError,
  );
  assert.equal(runs, 1);
  await server.done();
});

test('the connection cut while a Resume waits is CommitUnknownError', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Error', failure: IN_DOUBT }, commit.request, commit.transaction);
    await peer.expect('Resume');
    peer.cut();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await assert.rejects(tx.commit(), CommitUnknownError);
  await server.done();
});

test("a commit's signal stops the asking: CommitUnknownError, the commit left in doubt", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Error', failure: IN_DOUBT }, commit.request, commit.transaction);
    // Asked again until the client stops asking.
    for (let resume = await peer.maybe(5_000); resume?.message.kind === 'Resume'; resume = await peer.maybe(5_000)) {
      peer.send({ kind: 'Error', failure: IN_DOUBT }, resume.request, resume.transaction);
    }
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  const controller = new AbortController();
  const committing = tx.commit({ signal: controller.signal });
  setTimeout(() => controller.abort(), 300);
  await assert.rejects(committing, CommitUnknownError);
  conn.destroy();
  await server.done();
});

test("a committing batch whose Commit part is in doubt is resumed under its transaction's number", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const batch = await peer.expect('Batch');
    assert.deepEqual(
      batch.message.parts.map((part) => part.kind),
      ['Begin', 'Execute', 'Commit'],
    );
    peer.send({ kind: 'Began' }, batch.request, batch.transaction);
    peer.send({ kind: 'Done', changed: 1n }, batch.request, batch.transaction);
    peer.send({ kind: 'Error', failure: { ...IN_DOUBT, details: [['part', '2']] } }, batch.request, batch.transaction);
    const resume = await peer.expect('Resume');
    assert.equal(resume.transaction, batch.transaction);
    peer.send({ kind: 'Committed', index: 9n }, resume.request, resume.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const results = await conn.batch('shop', [{ sql: 'INSERT INTO t VALUES (1)' }]);
  assert.equal(results.length, 1);
  assert.equal(results[0]!.changed, 1);
  assert.equal(results.index, 9n);
  await conn.close();
  await server.done();
});

test('the connection cut while a committing batch or its Resume waits is CommitUnknownError', async () => {
  for (const cutAt of ['batch', 'resume'] as const) {
    const server = await Scripted.start(async (peer) => {
      await peer.handshake();
      const batch = await peer.expect('Batch');
      if (cutAt === 'batch') {
        peer.cut();
        return;
      }
      peer.send({ kind: 'Began' }, batch.request, batch.transaction);
      peer.send({ kind: 'Done', changed: 1n }, batch.request, batch.transaction);
      peer.send({ kind: 'Error', failure: { ...IN_DOUBT, details: [['part', '2']] } }, batch.request, batch.transaction);
      await peer.expect('Resume');
      peer.cut();
    });
    const conn = await connect(server.options);
    await assert.rejects(conn.run('shop', 'INSERT INTO t VALUES (1)'), CommitUnknownError, cutAt);
    await server.done();
  }
});

test('a batch of its own transaction is sent again on retry, and a failure that leaves it open rolled back', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const first = await peer.expect('Batch');
    // Refused before its Begin: the server's TooManyTransactions.
    peer.send({ kind: 'Error', failure: { code: 505, ended: true, retry: true, text: 'no room' } }, first.request, first.transaction);
    const second = await peer.expect('Batch');
    assert.ok(second.transaction > first.transaction);
    peer.send({ kind: 'Began' }, second.request, second.transaction);
    // A statement that fails with retry and leaves the transaction open.
    peer.send({ kind: 'Error', failure: { code: 600, retry: true, text: 'unavailable', details: [['part', '1']] } }, second.request, second.transaction);
    const rollback = await peer.expect('Rollback');
    assert.equal(rollback.transaction, second.transaction);
    peer.ok(rollback);
    const third = await peer.expect('Batch');
    peer.send({ kind: 'Began' }, third.request, third.transaction);
    peer.send({ kind: 'Done', changed: 1n }, third.request, third.transaction);
    peer.send({ kind: 'Committed', index: 3n }, third.request, third.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const result = await conn.run('shop', 'INSERT INTO t VALUES (?)', [1]);
  assert.equal(result.changed, 1);
  await conn.close();
  await server.done();
});

test('a batch that fails gives its part and the results before it', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const batch = await peer.expect('Batch');
    peer.send({ kind: 'Columns', columns: [['a', 1]] }, batch.request, batch.transaction);
    peer.send({ kind: 'Rows', rows: [[{ int: 1n }]] }, batch.request, batch.transaction);
    peer.send({ kind: 'Done', changed: 0n }, batch.request, batch.transaction);
    peer.send({ kind: 'Error', failure: { code: 314, text: 'no column "é𝄞x"', span: [7, 14], details: [['part', '1'], ['column', 'é𝄞x']] } }, batch.request, batch.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await assert.rejects(tx.batch([{ sql: 'SELECT 1' }, { sql: 'SELECT é𝄞x FROM t' }]), (err: unknown) => {
    assert.ok(err instanceof BatchError, String(err));
    assert.equal(err.part, 1);
    assert.equal(err.results.length, 1);
    assert.deepEqual(err.results[0]!.rows, [[1]]);
    assert.equal(err.statement, 'SELECT é𝄞x FROM t');
    assert.deepEqual(err.span, [7, 11]);
    assert.equal(err.statement!.slice(...err.span!), 'é𝄞x');
    assert.equal(err.ended, false);
    return true;
  });
  assert.equal(tx.state, 'open');
  await conn.close();
  await server.done();
});

test("a Resume's other outcomes: a failure is the commit's, NoSuch unknown", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    for (const outcome of ['Conflict', 'UniqueViolation', 'NoSuch']) {
      const begin = await peer.expect('Begin');
      peer.send({ kind: 'Began' }, begin.request, begin.transaction);
      const commit = await peer.expect('Commit');
      peer.send({ kind: 'Error', failure: IN_DOUBT }, commit.request, commit.transaction);
      const resume = await peer.expect('Resume');
      if (outcome === 'Conflict') {
        peer.error(resume, 400, 'another commit changed what it read', { ended: true, retry: true });
      } else if (outcome === 'UniqueViolation') {
        peer.error(resume, 401, 'a unique key taken', { ended: true });
      } else {
        peer.error(resume, 105, 'no commit in doubt under that number');
      }
    }
    await peer.rest();
  });
  const conn = await connect(server.options);
  await assert.rejects(conn.begin('shop').commit(), (err: unknown) => err instanceof DbError && err.code === 'Conflict' && err.retry);
  await assert.rejects(conn.begin('shop').commit(), (err: unknown) => err instanceof DbError && err.code === 'UniqueViolation' && !err.retry);
  await assert.rejects(conn.begin('shop').commit(), CommitUnknownError);
  await conn.close();
  await server.done();
});

test('a committing batch resumed after doubt still refuses an INTEGER past 2^53 - 1', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const batch = await peer.expect('Batch');
    peer.send({ kind: 'Began' }, batch.request, batch.transaction);
    peer.send({ kind: 'Columns', columns: [['n', 1]] }, batch.request, batch.transaction);
    peer.send({ kind: 'Rows', rows: [[{ int: 1n << 60n }]] }, batch.request, batch.transaction);
    peer.send({ kind: 'Done', changed: 0n }, batch.request, batch.transaction);
    peer.send({ kind: 'Error', failure: { ...IN_DOUBT, details: [['part', '2']] } }, batch.request, batch.transaction);
    const resume = await peer.expect('Resume');
    peer.send({ kind: 'Committed', index: 9n }, resume.request, resume.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  await assert.rejects(conn.batch('shop', [{ sql: 'SELECT n FROM t' }]), IntegerRangeError);
  await conn.close();
  await server.done();
});
