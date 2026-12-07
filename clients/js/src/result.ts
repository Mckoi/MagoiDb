/**
 * Results: whole (`execute`), and streamed by windows (`query`), with `Fetch` and `Discard`
 * (section 6 of `docs/js-client-plan.md`).
 */

import type { Connection, Holder, Request, TxState } from './connection.js';
import { cancelledBeforeSent } from './connection.js';
import { DbError, IntegerRangeError, ProtocolError, libraryFailure } from './errors.js';
import type { Failure } from './errors.js';
import { codes } from './protocol/codes.js';
import * as messages from './protocol/messages.js';
import type { Answer, Column, Reading } from './protocol/messages.js';
import type { Integers } from './protocol/values.js';
import { Reference } from './large.js';

/** A value as a result gives it. */
export type Value = null | number | bigint | string | boolean | Uint8Array | Reference;

/** A row: an array of values, in the order of the columns. */
export type Row = Value[];

/** How rows are given: arrays (the default), or objects by column name. */
export type RowMode = 'array' | 'object';

/** A whole result. */
export interface Result<R = Row> {
  /** The columns: each a name and a type, `null` for none. */
  readonly columns: Column[];
  readonly rows: R[];
  /** The rows the statement changed. */
  readonly changed: number;
  /** Lets go of the references the result gave. It does nothing for a result with none. */
  discard(): Promise<void>;
  [Symbol.asyncDispose](): Promise<void>;
}

/** Why a request of a transaction failed: a failure that ends it ends it, and a `NoTransaction`
 * after its end is given as its end's failure, the `NoTransaction` its cause. */
export function statementFailure(conn: Connection, tx: TxState, failure: Failure, statement: string | undefined): DbError {
  if (failure.code === codes.NoTransaction) {
    const own = new DbError(failure, { statement });
    if (tx.state !== 'ended') {
      // It ended before the client heard why.
      conn._endTx(tx, new DbError({ ...failure, ended: true }, { statement }));
    }
    return conn._endedError(tx, own);
  }
  const err = new DbError(failure, { statement });
  if (failure.ended) {
    conn._endTx(tx, err);
  }
  return err;
}

/** A request's number held past its last answer, for a paused result or references, until it is
 * let go of or its transaction ends. */
export class Holding implements Holder {
  #letGo = false;
  #discarding: Promise<void> | null = null;

  constructor(
    readonly conn: Connection,
    readonly tx: TxState,
    readonly number: number,
  ) {
    conn._hold(number, this, tx);
  }

  /** Whether what it held is let go of. */
  get isReleased(): boolean {
    return this.#letGo;
  }

  /** The connection lets go of it: its transaction or the connection has ended. */
  letGo(): void {
    this.#release();
  }

  /** Lets go of what is held: `Discard`, its answer `Ok` or `NoSuch` alike. */
  discard(): Promise<void> {
    if (this.#letGo) {
      return Promise.resolve();
    }
    this.#discarding ??= new Promise<void>((resolve) => {
      const done = () => {
        this.#release();
        resolve();
      };
      const req: Request = {
        frame: messages.discard(this.number),
        tx: this.tx,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: 'number' },
        answer: () => {
          done();
          return true;
        },
        lost: done,
      };
      this.conn._request(req);
    });
    return this.#discarding;
  }

  #release(): void {
    if (!this.#letGo) {
      this.#letGo = true;
      this.conn._release(this.number, this, this.tx);
    }
  }
}

/** Two columns of one name, which rows as objects cannot hold. */
export function duplicateName(columns: Column[]): string | null {
  const seen = new Set<string>();
  for (const { name } of columns) {
    if (seen.has(name)) {
      return name;
    }
    seen.add(name);
  }
  return null;
}

export function asObjects(columns: Column[], rows: unknown[][]): Record<string, unknown>[] {
  return rows.map((row) => {
    const object: Record<string, unknown> = {};
    columns.forEach((column, i) => {
      object[column.name] = row[i];
    });
    return object;
  });
}

/** What a statement is run with. */
export interface Running {
  conn: Connection;
  tx: TxState;
  sql: string;
  integers: Integers;
  rowMode: RowMode;
  references: boolean;
}

/** How a statement's values are read: references made as they come. */
export function readingOf(run: Running, refs: { given: boolean; holding: () => Holding | null }): Reading {
  return {
    integers: run.integers,
    references: run.references
      ? (id, length) => {
          refs.given = true;
          return new Reference(run.conn, run.tx, id, length, refs.holding);
        }
      : undefined,
  };
}

