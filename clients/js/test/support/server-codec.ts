/**
 * The tests' own codec, for what only a server sends and for reading what a client sends: written
 * apart from the library's, so that a mistake in one is not made again in the other.
 */

/** A value as the tests write it: its tag said outright. */
export type V =
  | null
  | boolean
  | string
  | Uint8Array
  | { int: bigint }
  | { real: number }
  | { ref: bigint; len: bigint }
  | { upload: number };

export interface TestFailure {
  code: number;
  ended?: boolean;
  retry?: boolean;
  text: string;
  span?: [number, number] | null;
  details?: [string, string][];
}

/** Its two numbers, and those of its snapshots. */
export type WrittenRetention = [bigint, bigint, [bigint, bigint, bigint] | null];

export type ServerMessage =
  | {
      kind: 'Welcome';
      version: number;
      frame: number;
      transactions: number;
      requests: number;
      results: bigint;
      ahead: number;
      upload: bigint;
      uploads: number;
      serverTransactions: number;
      requestBytes: bigint;
      idleTransaction: number;
      idleConnection: number;
    }
  | { kind: 'Ok' }
  | { kind: 'Began' }
  | { kind: 'Columns'; columns: [string, number][] }
  | { kind: 'Rows'; rows: V[][] }
  | { kind: 'Done'; changed: bigint }
  | { kind: 'Paused' }
  | { kind: 'More'; taken: bigint }
  | { kind: 'Uploaded'; length: bigint }
  | { kind: 'Data'; bytes: Uint8Array }
  | { kind: 'Committed'; index: bigint }
  | { kind: 'Profiles'; profiles: [string, boolean, boolean][] }
  | {
      kind: 'Space';
      /** Its number, its line and five sizes, when it was looked at, what holds it, why it stopped. */
      groups: [number, bigint[], bigint | null, string | null, string | null][];
      /** Its name, its group, three numbers from its head on, its retention and what is kept. */
      partitions: [string, number, bigint[], WrittenRetention, bigint[]][];
    }
  | {
      kind: 'Retentions';
      /** Its name, its retention and what that leaves. */
      partitions: [string, WrittenRetention, bigint[]][];
      later: WrittenRetention | null;
    }
  | { kind: 'Error' | 'Ended' | 'Goodbye'; failure: TestFailure };

const KINDS: Record<ServerMessage['kind'], number> = {
  Welcome: 128,
  Ok: 129,
  Began: 130,
  Columns: 131,
  Rows: 132,
  Done: 133,
  Paused: 134,
  More: 135,
  Uploaded: 136,
  Data: 137,
  Committed: 138,
  Profiles: 139,
  Error: 140,
  Ended: 141,
  Goodbye: 142,
  Space: 143,
  Retentions: 144,
};

class Out {
  parts: Buffer[] = [];

