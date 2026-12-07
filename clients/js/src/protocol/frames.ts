/**
 * Frames: writing them, and cutting what comes into them. No I/O.
 *
 * ```text
 * [length u32] [kind u8] [request u32] [transaction u32] [body]
 * ```
 *
 * Integers are little-endian, and `length` counts what follows it.
 */

import { ProtocolError } from '../errors.js';

/** What a frame holds before its body, its `length` not counted. */
export const HEADER = 9;

/** The longest frame, its `length` not counted. */
export const MAX_FRAME = 64 << 20;

/** The longest frame before login. */
export const MAX_EARLY_FRAME = 4 << 10;

/** The most parts of a batch. */
export const MAX_PARTS = 1_000;

/** The most values a frame from a client may hold. */
export const MAX_VALUES = 1 << 20;

const MAX_U32 = 0xffff_ffff;
const MAX_U64 = (1n << 64n) - 1n;

/** A text checked and refused if it holds a lone surrogate, which UTF-8 cannot hold. */
export function checkText(text: string, what: string): void {
  if (typeof text !== 'string') {
    throw new TypeError(`${what} is to be a string, not ${typeof text}`);
  }
  if (!text.isWellFormed()) {
    throw new TypeError(`${what} holds a lone surrogate, which is no text of UTF-8`);
  }
}

/** A frame, or a body, as it is written. */
export class Writer {
  #buf: Buffer;
  #len = 0;

  constructor(size = 128) {
    this.#buf = Buffer.allocUnsafe(size);
  }

  get length(): number {
    return this.#len;
  }

  #room(n: number): void {
    const need = this.#len + n;
    if (need <= this.#buf.length) {
      return;
    }
    let size = Math.max(64, this.#buf.length * 2);
    while (size < need) {
      size *= 2;
    }
    const grown = Buffer.allocUnsafe(size);
    this.#buf.copy(grown, 0, 0, this.#len);
    this.#buf = grown;
  }

  u8(n: number): void {
    this.#room(1);
    this.#buf[this.#len++] = n;
  }

  flag(flag: boolean): void {
    this.u8(flag ? 1 : 0);
  }

  u16(n: number): void {
    this.#room(2);
    this.#buf.writeUInt16LE(n, this.#len);
    this.#len += 2;
  }

  u32(n: number): void {
    if (!Number.isInteger(n) || n < 0 || n > MAX_U32) {
      throw new RangeError(`${n} is no number of 32 bits`);
    }
    this.#room(4);
    this.#buf.writeUInt32LE(n, this.#len);
    this.#len += 4;
  }

  u64(n: bigint | number): void {
    const big = BigInt(n);
    if (big < 0n || big > MAX_U64) {
      throw new RangeError(`${n} is no number of 64 bits`);
    }
    this.#room(8);
    this.#buf.writeBigUInt64LE(big, this.#len);
    this.#len += 8;
  }

  i64(n: bigint): void {
    this.#room(8);
    this.#buf.writeBigInt64LE(n, this.#len);
    this.#len += 8;
  }

  f64(n: number): void {
    this.#room(8);
    this.#buf.writeDoubleLE(n, this.#len);
    this.#len += 8;
  }

  raw(bytes: Uint8Array): void {
    this.#room(bytes.length);
    this.#buf.set(bytes, this.#len);
    this.#len += bytes.length;
  }

  bytes(bytes: Uint8Array): void {
    this.u32(bytes.length);
    this.raw(bytes);
  }

  /** A text, checked first. */
  text(text: string, what = 'a text'): void {
    checkText(text, what);
    const len = Buffer.byteLength(text, 'utf8');
    this.u32(len);
    this.#room(len);
    this.#buf.write(text, this.#len, len, 'utf8');
    this.#len += len;
  }

  /** What was written. */
  finish(): Buffer {
    return this.#buf.subarray(0, this.#len);
  }
}

/** A frame begun: its length is put in by [`endFrame`]. */
export function beginFrame(kind: number, request: number, transaction: number, size = 64): Writer {
  const w = new Writer(size);
  w.u32(0);
  w.u8(kind);
  w.u32(request);
  w.u32(transaction);
  return w;
}

