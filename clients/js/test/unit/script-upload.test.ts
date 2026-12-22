/** Uploads against a scripted server: the credit kept exactly, the longest upload, an upload
 * refused with retry and sent again. */

import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { Readable } from 'node:stream';
import { test } from 'node:test';

import { DbError, connect } from '../../src/index.js';
import { Scripted } from '../support/script.js';
import type { Peer } from '../support/script.js';

/** Reads an upload's frames to its `Finish`, giving `More` as `give` says, or, where it says
 * nothing, once the client has stopped sending for 50 ms: the bytes. */
async function receive(
  peer: Peer,
  number: number,
  ahead: number,
  give: (taken: number, sent: number) => number | null,
  stalled: (taken: number, sent: number) => void = () => {},
): Promise<Buffer> {
  const pieces: Buffer[] = [];
  let sent = 0;
  let taken = 0;
  for (;;) {
    const frame = await peer.maybe(50);
    if (frame === null) {
      // The client waits for room: it is given what it sent.
      stalled(taken, sent);
      if (sent > taken) {
        taken = sent;
        peer.send({ kind: 'More', taken: BigInt(taken) }, number);
      }
      continue;
    }
    assert.equal(frame.request, number);
    if (frame.message.kind === 'Finish') {
      return Buffer.concat(pieces);
    }
    assert.equal(frame.message.kind, 'Data');
    if (frame.message.kind !== 'Data') {
      continue;
    }
    pieces.push(frame.message.bytes);
    sent += frame.message.bytes.length;
    assert.ok(sent <= taken + ahead, `${sent} sent, ${taken} taken, ${ahead} ahead`);
    const more = give(taken, sent);
    if (more !== null && more > taken) {
      taken = more;
      peer.send({ kind: 'More', taken: BigInt(taken) }, number);
    }
  }
}

test('an upload never goes past its credit by a byte, More given slowly', async () => {
  const AHEAD = 4096;
  const source = randomBytes(50_000);
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ ahead: AHEAD });
    const upload = await peer.expect('Upload');
    assert.equal(upload.message.database, 'shop');
    assert.equal(upload.transaction, 0);
    let stalls = 0;
    // The client is to stop within a piece of its credit, and is given room only once it has.
    const got = await receive(
      peer,
      upload.request,
      AHEAD,
      () => null,
      (taken, sent) => {
        if (sent + 1024 > taken + AHEAD) {
          stalls += 1;
        }
      },
    );
    assert.ok(stalls >= 5, `the client stopped at its credit ${stalls} times`);
    assert.ok(got.equals(source));
    peer.send({ kind: 'Uploaded', length: BigInt(got.length) }, upload.request);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const slow = Readable.from(
    (async function* () {
      for (let at = 0; at < source.length; at += 3000) {
        yield source.subarray(at, at + 3000);
      }
    })(),
  );
  // The server gives More slowly: a timer stands in for its slowness.
  const upload = await conn.upload('shop', slow);
  assert.equal(upload.length, source.length);
  assert.equal(upload.database, 'shop');
  await upload.discard();
  assert.equal(upload.discarded, true);
  await conn.close();
  await server.done();
});

test("a Welcome's short longest upload refuses a longer one before a byte goes, and a stream as it passes it", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ upload: 1000n, ahead: 4096 });
    // The Uint8Array sends nothing; the stream sends its Upload and what is within the longest.
    const upload = await peer.expect('Upload');
    let sent = 0;
    for (;;) {
      const frame = await peer.next();
      if (frame.message.kind === 'Data') {
        sent += frame.message.bytes.length;
        continue;
      }
      assert.equal(frame.message.kind, 'Discard');
      if (frame.message.kind === 'Discard') {
        assert.equal(frame.message.of, upload.request);
      }
      peer.ok(frame);
      peer.error(upload, 500, 'the statement was cancelled');
      break;
    }
    assert.ok(sent <= 1000, `${sent} bytes sent`);
    await peer.rest();
  });
  const conn = await connect(server.options);
  await assert.rejects(conn.upload('shop', new Uint8Array(1001)), RangeError);
  await assert.rejects(conn.upload('shop', new Blob([new Uint8Array(1500)])), RangeError);
  const stream = Readable.from([Buffer.alloc(600), Buffer.alloc(600)]);
  await assert.rejects(conn.upload('shop', stream), RangeError);
  await conn.close();
  await server.done();
});

test('an Upload refused with retry before its first More is sent again from the bytes kept', async () => {
  const AHEAD = 4096;
  const source = randomBytes(20_000);
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ ahead: AHEAD });
    const first = await peer.expect('Upload');
    // Its first pieces come; the server refuses it, as one with no room for a transaction does.
    const data = await peer.expect('Data');
    assert.equal(data.request, first.request);
    peer.error(first, 505, 'the server has no room for another transaction now', { retry: true });
    // What the client sent of it meanwhile is passed over, as the server does.
    let second = await peer.next();
    while (second.message.kind !== 'Upload') {
      assert.equal(second.request, first.request);
      second = await peer.next();
    }
    assert.notEqual(second.request, first.request);
    const got = await receive(peer, second.request, AHEAD, (_taken, sent) => sent);
    assert.ok(got.equals(source), `${got.length} bytes, ${source.length} sent`);
    peer.send({ kind: 'Uploaded', length: BigInt(got.length) }, second.request);
    await peer.rest();
  });
  const conn = await connect(server.options);
  // A source that can be read once.
  let read = 0;
  const once = (async function* () {
    for (let at = 0; at < source.length; at += 1000) {
      read += 1;
      yield source.subarray(at, at + 1000);
    }
  })();
  const upload = await conn.upload('shop', once);
  assert.equal(upload.length, source.length);
  assert.equal(read, 20);
  await conn.close();
  await server.done();
});

