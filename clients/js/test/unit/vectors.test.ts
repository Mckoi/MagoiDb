/**
 * Every line of `server/vectors/`, named here by hand with the message it is. A vector no test
 * names fails, so that a message added to the server fails here until the library has it.
 */

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';

import * as m from '../../src/protocol/messages.js';
import { setNumbers } from '../../src/protocol/frames.js';
import type { Answer } from '../../src/protocol/messages.js';
import { encodeAnswer } from '../support/server-codec.js';
import type { ServerMessage } from '../support/server-codec.js';
import { VECTORS } from '../support/paths.js';

/** The vectors of a file: what each says, and its bytes. */
function vectors(file: string): Map<string, Buffer> {
  const lines = readFileSync(join(VECTORS, file), 'utf8').split(/\r?\n/);
  const found = new Map<string, Buffer>();
  for (let i = 0; i + 1 < lines.length; i++) {
    const said = lines[i]!;
    if (said === '') {
      continue;
    }
    const hex = lines[i + 1]!;
    assert.match(hex, /^[0-9a-f]+$/, `the bytes of ${said}`);
    found.set(said, Buffer.from(hex, 'hex'));
    i++;
  }
  return found;
}

function numbered(frame: Buffer, request: number, transaction: number): Buffer {
  setNumbers(frame, request, transaction);
  return frame;
}

const upload7 = (value: object) => ((value as { upload?: number }).upload === 7 ? 7 : undefined);

const CLIENT: Record<string, () => Buffer> = {
  'Hello: version 1, client "test"; request 1, transaction 0': () => numbered(m.hello('test'), 1, 0),
  'Login: profile "ann", password "secret"; request 2, transaction 0': () => numbered(m.login('ann', 'secret'), 2, 0),
  'Ping; request 3, transaction 0': () => numbered(m.ping(), 3, 0),
  'Begin: database "shop"; request 4, transaction 1': () => numbered(m.begin('shop'), 4, 1),
  'Execute: "SELECT ?, :a", references, window 65536, 5000 ms, the parameters NULL, INTEGER -2, REAL 1.5, TEXT "é", BLOB 00ff, FALSE, TRUE, and :a INTEGER 2^63-1; request 5, transaction 1':
    () =>
      numbered(
        m.execute({
          sql: 'SELECT ?, :a',
          references: true,
          window: 65536,
          timeoutMs: 5000,
          positional: [null, -2, 1.5, 'é', Buffer.from([0, 0xff]), false, true],
          named: { a: (1n << 63n) - 1n },
        }),
        5,
        1,
      ),
  'Execute: "INSERT INTO files VALUES (?)", the upload of request 7; request 6, transaction 1': () =>
    numbered(m.execute({ sql: 'INSERT INTO files VALUES (?)', positional: [{ upload: 7 }] }, upload7), 6, 1),
  'Fetch: of request 5, window 1024; request 8, transaction 1': () => numbered(m.fetch(5, 1024), 8, 1),
  'Discard: request 5; request 9, transaction 1': () => numbered(m.discard(5), 9, 1),
  'Upload: database "shop"; request 7, transaction 0': () => numbered(m.upload('shop'), 7, 0),
  'Data: 010203; request 7, transaction 0': () => numbered(m.data(Buffer.from([1, 2, 3])), 7, 0),
  'Finish; request 7, transaction 0': () => numbered(m.finish(), 7, 0),
  'Read: reference 3, 1024 bytes from 2^32; request 10, transaction 1': () =>
    numbered(m.read(3n, 2 ** 32, 1024), 10, 1),
  'Commit; request 11, transaction 1': () => numbered(m.commit(false), 11, 1),
  'Commit: only if no statement failed; request 12, transaction 1': () => numbered(m.commit(true), 12, 1),
  'Rollback; request 13, transaction 1': () => numbered(m.rollback(), 13, 1),
  'Resume; request 14, transaction 1': () => numbered(m.resume(), 14, 1),
  'Batch: Begin "shop", Execute an UPDATE with INTEGER 7, Commit; request 15, transaction 2': () =>
    numbered(
      m.batch([
        { begin: 'shop' },
        { execute: { sql: 'UPDATE stock SET n = n - 1 WHERE id = ?', positional: [7] } },
        { commit: false },
      ]),
      15,
      2,
    ),
  'Batch: Rollback; request 16, transaction 2': () => numbered(m.batch([{ rollback: true }]), 16, 2),
  'Cancel: request 15; request 0, transaction 0': () => m.cancel(15),
  'CreateDatabase: "shop"; request 17, transaction 0': () => numbered(m.createDatabase('shop'), 17, 0),
  'PutProfile: "bob", password "secret", an administrator, enabled; request 18, transaction 0': () =>
    numbered(m.putProfile('bob', 'secret', true, true), 18, 0),
  'PutProfile: "bob", the password kept, no administrator, disabled; request 19, transaction 0': () =>
    numbered(m.putProfile('bob', undefined, false, false), 19, 0),
  'DropProfile: "bob"; request 20, transaction 0': () => numbered(m.dropProfile('bob'), 20, 0),
  'ListProfiles; request 21, transaction 0': () => numbered(m.listProfiles(), 21, 0),
  'Stop; request 22, transaction 0': () => numbered(m.stop(), 22, 0),
};

