/**
 * Values both ways (section 4 of `docs/js-client-plan.md`), and reading a body. No I/O.
 *
 * | SQL | Read as | Sent from |
 * | --- | --- | --- |
 * | NULL | `null` | `null` |
 * | INTEGER | a `number`, or a `bigint` with `integers: 'bigint'` | a `bigint`, a safe integral `number`, `integer(x)` |
 * | REAL | a `number` | a `number` that is not integral, `real(x)` |
 * | TEXT | a `string` | a `string` with no lone surrogate |
 * | BLOB | a `Uint8Array` (a `Buffer`) | a `Uint8Array` |
 * | BOOLEAN | `true`, `false` | `true`, `false` |
 */

import { ProtocolError } from '../errors.js';
import { Writer } from './frames.js';

const I64_MIN = -(1n << 63n);
const I64_MAX = (1n << 63n) - 1n;

/** A number sent as a REAL, integral or not. */
export class Real {
  readonly value: number;

  constructor(value: number) {
    if (typeof value !== 'number') {
      throw new TypeError(`real() takes a number, not ${typeof value}`);
    }
    this.value = value;
  }
}

/** A number sent as an INTEGER. */
export class Integer {
  readonly value: bigint;

  constructor(value: number | bigint) {
    this.value = toI64(value, 'integer()');
  }
}

/** `x` sent as a REAL: `real(1)` is the REAL 1, `real(-0)` the REAL -0. */
export function real(x: number): Real {
  return new Real(x);
}

/** `x` sent as an INTEGER: a `bigint` within the `i64`, or a `number` that is an integer within
 * +/-(2^53 - 1). */
export function integer(x: number | bigint): Integer {
  return new Integer(x);
}

function toI64(value: number | bigint, what: string): bigint {
  if (typeof value === 'bigint') {
    if (value < I64_MIN || value > I64_MAX) {
      throw new RangeError(`${what}: ${value} is past the INTEGER's 64 bits`);
    }
    return value;
  }
  if (typeof value !== 'number') {
    throw new TypeError(`${what} takes a number or a bigint, not ${typeof value}`);
  }
  if (!Number.isInteger(value)) {
    throw new RangeError(`${what}: ${value} is no integer`);
  }
  if (!Number.isSafeInteger(value)) {
    throw new RangeError(
      `${what}: ${value} is past 2^53 - 1, and has lost its last digits already: send a bigint, or real(x)`,
    );
  }
  return BigInt(value);
}

/** What a parameter that is an upload is sent as: its request's number, once checked against the
 * transaction it is sent in. */
export type UploadResolver = (value: object) => number | undefined;

/** The tags of values. */
export const Tag = {
  Null: 0,
  Integer: 1,
  Real: 2,
  Text: 3,
  Blob: 4,
  False: 5,
  True: 6,
  Upload: 7,
  Reference: 8,
} as const;

/** Writes a parameter, or refuses it before anything is sent: `TypeError` for a value of no
 * type, `RangeError` for a number that cannot be sent as it is. */
export function writeParameter(w: Writer, value: unknown, uploads: UploadResolver | undefined, what: string): void {
  switch (typeof value) {
    case 'number':
      if (Number.isInteger(value)) {
        if (!Number.isSafeInteger(value)) {
          throw new RangeError(
            `${what}: ${value} is past 2^53 - 1, and has lost its last digits already: ` +
              'send a bigint, or real(x)',
          );
        }
        w.u8(Tag.Integer);
        // -0 is the INTEGER 0.
        w.i64(BigInt(value));
      } else {
        w.u8(Tag.Real);
        w.f64(value);
      }
      return;
    case 'bigint':
      w.u8(Tag.Integer);
      w.i64(toI64(value, what));
      return;
    case 'string':
      w.u8(Tag.Text);
      // Checked as it is written: a frame refused so is never sent.
      w.text(value, what);
      return;
    case 'boolean':
      w.u8(value ? Tag.True : Tag.False);
      return;
    case 'undefined':
      throw new TypeError(`${what} is undefined: send null for NULL`);
    case 'object': {
      if (value === null) {
        w.u8(Tag.Null);
        return;
      }
      if (value instanceof Uint8Array) {
        w.u8(Tag.Blob);
        w.bytes(value);
        return;
      }
      if (value instanceof Real) {
        w.u8(Tag.Real);
        w.f64(value.value);
        return;
      }
      if (value instanceof Integer) {
        w.u8(Tag.Integer);
        w.i64(value.value);
        return;
      }
      const upload = uploads?.(value);
      if (upload !== undefined) {
        w.u8(Tag.Upload);
        w.u32(upload);
        return;
      }
      throw new TypeError(`${what} is an object of no SQL type`);
    }
    default:
      throw new TypeError(`${what} is a ${typeof value}, of no SQL type`);
  }
}

const decoder = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

/** A body as it is read. Every read past its end, and every text that is not UTF-8, is a
 * `ProtocolError`. */
