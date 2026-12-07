/**
 * Transactions: statements, commit, rollback, a commit in doubt resumed, and the retry loop
 * (sections 6 and 7 of `docs/js-client-plan.md`).
 */

import type { Connection, Request, TxState } from './connection.js';
import { cancelledBeforeSent } from './connection.js';
import { CommitUnknownError, DbError, ProtocolError, libraryFailure } from './errors.js';
import { codes } from './protocol/codes.js';
import * as messages from './protocol/messages.js';
import type { Params } from './protocol/messages.js';
import { splitParams } from './protocol/messages.js';
import type { Integers, UploadResolver } from './protocol/values.js';
import { uploadResolver } from './large.js';
import { Query, statementFailure, wholeResult } from './result.js';
import type { Result, Row, RowMode, Running } from './result.js';
import { ATTEMPTS, pause, sleep, worthAnother } from './retry.js';
import type { RetryOptions } from './retry.js';
import { txBatch } from './batch.js';
import type { BatchOptions, BatchResults, BatchStatement } from './batch.js';

/** What a statement is run with. */
export interface StatementOptions {
  /** How long the statement may run, in ms, counted by the server from its start: 0 or none for
   * as long as it takes. */
  timeout?: number;
  /** Stops it: `Cancel` is sent, and its promise rejects when the server answers. */
  signal?: AbortSignal;
  /** How its INTEGERs are read; the connection's by default. */
  integers?: Integers;
  /** Rows as arrays (the default) or as objects by column name. */
  rowMode?: RowMode;
  /** Large BLOBs given by reference (`Reference`) in place of their bytes. */
  references?: boolean;
}

/** What a streamed query is run with. */
export interface QueryOptions extends StatementOptions {
  /** The bytes of rows the server sends before it pauses: 1 MiB by default. */
  window?: number;
}

export interface BeginOptions {
  /** Stops the wait for a place, while the `Begin` is held. */
  signal?: AbortSignal;
}

export interface CommitOptions {
  /** "Only if no statement failed": by default set where a statement had no answer yet. */
  ifNoneFailed?: boolean;
  /** Stops the asking after a commit in doubt: it then rejects `CommitUnknownError`. */
  signal?: AbortSignal;
}

/** The default window of a streamed query. */
export const WINDOW = 1 << 20;

const MAX_U32 = 0xffff_ffff;

/** A statement's `timeout_ms`. */
export function timeoutOf(timeout: number | undefined): number {
  if (timeout === undefined) {
    return 0;
  }
  if (typeof timeout !== 'number' || !(timeout >= 0)) {
    throw new RangeError(`a timeout of ${timeout} ms`);
  }
  return Math.min(MAX_U32, Math.ceil(timeout));
}

/** Why a transaction takes no more: its connection is lost, or it has ended, or is ending. */
export function refusal(conn: Connection, tx: TxState): Error | null {
  if (conn._lost !== null) {
    return conn._lost;
  }
  if (tx.state === 'ended') {
    return conn._endedError(tx);
  }
  if (tx.ending !== null) {
    const doing = tx.ending === 'commit' ? 'committing' : 'rolling back';
    return new DbError(libraryFailure(codes.NoTransaction, `the transaction is ${doing}: it takes no more`, { ended: true }));
  }
  return null;
}

/**
 * Asks again for the outcome of a commit in doubt, under the transaction's number, until there is
 * one: with a wait from 50 ms doubling to 2 s between, again after `InDoubt` or `TooManyRequests`.
 * A connection lost, or a `signal` that aborts, makes it `CommitUnknownError`.
 */
export async function resumeCommit(conn: Connection, transaction: number, signal: AbortSignal | undefined): Promise<bigint> {
  conn._doubt(1);
  try {
    let wait = 50;
    for (;;) {
      if (signal?.aborted) {
        throw new CommitUnknownError({ cause: signal.reason });
      }
      await sleep(wait, signal);
      if (signal?.aborted) {
        throw new CommitUnknownError({ cause: signal.reason });
      }
      wait = Math.min(wait * 2, 2_000);
      let answer: messages.Answer;
      try {
        answer = await new Promise<messages.Answer>((resolve, reject) => {
          const req: Request = {
            frame: messages.resume(),
            tx: null,
            number: 0,
            sent: false,
            begins: false,
            reading: { integers: 'number' },
            answer: (a) => {
              if (a.kind === 'Error') {
                reject(new DbError(a.failure));
              } else {
                resolve(a);
              }
              return true;
            },
            lost: reject,
          };
          conn._requestNow(req, transaction);
        });
      } catch (err) {
        if (err instanceof DbError && (err.code === 'InDoubt' || err.code === 'TooManyRequests')) {
          continue;
        }
        if (err instanceof DbError && err.code !== 'NoSuch') {
          // The commit's outcome: it failed.
          throw err;
        }
        throw new CommitUnknownError({ cause: err });
      }
      if (answer.kind !== 'Committed') {
        throw new ProtocolError(`a ${answer.kind} in answer to a Resume`);
      }
      return answer.index;
    }
  } finally {
    conn._doubt(-1);
  }
}