/** The request of a statement whose result comes whole: its promise settles at its last answer. */
export function wholeResult<R>(run: Running, frame: Buffer, signal: AbortSignal | undefined): { req: Request; result: Promise<Result<R>> } {
  const { conn, tx, sql } = run;
  let columns: Column[] = [];
  let rows: unknown[][] = [];
  let error: Error | null = null;
  let holding: Holding | null = null;
  const refs = { given: false, holding: () => holding };
  let settle!: { resolve: (r: Result<R>) => void; reject: (err: unknown) => void };
  const result = new Promise<Result<R>>((resolve, reject) => {
    settle = { resolve, reject };
  });
  let stop: (() => void) | undefined;
  const finished = () => {
    tx.unanswered -= 1;
    if (stop !== undefined) {
      signal?.removeEventListener('abort', stop);
    }
  };
  const req: Request = {
    frame,
    tx,
    number: 0,
    sent: false,
    begins: false,
    reading: readingOf(run, refs),
    answer(answer: Answer): boolean {
      switch (answer.kind) {
        case 'Columns':
          columns = answer.columns;
          if (run.rowMode === 'object' && error === null) {
            const twice = duplicateName(columns);
            if (twice !== null) {
              error = new TypeError(`two columns named ${JSON.stringify(twice)}: rows as objects cannot hold both`);
            }
          }
          return false;
        case 'Rows':
          if (error === null) {
            if (answer.outOfRange !== null) {
              const bad = answer.outOfRange;
              error = new IntegerRangeError(columns[bad.column]?.name ?? String(bad.column), rows.length + bad.row, bad.value);
            } else {
              for (const row of answer.rows) {
                rows.push(row);
              }
            }
          }
          return false;
        case 'Done': {
          finished();
          if (refs.given) {
            holding = new Holding(conn, tx, req.number);
          }
          if (error !== null) {
            void holding?.discard();
            settle.reject(error);
            return true;
          }
          const held = holding;
          const discard = () => held?.discard() ?? Promise.resolve();
          const out = run.rowMode === 'object' ? asObjects(columns, rows) : rows;
          rows = [];
          settle.resolve({
            columns,
            rows: out as R[],
            changed: answer.changed,
            discard,
            [Symbol.asyncDispose]: discard,
          });
          return true;
        }
        case 'Error': {
          finished();
          const failure = statementFailure(conn, tx, answer.failure, sql);
          // References sent before it stay good: nobody can let go of them but the library.
          if (refs.given && tx.state !== 'ended') {
            holding = new Holding(conn, tx, req.number);
            void holding.discard();
          }
          settle.reject(failure);
          return true;
        }
        default:
          throw new ProtocolError(`a ${answer.kind} in answer to a statement`);
      }
    },
    lost(err: Error): void {
      finished();
      settle.reject(err);
    },
  };
  // A signal aborted already is refused by the caller, before anything is sent.
  if (signal !== undefined && !signal.aborted) {
    stop = () => {
      if (conn._unqueue(req)) {
        finished();
        settle.reject(cancelledBeforeSent());
      } else if (req.sent) {
        conn._cancel(req.number);
      }
    };
    signal.addEventListener('abort', stop, { once: true });
  }
  tx.unanswered += 1;
  return { req, result };
}

/** A result read by windows: an async iterable of its rows. */
export class Query<R = Row> implements AsyncIterable<R> {
  /** The columns, once they have come. */
  readonly columns: Promise<Column[]>;
  /** The rows the statement changed, once it has ended. */
  changed: number | undefined;

  readonly #run: Running;
  readonly #window: number;
  #columns: Column[] | null = null;
  #settleColumns!: { resolve: (c: Column[]) => void; reject: (err: unknown) => void };
  #buffer: unknown[][] = [];
  #head = 0;
  /** The rows of the window that came last. */
  #lastWindow = 0;
  #rowsCome = 0;
  /** The `Execute`'s number, once sent: the result's, its pause's and its references'. */
  #number = 0;
  #inFlight: Request | null = null;
  #first = true;
  #paused = false;
  #done = false;
  #error: Error | null = null;
  #thrown = false;
  #abandoned = false;
  #holding: Holding | null = null;
  #refs = { given: false, holding: (): Holding | null => this.#holding };
  #waiter: (() => void) | null = null;
  #ending: Promise<void> | null = null;
  #signal: AbortSignal | undefined;
  #stop: (() => void) | null = null;