export class BodyReader {
  readonly body: Buffer;
  at = 0;

  constructor(body: Buffer) {
    this.body = body;
  }

  get left(): number {
    return this.body.length - this.at;
  }

  #need(n: number): void {
    if (this.at + n > this.body.length) {
      throw new ProtocolError('a message cut short');
    }
  }

  u8(): number {
    this.#need(1);
    return this.body[this.at++]!;
  }

  flag(): boolean {
    const b = this.u8();
    if (b > 1) {
      throw new ProtocolError('a flag that is neither 0 nor 1');
    }
    return b === 1;
  }

  u16(): number {
    this.#need(2);
    const n = this.body.readUInt16LE(this.at);
    this.at += 2;
    return n;
  }

  u32(): number {
    this.#need(4);
    const n = this.body.readUInt32LE(this.at);
    this.at += 4;
    return n;
  }

  u64(): bigint {
    this.#need(8);
    const n = this.body.readBigUInt64LE(this.at);
    this.at += 8;
    return n;
  }

  /** A `u64` as a number, refused past 2^53 - 1. */
  u64Number(what: string): number {
    const n = this.u64();
    if (n > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new ProtocolError(`${what} of ${n}, past 2^53 - 1`);
    }
    return Number(n);
  }

  raw(n: number): Buffer {
    this.#need(n);
    const out = this.body.subarray(this.at, this.at + n);
    this.at += n;
    return out;
  }

  /** Bytes, copied out of the frame. */
  bytes(): Buffer {
    const len = this.u32();
    return Buffer.from(this.raw(len));
  }

  text(): string {
    const len = this.u32();
    const raw = this.raw(len);
    try {
      return decoder.decode(raw);
    } catch {
      throw new ProtocolError('a text that is not UTF-8');
    }
  }

  /** A count of items, each of which takes `least` bytes at least: never more than the bytes left
   * could hold. */
  count(least = 1): number {
    const n = this.u32();
    if (n * least > this.left) {
      throw new ProtocolError('more items than the message has bytes');
    }
    return n;
  }

  end(): void {
    if (this.at !== this.body.length) {
      throw new ProtocolError('bytes after the end of a message');
    }
  }
}

/** How a result's INTEGERs are read. */
export type Integers = 'number' | 'bigint';

/** What makes a value given by reference. */
export type ReferenceMaker = (id: bigint, length: number) => unknown;

/** Where an INTEGER past 2^53 - 1 was met in a frame of rows, read as `'number'`. */
export interface OutOfRange {
  row: number;
  column: number;
  value: bigint;
}

/** Reads the rows of a `Rows` message. An INTEGER past 2^53 - 1, read as `'number'`, is given in
 * `outOfRange` (the first of them), and stands as a `bigint` in its row. */
export function readRows(
  from: BodyReader,
  integers: Integers,
  references: ReferenceMaker | undefined,
): { rows: unknown[][]; width: number; outOfRange: OutOfRange | null } {
  const count = from.u32();
  const width = from.u32();
  if (width === 0 && count > 0) {
    throw new ProtocolError('rows of no columns');
  }
  if (count * width > from.left) {
    throw new ProtocolError('more values than the message has bytes');
  }
  const body = from.body;
  const rows: unknown[][] = new Array(count);
  let outOfRange: OutOfRange | null = null;
  for (let r = 0; r < count; r++) {
    const row: unknown[] = new Array(width);
    for (let c = 0; c < width; c++) {
      const tag = from.u8();
      switch (tag) {
        case Tag.Null:
          row[c] = null;
          break;
        case Tag.Integer: {
          if (from.left < 8) {
            throw new ProtocolError('a message cut short');
          }
          if (integers === 'bigint') {
            row[c] = body.readBigInt64LE(from.at);
          } else {
            const low = body.readUInt32LE(from.at);
            const high = body.readInt32LE(from.at + 4);
            const n = high * 0x1_0000_0000 + low;
            if (Number.isSafeInteger(n)) {
              row[c] = n;
            } else {
              const value = body.readBigInt64LE(from.at);
              row[c] = value;
              outOfRange ??= { row: r, column: c, value };
            }
          }
          from.at += 8;
          break;
        }
        case Tag.Real:
          if (from.left < 8) {
            throw new ProtocolError('a message cut short');
          }
          row[c] = body.readDoubleLE(from.at);
          from.at += 8;
          break;
        case Tag.Text:
          row[c] = from.text();
          break;
        case Tag.Blob:
          row[c] = from.bytes();
          break;
        case Tag.False:
          row[c] = false;
          break;
        case Tag.True:
          row[c] = true;
          break;
        case Tag.Reference: {
          const id = from.u64();
          const length = from.u64Number("a value's length");
          if (references === undefined) {
            throw new ProtocolError('a reference not asked for');
          }
          row[c] = references(id, length);
          break;
        }
        default:
          throw new ProtocolError(`a value of no type, ${tag}`);
      }
    }
    rows[r] = row;
  }
  return { rows, width, outOfRange };
}
