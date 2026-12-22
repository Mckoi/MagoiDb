/**
 * Messages: the client's encoded, the server's decoded. No I/O.
 *
 * A client's frame is made with 0 for its request's and its transaction's numbers, which
 * [`setNumbers`] puts in when the frame is sent: a request held back is numbered when it goes.
 */

import { ProtocolError } from '../errors.js';
import type { Failure } from '../errors.js';
import { MAX_PARTS, MAX_VALUES, beginFrame, endFrame, Writer } from './frames.js';
import type { RawFrame } from './frames.js';
import { BodyReader, readRows, writeParameter } from './values.js';
import type { Integers, OutOfRange, ReferenceMaker, UploadResolver } from './values.js';

/** The protocol's version. */
export const VERSION = 1;

/** What a `Hello` begins with. */
export const MAGIC = Buffer.from('DBSQ', 'latin1');

/** The messages' kinds. */
export const Kind = {
  Hello: 1,
  Login: 2,
  Ping: 3,
  Begin: 4,
  Execute: 5,
  Fetch: 6,
  Discard: 7,
  Upload: 8,
  Data: 9,
  Finish: 10,
  Read: 11,
  Commit: 12,
  Rollback: 13,
  Resume: 14,
  Batch: 15,
  Cancel: 16,
  CreateDatabase: 32,
  PutProfile: 33,
  DropProfile: 34,
  ListProfiles: 35,
  Stop: 36,

  Welcome: 128,
  Ok: 129,
  Began: 130,
  Columns: 131,
  Rows: 132,
  Done: 133,
  Paused: 134,
  More: 135,
  Uploaded: 136,
  Piece: 137,
  Committed: 138,
  Profiles: 139,
  Error: 140,
  Ended: 141,
  Goodbye: 142,
} as const;

/** Parameters: an array for `?1`, `?2` and on, or an object by name. */
export type Params = readonly unknown[] | Readonly<Record<string, unknown>>;

/** Parameters as a statement sends them. */
export function splitParams(params: Params | null | undefined): Pick<StatementBody, 'positional' | 'named'> {
  if (params === undefined || params === null) {
    return {};
  }
  if (Array.isArray(params)) {
    return { positional: params };
  }
  if (typeof params !== 'object' || params instanceof Uint8Array) {
    throw new TypeError('parameters are an array, or an object by name');
  }
  return { named: params as Readonly<Record<string, unknown>> };
}

/** A statement as it is sent. */
export interface StatementBody {
  sql: string;
  /** The values of `?1`, `?2` and on. */
  positional?: readonly unknown[] | undefined;
  /** Values by name, a name with no prefix taken as `:name`. */
  named?: Readonly<Record<string, unknown>> | undefined;
  references?: boolean | undefined;
  window?: number | undefined;
  timeoutMs?: number | undefined;
}

/** The name a named parameter is sent by: its prefix as written, `:` where it has none. */
export function parameterName(key: string): string {
  return key.startsWith(':') || key.startsWith('@') || key.startsWith('$') ? key : `:${key}`;
}

/** The values a statement sends: its parameters. */
function valuesOf(statement: StatementBody): number {
  return (statement.positional?.length ?? 0) + Object.keys(statement.named ?? {}).length;
}

/** Refuses a request of more values than a frame holds, which the server would close the
 * connection on. */
function checkValues(values: number): void {
  if (values > MAX_VALUES) {
    throw new RangeError(`${values} parameters in one request, past the most a frame holds, ${MAX_VALUES}`);
  }
}

function writeStatement(w: Writer, statement: StatementBody, uploads: UploadResolver | undefined): void {
  w.text(statement.sql, 'the statement');
  w.flag(statement.references ?? false);
  w.u32(statement.window ?? 0);
  w.u32(statement.timeoutMs ?? 0);
  const positional = statement.positional ?? [];
  w.u32(positional.length);
  positional.forEach((value, i) => writeParameter(w, value, uploads, `parameter ?${i + 1}`));
  const entries = Object.entries(statement.named ?? {});
  w.u32(entries.length);
  for (const [key, value] of entries) {
    const name = parameterName(key);
    w.text(name, 'a parameter\'s name');
    writeParameter(w, value, uploads, `parameter ${name}`);
  }
}

// What a client sends: each a whole frame, its numbers 0 until it is sent.

export function hello(client: string): Buffer {
  const w = beginFrame(Kind.Hello, 0, 0);
  w.raw(MAGIC);
  w.u16(VERSION);
  w.text(client, "the client's name");
  return endFrame(w);
}

export function login(profile: string, password: string): Buffer {
  const w = beginFrame(Kind.Login, 0, 0);
  w.text(profile, 'the profile');
  w.text(password, 'the password');
  return endFrame(w);
}

function bare(kind: number): Buffer {
  return endFrame(beginFrame(kind, 0, 0, 13));
}

