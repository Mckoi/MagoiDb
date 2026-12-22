/** A connection against a scripted server: what a real one will not do on demand. */

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { ConnectionError, DbError, connect } from '../../src/index.js';
import { Scripted, welcome } from '../support/script.js';

test("a Goodbye in place of Welcome fails connect, holding the server's failure", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.expect('Hello');
    peer.send({ kind: 'Goodbye', failure: { code: 507, text: 'too many connections' } }, 0);
    peer.socket.end();
  });
  await assert.rejects(connect(server.options), (err: unknown) => {
    assert.ok(err instanceof ConnectionError, String(err));
    assert.equal(err.failure?.code, 'TooManyConnections');
    return true;
  });
  await server.done();
});

test('a login refused fails connect, and the password goes only after Welcome', async () => {
  const server = await Scripted.start(async (peer) => {
    const hello = await peer.expect('Hello');
    // Nothing more comes before the Welcome.
    assert.equal(await peer.maybe(200), null);
    peer.send(welcome({ results: 1n, upload: 10n }), hello.request);
    const login = await peer.expect('Login');
    assert.equal(login.message.profile, 'ann');
    peer.error(login, 200, 'the login failed');
  });
  await assert.rejects(connect(server.options), (err: unknown) => {
    assert.ok(err instanceof DbError, String(err));
    assert.equal(err.code, 'LoginFailed');
    return true;
  });
  await server.done();
});

test("Welcome's limits are kept", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({
      frame: 8192,
      transactions: 3,
      requests: 5,
      results: 2000n,
      ahead: 4096,
      upload: 1000n,
      uploads: 2,
      serverTransactions: 7,
      requestBytes: 6000n,
      idleTransaction: 9000,
      idleConnection: 11_000,
    });
    await peer.closed;
  });
  const conn = await connect(server.options);
  assert.deepEqual(conn.limits, {
    version: 1,
    frame: 8192,
    transactions: 3,
    requests: 5,
    results: 2000,
    ahead: 4096,
    upload: 1000,
    uploads: 2,
    serverTransactions: 7,
    requestBytes: 6000,
    idleTransaction: 9000,
    idleConnection: 11_000,
  });
  await conn.close();
  await server.done();
});

test("Welcome's times and lengths of all ones are no limit", async () => {
  const server = await Scripted.start(async (peer) => {
    const [u32, u64] = [0xffff_ffff, (1n << 64n) - 1n];
    await peer.handshake({ upload: u64, requestBytes: u64, idleTransaction: u32, idleConnection: u32 });
    await peer.closed;
  });
  const conn = await connect(server.options);
  const { upload, requestBytes, idleTransaction, idleConnection } = conn.limits;
  assert.deepEqual([upload, requestBytes, idleTransaction, idleConnection], [Infinity, Infinity, Infinity, Infinity]);
  await conn.close();
  await server.done();
});

test('a plain connection is only to a loopback host', async () => {
  await assert.rejects(connect({ host: 'db.example', port: 1, profile: 'a', password: 'b' }), TypeError);
  await assert.rejects(connect({ host: '10.0.0.1', port: 1, profile: 'a', password: 'b', tls: false }), TypeError);
});

test('Ended with requests waiting rejects each with why it ended, its NoTransaction the cause', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    const first = await peer.expect('Execute');
    const second = await peer.expect('Execute');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    peer.send({ kind: 'Ended', failure: { code: 508, ended: true, text: 'no request for 5 minutes' } }, 0, begin.transaction);
    for (const frame of [first, second]) {
      peer.error(frame, 104, 'no such transaction is open');
    }
    await peer.closed;
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  const statements = [tx.execute('SELECT 1'), tx.execute('SELECT 2')];
  for (const statement of statements) {
    await assert.rejects(statement, (err: unknown) => {
      assert.ok(err instanceof DbError);
      assert.equal(err.code, 'Idle');
      assert.ok(err.cause instanceof DbError);
      assert.equal(err.cause.code, 'NoTransaction');
      return true;
    });
  }
  // A later call is refused at once.
  await assert.rejects(tx.execute('SELECT 3'), (err: unknown) => err instanceof DbError && err.code === 'Idle');
  assert.equal(tx.state, 'ended');
  await conn.close();
  await server.done();
});

