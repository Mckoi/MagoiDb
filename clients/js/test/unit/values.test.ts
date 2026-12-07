/** Values both ways, at their edges. */

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { DbError, ProtocolError, utf16Offset } from '../../src/errors.js';
import { FrameReader, MAX_VALUES } from '../../src/protocol/frames.js';
import { batch, decodeAnswer, execute } from '../../src/protocol/messages.js';
import { integer, real } from '../../src/protocol/values.js';
import { decodeRequests, encodeAnswer } from '../support/server-codec.js';
import type { V } from '../support/server-codec.js';

const SAFE = Number.MAX_SAFE_INTEGER;
const I64_MAX = (1n << 63n) - 1n;
const I64_MIN = -(1n << 63n);

/** How the library sends `value`, as the tests' codec reads it. */
function sent(value: unknown): V {
  const frames = decodeRequests(execute({ sql: 'SELECT ?', positional: [value] }));
  const message = frames[0]!.message;
  assert.equal(message.kind, 'Execute');
  return message.kind === 'Execute' ? message.statement.positional[0]! : null;
}

/** How the library reads `values`, sent as a row. */
function readRow(values: V[], integers: 'number' | 'bigint' = 'number') {
  const reader = new FrameReader();
  reader.push(encodeAnswer({ kind: 'Rows', rows: [values] }, 1, 1));
  const answer = decodeAnswer(reader.next()!, { integers });
  assert.equal(answer.kind, 'Rows');
  return answer.kind === 'Rows' ? answer : assert.fail();
}

test('each type is sent with its tag', () => {
  assert.deepEqual(sent(null), null);
  assert.deepEqual(sent(true), true);
  assert.deepEqual(sent(false), false);
  assert.deepEqual(sent('é𝄞'), 'é𝄞');
  assert.deepEqual(sent(Buffer.from([1, 2])), Buffer.from([1, 2]));
  assert.deepEqual(sent(new Uint8Array([3])), Buffer.from([3]));
  assert.deepEqual(sent(7), { int: 7n });
  assert.deepEqual(sent(7n), { int: 7n });
  assert.deepEqual(sent(1.5), { real: 1.5 });
  assert.deepEqual(sent(real(1)), { real: 1 });
  assert.deepEqual(sent(integer(5)), { int: 5n });
  assert.deepEqual(sent(integer(-5n)), { int: -5n });
});

test('a number is an INTEGER where it is integral, and refused past 2^53 - 1', () => {
  assert.deepEqual(sent(SAFE), { int: BigInt(SAFE) });
  assert.deepEqual(sent(-SAFE), { int: -BigInt(SAFE) });
  assert.throws(() => sent(SAFE + 1), RangeError);
  assert.throws(() => sent(-SAFE - 1), RangeError);
  assert.throws(() => sent(1e300), RangeError);
  assert.throws(() => integer(SAFE + 1), RangeError);
  assert.throws(() => integer(1.5), RangeError);
  assert.deepEqual(sent(real(SAFE + 1)), { real: SAFE + 1 });
  // -0 is the INTEGER 0; the REAL is said outright.
  assert.deepEqual(sent(-0), { int: 0n });
  const negativeZero = sent(real(-0)) as { real: number };
  assert.ok(Object.is(negativeZero.real, -0));
  for (const n of [NaN, Infinity, -Infinity]) {
    const r = sent(n) as { real: number };
    assert.ok(Object.is(r.real, n), String(n));
  }
});

test("the i64's edges as bigints are sent, and one past them refused", () => {
  assert.deepEqual(sent(I64_MAX), { int: I64_MAX });
  assert.deepEqual(sent(I64_MIN), { int: I64_MIN });
  assert.throws(() => sent(I64_MAX + 1n), RangeError);
  assert.throws(() => sent(I64_MIN - 1n), RangeError);
  assert.throws(() => integer(I64_MAX + 1n), RangeError);
});

test('what has no SQL type is refused before anything is sent', () => {
  assert.throws(() => sent(undefined), TypeError);
  assert.throws(() => sent({}), TypeError);
  assert.throws(() => sent(Symbol('x')), TypeError);
  assert.throws(() => sent(() => 1), TypeError);
  assert.throws(() => sent(new Date()), TypeError);
});

test('a string with a lone surrogate is refused, not sent as U+FFFD', () => {
  for (const text of ['\ud800', 'a\udc00b', 'x\ud83d']) {
    assert.throws(() => sent(text), TypeError, JSON.stringify(text));
    assert.throws(() => execute({ sql: `SELECT '${text}'` }), TypeError);
  }
  assert.deepEqual(sent('😀'), '😀');
});