interface ServerVector {
  request: number;
  transaction: number;
  /** As the library reads it. */
  read: Answer;
  /** As the tests' codec writes it. */
  written: ServerMessage;
}

const MiB = 1 << 20;
const ALL_ONES = (1n << 64n) - 1n;
const blob = () => Buffer.from([0, 0xff]);

const SERVER: Record<string, ServerVector> = {
  'Welcome: version 1, frames of 64 MiB, 32 transactions, 64 requests waiting, results of 64 MiB, uploads 1 MiB ahead and of any length, 4 uploads at once, 64 transactions on the server, 64 MiB of requests waiting, idle transactions 5 minutes and connections 10; request 1, transaction 0':
    {
      request: 1,
      transaction: 0,
      read: {
        kind: 'Welcome',
        welcome: {
          version: 1,
          frame: 64 * MiB,
          transactions: 32,
          requests: 64,
          results: 64 * MiB,
          ahead: MiB,
          upload: Infinity,
          uploads: 4,
          serverTransactions: 64,
          requestBytes: 64 * MiB,
          idleTransaction: 300_000,
          idleConnection: 600_000,
        },
      },
      written: {
        kind: 'Welcome',
        version: 1,
        frame: 64 * MiB,
        transactions: 32,
        requests: 64,
        results: BigInt(64 * MiB),
        ahead: MiB,
        upload: ALL_ONES,
        uploads: 4,
        serverTransactions: 64,
        requestBytes: BigInt(64 * MiB),
        idleTransaction: 300_000,
        idleConnection: 600_000,
      },
    },
  'Ok; request 2, transaction 0': { request: 2, transaction: 0, read: { kind: 'Ok' }, written: { kind: 'Ok' } },
  'Began; request 4, transaction 1': { request: 4, transaction: 1, read: { kind: 'Began' }, written: { kind: 'Began' } },
  'Columns: a of no type, b INTEGER, c REAL, d TEXT, e BLOB, f BOOLEAN; request 5, transaction 1': {
    request: 5,
    transaction: 1,
    read: {
      kind: 'Columns',
      columns: [
        { name: 'a', type: null },
        { name: 'b', type: 'INTEGER' },
        { name: 'c', type: 'REAL' },
        { name: 'd', type: 'TEXT' },
        { name: 'e', type: 'BLOB' },
        { name: 'f', type: 'BOOLEAN' },
      ],
    },
    written: {
      kind: 'Columns',
      columns: [
        ['a', 0],
        ['b', 1],
        ['c', 2],
        ['d', 3],
        ['e', 4],
        ['f', 5],
      ],
    },
  },
  'Rows: two of seven values: NULL, INTEGER -2, REAL 1.5, TEXT "é", BLOB 00ff (in the second, reference 3 to 4 GiB), FALSE, TRUE; request 5, transaction 1':
    {
      request: 5,
      transaction: 1,
      read: {
        kind: 'Rows',
        rows: [
          [null, -2, 1.5, 'é', blob(), false, true],
          [null, -2, 1.5, 'é', { id: 3n, length: 4 * 1024 * MiB }, false, true],
        ],
        outOfRange: null,
      },
      written: {
        kind: 'Rows',
        rows: [
          [null, { int: -2n }, { real: 1.5 }, 'é', blob(), false, true],
          [null, { int: -2n }, { real: 1.5 }, 'é', { ref: 3n, len: 4n << 30n }, false, true],
        ],
      },
    },
  'Done: 0 rows changed; request 5, transaction 1': {
    request: 5,
    transaction: 1,
    read: { kind: 'Done', changed: 0 },
    written: { kind: 'Done', changed: 0n },
  },
  'Paused; request 5, transaction 1': { request: 5, transaction: 1, read: { kind: 'Paused' }, written: { kind: 'Paused' } },
  'More: 1 MiB taken; request 7, transaction 0': {
    request: 7,
    transaction: 0,
    read: { kind: 'More', taken: MiB },
    written: { kind: 'More', taken: BigInt(MiB) },
  },
  'Uploaded: 4 GiB; request 7, transaction 0': {
    request: 7,
    transaction: 0,
    read: { kind: 'Uploaded', length: 4 * 1024 * MiB },
    written: { kind: 'Uploaded', length: 4n << 30n },
  },
  'Data: 010203; request 10, transaction 1': {
    request: 10,
    transaction: 1,
    read: { kind: 'Data', bytes: Buffer.from([1, 2, 3]) },
    written: { kind: 'Data', bytes: Buffer.from([1, 2, 3]) },
  },
  'Committed: at 12; request 11, transaction 1': {
    request: 11,
    transaction: 1,
    read: { kind: 'Committed', index: 12n },
    written: { kind: 'Committed', index: 12n },
  },
  'Profiles: ann, an administrator, and bob, disabled; request 21, transaction 0': {
    request: 21,
    transaction: 0,
    read: {
      kind: 'Profiles',
      profiles: [
        { name: 'ann', admin: true, enabled: true },
        { name: 'bob', admin: false, enabled: false },
      ],
    },
    written: {
      kind: 'Profiles',
      profiles: [
        ['ann', true, true],
        ['bob', false, false],
      ],
    },
  },
  'Error: NoColumn, its span bytes 7 to 8; request 5, transaction 1': {
    request: 5,
    transaction: 1,
    read: {
      kind: 'Error',
      failure: {
        code: 314,
        ended: false,
        retry: false,
        text: 'no column "x" at byte 7',
        span: [7, 8],
        details: [],
      },
    },
    written: { kind: 'Error', failure: { code: 314, text: 'no column "x" at byte 7', span: [7, 8] } },
  },
  'Error: Conflict on the table stock, ended, retry; request 11, transaction 1': {
    request: 11,
    transaction: 1,
    read: {
      kind: 'Error',
      failure: {
        code: 400,
        ended: true,
        retry: true,
        text: 'another commit came first',
        span: null,
        details: [['table', 'stock']],
      },
    },
    written: {
      kind: 'Error',
      failure: { code: 400, ended: true, retry: true, text: 'another commit came first', details: [['table', 'stock']] },
    },
  },
  'Ended: Idle; request 0, transaction 1': {
    request: 0,
    transaction: 1,
    read: {
      kind: 'Ended',
      failure: { code: 508, ended: true, retry: false, text: 'no request for 5 minutes', span: null, details: [] },
    },
    written: { kind: 'Ended', failure: { code: 508, ended: true, text: 'no request for 5 minutes' } },
  },
  'Goodbye: Closing; request 0, transaction 0': {
    request: 0,
    transaction: 0,
    read: {
      kind: 'Goodbye',
      failure: { code: 504, ended: false, retry: false, text: 'the server is stopping', span: null, details: [] },
    },
    written: { kind: 'Goodbye', failure: { code: 504, text: 'the server is stopping' } },
  },
};