test('a Goodbye in the middle of a result fails it with the server\'s failure', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    const execute = await peer.expect('Execute');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    peer.send({ kind: 'Columns', columns: [['a', 1]] }, execute.request, execute.transaction);
    peer.send({ kind: 'Rows', rows: [[{ int: 1n }]] }, execute.request, execute.transaction);
    peer.send({ kind: 'Goodbye', failure: { code: 504, text: 'the server is stopping' } }, 0);
    peer.socket.end();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await assert.rejects(tx.execute('SELECT a FROM t'), (err: unknown) => {
    assert.ok(err instanceof ConnectionError, String(err));
    assert.equal(err.failure?.code, 'Closing');
    return true;
  });
  const why = await conn.closed;
  assert.ok(why instanceof ConnectionError);
  await server.done();
});

test('a frame past the longest closes the connection as a ProtocolError', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const ping = await peer.expect('Ping');
    const head = Buffer.alloc(13);
    head.writeUInt32LE((64 << 20) + 1, 0);
    head[4] = 129;
    head.writeUInt32LE(ping.request, 5);
    peer.raw(head);
    await peer.closed;
  });
  const conn = await connect(server.options);
  await assert.rejects(conn.ping(), (err: unknown) => {
    assert.ok(err instanceof ConnectionError);
    assert.equal((err.cause as Error).name, 'ProtocolError');
    return true;
  });
  await server.done();
});

test('answers of three transactions interleaved go to their requests', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const frames = [];
    for (let i = 0; i < 6; i++) {
      frames.push(await peer.next());
    }
    const begins = frames.filter((f) => f.message.kind === 'Begin');
    const executes = frames.filter((f) => f.message.kind === 'Execute');
    assert.equal(begins.length, 3);
    assert.deepEqual(begins.map((b) => b.transaction), [1, 2, 3]);
    for (const begin of [...begins].reverse()) {
      peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    }
    // Columns of each, then rows of each in another order, then each one's end.
    for (const e of executes) {
      peer.send({ kind: 'Columns', columns: [['t', 1]] }, e.request, e.transaction);
    }
    for (const e of [executes[1]!, executes[2]!, executes[0]!]) {
      peer.send({ kind: 'Rows', rows: [[{ int: BigInt(e.transaction) }]] }, e.request, e.transaction);
    }
    for (const e of [executes[2]!, executes[0]!, executes[1]!]) {
      peer.send({ kind: 'Rows', rows: [[{ int: BigInt(e.transaction * 10) }]] }, e.request, e.transaction);
      peer.send({ kind: 'Done', changed: 0n }, e.request, e.transaction);
    }
    await peer.closed;
  });
  const conn = await connect(server.options);
  const txs = [conn.begin('a'), conn.begin('b'), conn.begin('c')];
  const results = await Promise.all(txs.map((tx) => tx.execute('SELECT t')));
  results.forEach((result, i) => assert.deepEqual(result.rows, [[i + 1], [(i + 1) * 10]]));
  conn.destroy();
  await server.done();
});

test('numbers wrap past 2^32 - 1 to 1, and references hold theirs until let go of', async () => {
  const MAX = 0xffff_ffff;
  const seen: number[] = [];
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const query = await peer.expect('Execute');
    assert.equal(query.message.statement.references, true);
    peer.send({ kind: 'Columns', columns: [['a', 4]] }, query.request, query.transaction);
    const id = (BigInt(query.request) << 32n) | 0n;
    peer.send({ kind: 'Rows', rows: [[{ ref: id, len: 1000n }]] }, query.request, query.transaction);
    peer.send({ kind: 'Done', changed: 0n }, query.request, query.transaction);
    seen.push(begin.request, query.request);
    for (;;) {
      const frame = await peer.next();
      seen.push(frame.request);
      if (frame.message.kind === 'Discard') {
        assert.equal(frame.message.of, query.request);
        peer.ok(frame);
        break;
      }
      peer.ok(frame);
    }
    await peer.rest();
  });
  const conn = await connect({ ...server.options, firstRequest: MAX - 4 });
  const tx = conn.begin('shop');
  const result = await tx.execute('SELECT a', [], { references: true });
  assert.equal(conn.state.held, 1);
  for (let i = 0; i < 4; i++) {
    await conn.ping();
  }
  // Round again to the reference's number: it is passed over.
  conn._setNextRequest(MAX - 1);
  await conn.ping();
  await result.discard();
  assert.equal(conn.state.held, 0);
  await conn.close();
  await server.done();
  // Hello and Login took MAX - 4 and MAX - 3, the Begin MAX - 2, the query MAX - 1, which the
  // ping after the counter came round to it passed over; the Discard then took 1 again.
  assert.deepEqual(seen, [MAX - 2, MAX - 1, MAX, 1, 2, 3, MAX, 1]);
});