  u8(n: number): void {
    this.parts.push(Buffer.from([n]));
  }
  u16(n: number): void {
    const b = Buffer.alloc(2);
    b.writeUInt16LE(n);
    this.parts.push(b);
  }
  u32(n: number): void {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(n);
    this.parts.push(b);
  }
  u64(n: bigint): void {
    const b = Buffer.alloc(8);
    b.writeBigUInt64LE(BigInt.asUintN(64, n));
    this.parts.push(b);
  }
  bytes(bytes: Uint8Array): void {
    this.u32(bytes.length);
    this.parts.push(Buffer.from(bytes));
  }
  text(text: string): void {
    this.bytes(Buffer.from(text, 'utf8'));
  }
  value(v: V): void {
    if (v === null) {
      this.u8(0);
    } else if (typeof v === 'boolean') {
      this.u8(v ? 6 : 5);
    } else if (typeof v === 'string') {
      this.u8(3);
      this.text(v);
    } else if (v instanceof Uint8Array) {
      this.u8(4);
      this.bytes(v);
    } else if ('int' in v) {
      this.u8(1);
      this.u64(v.int);
    } else if ('real' in v) {
      this.u8(2);
      const b = Buffer.alloc(8);
      b.writeDoubleLE(v.real);
      this.parts.push(b);
    } else if ('ref' in v) {
      this.u8(8);
      this.u64(v.ref);
      this.u64(v.len);
    } else {
      this.u8(7);
      this.u32(v.upload);
    }
  }
  retention([versions, atLeast, snapshots]: WrittenRetention): void {
    this.u64(versions);
    this.u64(atLeast);
    this.u8(snapshots === null ? 0 : 1);
    snapshots?.forEach((n) => this.u64(n));
  }
  failure(f: TestFailure): void {
    this.u16(f.code);
    this.u8((f.ended ? 1 : 0) | (f.retry ? 2 : 0));
    this.text(f.text);
    if (f.span) {
      this.u8(1);
      this.u32(f.span[0]);
      this.u32(f.span[1]);
    } else {
      this.u8(0);
    }
    const details = f.details ?? [];
    this.u32(details.length);
    for (const [name, value] of details) {
      this.text(name);
      this.text(value);
    }
  }
}

/** A server's message as a frame. */
export function encodeAnswer(m: ServerMessage, request: number, transaction: number): Buffer {
  const out = new Out();
  switch (m.kind) {
    case 'Welcome':
      out.u16(m.version);
      out.u32(m.frame);
      out.u32(m.transactions);
      out.u32(m.requests);
      out.u64(m.results);
      out.u32(m.ahead);
      out.u64(m.upload);
      out.u32(m.uploads);
      out.u32(m.serverTransactions);
      out.u64(m.requestBytes);
      out.u32(m.idleTransaction);
      out.u32(m.idleConnection);
      break;
    case 'Ok':
    case 'Began':
    case 'Paused':
      break;
    case 'Columns':
      out.u32(m.columns.length);
      for (const [name, type] of m.columns) {
        out.text(name);
        out.u8(type);
      }
      break;
    case 'Rows':
      out.u32(m.rows.length);
      out.u32(m.rows[0]?.length ?? 0);
      for (const row of m.rows) {
        for (const v of row) {
          out.value(v);
        }
      }
      break;
    case 'Done':
      out.u64(m.changed);
      break;
    case 'More':
      out.u64(m.taken);
      break;
    case 'Uploaded':
      out.u64(m.length);
      break;
    case 'Data':
      out.bytes(m.bytes);
      break;
    case 'Committed':
      out.u64(m.index);
      break;
    case 'Profiles':
      out.u32(m.profiles.length);
      for (const [name, admin, enabled] of m.profiles) {
        out.text(name);
        out.u8(admin ? 1 : 0);
        out.u8(enabled ? 1 : 0);
      }
      break;
    case 'Space':
      out.u32(m.groups.length);
      for (const [group, sizes, lookedAt, ...texts] of m.groups) {
        out.u32(group);
        sizes.forEach((n) => out.u64(n));
        out.u8(lookedAt === null ? 0 : 1);
        if (lookedAt !== null) {
          out.u64(lookedAt);
        }
        for (const text of texts) {
          out.u8(text === null ? 0 : 1);
          if (text !== null) {
            out.text(text);
          }
        }
      }
      out.u32(m.partitions.length);
      for (const [name, group, numbers, retention, kept] of m.partitions) {
        out.text(name);
        out.u32(group);
        numbers.forEach((n) => out.u64(n));
        out.retention(retention);
        kept.forEach((n) => out.u64(n));
      }
      break;
    case 'Retentions':
      out.u32(m.partitions.length);
      for (const [name, retention, left] of m.partitions) {
        out.text(name);
        out.retention(retention);
        left.forEach((n) => out.u64(n));
      }
      out.u8(m.later === null ? 0 : 1);
      if (m.later !== null) {
        out.retention(m.later);
      }
      break;
    case 'Error':
    case 'Ended':
    case 'Goodbye':
      out.failure(m.failure);
      break;
  }
  const body = Buffer.concat(out.parts);
  const head = Buffer.alloc(13);
  head.writeUInt32LE(9 + body.length, 0);
  head[4] = KINDS[m.kind];
  head.writeUInt32LE(request, 5);
  head.writeUInt32LE(transaction, 9);
  return Buffer.concat([head, body]);
}