  /** @internal */
  constructor(run: Running, frame: Buffer | Error, window: number, signal: AbortSignal | undefined) {
    this.#run = run;
    this.#window = window;
    this.columns = new Promise<Column[]>((resolve, reject) => {
      this.#settleColumns = { resolve, reject };
    });
    // A failure nobody waits for here comes out of the rows.
    this.columns.catch(() => {});
    if (frame instanceof Error) {
      // Refused before anything was sent.
      this.#first = false;
      this.#error = frame;
      this.#abandoned = true;
      this.#done = true;
      this.#settleColumns.reject(frame);
      return;
    }
    run.tx.unanswered += 1;
    const req = this.#request(frame);
    this.#inFlight = req;
    // A signal aborted already is refused by the caller, before anything is sent. One that aborts
    // later is listened to until the rows end.
    if (signal !== undefined && !signal.aborted) {
      this.#signal = signal;
      this.#stop = () => void this.cancel();
      signal.addEventListener('abort', this.#stop, { once: true });
    }
    run.conn._request(req);
  }

  /** Nothing more is listened to: the rows have ended, or are let go of. */
  #unlisten(): void {
    if (this.#stop !== null) {
      this.#signal?.removeEventListener('abort', this.#stop);
      this.#stop = null;
    }
  }

  #request(frame: Buffer): Request {
    const req: Request = {
      frame,
      tx: this.#run.tx,
      number: 0,
      sent: false,
      begins: false,
      reading: readingOf(this.#run, this.#refs),
      answer: (answer) => this.#answer(req, answer),
      lost: (err) => this.#lost(err),
    };
    return req;
  }