test("every vector of the client's is named here, and each name is a vector", () => {
  const found = vectors('client.txt');
  assert.deepEqual([...found.keys()].filter((said) => !(said in CLIENT)), [], 'vectors no test names');
  assert.deepEqual(Object.keys(CLIENT).filter((said) => !found.has(said)), [], 'names of no vector');
});

test("the client's messages are encoded as the vectors have them", () => {
  for (const [said, bytes] of vectors('client.txt')) {
    const made = CLIENT[said]!();
    assert.equal(made.toString('hex'), bytes.toString('hex'), said);
  }
});

test("every vector of the server's is named here, and each name is a vector", () => {
  const found = vectors('server.txt');
  assert.deepEqual([...found.keys()].filter((said) => !(said in SERVER)), [], 'vectors no test names');
  assert.deepEqual(Object.keys(SERVER).filter((said) => !found.has(said)), [], 'names of no vector');
});

test("the server's messages are decoded as the vectors say, and encoded again alike", async () => {
  const { FrameReader } = await import('../../src/protocol/frames.js');
  for (const [said, bytes] of vectors('server.txt')) {
    const vector = SERVER[said]!;
    const reader = new FrameReader();
    reader.push(bytes);
    const raw = reader.next();
    assert.ok(raw !== null, said);
    assert.equal(reader.buffered, 0, said);
    assert.equal(raw.request, vector.request, said);
    assert.equal(raw.transaction, vector.transaction, said);
    const read = m.decodeAnswer(raw, {
      integers: 'number',
      references: (id, length) => ({ id, length }),
    });
    assert.deepStrictEqual(read, vector.read, said);
    const written = encodeAnswer(vector.written, vector.request, vector.transaction);
    assert.equal(written.toString('hex'), bytes.toString('hex'), said);
  }
});