/** A transaction on a connection. Its `Begin` is sent at once, or held for a place; its requests
 * are sent behind it without waiting. */
export class Transaction {
  readonly connection: Connection;
  readonly database: string;
  /** Settles when `Began` has come, or the `Begin` failed. Only to wait for it: a failure nobody
   * waits for here comes out of the statements that follow. */
  readonly began: Promise<void>;
  /** @internal */
  readonly _tx: TxState;
  readonly #uploads: UploadResolver;
  #rolling: Promise<void> | null = null;

  /** @internal Use `connection.begin`. */
  constructor(conn: Connection, database: string, options: BeginOptions = {}) {
    if (typeof database !== 'string') {
      throw new TypeError('the database is a string');
    }
    const frame = messages.begin(database);
    this.connection = conn;
    this.database = database;
    this.#uploads = uploadResolver(conn, database);
    const tx = conn._transaction(database);
    this._tx = tx;
    this.began = new Promise<void>((resolve, reject) => {
      const req: Request = {
        frame,
        tx,
        number: 0,
        sent: false,
        begins: true,
        reading: { integers: 'number' },
        answer: (answer) => {
          if (answer.kind === 'Began') {
            resolve();
          } else if (answer.kind === 'Error') {
            const err = new DbError({ ...answer.failure, ended: true });
            conn._endTx(tx, err);
            reject(err);
          } else {
            throw new ProtocolError(`a ${answer.kind} in answer to a Begin`);
          }
          return true;
        },
        lost: reject,
      };
      conn._request(req);
    });
    this.began.catch(() => {});
    const signal = options.signal;
    if (signal !== undefined) {
      const stop = () => {
        const why = new DbError(libraryFailure(codes.Cancelled, 'the wait for a place was stopped', { ended: true }), {
          cause: signal.reason,
        });
        conn._dropHeld(tx, why);
      };
      if (signal.aborted) {
        stop();
      } else {
        signal.addEventListener('abort', stop, { once: true });
        void tx.ended.then(() => signal.removeEventListener('abort', stop));
      }
    }
  }

  /** The transaction's number, once its `Begin` has gone; 0 before. */
  get number(): number {
    return this._tx.number;
  }

  /** `'held'` (its `Begin` waits for a place), `'open'` or `'ended'`. */
  get state(): 'held' | 'open' | 'ended' {
    return this._tx.state;
  }

  /** A `Commit` or a `Rollback` asked for, which it takes nothing after. */
  get ending(): 'commit' | 'rollback' | null {
    return this._tx.ending;
  }

  /** Settles once the transaction is over, however it ended. */
  get done(): Promise<void> {
    return this._tx.ended;
  }

  /** Why it ended, where it ended with a failure. */
  get endedBy(): DbError | null {
    return this._tx.endedBy;
  }

