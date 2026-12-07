/**
 * Batches (section 8 of `docs/js-client-plan.md`): statements as one request, its answers sent
 * once it has ended, its results whole. It stops at the first part that fails.
 */

import type { Connection, Request, TxState } from './connection.js';
import { cancelledBeforeSent } from './connection.js';
import { BatchError, CommitUnknownError, DbError, IntegerRangeError, ProtocolError, libraryFailure } from './errors.js';
import { codes } from './protocol/codes.js';
import { MAX_PARTS } from './protocol/frames.js';
import * as messages from './protocol/messages.js';
import type { Column, Params, Part } from './protocol/messages.js';
import { splitParams } from './protocol/messages.js';
import type { Integers, UploadResolver } from './protocol/values.js';
import { uploadResolver } from './large.js';
import { Holding, asObjects, duplicateName, readingOf, statementFailure } from './result.js';
import type { Result, Row, RowMode } from './result.js';
import { ATTEMPTS, pause, worthAnother } from './retry.js';
import type { RetryOptions } from './retry.js';
import type { Transaction } from './transaction.js';
import { refusal, resumeCommit, timeoutOf } from './transaction.js';

/** A statement of a batch. */
export interface BatchStatement {
  sql: string;
  params?: Params | null;
  /** Large BLOBs given by reference: only in a batch that leaves its transaction open. */
  references?: boolean;
  /** How long it may run, in ms. */
  timeout?: number;
}

export interface BatchOptions {
  integers?: Integers;
  rowMode?: RowMode;
  /**
   * Stops the batch: not sent if it has not gone, and `Cancel` sent if it has, which fails the
   * part running or the next with `Cancelled` (a `Commit` begun is not stopped). It stops the asking
   * after a `Commit` part in doubt too, as `commit()`'s does; and a batch of its own transaction
   * runs no more attempts after it.
   */
  signal?: AbortSignal;
}

/** The results of a batch's statements, in order; `index` the commit's, if it committed. Their
 * references share one `discard()`. */
export type BatchResults = Result[] & { index: bigint | undefined; discard(): Promise<void> };

type PartKind = 'begin' | 'execute' | 'commit' | 'rollback';

interface Plan {
  conn: Connection;
  tx: TxState;
  kinds: PartKind[];
  /** Each part's statement, where it is one. */
  sqls: (string | undefined)[];
  integers: Integers;
  rowMode: RowMode;
  references: boolean;
  signal: AbortSignal | undefined;
}

function statementPart(statement: BatchStatement, ends: boolean): Part {
  if (statement === null || typeof statement !== 'object' || typeof statement.sql !== 'string') {
    throw new TypeError('a batch statement is { sql, params }');
  }
  if (statement.references === true && ends) {
    throw new TypeError("references end with their transaction, which the batch ends: a batch that ends its transaction takes none");
  }
  return {
    execute: {
      sql: statement.sql,
      ...splitParams(statement.params),
      references: statement.references ?? false,
      window: 0,
      timeoutMs: timeoutOf(statement.timeout),
    },
  };
}