/** A statement as a client sends it. */
export interface TestStatement {
  sql: string;
  references: boolean;
  window: number;
  timeoutMs: number;
  positional: V[];
  named: [string, V][];
}

export type TestPart =
  | { kind: 'Begin'; database: string }
  | { kind: 'Execute'; statement: TestStatement }
  | { kind: 'Commit'; unlessFailed: boolean }
  | { kind: 'Rollback' };

export type ClientMessage =
  | { kind: 'Hello'; version: number; client: string }
  | { kind: 'Login'; profile: string; password: string }
  | { kind: 'Ping' }
  | { kind: 'Begin'; database: string }
  | { kind: 'Execute'; statement: TestStatement }
  | { kind: 'Fetch'; of: number; window: number }
  | { kind: 'Discard'; of: number }
  | { kind: 'Upload'; database: string }
  | { kind: 'Data'; bytes: Buffer }
  | { kind: 'Finish' }
  | { kind: 'Read'; id: bigint; offset: bigint; length: number }
  | { kind: 'Commit'; unlessFailed: boolean }
  | { kind: 'Rollback' }
  | { kind: 'Resume' }
  | { kind: 'Batch'; parts: TestPart[] }
  | { kind: 'Cancel'; of: number }
  | { kind: 'CreateDatabase'; name: string }
  | { kind: 'PutProfile'; name: string; password: string | null; admin: boolean; enabled: boolean }
  | { kind: 'DropProfile'; name: string }
  | { kind: 'ListProfiles' }
  | { kind: 'Stop' };

export interface ClientFrame {
  request: number;
  transaction: number;
  message: ClientMessage;
  /** The frame's bytes, its length among them. */
  bytes: number;
}

class In {
  at = 0;
  constructor(readonly b: Buffer) {}
  u8(): number {
    if (this.at + 1 > this.b.length) throw new Error('cut short');
    return this.b[this.at++]!;
  }
  flag(): boolean {
    const f = this.u8();
    if (f > 1) throw new Error('no flag');
    return f === 1;
  }
  u16(): number {
    const n = this.b.readUInt16LE(this.at);
    this.at += 2;
    return n;
  }
  u32(): number {
    const n = this.b.readUInt32LE(this.at);
    this.at += 4;
    return n;
  }
  u64(): bigint {
    const n = this.b.readBigUInt64LE(this.at);
    this.at += 8;
    return n;
  }
  bytes(): Buffer {
    const len = this.u32();
    if (this.at + len > this.b.length) throw new Error('cut short');
    const out = this.b.subarray(this.at, this.at + len);
    this.at += len;
    return out;
  }
  text(): string {
    return new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(this.bytes());
  }
  value(): V {
    const tag = this.u8();
    switch (tag) {
      case 0:
        return null;
      case 1:
        return { int: BigInt.asIntN(64, this.u64()) };
      case 2: {
        const n = this.b.readDoubleLE(this.at);
        this.at += 8;
        return { real: n };
      }
      case 3:
        return this.text();
      case 4:
        return Buffer.from(this.bytes());
      case 5:
        return false;
      case 6:
        return true;
      case 7:
        return { upload: this.u32() };
      default:
        throw new Error(`no value of tag ${tag}`);
    }
  }
  statement(): TestStatement {
    const sql = this.text();
    const references = this.flag();
    const window = this.u32();
    const timeoutMs = this.u32();
    const positional: V[] = [];
    for (let i = this.u32(); i > 0; i--) positional.push(this.value());
    const named: [string, V][] = [];
    for (let i = this.u32(); i > 0; i--) named.push([this.text(), this.value()]);
    return { sql, references, window, timeoutMs, positional, named };
  }
}