  #wake(): void {
    const waiter = this.#waiter;
    this.#waiter = null;
    waiter?.();
  }

  #windowEnded(): void {
    this.#inFlight = null;
    if (this.#first) {
      this.#first = false;
      this.#run.tx.unanswered -= 1;
    }
  }

  #answer(req: Request, answer: Answer): boolean {
    const run = this.#run;
    if (this.#number === 0) {
      this.#number = req.number;
    }
    switch (answer.kind) {
      case 'Columns':
        this.#columns = answer.columns;
        this.#settleColumns.resolve(answer.columns);
        if (run.rowMode === 'object') {
          const twice = duplicateName(answer.columns);
          if (twice !== null) {
            this.#fail(new TypeError(`two columns named ${JSON.stringify(twice)}: rows as objects cannot hold both`));
          }
        }
        return false;
      case 'Rows': {
        if (this.#abandoned) {
          return false;
        }
        let rows = answer.rows;
        if (answer.outOfRange !== null) {
          const bad = answer.outOfRange;
          const name = this.#columns?.[bad.column]?.name ?? String(bad.column);
          this.#fail(new IntegerRangeError(name, this.#rowsCome + bad.row, bad.value));
          rows = rows.slice(0, bad.row);
        }
        for (const row of rows) {
          this.#buffer.push(row);
        }
        this.#rowsCome += rows.length;
        this.#lastWindow += rows.length;
        this.#wake();
        return false;
      }
      case 'Done':
        this.#windowEnded();
        this.#settleColumns.resolve([]);
        this.changed = answer.changed;
        this.#done = true;
        this.#unlisten();
        this.#paused = false;
        if (this.#refs.given) {
          this.#holding ??= new Holding(run.conn, run.tx, this.#number);
        } else if (this.#holding !== null) {
          // Nothing is held under the number now.
          run.conn._release(this.#number, this.#holding, run.tx);
          this.#holding = null;
        }
        if (this.#abandoned) {
          void this.#holding?.discard();
        }
        this.#wake();
        return true;
      case 'Paused':
        this.#windowEnded();
        this.#settleColumns.resolve(this.#columns ?? []);
        this.#paused = true;
        this.#holding ??= new Holding(run.conn, run.tx, this.#number);
        if (this.#abandoned) {
          void this.#holding.discard();
        } else {
          this.#fetchIfTaken();
        }
        this.#wake();
        return true;
      case 'Error': {
        this.#windowEnded();
        this.#paused = false;
        const failure = statementFailure(run.conn, run.tx, answer.failure, run.sql);
        this.#settleColumns.reject(failure);
        if (!(this.#abandoned && failure.code === 'Cancelled')) {
          this.#fail(failure);
        }
        // What was held under the number: references sent stay good until let go of.
        if (this.#refs.given && run.tx.state !== 'ended') {
          this.#holding ??= new Holding(run.conn, run.tx, this.#number);
          void this.#holding.discard();
        } else if (this.#holding !== null) {
          run.conn._release(this.#number, this.#holding, run.tx);
          this.#holding = null;
        }
        this.#wake();
        return true;
      }
      default:
        throw new ProtocolError(`a ${answer.kind} in answer to a statement`);
    }
  }

  #lost(err: Error): void {
    if (this.#inFlight !== null) {
      this.#windowEnded();
    }
    this.#paused = false;
    this.#settleColumns.reject(err);
    this.#fail(err);
    this.#wake();
  }

  /** The stream ends with `err`, after the rows before it: what is held is let go of. */
  #fail(err: Error): void {
    if (this.#error === null) {
      this.#error = err;
    }
    this.#unlisten();
    this.#abandon();
  }

  /** Nothing more is taken: a window in flight is stopped, and what is held let go of once it
   * has ended. */
  #abandon(): void {
    if (this.#abandoned) {
      return;
    }
    this.#abandoned = true;
    this.#unlisten();
    const req = this.#inFlight;
    if (req !== null) {
      if (this.#run.conn._unqueue(req)) {
        this.#windowEnded();
        this.#done = true;
      } else if (req.sent) {
        this.#run.conn._cancel(req.number);
      }
    } else if (this.#holding !== null) {
      void this.#holding.discard();
    }
  }

  /** Sends `Fetch` once the rows of the windows before the last are taken: at most two windows
   * are held. */
  #fetchIfTaken(): void {
    if (!this.#paused || this.#inFlight !== null || this.#abandoned) {
      return;
    }
    if (this.#buffer.length - this.#head > this.#lastWindow) {
      return;
    }
    this.#paused = false;
    this.#lastWindow = 0;
    const run = this.#run;
    if (run.tx.state === 'ended') {
      this.#fail(run.conn._endedError(run.tx));
      return;
    }
    const req = this.#request(messages.fetch(this.#number, this.#window));
    this.#inFlight = req;
    run.conn._request(req);
  }

  #row(row: unknown[]): R {
    if (this.#run.rowMode === 'object') {
      return asObjects(this.#columns ?? [], [row])[0] as R;
    }
    return row as R;
  }

  /** The next row, or the end. */
  async next(): Promise<IteratorResult<R, undefined>> {
    for (;;) {
      if (this.#head < this.#buffer.length) {
        const row = this.#buffer[this.#head]!;
        this.#buffer[this.#head] = [];
        this.#head += 1;
        if (this.#head > 1024 && this.#head * 2 > this.#buffer.length) {
          this.#buffer = this.#buffer.slice(this.#head);
          this.#head = 0;
        }
        this.#fetchIfTaken();
        return { value: this.#row(row), done: false };
      }
      if (this.#error !== null) {
        if (this.#thrown) {
          return { value: undefined, done: true };
        }
        this.#thrown = true;
        throw this.#error;
      }
      if (this.#done || (this.#abandoned && this.#inFlight === null)) {
        return { value: undefined, done: true };
      }
      this.#fetchIfTaken();
      await new Promise<void>((resolve) => {
        this.#waiter = resolve;
      });
    }
  }

  [Symbol.asyncIterator](): AsyncIterator<R, undefined> {
    return {
      next: () => this.next(),
      return: async () => {
        await this.discard();
        return { value: undefined, done: true };
      },
    };
  }

  /** Stops the statement: the window in flight is cancelled, or a paused result let go of. The
   * rows then end with `Cancelled`. */
  async cancel(): Promise<void> {
    if (this.#done || this.#abandoned) {
      return;
    }
    const req = this.#inFlight;
    if (req !== null && !req.sent && this.#run.conn._unqueue(req)) {
      this.#windowEnded();
      this.#error ??= cancelledBeforeSent();
      this.#settleColumns.reject(this.#error);
      this.#abandoned = true;
      this.#unlisten();
      this.#wake();
      return;
    }
    if (req === null) {
      this.#error ??= new DbError(libraryFailure(codes.Cancelled, 'the statement was cancelled while its result was paused'));
      this.#abandon();
      this.#wake();
      return;
    }
    // The server answers the window `Cancelled`, which ends the rows.
    this.#run.conn._cancel(req.number);
  }

  /** Lets go of the rows not taken and of the references the result gave, and ends the rows. */
  discard(): Promise<void> {
    this.#ending ??= (async () => {
      this.#abandon();
      this.#buffer = [];
      this.#head = 0;
      this.#wake();
      // The window in flight ends first; what is held is then let go of.
      while (this.#inFlight !== null) {
        await new Promise<void>((resolve) => {
          const before = this.#waiter;
          this.#waiter = () => {
            before?.();
            resolve();
          };
        });
      }
      await this.#holding?.discard();
    })();
    return this.#ending;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.discard();
  }
}