/** The request of a batch, and its promise. */
function batchRequest(plan: Plan, frame: Buffer): { req: Request; done: Promise<BatchResults> } {
  const { conn, tx, kinds, sqls } = plan;
  const commits = kinds.includes('commit');
  const ends = commits || kinds.includes('rollback');
  const statements = kinds.filter((kind) => kind === 'execute').length;
  let part = 0;
  let columns: Column[] = [];
  let rows: unknown[][] = [];
  let error: Error | null = null;
  const results: { columns: Column[]; rows: unknown[][]; changed: number }[] = [];
  let index: bigint | undefined;
  let holding: Holding | null = null;
  const refs = { given: false, holding: () => holding };
  let settle!: { resolve: (r: BatchResults) => void; reject: (err: unknown) => void };
  const done = new Promise<BatchResults>((resolve, reject) => {
    settle = { resolve, reject };
  });
  let answered = false;
  const finished = () => {
    if (!answered) {
      answered = true;
      tx.unanswered -= statements;
    }
  };
  const made = (): BatchResults => {
    const held = holding;
    const discard = () => held?.discard() ?? Promise.resolve();
    const out = results.map(
      (r): Result => ({
        columns: r.columns,
        rows: (plan.rowMode === 'object' ? asObjects(r.columns, r.rows) : r.rows) as Row[],
        changed: r.changed,
        discard,
        [Symbol.asyncDispose]: discard,
      }),
    ) as BatchResults;
    out.index = index;
    out.discard = discard;
    return out;
  };
  const req: Request = {
    frame,
    tx,
    number: 0,
    sent: false,
    begins: kinds[0] === 'begin',
    reading: readingOf({ conn, tx, sql: '', integers: plan.integers, rowMode: plan.rowMode, references: plan.references }, refs),
    answer(answer): boolean {
      const kind = kinds[part];
      const expect = (k: PartKind) => {
        if (kind !== k) {
          throw new ProtocolError(`a ${answer.kind} in answer to a batch's part ${part}, a ${kind}`);
        }
      };
      switch (answer.kind) {
        case 'Began':
          expect('begin');
          part += 1;
          break;
        case 'Columns':
          expect('execute');
          columns = answer.columns;
          if (plan.rowMode === 'object' && error === null) {
            const twice = duplicateName(columns);
            if (twice !== null) {
              error = new TypeError(`two columns named ${JSON.stringify(twice)}: rows as objects cannot hold both`);
            }
          }
          return false;
        case 'Rows':
          expect('execute');
          if (error === null && answer.outOfRange !== null) {
            const bad = answer.outOfRange;
            error = new IntegerRangeError(columns[bad.column]?.name ?? String(bad.column), rows.length + bad.row, bad.value);
          }
          for (const row of answer.rows) {
            rows.push(row);
          }
          return false;
        case 'Done':
          expect('execute');
          results.push({ columns, rows, changed: answer.changed });
          columns = [];
          rows = [];
          part += 1;
          break;
        case 'Committed':
          expect('commit');
          index = answer.index;
          part += 1;
          break;
        case 'Ok':
          expect('rollback');
          part += 1;
          break;
        case 'Error': {
          finished();
          const failure = answer.failure;
          const at = Number(answer.failure.details.find(([name]) => name === 'part')?.[1] ?? part);
          if (failure.code === codes.NoTransaction) {
            settle.reject(statementFailure(conn, tx, failure, sqls[at]));
            return true;
          }
          const err = new BatchError(failure, at, made(), { statement: sqls[at] });
          if (failure.ended) {
            conn._endTx(tx, err);
          } else if (tx.commitRequest === req) {
            // It stopped before its `Commit`: the transaction is open, for its caller to go on or
            // roll back.
            tx.ending = null;
            tx.commitRequest = null;
          }
          if (refs.given && tx.state !== 'ended') {
            holding = new Holding(conn, tx, req.number);
            void holding.discard();
          }
          // Its `Commit` part in doubt: the server keeps it under the batch's transaction number.
          if (failure.code === codes.InDoubt && kinds[at] === 'commit') {
            resumeCommit(conn, tx.number, plan.signal).then(
              (committed) => {
                index = committed;
                if (error !== null) {
                  // Committed, but a value could not be given.
                  settle.reject(error);
                } else {
                  settle.resolve(made());
                }
              },
              (outcome: unknown) => {
                settle.reject(outcome instanceof DbError && !(outcome instanceof BatchError) ? new BatchError(outcome.failure, at, made(), { statement: undefined }) : outcome);
              },
            );
          } else {
            settle.reject(err);
          }
          return true;
        }
        default:
          throw new ProtocolError(`a ${answer.kind} in answer to a batch`);
      }
      if (part < kinds.length) {
        return false;
      }
      finished();
      if (ends) {
        conn._endTx(tx, null);
      } else if (refs.given) {
        holding = new Holding(conn, tx, req.number);
      }
      if (error !== null) {
        void holding?.discard();
        settle.reject(error);
      } else {
        settle.resolve(made());
      }
      return true;
    },
    lost(err: Error): void {
      finished();
      settle.reject(req.sent && commits ? new CommitUnknownError({ cause: err }) : err);
    },
  };
  tx.unanswered += statements;
  // A signal aborted already is refused by the caller, before anything is sent.
  const signal = plan.signal;
  if (signal !== undefined && !signal.aborted) {
    const stop = () => {
      if (req.sent) {
        conn._cancel(req.number);
      } else if (req.begins && tx.state === 'held') {
        // Waiting for a place: its transaction never begins, and the request is told so.
        conn._dropHeld(tx, new DbError(libraryFailure(codes.Cancelled, 'the batch was cancelled before it was sent', { ended: true })));
      } else if (conn._unqueue(req)) {
        finished();
        if (tx.commitRequest === req) {
          tx.ending = null;
          tx.commitRequest = null;
        }
        settle.reject(cancelledBeforeSent());
      }
    };
    signal.addEventListener('abort', stop, { once: true });
    const unlisten = () => signal.removeEventListener('abort', stop);
    done.then(unlisten, unlisten);
  }
  return { req, done };
}

