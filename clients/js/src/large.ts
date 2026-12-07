/**
 * Large values (section 9 of `docs/js-client-plan.md`): uploads, sent from a source with the
 * server's credit kept exactly, and references, read back as a stream.
 */

import { Readable } from 'node:stream';

import type { Connection, Holder, Request, TxState } from './connection.js';
import { ConnectionError, DbError, ProtocolError } from './errors.js';
import { HEADER, setNumbers } from './protocol/frames.js';
import * as messages from './protocol/messages.js';
import type { UploadResolver } from './protocol/values.js';
import { ATTEMPTS, pause } from './retry.js';
import type { Holding } from './result.js';
import { statementFailure } from './result.js';

/** The most bytes a `Data` frame holds on `conn`: what one `Read` asks for, and what one piece of
 * an upload sends. */
function mostData(conn: Connection): number {
  return conn.limits.frame - HEADER - 4;
}

/** What a reference's stream reads at a time. */
const STREAM_PIECE = 1 << 20;

/** A large BLOB of a result, by reference: read while its transaction is open, and until its
 * result's `discard()`. */
export class Reference {
  /** The value's length in bytes. */
  readonly length: number;
  readonly #conn: Connection;
  readonly #tx: TxState;
  readonly #id: bigint;
  readonly #holding: () => Holding | null;

  /** @internal */
  constructor(conn: Connection, tx: TxState, id: bigint, length: number, holding: () => Holding | null) {
    this.#conn = conn;
    this.#tx = tx;
    this.#id = id;
    this.length = length;
    this.#holding = holding;
  }

  /** `length` bytes from `offset`, or as many as there are: at most what one frame holds. */
  read(offset = 0, length = this.length - offset): Promise<Buffer> {
    if (!Number.isSafeInteger(offset) || offset < 0 || !Number.isSafeInteger(length) || length < 0) {
      return Promise.reject(new RangeError('an offset and a length are whole numbers, not below 0'));
    }
    const tx = this.#tx;
    const conn = this.#conn;
    if (tx.state === 'ended' || tx.ending !== null) {
      return Promise.reject(conn._endedError(tx));
    }
    if (this.#holding()?.isReleased === true) {
      return Promise.reject(new TypeError("the reference's result was discarded"));
    }
    return new Promise<Buffer>((resolve, reject) => {
      const req: Request = {
        frame: messages.read(this.#id, offset, Math.min(length, mostData(conn))),
        tx,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: 'number' },
        answer: (answer) => {
          if (answer.kind === 'Data') {
            resolve(answer.bytes);
          } else if (answer.kind === 'Error') {
            reject(statementFailure(conn, tx, answer.failure, undefined));
          } else {
            throw new ProtocolError(`a ${answer.kind} in answer to a Read`);
          }
          return true;
        },
        lost: reject,
      };
      conn._request(req);
    });
  }

  /** The value as a stream, from `start` to `end` (not included), read 1 MiB at a time, one read
   * ahead. */
  stream(options: { start?: number; end?: number } = {}): Readable {
    const end = Math.min(options.end ?? this.length, this.length);
    let offset = options.start ?? 0;
    const next = (): Promise<Buffer> | null => {
      if (offset >= end) {
        return null;
      }
      const len = Math.min(STREAM_PIECE, end - offset);
      const piece = this.read(offset, len);
      piece.catch(() => {});
      offset += len;
      return piece;
    };
    let ahead: Promise<Buffer> | null | undefined;
    return new Readable({
      highWaterMark: STREAM_PIECE,
      read() {
        const current = ahead === undefined ? next() : ahead;
        if (current === null) {
          this.push(null);
          return;
        }
        ahead = next();
        current.then(
          (bytes) => {
            this.push(bytes.length === 0 ? null : bytes);
          },
          (err: unknown) => this.destroy(err instanceof Error ? err : new Error(String(err))),
        );
      },
    });
  }
}

/** What an upload is read from. */
export type UploadSource = Uint8Array | Blob | NodeJS.ReadableStream | AsyncIterable<Uint8Array> | Iterable<Uint8Array>;

/** A large value stored, a parameter of any transaction on its database on its connection, until
 * it is discarded. */
export class Upload implements Holder {
  /** Its length in bytes. */
  readonly length: number;
  readonly database: string;
  readonly connection: Connection;
  /** @internal The `Upload`'s request number, which it is a parameter by. */
  readonly _number: number;
  #discarded = false;
  #discarding: Promise<void> | null = null;

  /** @internal */
  constructor(conn: Connection, database: string, number: number, length: number) {
    this.connection = conn;
    this.database = database;
    this._number = number;
    this.length = length;
    conn._hold(number, this, null);
  }

  /** Whether it was let go of, by `discard()` or with its connection. */
  get discarded(): boolean {
    return this.#discarded;
  }