/** A client's frame read: `null` until a whole one has come. */
export function takeRequest(buffer: { bytes: Buffer }): ClientFrame | null {
  const b = buffer.bytes;
  if (b.length < 4) return null;
  const len = b.readUInt32LE(0);
  if (b.length < 4 + len) return null;
  const frame = b.subarray(0, 4 + len);
  buffer.bytes = b.subarray(4 + len);
  const kind = frame[4]!;
  const request = frame.readUInt32LE(5);
  const transaction = frame.readUInt32LE(9);
  const from = new In(frame.subarray(13));
  let message: ClientMessage;
  switch (kind) {
    case 1: {
      const magic = from.b.subarray(0, 4).toString('latin1');
      from.at = 4;
      if (magic !== 'DBSQ') throw new Error('no magic');
      message = { kind: 'Hello', version: from.u16(), client: from.text() };
      break;
    }
    case 2:
      message = { kind: 'Login', profile: from.text(), password: from.text() };
      break;
    case 3:
      message = { kind: 'Ping' };
      break;
    case 4:
      message = { kind: 'Begin', database: from.text() };
      break;
    case 5:
      message = { kind: 'Execute', statement: from.statement() };
      break;
    case 6:
      message = { kind: 'Fetch', of: from.u32(), window: from.u32() };
      break;
    case 7:
      message = { kind: 'Discard', of: from.u32() };
      break;
    case 8:
      message = { kind: 'Upload', database: from.text() };
      break;
    case 9:
      message = { kind: 'Data', bytes: Buffer.from(from.bytes()) };
      break;
    case 10:
      message = { kind: 'Finish' };
      break;
    case 11:
      message = { kind: 'Read', id: from.u64(), offset: from.u64(), length: from.u32() };
      break;
    case 12:
      message = { kind: 'Commit', unlessFailed: from.flag() };
      break;
    case 13:
      message = { kind: 'Rollback' };
      break;
    case 14:
      message = { kind: 'Resume' };
      break;
    case 15: {
      const parts: TestPart[] = [];
      for (let i = from.u32(); i > 0; i--) {
        const part = from.u8();
        if (part === 4) parts.push({ kind: 'Begin', database: from.text() });
        else if (part === 5) parts.push({ kind: 'Execute', statement: from.statement() });
        else if (part === 12) parts.push({ kind: 'Commit', unlessFailed: from.flag() });
        else if (part === 13) parts.push({ kind: 'Rollback' });
        else throw new Error(`no part of kind ${part}`);
      }
      message = { kind: 'Batch', parts };
      break;
    }
    case 16:
      message = { kind: 'Cancel', of: from.u32() };
      break;
    case 32:
      message = { kind: 'CreateDatabase', name: from.text() };
      break;
    case 33: {
      const name = from.text();
      const password = from.flag() ? from.text() : null;
      message = { kind: 'PutProfile', name, password, admin: from.flag(), enabled: from.flag() };
      break;
    }
    case 34:
      message = { kind: 'DropProfile', name: from.text() };
      break;
    case 35:
      message = { kind: 'ListProfiles' };
      break;
    case 36:
      message = { kind: 'Stop' };
      break;
    default:
      throw new Error(`a client's message of kind ${kind}`);
  }
  if (from.at !== from.b.length) throw new Error(`bytes after the end of a ${message.kind}`);
  return { request, transaction, message, bytes: 4 + len };
}

/** Every whole frame in `bytes`. */
export function decodeRequests(bytes: Buffer): ClientFrame[] {
  const buffer = { bytes };
  const frames: ClientFrame[] = [];
  for (;;) {
    const frame = takeRequest(buffer);
    if (frame === null) break;
    frames.push(frame);
  }
  return frames;
}