export function endFrame(w: Writer): Buffer {
  const frame = w.finish();
  frame.writeUInt32LE(frame.length - 4, 0);
  return frame;
}

/** Puts a frame's request and transaction numbers in, once they are known. */
export function setNumbers(frame: Buffer, request: number, transaction: number): void {
  frame.writeUInt32LE(request, 5);
  frame.writeUInt32LE(transaction, 9);
}

const EMPTY = Buffer.alloc(0);

/** A whole frame, its body not read yet. */
export interface RawFrame {
  kind: number;
  request: number;
  transaction: number;
  body: Buffer;
}

/**
 * Cuts what comes into frames. A frame's length is looked at as soon as it has come, and nothing
 * is held past what has come: a length below the header's or past the longest frame is a
 * `ProtocolError`.
 */
export class FrameReader {
  #chunks: Buffer[] = [];
  /** The first chunk not taken whole yet. */
  #head = 0;
  /** Where its bytes not taken yet begin. */
  #offset = 0;
  #total = 0;

  /** The bytes held, not yet given as frames. */
  get buffered(): number {
    return this.#total;
  }

  push(chunk: Buffer): void {
    if (this.#head > 64 && this.#head * 2 > this.#chunks.length) {
      this.#chunks = this.#chunks.slice(this.#head);
      this.#head = 0;
    }
    if (chunk.length > 0) {
      this.#chunks.push(chunk);
      this.#total += chunk.length;
    }
  }

  /** The first `n` bytes, without taking them. */
  #peek(n: number): Buffer {
    const first = this.#chunks[this.#head]!;
    if (first.length - this.#offset >= n) {
      return first.subarray(this.#offset, this.#offset + n);
    }
    const out = Buffer.allocUnsafe(n);
    let at = 0;
    let offset = this.#offset;
    for (let i = this.#head; i < this.#chunks.length; i++) {
      const chunk = this.#chunks[i]!;
      const take = Math.min(chunk.length - offset, n - at);
      chunk.copy(out, at, offset, offset + take);
      at += take;
      offset = 0;
      if (at === n) {
        break;
      }
    }
    return out;
  }

  /** Takes `n` bytes. */
  #take(n: number): Buffer {
    this.#total -= n;
    const first = this.#chunks[this.#head]!;
    if (first.length - this.#offset >= n) {
      const out = first.subarray(this.#offset, this.#offset + n);
      this.#offset += n;
      if (this.#offset === first.length) {
        this.#drop();
      }
      return out;
    }
    const out = Buffer.allocUnsafe(n);
    let at = 0;
    while (at < n) {
      const chunk = this.#chunks[this.#head]!;
      const take = Math.min(chunk.length - this.#offset, n - at);
      chunk.copy(out, at, this.#offset, this.#offset + take);
      at += take;
      this.#offset += take;
      if (this.#offset === chunk.length) {
        this.#drop();
      }
    }
    return out;
  }

  /** The first chunk is taken whole. */
  #drop(): void {
    this.#chunks[this.#head] = EMPTY;
    this.#head++;
    this.#offset = 0;
    if (this.#head === this.#chunks.length) {
      this.#chunks = [];
      this.#head = 0;
    }
  }

  /** The next whole frame, if one has come. A frame longer than `most` is refused as soon as its
   * length has come. */
  next(most: number = MAX_FRAME): RawFrame | null {
    if (this.#total < 4) {
      return null;
    }
    const len = this.#peek(4).readUInt32LE(0);
    if (len > most) {
      throw new ProtocolError(`a frame of ${len} bytes, past the longest, ${most}`);
    }
    if (len < HEADER) {
      throw new ProtocolError(`a frame of ${len} bytes, shorter than its header`);
    }
    if (this.#total < 4 + len) {
      return null;
    }
    const frame = this.#take(4 + len);
    return {
      kind: frame[4]!,
      request: frame.readUInt32LE(5),
      transaction: frame.readUInt32LE(9),
      body: frame.subarray(4 + HEADER),
    };
  }
}