test('INTEGERs are read as numbers within 2^53 - 1, and as bigints on request', () => {
  const edges: V[] = [{ int: BigInt(SAFE) }, { int: -BigInt(SAFE) }, { int: 0n }];
  assert.deepEqual(readRow(edges).rows, [[SAFE, -SAFE, 0]]);
  assert.equal(readRow(edges).outOfRange, null);
  for (const past of [BigInt(SAFE) + 1n, -BigInt(SAFE) - 1n, I64_MAX, I64_MIN, 1n << 53n, -(1n << 53n)]) {
    const read = readRow([{ int: 1n }, { int: past }]);
    assert.deepEqual(read.outOfRange, { row: 0, column: 1, value: past }, String(past));
  }
  assert.deepEqual(readRow([{ int: I64_MAX }, { int: I64_MIN }, { int: -1n }], 'bigint').rows, [[I64_MAX, I64_MIN, -1n]]);
});

test('REALs, text, blobs and booleans are read as sent', () => {
  const row = readRow([{ real: -0 }, { real: NaN }, { real: Infinity }, { real: 1 }, '', 'é𝄞﻿', Buffer.alloc(0), true]).rows[0]!;
  assert.ok(Object.is(row[0], -0));
  assert.ok(Number.isNaN(row[1]));
  assert.equal(row[2], Infinity);
  assert.equal(row[3], 1);
  assert.equal(row[4], '');
  // A byte order mark is kept: it is text.
  assert.equal(row[5], 'é𝄞﻿');
  assert.deepEqual(row[6], Buffer.alloc(0));
  assert.equal(row[7], true);
});

test('bytes from the server that are not UTF-8 are refused', () => {
  for (const bad of [[0xff], [0xc3], [0xed, 0xa0, 0x80], [0xc0, 0xaf]]) {
    const frame = encodeAnswer({ kind: 'Rows', rows: [['xx']] }, 1, 1);
    const text = Buffer.from(bad);
    const at = frame.indexOf('xx');
    const changed = Buffer.concat([frame.subarray(0, at - 4), Buffer.alloc(4), text]);
    changed.writeUInt32LE(text.length, at - 4);
    changed.writeUInt32LE(changed.length - 4, 0);
    const reader = new FrameReader();
    reader.push(changed);
    assert.throws(() => decodeAnswer(reader.next()!), ProtocolError, Buffer.from(bad).toString('hex'));
  }
});

test('spans in bytes are given in UTF-16 units of the statement', () => {
  const sql = "SELECT 'é𝄞' + x";
  const x = sql.indexOf('x');
  const bytes = Buffer.byteLength(sql.slice(0, x));
  assert.equal(bytes, x + 1 + 2);
  const err = new DbError(
    { code: 314, ended: false, retry: false, text: 'no column', span: [bytes, bytes + 1], details: [] },
    { statement: sql },
  );
  assert.deepEqual(err.span, [x, x + 1]);
  assert.deepEqual(err.byteSpan, [bytes, bytes + 1]);
  assert.equal(sql.slice(...err.span!), 'x');
  for (let i = 0; i <= sql.length; i++) {
    if (i > 0 && sql.charCodeAt(i - 1) >= 0xd800 && sql.charCodeAt(i - 1) <= 0xdbff) {
      continue;
    }
    assert.equal(utf16Offset(sql, Buffer.byteLength(sql.slice(0, i))), i, `at ${i}`);
  }
  // Past the end, the end.
  assert.equal(utf16Offset(sql, 1000), sql.length);
});

test('a statement that is no string is a TypeError, never a frame', () => {
  for (const sql of [5, undefined, null, { length: -64 }, ['SELECT 1']]) {
    assert.throws(() => execute({ sql: sql as unknown as string }), TypeError, String(sql));
    assert.throws(() => batch([{ execute: { sql: sql as unknown as string } }]), TypeError, String(sql));
  }
});

test('a request of more values than a frame holds is refused, the most taken', () => {
  const most = new Array<null>(MAX_VALUES).fill(null);
  assert.equal(decodeRequests(execute({ sql: 'SELECT 1 FROM t', positional: most })).length, 1);
  assert.throws(() => execute({ sql: 'SELECT 1 FROM t', positional: [...most, null] }), RangeError);
  assert.throws(() => execute({ sql: 'SELECT 1 FROM t', positional: most, named: { a: 1 } }), RangeError);
  // A batch's values are counted across its parts.
  const half = most.slice(0, MAX_VALUES / 2);
  const part = { execute: { sql: 'SELECT 1 FROM t', positional: half } };
  assert.equal(decodeRequests(batch([part, part])).length, 1);
  assert.throws(() => batch([part, part, { execute: { sql: 'SELECT 1 FROM t', positional: [null] } }]), RangeError);
});
