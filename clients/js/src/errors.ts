/**
 * The errors the library gives (section 11 of `docs/js-client-plan.md`).
 */

import { codeName } from './protocol/codes.js';
import type { Result } from './result.js';

/** A failure as the server sends one. */
export interface Failure {
  code: number;
  ended: boolean;
  retry: boolean;
  text: string;
  /** In bytes of UTF-8, as the server counts them. */
  span: [number, number] | null;
  details: [string, string][];
}

/** The UTF-16 offset in `text` of the UTF-8 byte offset `bytes`: a byte within a character is
 * taken as the character's start. */
export function utf16Offset(text: string, bytes: number): number {
  let at = 0;
  let i = 0;
  while (i < text.length && at < bytes) {
    const unit = text.charCodeAt(i);
    let len: number;
    let units = 1;
    if (unit < 0x80) {
      len = 1;
    } else if (unit < 0x800) {
      len = 2;
    } else if (unit >= 0xd800 && unit <= 0xdbff && i + 1 < text.length) {
      const next = text.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        len = 4;
        units = 2;
      } else {
        len = 3;
      }
    } else {
      len = 3;
    }
    if (at + len > bytes) {
      break;
    }
    at += len;
    i += units;
  }
  return i;
}

/** The server's `Error`, `Ended` or `Goodbye`. */
export class DbError extends Error {
  /** The code's name, such as `'Conflict'`, or its number as text for a code the library does not
   * know. */
  readonly code: string;
  /** The code's number, such as 400. */
  readonly number: number;
  /** The transaction is over, or was never begun. */
  readonly ended: boolean;
  /** The same transaction, run again from `Begin`, may succeed. */
  readonly retry: boolean;
  /** What the failure names: `table`, `index`, `column`, `name`, `found`, `part`. */
  readonly details: Readonly<Record<string, string>>;
  /** The part of the statement the failure is about, in UTF-16 units of `statement`. */
  readonly span: readonly [number, number] | null;
  /** The same in bytes of UTF-8, as the server sent it. */
  readonly byteSpan: readonly [number, number] | null;
  /** The statement's text, where the failure is a statement's. */
  readonly statement: string | undefined;

  constructor(failure: Failure, options: { statement?: string | undefined; cause?: unknown } = {}) {
    super(failure.text, options.cause === undefined ? undefined : { cause: options.cause });
    this.name = 'DbError';
    this.code = codeName(failure.code);
    this.number = failure.code;
    this.ended = failure.ended;
    this.retry = failure.retry;
    const details: Record<string, string> = {};
    for (const [name, value] of failure.details) {
      details[name] = value;
    }
    this.details = details;
    this.byteSpan = failure.span;
    this.statement = options.statement;
    if (failure.span !== null && options.statement !== undefined) {
      const [start, end] = failure.span;
      this.span = [utf16Offset(options.statement, start), utf16Offset(options.statement, end)];
    } else {
      this.span = null;
    }
  }

  /** The failure it was made from. */
  get failure(): Failure {
    return {
      code: this.number,
      ended: this.ended,
      retry: this.retry,
      text: this.message,
      span: this.byteSpan === null ? null : [this.byteSpan[0], this.byteSpan[1]],
      details: Object.entries(this.details),
    };
  }
}

/** A failure of the library's own, with a code of the protocol's. */
export function libraryFailure(code: number, text: string, flags: { ended?: boolean; retry?: boolean } = {}): Failure {
  return { code, text, ended: flags.ended ?? false, retry: flags.retry ?? false, span: null, details: [] };
}

/** A batch's part failed. */
export class BatchError extends DbError {
  /** The part that failed, counted from 0. */
  readonly part: number;
  /** The results of the statements of the parts before it. */
  readonly results: Result[];

  constructor(failure: Failure, part: number, results: Result[], options: { statement?: string | undefined; cause?: unknown } = {}) {
    super(failure, options);
    this.name = 'BatchError';
    this.part = part;
    this.results = results;
  }
}

/** The connection was lost while a commit waited for its outcome, or the asking was stopped: it may
 * have been made, or not. */
export class CommitUnknownError extends Error {
  constructor(options: { cause?: unknown } = {}) {
    super(
      'the outcome of the commit is unknown: it may have been made, or not. To know, write a row ' +
        "with an id of the client's own in the same transaction, and look for it after connecting again",
      options.cause === undefined ? undefined : { cause: options.cause },
    );
    this.name = 'CommitUnknownError';
  }
}

/** The connection closed or failed, could not be made, or was closed by the caller. */
export class ConnectionError extends Error {
  /** What the server said when it closed the connection (`Goodbye`), where it said anything. */
  readonly failure: DbError | undefined;

  constructor(message: string, options: { cause?: unknown; failure?: DbError | undefined } = {}) {
    super(message, options.cause === undefined ? undefined : { cause: options.cause });
    this.name = 'ConnectionError';
    this.failure = options.failure;
  }
}

/** The server sent what is no frame, or no message. The connection is closed. */
export class ProtocolError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ProtocolError';
  }
}

/** An INTEGER read past 2^53 - 1, which a `number` cannot hold. */
export class IntegerRangeError extends Error {
  /** The column's name. */
  readonly column: string;
  /** The row of the result, counted from 0. */
  readonly row: number;
  /** The value. */
  readonly value: bigint;

  constructor(column: string, row: number, value: bigint) {
    super(
      `the INTEGER ${value} of column ${JSON.stringify(column)}, row ${row}, is past 2^53 - 1: ` +
        "read it with integers: 'bigint'",
    );
    this.name = 'IntegerRangeError';
    this.column = column;
    this.row = row;
    this.value = value;
  }
}

/** A pool found no place for a transaction in time. */
export class PoolTimeoutError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'PoolTimeoutError';
  }
}