test('an upload past its first More is not sent again', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ ahead: 4096 });
    const upload = await peer.expect('Upload');
    await peer.expect('Data');
    peer.send({ kind: 'More', taken: 1024n }, upload.request);
    peer.error(upload, 600, 'unavailable', { retry: true });
    await peer.rest();
  });
  const conn = await connect(server.options);
  await assert.rejects(conn.upload('shop', Readable.from([randomBytes(10_000)])), (err: unknown) => err instanceof DbError && err.code === 'Unavailable');
  await conn.close();
  await server.done();
});

test('an upload is a parameter only on its own connection and database', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const upload = await peer.expect('Upload');
    await receive(peer, upload.request, 1 << 20, (_t, sent) => sent);
    peer.send({ kind: 'Uploaded', length: 3n }, upload.request);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const upload = await conn.upload('shop', new Uint8Array([1, 2, 3]));
  const other = conn.begin('other');
  await assert.rejects(other.execute('INSERT INTO f VALUES (?)', [upload]), TypeError);
  await upload.discard();
  const tx = conn.begin('shop');
  await assert.rejects(tx.execute('INSERT INTO f VALUES (?)', [upload]), TypeError);
  conn.destroy();
  await server.done();
});

test("a source that fails stops its upload: the server is told to let go, and the slot is free", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ ahead: 4096 });
    const upload = await peer.expect('Upload');
    await peer.expect('Data');
    // The source fails: the client asks the server to let go of it.
    let discard = await peer.next();
    while (discard.message.kind === 'Data') {
      discard = await peer.next();
    }
    assert.equal(discard.message.kind, 'Discard');
    assert.equal(discard.message.kind === 'Discard' && discard.message.of, upload.request);
    peer.error(upload, 500, 'the upload was let go of');
    peer.ok(discard);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const failing = (async function* () {
    yield randomBytes(1000);
    throw new Error('the disk went away');
  })();
  await assert.rejects(conn.upload('shop', failing), /the disk went away/);
  assert.equal(conn.state.uploads, 0);
  const start = Date.now();
  await conn.close();
  assert.ok(Date.now() - start < 3_000);
  await server.done();
});

test('a fifth upload waits until one of the four at once ends', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const uploads: number[] = [];
    while (uploads.length < 4) {
      const frame = await peer.next();
      if (frame.message.kind === 'Upload') {
        uploads.push(frame.request);
      }
    }
    // Their Data and Finish come; no fifth Upload.
    for (;;) {
      const frame = await peer.maybe(300);
      if (frame === null) {
        break;
      }
      assert.notEqual(frame.message.kind, 'Upload');
    }
    peer.send({ kind: 'Uploaded', length: 3n }, uploads[0]!);
    const fifth = await peer.expect('Upload');
    await peer.expect('Data');
    await peer.expect('Finish');
    for (const number of [...uploads.slice(1), fifth.request]) {
      peer.send({ kind: 'Uploaded', length: 3n }, number);
    }
    await peer.rest();
  });
  const conn = await connect(server.options);
  const all = Array.from({ length: 5 }, () => conn.upload('shop', new Uint8Array([1, 2, 3])));
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(conn.state.uploads, 4);
  const uploads = await Promise.all(all);
  assert.equal(uploads.length, 5);
  conn.destroy();
  await server.done();
});

test("past Welcome's uploads at once, the next sends nothing until one has ended", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake({ uploads: 1 });
    const first = await peer.expect('Upload');
    await peer.expect('Data');
    await peer.expect('Finish');
    assert.equal(await peer.maybe(300), null);
    peer.send({ kind: 'Uploaded', length: 3n }, first.request);
    const second = await peer.expect('Upload');
    await peer.expect('Data');
    await peer.expect('Finish');
    peer.send({ kind: 'Uploaded', length: 3n }, second.request);
    await peer.rest();
  });
  const conn = await connect(server.options);
  const uploads = await Promise.all([1, 2].map(() => conn.upload('shop', new Uint8Array([1, 2, 3]))));
  assert.equal(uploads.length, 2);
  conn.destroy();
  await server.done();
});

test("an upload of another connection is refused before anything is sent", async () => {
  const server = await Scripted.start(async (peer, index) => {
    await peer.handshake();
    if (index === 0) {
      const upload = await peer.expect('Upload');
      await receive(peer, upload.request, 1 << 20, (_t, sent) => sent);
      peer.send({ kind: 'Uploaded', length: 3n }, upload.request);
    } else {
      const begin = await peer.expect('Begin');
      peer.send({ kind: 'Began' }, begin.request, begin.transaction);
      // The statement is not sent.
      const rollback = await peer.expect('Rollback');
      peer.ok(rollback);
    }
    await peer.rest();
  });
  const one = await connect(server.options);
  const two = await connect(server.options);
  const upload = await one.upload('shop', new Uint8Array([1, 2, 3]));
  const tx = two.begin('shop');
  await assert.rejects(tx.execute('INSERT INTO f VALUES (?)', [upload]), /another connection/);
  await assert.rejects(two.run('shop', 'INSERT INTO f VALUES (?)', [upload]), /another connection/);
  await tx.rollback();
  one.destroy();
  two.destroy();
  await server.done();
});
