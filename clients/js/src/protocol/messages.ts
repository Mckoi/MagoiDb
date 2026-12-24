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
  GetSpace: 37,
  Retention: 38,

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
  Space: 143,
  Retentions: 144,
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
export const getSpace = (): Buffer => bare(Kind.GetSpace);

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

/** Stands for `'forever'` where a number of milliseconds is written. */
const FOREVER = 0xffff_ffff_ffff_ffffn;

function writeKeep(w: Writer, keep: number | 'forever'): void {
  w.u64(keep === 'forever' ? FOREVER : keep);
}

export function retention(change: RetentionChange, apply: boolean): Buffer {
  const { database, versions, atLeast, snapshots } = change;
  const w = beginFrame(Kind.Retention, 0, 0);
  w.flag(database !== undefined);
  if (database !== undefined) {
    w.text(database, 'the database');
  }
  w.flag(versions !== undefined);
  if (versions !== undefined) {
    writeKeep(w, versions);
  }
  w.flag(atLeast !== undefined);
  if (atLeast !== undefined) {
    w.u64(atLeast);
  }
  w.flag(snapshots !== undefined);
  if (snapshots !== undefined) {
    w.flag(snapshots !== null);
  }
  if (snapshots) {
    w.u64(snapshots.every);
    writeKeep(w, snapshots.keep);
    w.u64(snapshots.atLeast);
  }
  w.flag(apply);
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

/** Periodic snapshot schedule for versions older than the full retention window. */
export interface Snapshots {
  /**
   * Interval between snapshots in milliseconds (at least one hour). Each snapshot is the latest
   * version at an aligned multiple of this interval since 1970-01-01 UTC (e.g., UTC midnight for
   * one day).
   */
  every: number;
  /** Duration to retain each snapshot in milliseconds, or `'forever'`. */
  keep: number | 'forever';
  /** Minimum number of snapshots retained regardless of age. */
  atLeast: number;
}

/** Version retention policy for a database. */
export interface Retention {
  /** Duration to retain all historical versions in milliseconds, or `'forever'`. */
  versions: number | 'forever';
  /** Minimum number of versions retained regardless of age. */
  atLeast: number;
  /** Periodic snapshot schedule beyond `versions`, or `null` if disabled. */
  snapshots: Snapshots | null;
}

/** Summary of snapshots retained before the continuous retention window. */
export interface SnapshotsKept {
  count: number;
  /** Commit timestamp of the oldest retained snapshot, or `null` if none exist. */
  since: Date | null;
}

/** Partial retention policy update. Omitted fields keep their current settings. */
export interface RetentionChange extends Partial<Retention> {
  /** Target database name. Omit to update all existing databases and the default for future ones. */
  database?: string;
}

/** Retention policy and version counts for a single database. */
export interface DatabaseRetention extends Retention {
  name: string;
  /** Commit timestamp of the oldest retained version, or `null` if no versions have been dropped. */
  since: Date | null;
  /** Number of retained non-snapshot versions, and number of versions that would be or were dropped. */
  kept: number;
  dropped: number;
  /** Snapshots retained from before `since` (excluded from `kept`). */
  keptSnapshots: SnapshotsKept;
}

export interface RetentionReport {
  databases: DatabaseRetention[];
  /** Default retention policy for future databases, or `null` when querying a single database. */
  later: Retention | null;
}

/** Server storage usage breakdown. */
export interface Space {
  groups: GroupSpace[];
  databases: DatabaseSpace[];
}

/** Storage usage for a group of databases sharing block files (byte counts per single replica). */
export interface GroupSpace {
  group: number;
  /** Bytes referenced by the current head version of each database. */
  live: number;
  /** Bytes referenced only by historical versions. */
  old: number;
  /** Unreferenced bytes that may still belong to open transactions or uploads. */
  unfinished: number;
  /** Unreferenced bytes eligible for background reclamation. */
  dead: number;
  /** Cumulative bytes reclaimed so far. */
  givenBack: number;
  /** Timestamp of the last scan, or `null` if the server has not scanned yet. */
  lookedAt: Date | null;
  /** Reason reclamation is currently paused, or `null` if active. */
  heldBy: string | null;
  /** Internal fault message if reclamation was halted for this group, or `null`. */
  stopped: string | null;
}

/** Storage usage and retention summary for a single database. */
export interface DatabaseSpace {
  name: string;
  /** Storage group ID. */
  group: number;
  /** Bytes referenced by the current head version. */
  live: number;
  retention: Retention;
  /** Number of retained non-snapshot versions. */
  versions: number;
  /** Commit timestamp of the oldest retained version, or `null` if no versions have been dropped. */
  since: Date | null;
  /** Snapshots retained from before `since` (excluded from `versions`). */
  keptSnapshots: SnapshotsKept;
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
  | { kind: 'Space'; space: Space }
  | { kind: 'Retentions'; report: RetentionReport }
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

const date = (ms: bigint): Date => new Date(limit(ms));

function readRetention(from: BodyReader): Retention {
  const [versions, atLeast] = [readKeep(from), limit(from.u64())];
  const snapshots = from.flag()
    ? { every: limit(from.u64()), keep: readKeep(from), atLeast: limit(from.u64()) }
    : null;
  return { versions, atLeast, snapshots };
}

function readKeep(from: BodyReader): number | 'forever' {
  const keep = from.u64();
  return keep === FOREVER ? 'forever' : limit(keep);
}

function readSnapshotsKept(from: BodyReader): SnapshotsKept {
  const count = limit(from.u64());
  from.u64(); // The number of the oldest one.
  const since = date(from.u64());
  return { count, since: count > 0 ? since : null };
}

function readSpace(from: BodyReader): Space {
  const groups: GroupSpace[] = [];
  for (let i = from.count(55); i > 0; i--) {
    const group = from.u32();
    from.u64(); // The first block that is still protected, which says nothing to an application.
    groups.push({
      group,
      live: limit(from.u64()),
      old: limit(from.u64()),
      unfinished: limit(from.u64()),
      dead: limit(from.u64()),
      givenBack: limit(from.u64()),
      lookedAt: from.flag() ? date(from.u64()) : null,
      heldBy: from.flag() ? from.text() : null,
      stopped: from.flag() ? from.text() : null,
    });
  }
  const databases: DatabaseSpace[] = [];
  for (let i = from.count(97); i > 0; i--) {
    const name = from.text();
    const group = from.u32();
    from.u64(); // The log's length, and how much of it the server has looked at.
    from.u64();
    const live = limit(from.u64());
    const retention = readRetention(from);
    const since = readSince(from);
    const versions = limit(from.u64());
    databases.push({ name, group, live, retention, versions, since, keptSnapshots: readSnapshotsKept(from) });
  }
  return { groups, databases };
}

/** The number of the oldest version kept, which is 0 if none has been dropped, and its time. */
function readSince(from: BodyReader): Date | null {
  const oldest = from.u64();
  const since = date(from.u64());
  return oldest > 0n ? since : null;
}

function readRetentions(from: BodyReader): RetentionReport {
  const databases: DatabaseRetention[] = [];
  for (let i = from.count(77); i > 0; i--) {
    const name = from.text();
    const retention = readRetention(from);
    databases.push({
      name,
      ...retention,
      since: readSince(from),
      kept: limit(from.u64()),
      dropped: limit(from.u64()),
      keptSnapshots: readSnapshotsKept(from),
    });
  }
  return { databases, later: from.flag() ? readRetention(from) : null };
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
    case Kind.Space:
      answer = { kind: 'Space', space: readSpace(from) };
      break;
    case Kind.Retentions:
      answer = { kind: 'Retentions', report: readRetentions(from) };
      break;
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