  /** @internal Its connection has ended. */
  letGo(): void {
    this.#discarded = true;
  }

  /** Lets go of it: the server forgets it, and the number is free. */
  discard(): Promise<void> {
    if (this.#discarded && this.#discarding === null) {
      return Promise.resolve();
    }
    this.#discarding ??= new Promise<void>((resolve) => {
      this.#discarded = true;
      const done = () => {
        this.connection._release(this._number, this, null);
        resolve();
      };
      const req: Request = {
        frame: messages.discard(this._number),
        tx: null,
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
      this.connection._request(req);
    });
    return this.#discarding;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.discard();
  }
}

/** How a transaction of `database` on `conn` sends an upload: an `Upload` of another connection or
 * database, or one discarded, is refused before anything is sent. */
export function uploadResolver(conn: Connection, database: string): UploadResolver {
  return (value) => {
    if (!(value instanceof Upload)) {
      return undefined;
    }
    if (value.connection !== conn) {
      throw new TypeError('an upload of another connection: an upload is a parameter on its own connection alone');
    }
    if (value.database !== database) {
      throw new TypeError(`an upload of the database ${JSON.stringify(value.database)}, not ${JSON.stringify(database)}`);
    }
    if (value.discarded) {
      throw new TypeError('an upload that was discarded');
    }
    return value._number;
  };
}

/** The bytes of a source, as they come. */
async function* chunks(source: UploadSource): AsyncGenerator<Uint8Array> {
  if (source instanceof Uint8Array) {
    yield source;
    return;
  }
  if (typeof Blob !== 'undefined' && source instanceof Blob) {
    const reader = source.stream().getReader();
    for (;;) {
      const { value, done } = await reader.read();
      if (done) {
        return;
      }
      yield value;
    }
  }
  for await (const chunk of source as AsyncIterable<unknown>) {
    if (typeof chunk === 'string') {
      throw new TypeError("an upload's source gave a string: give it bytes");
    }
    if (!(chunk instanceof Uint8Array)) {
      throw new TypeError("an upload's source gave what is no bytes");
    }
    yield chunk;
  }
}

/** The length of a source that has one before a byte is read. */
function knownLength(source: UploadSource): number | null {
  if (source instanceof Uint8Array) {
    return source.length;
  }
  if (typeof Blob !== 'undefined' && source instanceof Blob) {
    return source.size;
  }
  return null;
}

export interface UploadOptions {
  signal?: AbortSignal;
  /** How many attempts at most where the server refuses the upload with **retry** before its
   * first `More`: 10 by default. */
  attempts?: number;
}

/** One attempt of an upload. */
interface Attempt {
  number: number;
  /** The server's last `More`. */
  taken: number;
  /** A `More` has come. */
  more: boolean;
  /** Its last answer: the length, or why it failed. */
  outcome: { length: number } | { error: Error } | null;
  wake: (() => void) | null;
}

/**
 * Stores what `source` gives as a large value for the transactions of `database` on `conn`.
 * Bytes are pulled from the source only while what was sent is within `ahead` of the last `More`.
 */
