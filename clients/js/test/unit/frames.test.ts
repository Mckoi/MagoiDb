/** Frames cut out of what comes however it is cut, and what is no frame refused. */

import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { test } from 'node:test';

import { FrameReader, HEADER, MAX_FRAME } from '../../src/protocol/frames.js';
import { decodeAnswer } from '../../src/protocol/messages.js';
import { ProtocolError } from '../../src/errors.js';
import { encodeAnswer } from '../support/server-codec.js';
import type { ServerMessage } from '../support/server-codec.js';

/** A random number below `n`, from a seed, so that a failure can be run again. */
function random(seed: number): (n: number) => number {
  let s = seed >>> 0 || 1;
  return (n) => {
    s ^= s << 13;
    s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5;
    s >>>= 0;
    return s % n;
  };
}

const MESSAGES: ServerMessage[] = [
  { kind: 'Ok' },
  { kind: 'Began' },
  { kind: 'Columns', columns: [['a', 1], ['b', 3]] },
  { kind: 'Rows', rows: [[{ int: 1n }, 'one'], [{ int: 2n }, 'twö']] },
  { kind: 'Done', changed: 2n },
  { kind: 'Data', bytes: randomBytes(70_000) },
  { kind: 'Committed', index: 99n },
  { kind: 'Error', failure: { code: 400, ended: true, retry: true, text: 'conflict' } },
];

function stream(): { bytes: Buffer; frames: number } {
  const parts = MESSAGES.map((message, i) => encodeAnswer(message, i + 1, 7));
  return { bytes: Buffer.concat(parts), frames: parts.length };
}

function readAll(reader: FrameReader, into: unknown[]): void {
  for (let raw = reader.next(); raw !== null; raw = reader.next()) {
    into.push(decodeAnswer(raw));
  }
}

test('frames given a byte at a time are the frames sent', () => {
  const { bytes, frames } = stream();
  const reader = new FrameReader();
  const read: unknown[] = [];
  for (let i = 0; i < bytes.length; i++) {
    reader.push(bytes.subarray(i, i + 1));
    readAll(reader, read);
  }
  assert.equal(read.length, frames);
  assert.equal(reader.buffered, 0);
});

test('frames given in random cuts are the frames sent', () => {
  const { bytes, frames } = stream();
  const whole: unknown[] = [];
  const once = new FrameReader();
  once.push(bytes);
  readAll(once, whole);
  for (let seed = 1; seed <= 200; seed++) {
    const next = random(seed);
    const reader = new FrameReader();
    const read: unknown[] = [];
    for (let at = 0; at < bytes.length; ) {
      const len = 1 + next(seed % 2 === 0 ? 40 : 20_000);
      reader.push(bytes.subarray(at, at + len));
      at += len;
      readAll(reader, read);
    }
    assert.equal(read.length, frames, `seed ${seed}`);
    assert.deepStrictEqual(read, whole, `seed ${seed}`);
  }
});

test('every frame cut at each byte waits for the rest, and is then whole', () => {
  for (const message of MESSAGES.filter((m) => m.kind !== 'Data')) {
    const frame = encodeAnswer(message, 3, 4);
    for (let cut = 0; cut <= frame.length; cut++) {
      const reader = new FrameReader();
      reader.push(frame.subarray(0, cut));
      if (cut < frame.length) {
        assert.equal(reader.next(), null, `${message.kind} cut at ${cut}`);
      }
      reader.push(frame.subarray(cut));
      const raw = reader.next();
      assert.ok(raw !== null, `${message.kind} cut at ${cut}`);
      assert.equal(raw.request, 3);
      assert.equal(raw.transaction, 4);
      decodeAnswer(raw);
    }
  }
});

test('a length below the header or past the longest frame is refused as soon as it comes', () => {
  for (const len of [0, 1, HEADER - 1, MAX_FRAME + 1, 0xffff_ffff]) {
    const reader = new FrameReader();
    const head = Buffer.alloc(4);
    head.writeUInt32LE(len >>> 0);
    reader.push(head);
    assert.throws(() => reader.next(), ProtocolError, `length ${len}`);
  }
  const early = new FrameReader();
  const head = Buffer.alloc(4);
  head.writeUInt32LE(5000);
  early.push(head);
  assert.throws(() => early.next(4096), ProtocolError);
  // The longest itself is waited for.
  const longest = new FrameReader();
  head.writeUInt32LE(MAX_FRAME);
  longest.push(head);
  assert.equal(longest.next(), null);
});

test('random bytes are a ProtocolError or frames, never a crash or a buffer they do not bear out', () => {
  for (let seed = 1; seed <= 2000; seed++) {
    const next = random(seed);
    const bytes = randomBytes(5 + next(300));
    // Short lengths, so that frames come whole often.
    if (seed % 2 === 0) {
      bytes.writeUInt32LE(HEADER + next(200), 0);
      bytes[4] = 128 + next(16);
    }
    const reader = new FrameReader();
    reader.push(bytes);
    assert.ok(reader.buffered <= bytes.length);
    try {
      for (let raw = reader.next(); raw !== null; raw = reader.next()) {
        try {
          decodeAnswer(raw, { integers: 'number', references: () => null });
        } catch (err) {
          assert.ok(err instanceof ProtocolError, `seed ${seed}: ${String(err)}`);
        }
      }
    } catch (err) {
      assert.ok(err instanceof ProtocolError, `seed ${seed}: ${String(err)}`);
    }
  }
});

test('a count past what the bytes could hold is refused before anything is made for it', () => {
  const rows = Buffer.alloc(13 + 8);
  rows.writeUInt32LE(9 + 8, 0);
  rows[4] = 132;
  rows.writeUInt32LE(0xffff_ffff, 13);
  rows.writeUInt32LE(0xffff_ffff, 17);
  const reader = new FrameReader();
  reader.push(rows);
  const raw = reader.next()!;
  assert.throws(() => decodeAnswer(raw), ProtocolError);
  const columns = Buffer.alloc(13 + 4);
  columns.writeUInt32LE(9 + 4, 0);
  columns[4] = 131;
  columns.writeUInt32LE(0xffff_ffff, 13);
  reader.push(columns);
  assert.throws(() => decodeAnswer(reader.next()!), ProtocolError);
});

test('bytes after the end of a message are refused, as a cut one is', () => {
  const done = encodeAnswer({ kind: 'Done', changed: 1n }, 1, 1);
  const longer = Buffer.concat([done, Buffer.from([0])]);
  longer.writeUInt32LE(done.length - 4 + 1, 0);
  const reader = new FrameReader();
  reader.push(longer);
  assert.throws(() => decodeAnswer(reader.next()!), ProtocolError);
  const shorter = Buffer.from(done.subarray(0, done.length - 1));
  shorter.writeUInt32LE(done.length - 4 - 1, 0);
  reader.push(shorter);
  assert.throws(() => decodeAnswer(reader.next()!), ProtocolError);
});