export const ping = (): Buffer => bare(Kind.Ping);
export const finish = (): Buffer => bare(Kind.Finish);
export const rollback = (): Buffer => bare(Kind.Rollback);
export const resume = (): Buffer => bare(Kind.Resume);
export const listProfiles = (): Buffer => bare(Kind.ListProfiles);
export const stop = (): Buffer => bare(Kind.Stop);

function named(kind: number, text: string, what: string): Buffer {
  const w = beginFrame(kind, 0, 0);
  w.text(text, what);
  return endFrame(w);
}

export const begin = (database: string): Buffer => named(Kind.Begin, database, 'the database');
export const upload = (database: string): Buffer => named(Kind.Upload, database, 'the database');
export const createDatabase = (name: string): Buffer => named(Kind.CreateDatabase, name, 'the name');
export const dropProfile = (name: string): Buffer => named(Kind.DropProfile, name, 'the name');

export function execute(statement: StatementBody, uploads?: UploadResolver): Buffer {
  checkValues(valuesOf(statement));
  // What is no string is refused as it is written.
  const w = beginFrame(Kind.Execute, 0, 0, typeof statement.sql === 'string' ? 64 + statement.sql.length : 64);
  writeStatement(w, statement, uploads);
  return endFrame(w);
}

export function fetch(of: number, window: number): Buffer {
  const w = beginFrame(Kind.Fetch, 0, 0, 21);
  w.u32(of);
  w.u32(window);
  return endFrame(w);
}

export function discard(of: number): Buffer {
  const w = beginFrame(Kind.Discard, 0, 0, 17);
  w.u32(of);
  return endFrame(w);
}

export function data(bytes: Uint8Array): Buffer {
  const w = beginFrame(Kind.Data, 0, 0, 17 + bytes.length);
  w.bytes(bytes);
  return endFrame(w);
}

export function read(id: bigint, offset: number | bigint, length: number): Buffer {
  const w = beginFrame(Kind.Read, 0, 0, 33);
  w.u64(id);
  w.u64(offset);
  w.u32(length);
  return endFrame(w);
}

export function commit(unlessFailed: boolean): Buffer {
  const w = beginFrame(Kind.Commit, 0, 0, 14);
  w.flag(unlessFailed);
  return endFrame(w);
}

/** A part of a batch. */
export type Part =
  | { begin: string }
  | { execute: StatementBody }
  | { commit: boolean }
  | { rollback: true };

export function batch(parts: readonly Part[], uploads?: UploadResolver): Buffer {
  if (parts.length > MAX_PARTS) {
    throw new RangeError(`a batch of ${parts.length} parts, past the most, ${MAX_PARTS}`);
  }
  checkValues(parts.reduce((sum, part) => sum + ('execute' in part ? valuesOf(part.execute) : 0), 0));
  const w = beginFrame(Kind.Batch, 0, 0, 256);
  w.u32(parts.length);
  for (const part of parts) {
    if ('begin' in part) {
      w.u8(Kind.Begin);
      w.text(part.begin, 'the database');
    } else if ('execute' in part) {
      w.u8(Kind.Execute);
      writeStatement(w, part.execute, uploads);
    } else if ('commit' in part) {
      w.u8(Kind.Commit);
      w.flag(part.commit);
    } else {
      w.u8(Kind.Rollback);
    }
  }
  return endFrame(w);
}

/** A `Cancel` of the request `of`: its own number is 0, which the server passes over. */
export function cancel(of: number): Buffer {
  const w = beginFrame(Kind.Cancel, 0, 0, 17);
  w.u32(of);
  return endFrame(w);
}

export function putProfile(name: string, password: string | undefined, admin: boolean, enabled: boolean): Buffer {
  const w = beginFrame(Kind.PutProfile, 0, 0);
  w.text(name, 'the name');
  w.flag(password !== undefined);
  if (password !== undefined) {
    w.text(password, 'the password');
  }
  w.flag(admin);
  w.flag(enabled);
  return endFrame(w);
}

// What the server sends.

/** What the server allows. */
export interface Welcome {
  version: number;
  /** The longest frame. */
  frame: number;
  /** The transactions open at once on a connection. */
  transactions: number;
  /** The requests waiting at once for a transaction. */
  requests: number;
  /** The bytes of results held for a transaction. */
  results: number;
  /** The bytes of an upload sent ahead of its last `More`. */
  ahead: number;
  /** The longest upload: `Infinity` for no limit. */
  upload: number;
  /** The uploads that run at once on a connection. */
  uploads: number;
  /** The transactions open at once on the whole server, every client's, running uploads among
   * them. */
  serverTransactions: number;
  /** The bytes of request bodies waiting for a transaction at which the next is refused. */
  requestBytes: number;
  /** How long a transaction stays open with no request, in ms: `Infinity` for no limit. */
  idleTransaction: number;
  /** How long a connection stays open with nothing sent and nothing running, in ms: `Infinity` for
   * no limit. */
  idleConnection: number;
}

/** A column of a result. */
export interface Column {
  name: string;
  /** `null` for an expression with no type. */
  type: ColumnType | null;
}

export type ColumnType = 'INTEGER' | 'REAL' | 'TEXT' | 'BLOB' | 'BOOLEAN';