export async function upload(conn: Connection, database: string, source: UploadSource, options: UploadOptions = {}): Promise<Upload> {
  if (typeof database !== 'string') {
    throw new TypeError('the database is a string');
  }
  const frame = messages.upload(database);
  const longest = conn.limits.upload;
  const known = knownLength(source);
  if (known !== null && known > longest) {
    throw new RangeError(`an upload of ${known} bytes, past the server's longest, ${longest}`);
  }
  const signal = options.signal;
  signal?.throwIfAborted();
  await conn._uploadSlot();
  let slot = true;
  const free = () => {
    if (slot) {
      slot = false;
      conn._uploadEnded();
    }
  };
  const ahead = conn.limits.ahead;
  const pieceSize = Math.max(1, Math.min(Math.floor(ahead / 4), mostData(conn)));
  const pieces = chunks(source)[Symbol.asyncIterator]();
  /** Bytes sent and not yet taken by a `More`, which an attempt refused before its first `More`
   * sends again. */
  let kept: Uint8Array[] = [];
  let keptBytes = 0;
  /** Bytes of the source not yet sent. */
  let rest: Uint8Array | null = null;
  let sourceDone = false;
  let attempts = 0;
  let stopped: Error | null = null;
  const unregister = conn._onClose(() => {
    stopped ??= new ConnectionError('the connection was closed while the upload was sent');
    current?.wake?.();
  });
  const onAbort = () => {
    stopped ??= signal?.reason instanceof Error ? signal.reason : new Error('the upload was aborted');
    current?.wake?.();
  };
  signal?.addEventListener('abort', onAbort, { once: true });
  let current: Attempt | null = null;
  try {
    for (;;) {
      attempts += 1;
      const attempt: Attempt = { number: 0, taken: 0, more: false, outcome: null, wake: null };
      current = attempt;
      const wake = () => {
        const w = attempt.wake;
        attempt.wake = null;
        w?.();
      };
      const req: Request = {
        frame: Buffer.from(frame),
        tx: null,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: 'number' },
        answer: (answer) => {
          switch (answer.kind) {
            case 'More':
              attempt.more = true;
              if (answer.taken > attempt.taken) {
                // What the server has taken is kept no more.
                let drop = answer.taken - attempt.taken;
                attempt.taken = answer.taken;
                while (drop > 0 && kept.length > 0) {
                  const first = kept[0]!;
                  if (first.length <= drop) {
                    kept.shift();
                    drop -= first.length;
                    keptBytes -= first.length;
                  } else {
                    kept[0] = first.subarray(drop);
                    keptBytes -= drop;
                    drop = 0;
                  }
                }
              }
              wake();
              return false;
            case 'Uploaded':
              attempt.outcome = { length: answer.length };
              free();
              wake();
              return true;
            case 'Error':
              attempt.outcome = { error: new DbError(answer.failure) };
              free();
              wake();
              return true;
            default:
              throw new ProtocolError(`a ${answer.kind} in answer to an Upload`);
          }
        },
        lost: (err) => {
          attempt.outcome = { error: err };
          free();
          wake();
        },
      };
      if (!slot) {
        await conn._uploadSlot();
        slot = true;
      }
      conn._request(req);
      attempt.number = req.number;
      const waitForMore = () =>
        new Promise<void>((resolve) => {
          attempt.wake = resolve;
        });
      let sent = 0;
      const sendPiece = async (piece: Uint8Array): Promise<boolean> => {
        while (sent + piece.length > attempt.taken + ahead && attempt.outcome === null && stopped === null) {
          await waitForMore();
        }
        if (attempt.outcome !== null || stopped !== null) {
          return false;
        }
        await conn._writable();
        if (attempt.outcome !== null || stopped !== null) {
          return false;
        }
        const data = messages.data(piece);
        setNumbers(data, attempt.number, 0);
        conn._write(data);
        sent += piece.length;
        return true;
      };
      // What was kept from an attempt refused goes first.
      let going = true;
      const replayed = keptBytes;
      for (const piece of [...kept]) {
        if (!(await sendPiece(piece))) {
          going = false;
          break;
        }
      }
      let total = replayed;
      while (going && !sourceDone) {
        if (rest === null || rest.length === 0) {
          let next: IteratorResult<Uint8Array>;
          try {
            next = await pieces.next();
          } catch (err) {
            // The source failed: the upload is stopped as an abort stops it, the server told to
            // let go of what was sent.
            stopped ??= err instanceof Error ? err : new Error(String(err));
            break;
          }
          if (next.done) {
            sourceDone = true;
            break;
          }
          rest = next.value;
          continue;
        }
        const piece = rest.subarray(0, pieceSize);
        if (total + piece.length > longest) {
          stopped ??= new RangeError(`an upload past the server's longest, ${longest} bytes`);
          break;
        }
        if (!(await sendPiece(piece))) {
          break;
        }
        rest = rest.subarray(piece.length);
        total += piece.length;
        // Kept until a `More` takes it: never more than `ahead`.
        kept.push(piece);
        keptBytes += piece.length;
      }
      if (stopped === null && attempt.outcome === null) {
        const finish = messages.finish();
        setNumbers(finish, attempt.number, 0);
        conn._write(finish);
      } else if (attempt.outcome === null) {
        // Stopped while it was sent: the server ends it.
        void conn._ask(null, messages.discard(attempt.number)).catch(() => {});
      }
      while (attempt.outcome === null) {
        await waitForMore();
      }
      const outcome: { length: number } | { error: Error } = attempt.outcome;
      if (stopped !== null) {
        if ('length' in outcome) {
          // It was stored before the stop came: let go of it.
          new Upload(conn, database, attempt.number, outcome.length).discard().catch(() => {});
        }
        throw stopped;
      }
      if ('length' in outcome) {
        return new Upload(conn, database, attempt.number, outcome.length);
      }
      const err = outcome.error;
      // Refused with retry before its first `More`: everything sent is kept, and is sent again.
      const again = err instanceof DbError && err.retry && !attempt.more && attempts < (options.attempts ?? ATTEMPTS);
      if (!again) {
        throw err;
      }
      await pause(attempts, signal);
      if (signal?.aborted) {
        throw err;
      }
    }
  } finally {
    free();
    unregister();
    signal?.removeEventListener('abort', onAbort);
    if (!sourceDone) {
      await pieces.return?.(undefined).catch(() => {});
    }
  }
}

export type { Holding };