test('a paused result and a request waiting keep their numbers from every other request', async () => {
  const MAX = 0xffff_ffff;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const query = await peer.expect('Execute');
    assert.equal(query.request, 4);
    peer.send({ kind: 'Columns', columns: [['a', 1]] }, query.request, query.transaction);
    peer.send({ kind: 'Rows', rows: [[{ int: 1n }]] }, query.request, query.transaction);
    peer.send({ kind: 'Paused' }, query.request, query.transaction);
    // The next window is asked for at once; it is not answered yet.
    const fetch = await peer.expect('Fetch');
    assert.equal(fetch.request, 5);
    assert.equal(fetch.message.of, 4);
    const used: number[] = [];
    for (let i = 0; i < 6; i++) {
      const ping = await peer.expect('Ping');
      used.push(ping.request);
      peer.ok(ping);
    }
    assert.deepEqual(used, [3, 6, 7, MAX - 1, MAX, 1]);
    peer.send({ kind: 'Rows', rows: [[{ int: 2n }]] }, fetch.request, fetch.transaction);
    peer.send({ kind: 'Done', changed: 0n }, fetch.request, fetch.transaction);
    await peer.rest();
  });
  const conn = await connect({ ...server.options, firstRequest: 1 });
  const tx = conn.begin('shop');
  const rows = tx.query('SELECT a', [], { window: 1 });
  const iterator = rows[Symbol.asyncIterator]();
  assert.deepEqual((await iterator.next()).value, [1]);
  // Hello 1, Login 2, Begin 3, the query 4 (paused), the Fetch 5 (waiting).
  conn._setNextRequest(3);
  for (let i = 0; i < 3; i++) {
    await conn.ping();
  }
  conn._setNextRequest(MAX - 1);
  for (let i = 0; i < 3; i++) {
    await conn.ping();
  }
  assert.deepEqual((await iterator.next()).value, [2]);
  assert.equal((await iterator.next()).done, true);
  assert.equal(conn.state.held, 0);
  await conn.close();
  await server.done();
});

test("a Begin past Welcome's transactions is held until a place is free", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 2 });
    const a = await peer.expect('Begin');
    const b = await peer.expect('Begin');
    // The third waits for a place.
    assert.equal(await peer.maybe(300), null);
    peer.send({ kind: 'Began' }, a.request, a.transaction);
    peer.send({ kind: 'Began' }, b.request, b.transaction);
    const rollback = await peer.expect('Rollback');
    assert.equal(rollback.transaction, a.transaction);
    peer.ok(rollback);
    const c = await peer.expect('Begin');
    assert.equal(c.transaction, 3);
    peer.send({ kind: 'Began' }, c.request, c.transaction);
    await peer.closed;
  });
  const conn = await connect(server.options);
  const a = conn.begin('shop');
  conn.begin('shop');
  const c = conn.begin('shop');
  assert.equal(c.state, 'held');
  await a.began;
  await a.rollback();
  await c.began;
  assert.equal(c.state, 'open');
  conn.destroy();
  await server.done();
});

test('a Begin held for a place is stopped by its signal', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 1 });
    const a = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, a.request, a.transaction);
    assert.equal(await peer.maybe(300), null);
    await peer.closed;
  });
  const conn = await connect(server.options);
  await conn.begin('shop').began;
  const controller = new AbortController();
  const held = conn.begin('shop', { signal: controller.signal });
  const statement = held.execute('SELECT 1');
  controller.abort();
  await assert.rejects(held.began, (err: unknown) => err instanceof DbError && err.code === 'Cancelled');
  await assert.rejects(statement, (err: unknown) => err instanceof DbError && err.code === 'Cancelled');
  assert.equal(held.state, 'ended');
  conn.destroy();
  await server.done();
});

test("past Welcome's requests waiting, the library holds them and sends them as answers come", async () => {
  const LIMIT = 5;
  let most = 0;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ requests: LIMIT });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    let waiting = 0;
    let answered = 0;
    const queue: { request: number; transaction: number }[] = [];
    // The Begin's answer is in flight: it counted until now.
    while (answered < 20) {
      let frame = await peer.maybe(100);
      while (frame !== null) {
        queue.push(frame);
        waiting += 1;
        most = Math.max(most, waiting);
        frame = await peer.maybe(50);
      }
      const next = queue.shift();
      if (next !== undefined) {
        peer.send({ kind: 'Done', changed: 1n }, next.request, next.transaction);
        waiting -= 1;
        answered += 1;
      }
    }
    await peer.closed;
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  const all = Array.from({ length: 20 }, (_, i) => tx.execute('INSERT INTO t VALUES (?)', [i]));
  await Promise.all(all);
  assert.ok(most <= LIMIT, `${most} waited at once`);
  assert.equal(most, LIMIT);
  conn.destroy();
  await server.done();
});