const COLUMN_TYPES: readonly (ColumnType | null)[] = [null, 'INTEGER', 'REAL', 'TEXT', 'BLOB', 'BOOLEAN'];

/** A profile as an administrator sees one. */
export interface ProfileInfo {
  name: string;
  admin: boolean;
  enabled: boolean;
}

export type Answer =
  | { kind: 'Welcome'; welcome: Welcome }
  | { kind: 'Ok' }
  | { kind: 'Began' }
  | { kind: 'Columns'; columns: Column[] }
  | { kind: 'Rows'; rows: unknown[][]; outOfRange: OutOfRange | null }
  | { kind: 'Done'; changed: number }
  | { kind: 'Paused' }
  | { kind: 'More'; taken: number }
  | { kind: 'Uploaded'; length: number }
  | { kind: 'Data'; bytes: Buffer }
  | { kind: 'Committed'; index: bigint }
  | { kind: 'Profiles'; profiles: ProfileInfo[] }
  | { kind: 'Error' | 'Ended' | 'Goodbye'; failure: Failure };

/** How a frame's values are read. */
export interface Reading {
  integers: Integers;
  references?: ReferenceMaker | undefined;
}

const DEFAULT_READING: Reading = { integers: 'number' };

function readFailure(from: BodyReader): Failure {
  const code = from.u16();
  const flags = from.u8();
  if (flags > 3) {
    throw new ProtocolError('flags of a failure that are none');
  }
  const text = from.text();
  const span: [number, number] | null = from.flag() ? [from.u32(), from.u32()] : null;
  const count = from.count(8);
  const details: [string, string][] = [];
  for (let i = 0; i < count; i++) {
    details.push([from.text(), from.text()]);
  }
  return { code, ended: (flags & 1) !== 0, retry: (flags & 2) !== 0, text, span, details };
}

function limit(n: bigint): number {
  return n > BigInt(Number.MAX_SAFE_INTEGER) ? Infinity : Number(n);
}

/** A time in ms, all ones for no limit. */
function time(ms: number): number {
  return ms === 0xffff_ffff ? Infinity : ms;
}

/** The message of a frame the server sent. */
export function decodeAnswer(raw: RawFrame, reading: Reading = DEFAULT_READING): Answer {
  const from = new BodyReader(raw.body);
  let answer: Answer;
  switch (raw.kind) {
    case Kind.Welcome:
      answer = {
        kind: 'Welcome',
        welcome: {
          version: from.u16(),
          frame: from.u32(),
          transactions: from.u32(),
          requests: from.u32(),
          results: limit(from.u64()),
          ahead: from.u32(),
          upload: limit(from.u64()),
          uploads: from.u32(),
          serverTransactions: from.u32(),
          requestBytes: limit(from.u64()),
          idleTransaction: time(from.u32()),
          idleConnection: time(from.u32()),
        },
      };
      break;
    case Kind.Ok:
      answer = { kind: 'Ok' };
      break;
    case Kind.Began:
      answer = { kind: 'Began' };
      break;
    case Kind.Columns: {
      const count = from.count(5);
      const columns: Column[] = [];
      for (let i = 0; i < count; i++) {
        const name = from.text();
        const type = COLUMN_TYPES[from.u8()];
        if (type === undefined) {
          throw new ProtocolError('a column of no type');
        }
        columns.push({ name, type });
      }
      answer = { kind: 'Columns', columns };
      break;
    }
    case Kind.Rows: {
      const { rows, outOfRange } = readRows(from, reading.integers, reading.references);
      answer = { kind: 'Rows', rows, outOfRange };
      break;
    }
    case Kind.Done:
      answer = { kind: 'Done', changed: from.u64Number('rows changed') };
      break;
    case Kind.Paused:
      answer = { kind: 'Paused' };
      break;
    case Kind.More:
      answer = { kind: 'More', taken: from.u64Number("an upload's bytes taken") };
      break;
    case Kind.Uploaded:
      answer = { kind: 'Uploaded', length: from.u64Number("an upload's length") };
      break;
    case Kind.Piece:
      answer = { kind: 'Data', bytes: from.bytes() };
      break;
    case Kind.Committed:
      answer = { kind: 'Committed', index: from.u64() };
      break;
    case Kind.Profiles: {
      const count = from.count(6);
      const profiles: ProfileInfo[] = [];
      for (let i = 0; i < count; i++) {
        profiles.push({ name: from.text(), admin: from.flag(), enabled: from.flag() });
      }
      answer = { kind: 'Profiles', profiles };
      break;
    }
    case Kind.Error:
      answer = { kind: 'Error', failure: readFailure(from) };
      break;
    case Kind.Ended:
      answer = { kind: 'Ended', failure: readFailure(from) };
      break;
    case Kind.Goodbye:
      answer = { kind: 'Goodbye', failure: readFailure(from) };
      break;
    default:
      throw new ProtocolError(`a message of kind ${raw.kind}, which a server does not send`);
  }
  from.end();
  return answer;
}