/** A batch in a transaction open, which it may end with a `Commit`. */
export function txBatch(
  transaction: Transaction,
  statements: readonly BatchStatement[],
  options: BatchOptions & { commit?: boolean; ifNoneFailed?: boolean } = {},
): Promise<BatchResults> {
  const conn = transaction.connection;
  const tx = transaction._tx;
  const refused = refusal(conn, tx);
  if (refused !== null) {
    return Promise.reject(refused);
  }
  if (options.signal?.aborted === true) {
    return Promise.reject(cancelledBeforeSent());
  }
  const commit = options.commit ?? false;
  let frame: Buffer;
  let parts: Part[];
  try {
    if (!Array.isArray(statements)) {
      throw new TypeError('a batch is an array of statements');
    }
    parts = statements.map((statement) => statementPart(statement, commit));
    if (commit) {
      parts.push({ commit: options.ifNoneFailed ?? tx.unanswered > 0 });
    }
    if (parts.length > MAX_PARTS) {
      throw new RangeError(`a batch of ${parts.length} parts, past the most, ${MAX_PARTS}`);
    }
    frame = messages.batch(parts, transaction._uploads);
    // Before the transaction is marked as committing.
    conn._check(frame);
  } catch (err) {
    return Promise.reject(err);
  }
  const kinds: PartKind[] = parts.map((part) => ('execute' in part ? 'execute' : 'commit'));
  const { req, done } = batchRequest(
    {
      conn,
      tx,
      kinds,
      sqls: statements.map((statement) => statement.sql),
      integers: options.integers ?? conn.integers,
      rowMode: options.rowMode ?? 'array',
      references: statements.some((statement) => statement.references === true),
      signal: options.signal,
    },
    frame,
  );
  if (commit) {
    tx.ending = 'commit';
    tx.commitRequest = req;
  }
  conn._request(req);
  return done;
}

/**
 * A batch of its own transaction: its own `Begin` and `Commit`. One that fails and leaves its
 * transaction open is rolled back; on **retry** it is sent again as it is under a new transaction
 * number, up to `attempts`.
 */
export async function connBatch(
  conn: Connection,
  database: string,
  statements: readonly BatchStatement[],
  options: BatchOptions & RetryOptions = {},
): Promise<BatchResults> {
  if (typeof database !== 'string') {
    throw new TypeError('the database is a string');
  }
  if (!Array.isArray(statements)) {
    throw new TypeError('a batch is an array of statements');
  }
  const uploads: UploadResolver = uploadResolver(conn, database);
  const parts: Part[] = [{ begin: database }, ...statements.map((statement) => statementPart(statement, true)), { commit: false }];
  if (parts.length > MAX_PARTS) {
    throw new RangeError(`a batch of ${parts.length} parts, past the most, ${MAX_PARTS}`);
  }
  const frame = messages.batch(parts, uploads);
  // Before a transaction is made for it.
  conn._check(frame);
  const kinds: PartKind[] = parts.map((part) => ('begin' in part ? 'begin' : 'execute' in part ? 'execute' : 'commit'));
  const sqls = [undefined, ...statements.map((statement) => statement.sql), undefined];
  const attempts = options.attempts ?? ATTEMPTS;
  for (let attempt = 1; ; attempt++) {
    if (attempt === 1 && options.signal?.aborted === true) {
      throw cancelledBeforeSent();
    }
    const tx = conn._transaction(database);
    const { req, done } = batchRequest(
      {
        conn,
        tx,
        kinds,
        sqls,
        integers: options.integers ?? conn.integers,
        rowMode: options.rowMode ?? 'array',
        references: false,
        signal: options.signal,
      },
      // Its numbers are put in as it is sent: a frame of its own each time.
      Buffer.from(frame),
    );
    tx.ending = 'commit';
    tx.commitRequest = req;
    conn._request(req);
    try {
      return await done;
    } catch (err) {
      // Nobody holds it: a failure that left it open is rolled back.
      if (tx.state !== 'ended') {
        conn._rollbackQuietly(tx);
      }
      if (!worthAnother(err) || attempt >= attempts || options.signal?.aborted === true) {
        throw err;
      }
      await pause(attempt, options.signal);
    }
  }
}

/** A statement alone in a batch of its own transaction: one round trip, a conflict run again. */
export async function connRun(
  conn: Connection,
  database: string,
  sql: string,
  params?: Params | null,
  options: BatchOptions & RetryOptions & { timeout?: number } = {},
): Promise<Result> {
  const statement: BatchStatement = options.timeout === undefined ? { sql, params } : { sql, params, timeout: options.timeout };
  const results = await connBatch(conn, database, [statement], options);
  return results[0]!;
}