test('close() rejects at once what is held and not sent, and waits for the last answers', async () => {
  let rolledBack = false;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 1, requests: 2 });
    const begin = await peer.expect('Begin');
    const first = await peer.expect('Execute');
    // The second statement is held: two wait already. The other transaction waits for a place.
    // close() is called meanwhile.
    await new Promise((resolve) => setTimeout(resolve, 300));
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    peer.send({ kind: 'Done', changed: 0n }, first.request, first.transaction);
    // close() was called meanwhile: what was held was not sent, and the open one is rolled back.
    const rollback = await peer.expect('Rollback');
    rolledBack = true;
    // The last answer is waited for before the socket ends.
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(peer.ended, false);
    peer.ok(rollback);
    await peer.closed;
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  const first = tx.execute('SELECT 1');
  const held = tx.execute('SELECT 2');
  const other = conn.begin('shop');
  const otherStatement = other.execute('SELECT 3');
  await new Promise((resolve) => setTimeout(resolve, 100));
  const closing = conn.close();
  await assert.rejects(held, ConnectionError);
  await assert.rejects(otherStatement, ConnectionError);
  await assert.rejects(other.began, ConnectionError);
  await first;
  await closing;
  assert.ok(rolledBack);
  assert.equal(await conn.closed, undefined);
  await server.done();
});

test('a connection out of transaction numbers begins no more, and is closed once its transactions end', async () => {
  const MAX = 0xffff_ffff;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    assert.equal(begin.transaction, MAX);
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const commit = await peer.expect('Commit');
    peer.send({ kind: 'Committed', index: 1n }, commit.request, commit.transaction);
    await peer.closed;
  });
  const conn = await connect({ ...server.options, lastTransaction: MAX - 1 });
  const tx = conn.begin('shop');
  assert.equal(conn.state.canBegin, false);
  assert.throws(() => conn.begin('shop'), ConnectionError);
  await tx.commit();
  assert.equal(await conn.closed, undefined);
  await server.done();
});

test("a request past Welcome's longest frame is refused before it is sent, and the connection goes on", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ frame: 4096 });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    // Neither the long statement, nor the long batches, nor a Begin for the batch of its own.
    const commit = await peer.expect('Commit');
    assert.equal(commit.transaction, begin.transaction);
    peer.send({ kind: 'Committed', index: 1n }, commit.request, commit.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const long = 'x'.repeat(5000);
  const tx = conn.begin('shop');
  await assert.rejects(tx.execute('INSERT INTO t VALUES (?)', [long]), RangeError);
  await assert.rejects(tx.query('INSERT INTO t VALUES (?)', [long]).next(), RangeError);
  await assert.rejects(tx.batch([{ sql: 'INSERT INTO t VALUES (?)', params: [long] }], { commit: true }), RangeError);
  // The batch that would have committed left the transaction as it was.
  assert.equal(tx.ending, null);
  await assert.rejects(conn.batch('shop', [{ sql: 'INSERT INTO t VALUES (?)', params: [long] }]), RangeError);
  await assert.rejects(conn.run('shop', 'INSERT INTO t VALUES (?)', [long]), RangeError);
  assert.equal(conn.state.transactions, 1);
  await tx.commit();
  await conn.close();
  await server.done();
});

test('a Hello past 4 KiB is refused before it is sent', async () => {
  const server = await Scripted.start(async (peer) => {
    assert.equal(await peer.maybe(300), null);
    await peer.closed;
  });
  await assert.rejects(connect({ ...server.options, name: 'x'.repeat(5000) }), RangeError);
  await server.done();
});

test('connecting that takes longer than connectTimeout fails', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.expect('Hello');
    await peer.closed;
  });
  const start = Date.now();
  await assert.rejects(connect({ ...server.options, connectTimeout: 300 }), (err: unknown) => err instanceof ConnectionError && /longer than 300 ms/.test(err.message));
  assert.ok(Date.now() - start < 5_000);
  await server.done();
});

test('a Begin held for a place is not sent after a Goodbye, and fails as the connection ends', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 1 });
    const a = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, a.request, a.transaction);
    peer.send({ kind: 'Goodbye', failure: { code: 504, text: 'the server is stopping' } }, 0);
    const rollback = await peer.expect('Rollback');
    peer.ok(rollback);
    // The place is free, but the held Begin does not come.
    assert.equal(await peer.maybe(300), null);
    peer.socket.end();
    await peer.closed;
  });
  const conn = await connect(server.options);
  const a = conn.begin('shop');
  const held = conn.begin('shop');
  await a.began;
  const failed = assert.rejects(held.began, (err: unknown) => err instanceof ConnectionError && err.failure?.code === 'Closing');
  while (conn.state.phase === 'open') {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  await a.rollback();
  await failed;
  await server.done();
});

