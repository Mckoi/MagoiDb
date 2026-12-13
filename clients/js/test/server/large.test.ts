/** Large values against `magoidb-server`: uploaded from a stream, read back by reference. */

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { Readable } from 'node:stream';
import { after, before, test } from 'node:test';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';

import { DbError, Reference } from '../../src/index.js';
import type { Connection } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;
let conn: Connection;

const MiB = 1 << 20;

before(async () => {
  server = await DbServer.start({ name: 'large' });
  await server.createDatabase('shop');
  conn = await server.connect();
  await conn.run('shop', 'CREATE TABLE files (name TEXT PRIMARY KEY, data BLOB)');
});

after(async () => {
  await conn?.close();
  await server?.stop();
});

/** `mib` MiB of bytes made as they are read, never held whole. */
function* made(mib: number): Generator<Buffer> {
  let state = 12345;
  for (let i = 0; i < mib; i++) {
    const piece = Buffer.allocUnsafe(MiB);
    for (let at = 0; at < MiB; at += 4) {
      state = (state * 1103515245 + 12345) >>> 0;
      piece.writeUInt32LE(state, at);
    }
    yield piece;
  }
}

setFlagsFromString('--expose-gc');
const gc = runInNewContext('gc') as () => void;

/** What the process holds, its garbage collected first. */
function memory(): number {
  gc();
  const usage = process.memoryUsage();
  return usage.heapUsed + usage.arrayBuffers;
}

test('64 MiB uploaded from a stream and read back by reference, the memory looked at', async (t) => {
  const base = memory();
  let most = base;
  const sampler = setInterval(() => {
    most = Math.max(most, memory());
  }, 20);
  // Stopped where the reading ends, or with the test if it fails before.
  t.after(() => clearInterval(sampler));
  const hash = createHash('sha256');
  const source = Readable.from(
    (function* () {
      for (const piece of made(64)) {
        hash.update(piece);
        yield piece;
      }
    })(),
  );
  const upload = await conn.upload('shop', source);
  assert.equal(upload.length, 64 * MiB);
  await conn.transaction('shop', (tx) => tx.execute('INSERT INTO files VALUES (?, ?)', ['a.iso', upload]));
  const expected = hash.digest('hex');
  const tx = conn.begin('shop');
  const { rows } = await tx.execute('SELECT data FROM files WHERE name = ?', ['a.iso'], { references: true });
  const ref = rows[0]![0];
  assert.ok(ref instanceof Reference);
  assert.equal(ref.length, 64 * MiB);
  const read = createHash('sha256');
  let length = 0;
  for await (const piece of ref.stream()) {
    read.update(piece as Buffer);
    length += (piece as Buffer).length;
  }
  clearInterval(sampler);
  assert.equal(length, 64 * MiB);
  assert.equal(read.digest('hex'), expected);
  // A part of it.
  const part = await ref.read(MiB - 2, 4);
  assert.equal(part.length, 4);
  const ranged: Buffer[] = [];
  for await (const piece of ref.stream({ start: 10, end: 20 })) {
    ranged.push(piece as Buffer);
  }
  assert.equal(Buffer.concat(ranged).length, 10);
  const grew = most - base;
  console.log(`64 MiB up and back: the memory grew by ${(grew / MiB).toFixed(1)} MiB at the most`);
  assert.ok(grew < 40 * MiB, `the memory grew by ${(grew / MiB).toFixed(1)} MiB`);
  await tx.commit();
  await upload.discard();
});

test('an upload fills rows of several transactions, and is run again with a transaction after a conflict', async () => {
  const upload = await conn.upload('shop', Buffer.alloc(300_000, 3));
  await conn.run('shop', 'INSERT INTO files VALUES (?, ?)', ['one', upload]);
  let attempts = 0;
  const other = await server.connect();
  await conn.transaction('shop', async (tx) => {
    attempts += 1;
    await tx.execute('UPDATE files SET data = ? WHERE name = ?', [upload, 'one']);
    if (attempts === 1) {
      await other.run('shop', 'UPDATE files SET data = ? WHERE name = ?', [Buffer.from('x'), 'one']);
    }
  });
  await other.close();
  assert.equal(attempts, 2);
  const { rows } = await conn.run('shop', 'SELECT length(data) FROM files WHERE name = ?', ['one']);
  assert.deepEqual(rows, [[300_000]]);
  await upload.discard();
  // Discarded, it is refused before anything is sent.
  await assert.rejects(conn.run('shop', 'INSERT INTO files VALUES (?, ?)', ['two', upload]), TypeError);
});

test("a reference of a row the transaction has changed since is refused, NoSuch", async () => {
  await conn.run('shop', 'INSERT INTO files VALUES (?, ?)', ['changed', Buffer.alloc(1_000, 9)]);
  const tx = conn.begin('shop');
  const result = await tx.execute('SELECT data FROM files WHERE name = ?', ['changed'], { references: true });
  const ref = result.rows[0]![0] as Reference;
  assert.ok((await ref.read()).equals(Buffer.alloc(1_000, 9)));
  await tx.execute('UPDATE files SET data = ? WHERE name = ?', [Buffer.from('y'), 'changed']);
  await assert.rejects(ref.read(), (err: unknown) => err instanceof DbError && err.code === 'NoSuch');
  await result.discard();
  await tx.rollback();
  await assert.rejects(ref.read(), DbError);
});

test('an upload aborted while it is sent is ended, and its connection goes on', async () => {
  const controller = new AbortController();
  const endless = Readable.from(
    (function* () {
      for (;;) {
        yield Buffer.alloc(MiB);
      }
    })(),
  );
  setTimeout(() => controller.abort(new Error('enough')), 300);
  await assert.rejects(conn.upload('shop', endless, { signal: controller.signal }), /enough/);
  assert.equal(conn.state.uploads, 0);
  assert.deepEqual((await conn.run('shop', 'SELECT count(*) FROM files')).rows[0]!.length, 1);
});

test('an upload whose source fails is ended, and leaves no slot taken nor anything waiting', async () => {
  const failing = Readable.from(
    (function* () {
      for (let i = 0; i < 3; i++) {
        yield Buffer.alloc(MiB, i);
      }
      throw new Error('the disk went away');
    })(),
  );
  await assert.rejects(conn.upload('shop', failing), /the disk went away/);
  assert.equal(conn.state.uploads, 0);
  // The server's answer to the upload and to its Discard come, and nothing waits.
  for (let i = 0; i < 100 && (conn.state.waiting > 0 || conn.state.held > 0); i++) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  assert.equal(conn.state.waiting, 0);
  assert.equal(conn.state.held, 0);
  // Four go at once still, on the same connection.
  const uploads = await Promise.all(Array.from({ length: 4 }, (_, i) => conn.upload('shop', Buffer.alloc(1_000, i))));
  assert.deepEqual(uploads.map((upload) => upload.length), [1_000, 1_000, 1_000, 1_000]);
  await Promise.all(uploads.map((upload) => upload.discard()));
  // And it closes at once.
  const other = await server.connect();
  await assert.rejects(other.upload('shop', Readable.from((function* () { yield Buffer.alloc(10); throw new Error('again'); })())), /again/);
  const start = Date.now();
  await other.close();
  assert.ok(Date.now() - start < 3_000);
});