  #running(sql: string, options: StatementOptions): Running {
    return {
      conn: this.connection,
      tx: this._tx,
      sql,
      integers: options.integers ?? this.connection.integers,
      rowMode: options.rowMode ?? 'array',
      references: options.references ?? false,
    };
  }

  /** Runs a statement, and gives its whole result. */
  execute<R = Row>(sql: string, params?: Params | null, options: StatementOptions = {}): Promise<Result<R>> {
    const refused = refusal(this.connection, this._tx);
    if (refused !== null) {
      return Promise.reject(refused);
    }
    if (options.signal?.aborted === true) {
      return Promise.reject(cancelledBeforeSent());
    }
    let frame: Buffer;
    try {
      frame = messages.execute(
        { sql, ...splitParams(params), references: options.references ?? false, window: 0, timeoutMs: timeoutOf(options.timeout) },
        this.#uploads,
      );
      this.connection._check(frame);
    } catch (err) {
      return Promise.reject(err);
    }
    const { req, result } = wholeResult<R>(this.#running(sql, options), frame, options.signal);
    this.connection._request(req);
    return result;
  }

  /** Runs a statement, and streams its rows by windows. */
  query<R = Row>(sql: string, params?: Params | null, options: QueryOptions = {}): Query<R> {
    const window = options.window ?? WINDOW;
    let frame: Buffer | Error;
    const refused = refusal(this.connection, this._tx);
    if (refused !== null) {
      frame = refused;
    } else if (options.signal?.aborted === true) {
      frame = cancelledBeforeSent();
    } else {
      try {
        if (!Number.isInteger(window) || window < 1 || window > MAX_U32) {
          throw new RangeError(`a window of ${window} bytes`);
        }
        frame = messages.execute(
          { sql, ...splitParams(params), references: options.references ?? false, window, timeoutMs: timeoutOf(options.timeout) },
          this.#uploads,
        );
        this.connection._check(frame);
      } catch (err) {
        frame = err instanceof Error ? err : new Error(String(err));
      }
    }
    return new Query<R>(this.#running(sql, options), frame, window, options.signal);
  }

  /** Runs statements as one request; `commit: true` ends it with a `Commit`. */
  batch(statements: readonly BatchStatement[], options: BatchOptions & { commit?: boolean; ifNoneFailed?: boolean } = {}): Promise<BatchResults> {
    return txBatch(this, statements, options);
  }

  /** @internal What a parameter that is an upload is sent as. */
  get _uploads(): UploadResolver {
    return this.#uploads;
  }

  /** Commits: the entry's index in the database's log. A commit in doubt is resumed until it has an
   * outcome; a connection lost while it waits is `CommitUnknownError`. */
  commit(options: CommitOptions = {}): Promise<{ index: bigint }> {
    const conn = this.connection;
    const tx = this._tx;
    const refused = refusal(conn, tx);
    if (refused !== null) {
      return Promise.reject(refused);
    }
    const flag = options.ifNoneFailed ?? tx.unanswered > 0;
    tx.ending = 'commit';
    return new Promise((resolve, reject) => {
      const req: Request = {
        frame: messages.commit(flag),
        tx,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: 'number' },
        answer: (answer) => {
          if (answer.kind === 'Committed') {
            conn._endTx(tx, null);
            resolve({ index: answer.index });
          } else if (answer.kind === 'Error') {
            const err = statementFailure(conn, tx, answer.failure, undefined);
            conn._endTx(tx, err);
            if (err.code === 'InDoubt' && answer.failure.code === codes.InDoubt) {
              resumeCommit(conn, tx.number, options.signal).then((index) => resolve({ index }), reject);
            } else {
              reject(err);
            }
          } else {
            throw new ProtocolError(`a ${answer.kind} in answer to a Commit`);
          }
          return true;
        },
        lost: (err) => reject(req.sent ? new CommitUnknownError({ cause: err }) : err),
      };
      tx.commitRequest = req;
      conn._request(req);
    });
  }

  /** Rolls back. A transaction the server has ended is not asked again. */
  rollback(): Promise<void> {
    const conn = this.connection;
    const tx = this._tx;
    if (tx.state === 'ended') {
      return Promise.resolve();
    }
    if (this.#rolling !== null) {
      return this.#rolling;
    }
    if (tx.ending === 'commit') {
      return Promise.reject(new DbError(libraryFailure(codes.NoTransaction, 'the transaction is committing: it cannot be rolled back', { ended: true })));
    }
    if (tx.state === 'held' && conn._dropHeld(tx, new DbError(libraryFailure(codes.NoTransaction, 'the transaction was rolled back before it began', { ended: true })))) {
      return Promise.resolve();
    }
    tx.ending = 'rollback';
    this.#rolling = new Promise<void>((resolve) => {
      const req: Request = {
        frame: messages.rollback(),
        tx,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: 'number' },
        answer: (answer) => {
          if (answer.kind === 'Error') {
            statementFailure(conn, tx, answer.failure, undefined);
          }
          conn._endTx(tx, null);
          resolve();
          return true;
        },
        // The server rolls back what a lost connection had open.
        lost: () => resolve(),
      };
      tx.rollbackRequest = req;
      conn._request(req);
    });
    return this.#rolling;
  }

  /** Rolled back when its scope ends, if still open. */
  async [Symbol.asyncDispose](): Promise<void> {
    if (this._tx.state !== 'ended' && this._tx.ending === null) {
      await this.rollback();
    }
  }
}

/**
 * Runs `fn` in a transaction, and commits. It is run again, from its `Begin`, only where a failure
 * has **retry** set (from the `Begin`, a statement or the commit), with a random wait from 2 ms
 * growing to 250 ms, up to `attempts`; the function's own errors roll back and are thrown.
 */
export async function runTransaction<T>(
  conn: Connection,
  database: string,
  fn: (tx: Transaction) => Promise<T> | T,
  options: RetryOptions & { commit?: CommitOptions } = {},
): Promise<T> {
  const attempts = options.attempts ?? ATTEMPTS;
  for (let attempt = 1; ; attempt++) {
    const tx = new Transaction(conn, database);
    try {
      const value = await fn(tx);
      if (tx.state !== 'ended' && tx.ending === null) {
        await tx.commit(options.commit);
      }
      return value;
    } catch (err) {
      if (tx.state !== 'ended' && tx.ending !== 'commit') {
        await tx.rollback().catch(() => {});
      }
      if (!worthAnother(err) || attempt >= attempts || options.signal?.aborted === true) {
        throw err;
      }
      await pause(attempt, options.signal);
    }
  }
}

export { Query };
export type { Result, BatchStatement, BatchOptions, BatchResults };