test('a held Begin is refused once the transaction numbers run out, never numbered past them', async () => {
  const MAX = 0xffff_ffff;
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ transactions: 1 });
    for (const number of [MAX - 1, MAX]) {
      const begin = await peer.expect('Begin');
      assert.equal(begin.transaction, number);
      peer.send({ kind: 'Began' }, begin.request, begin.transaction);
      const commit = await peer.expect('Commit');
      peer.send({ kind: 'Committed', index: 1n }, commit.request, commit.transaction);
    }
    assert.equal(await peer.maybe(300), null);
    await peer.closed;
  });
  const conn = await connect({ ...server.options, lastTransaction: MAX - 2 });
  const a = conn.begin('shop');
  const b = conn.begin('shop');
  const c = conn.begin('shop');
  const refused = assert.rejects(c.began, (err: unknown) => err instanceof ConnectionError && /no transaction numbers left/.test(err.message));
  await a.commit();
  await b.commit();
  await refused;
  assert.equal(c.endedBy?.code, 'TooManyTransactions');
  // Closed as asked, not lost.
  assert.equal(await conn.closed, undefined);
  await server.done();
});

test("requests waiting whose bytes reach Welcome's requestBytes hold back the next, one of no bytes too", async () => {
  const sql = 'SELECT ' + 'x'.repeat(72);
  const server = await Scripted.start(async (peer) => {
    // Under a frame of 64 MiB.
    await peer.handshake({ requestBytes: 200n });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const first = await peer.expect('Execute');
    const second = await peer.expect('Execute');
    // Two statements of 100 bytes each wait: the Rollback, of none, is held.
    assert.equal(await peer.maybe(300), null);
    peer.send({ kind: 'Done', changed: 0n }, first.request, first.transaction);
    const rollback = await peer.expect('Rollback');
    peer.send({ kind: 'Done', changed: 0n }, second.request, second.transaction);
    peer.ok(rollback);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  const statements = [tx.execute(sql), tx.execute(sql)];
  await tx.rollback();
  await Promise.all(statements);
  await conn.close();
  await server.done();
});

test("a request longer than Welcome's requestBytes goes once nothing else waits", async () => {
  const long = 'SELECT ' + 'x'.repeat(1000);
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ requestBytes: 200n });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const first = await peer.expect('Execute');
    assert.equal(await peer.maybe(300), null);
    peer.send({ kind: 'Done', changed: 0n }, first.request, first.transaction);
    const second = await peer.expect('Execute');
    assert.equal(second.message.statement.sql, long);
    peer.send({ kind: 'Done', changed: 0n }, second.request, second.transaction);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  await Promise.all([tx.execute('SELECT 1'), tx.execute(long)]);
  await tx.rollback();
  await conn.close();
  await server.done();
});

test('close() called twice rolls each transaction back once, and not one whose Rollback went', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const a = await peer.expect('Begin');
    const b = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, a.request, a.transaction);
    peer.send({ kind: 'Began' }, b.request, b.transaction);
    const first = await peer.expect('Rollback');
    assert.equal(first.transaction, a.transaction);
    const second = await peer.expect('Rollback');
    assert.equal(second.transaction, b.transaction);
    assert.equal(await peer.maybe(300), null);
    peer.ok(first);
    peer.ok(second);
    await peer.closed;
  });
  const conn = await connect(server.options);
  const a = conn.begin('shop');
  const b = conn.begin('shop');
  await Promise.all([a.began, b.began]);
  const rolling = a.rollback();
  await new Promise((resolve) => setTimeout(resolve, 100));
  await Promise.all([conn.close(), conn.close(), rolling]);
  await server.done();
});

test("close()'s signal destroys the connection, a second call's too", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    // The statement is never answered.
    await peer.expect('Execute');
    await peer.closed;
  });
  const conn = await connect(server.options);
  const tx = conn.begin('shop');
  await tx.began;
  const statement = assert.rejects(tx.execute('SELECT 1 FROM t'), ConnectionError);
  await new Promise((resolve) => setTimeout(resolve, 50));
  const first = conn.close();
  const controller = new AbortController();
  const second = conn.close({ signal: controller.signal });
  setTimeout(() => controller.abort(), 100);
  const start = Date.now();
  await Promise.all([first, second, statement]);
  assert.ok(Date.now() - start < 3_000);
  assert.equal(conn.state.phase, 'closed');
  await server.done();
});
