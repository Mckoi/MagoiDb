/**
 * A connection: its socket, `Hello` and `Login`, the numbers of requests and transactions, the
 * routing of answers, the queues that hold back what the server would refuse, the server's unasked
 * messages, and its end (section 5 of `docs/js-client-plan.md`).
 */

import { isIP } from 'node:net';
import * as net from 'node:net';
import * as tls from 'node:tls';

import { ConnectionError, DbError, ProtocolError, libraryFailure } from './errors.js';
import type { Failure } from './errors.js';
import { codes } from './protocol/codes.js';
import { FrameReader, MAX_EARLY_FRAME, MAX_FRAME, setNumbers } from './protocol/frames.js';
import * as messages from './protocol/messages.js';
import type { Answer, Reading, Welcome } from './protocol/messages.js';
import type { Integers } from './protocol/values.js';
import type { Params } from './protocol/messages.js';
import { Admin } from './admin.js';
import { connBatch, connRun } from './batch.js';
import type { BatchOptions, BatchResults, BatchStatement } from './batch.js';
import { upload } from './large.js';
import type { Upload, UploadOptions, UploadSource } from './large.js';
import type { Result } from './result.js';
import type { RetryOptions } from './retry.js';
import { Transaction, runTransaction } from './transaction.js';
import type { BeginOptions, CommitOptions } from './transaction.js';

/** How a connection is made. */
export interface ConnectOptions {
  host?: string;
  port?: number;
  profile: string;
  password: string;
  /** Encryption, TLS 1.3, with Node's options (`ca` among them); `false` for none, which only a
   * loopback host takes. Left out: none for a loopback host. */
  tls?: tls.ConnectionOptions | false;
  /** The client's name, as the server is told it. */
  name?: string;
  /** How INTEGERs are read: as numbers (one past 2^53 - 1 is an error), or as bigints. */
  integers?: Integers;
  /** How long connecting and logging in may take, in ms. */
  connectTimeout?: number;
  /** @internal For the tests: the first request's number. */
  firstRequest?: number;
  /** @internal For the tests: the last transaction's number. */
  lastTransaction?: number;
}

/** What a connection keeps to: what `Welcome` gave, and what it does not give. */
export interface Limits extends Welcome {
  /** Uploads at once on a connection: 4, which `Welcome` does not say. */
  uploads: number;
}

/** The uploads at once on a connection (the protocol document, section 7). */
const UPLOADS_AT_ONCE = 4;

/** When TCP keep-alive sends its first probe. */
const KEEP_ALIVE = 30_000;

const MAX_U32 = 0xffff_ffff;

/** Whether `host` is a loopback one: `localhost`, an address of `127.0.0.0/8` or `::1`. */
export function isLoopback(host: string): boolean {
  const bare = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
  if (bare.toLowerCase() === 'localhost') {
    return true;
  }
  if (isIP(bare) === 4) {
    return bare.startsWith('127.');
  }
  if (isIP(bare) === 6) {
    const lower = bare.toLowerCase();
    return lower === '::1' || lower === '0:0:0:0:0:0:0:1' || /^::ffff:127\./.test(lower);
  }
  return false;
}

/** A request on its way: sent once its transaction may send it, and answered by its number. */
export interface Request {
  frame: Buffer;
  /** Its transaction, or `null` for a request of none. */
  tx: TxState | null;
  /** Its number, once sent. */
  number: number;
  sent: boolean;
  /** It begins a transaction: a `Begin`, or a batch with one. */
  begins: boolean;
  /** How its answers' values are read. */
  reading: Reading;
  /** An answer to it: whether it was the last. */
  answer(answer: Answer): boolean;
  /** No answer will come, or no more: why. */
  lost(err: Error): void;
}

/** A transaction as the connection keeps it. */
export class TxState {
  /** Its number, once its `Begin` has gone. */
  number = 0;
  state: 'held' | 'open' | 'ended' = 'held';
  /** Why it ended, if it has. */
  endedBy: DbError | null = null;
  /** It took one of the connection's places. */
  placed = false;
  /** Requests not sent yet, in order. */
  readonly queue: Request[] = [];
  /** Requests sent and not answered to their last, and their bytes. */
  outstanding = 0;
  outstandingBytes = 0;
  /** Statements with no answer yet, for the commit's flag. */
  unanswered = 0;
  /** A `Commit` or a `Rollback` has been asked for: nothing more is taken. */
  ending: 'commit' | 'rollback' | null = null;
  /** The request that commits it, once asked for: a `Commit`, or a batch with one. */
  commitRequest: Request | null = null;
  /** The `Rollback` asked for, if one was. */
  rollbackRequest: Request | null = null;
  /** What it holds under numbers of its own, let go of when it ends. */
  readonly holders = new Set<Holder>();
  /** Called once it ends. */
  readonly ended: Promise<void>;
  #resolve!: () => void;

  constructor(readonly database: string) {
    this.ended = new Promise((resolve) => {
      this.#resolve = resolve;
    });
  }

  /** @internal */
  _settle(): void {
    this.#resolve();
  }
}

/** Something that holds a request's number past its last answer: a paused result, references, an
 * upload. Told when what it holds is let go of with its transaction or its connection. */
export interface Holder {
  letGo(why: Error): void;
}

/** A snapshot of what a connection carries, for a pool. */
export interface ConnectionState {
  /** Transactions begun or waiting for a place, not ended. */
  transactions: number;
  /** Uploads being sent. */
  uploads: number;
  /** Numbers held past their answers: paused results, references, uploads. */
  held: number;
  /** Commits whose outcome is being asked after. */
  inDoubt: number;
  /** Requests sent and not answered to their last. */
  waiting: number;
  /** When a frame was last sent, and last came, by `Date.now()`. */
  lastSent: number;
  lastHeard: number;
  /** Whether a transaction can still be begun on it. */
  canBegin: boolean;
  /** `'open'`, `'closing'` (by `close()` or a `Goodbye`) or `'closed'`. */
  phase: 'open' | 'closing' | 'closed';
}

/** `promise`, or after `ms` whatever it is then: the timer goes with it, and keeps no process alive. */
async function within(promise: Promise<unknown>, ms: number): Promise<void> {
  let timer: NodeJS.Timeout | undefined;
  const timeout = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, ms);
    timer.unref();
  });
  try {
    await Promise.race([promise, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

/** A connection to a server, logged in as one profile. */
export class Connection {
  /** What the server allows, with what `Welcome` does not say. */
  limits: Limits = {
    version: messages.VERSION,
    frame: MAX_FRAME,
    transactions: 32,
    requests: 64,
    results: 64 << 20,
    ahead: 1 << 20,
    upload: Infinity,
    uploads: UPLOADS_AT_ONCE,
  };
  /** How INTEGERs are read unless a statement says otherwise. */
  readonly integers: Integers;
  /** Settled once the socket is closed: with why, `undefined` for a close asked for. */
  readonly closed: Promise<Error | undefined>;

  readonly #socket: net.Socket;
  readonly #reader = new FrameReader();
  readonly #pending = new Map<number, Request>();
  readonly #held = new Map<number, Holder>();
  #counter: number;
  #lastTx: number;
  readonly #transactions = new Set<TxState>();
  #placesTaken = 0;
  readonly #waitingForPlace: TxState[] = [];
  #uploads = 0;
  readonly #uploadWaiters: (() => void)[] = [];
  #inDoubt = 0;
  #phase: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting';
  #lostWith: Error | null = null;
  #goodbye: DbError | undefined;
  #corked = false;
  #blocked = false;
  readonly #outQueue: Buffer[] = [];
  #drainWaiters: (() => void)[] = [];
  #lastSent = Date.now();
  #lastHeard = Date.now();
  #settleClosed!: (why: Error | undefined) => void;
  readonly #idleWaiters: (() => void)[] = [];

  /** @internal Use `connect`. */
  constructor(socket: net.Socket, options: ConnectOptions) {
    this.#socket = socket;
    this.integers = options.integers ?? 'number';
    this.#counter = options.firstRequest ?? 1;
    this.#lastTx = options.lastTransaction ?? 0;
    this.closed = new Promise((resolve) => {
      this.#settleClosed = resolve;
    });
    socket.on('data', (chunk: Buffer) => this.#data(chunk));
    socket.on('drain', () => this.#drain());
    socket.on('error', (err) => this.#lose(new ConnectionError(`the connection failed: ${err.message}`, { cause: err })));
    socket.on('close', () => {
      const why =
        this.#goodbye !== undefined
          ? new ConnectionError(`the server closed the connection: ${this.#goodbye.message}`, {
              cause: this.#goodbye,
              failure: this.#goodbye,
            })
          : new ConnectionError('the connection was closed');
      this.#lose(why);
    });
  }

  // The state a pool looks at.

  /** What the connection carries now. */
  get state(): ConnectionState {
    return {
      transactions: this.#transactions.size,
      uploads: this.#uploads,
      held: this.#held.size,
      inDoubt: this.#inDoubt,
      waiting: this.#pending.size,
      lastSent: this.#lastSent,
      lastHeard: this.#lastHeard,
      canBegin: this.#phase === 'open' && this.#lastTx < MAX_U32,
      phase: this.#phase === 'connecting' ? 'open' : this.#phase,
    };
  }

  // The handshake.

  /** @internal Sends `Hello`, waits for `Welcome`, and logs in. */
  async _handshake(options: ConnectOptions): Promise<void> {
    const welcome = await this._ask(null, messages.hello(options.name ?? 'dbclient'), 'Welcome');
    if (welcome.kind !== 'Welcome') {
      throw new ProtocolError('no Welcome');
    }
    this.limits = { ...welcome.welcome, uploads: UPLOADS_AT_ONCE };
    // The password goes out only now that the server has answered.
    const login = messages.login(options.profile, options.password);
    if (login.length - 4 > MAX_EARLY_FRAME) {
      throw new RangeError(`a profile and a password longer than ${MAX_EARLY_FRAME} bytes`);
    }
    await this._ask(null, login, 'Ok');
    if (this.#phase === 'connecting') {
      this.#phase = 'open';
    }
  }

  // Sending.

  /** Writes a frame: frames made in one turn of the event loop go together, and past what the
   * socket takes they are kept and written on `drain`. */
  _write(frame: Buffer): void {
    if (this.#phase === 'closed') {
      return;
    }
    this.#lastSent = Date.now();
    if (!this.#corked) {
      this.#corked = true;
      this.#socket.cork();
      process.nextTick(() => {
        this.#corked = false;
        this.#socket.uncork();
      });
    }
    if (this.#blocked) {
      this.#outQueue.push(frame);
      return;
    }
    if (!this.#socket.write(frame)) {
      this.#blocked = true;
    }
  }

  #drain(): void {
    this.#blocked = false;
    while (this.#outQueue.length > 0 && !this.#blocked) {
      if (!this.#socket.write(this.#outQueue.shift()!)) {
        this.#blocked = true;
      }
    }
    if (!this.#blocked) {
      const waiters = this.#drainWaiters;
      this.#drainWaiters = [];
      for (const wake of waiters) {
        wake();
      }
    }
  }

  /** @internal Resolves once the socket takes more: at once if it does now. */
  _writable(): Promise<void> {
    if (!this.#blocked || this.#phase === 'closed') {
      return Promise.resolve();
    }
    return new Promise((resolve) => this.#drainWaiters.push(resolve));
  }

  /** @internal For the tests: the number the next request is to try first. */
  _setNextRequest(n: number): void {
    this.#counter = n;
  }

  /** The next request's number: never 0, nor one waiting or held. */
  #nextNumber(): number {
    for (;;) {
      const n = this.#counter;
      this.#counter = n >= MAX_U32 ? 1 : n + 1;
      if (n !== 0 && !this.#pending.has(n) && !this.#held.has(n)) {
        return n;
      }
    }
  }

  /** Sends `req` now. */
  #send(req: Request): void {
    const tx = req.tx;
    if (req.begins && tx !== null) {
      this.#lastTx += 1;
      tx.number = this.#lastTx;
      tx.state = 'open';
    }
    req.number = this.#nextNumber();
    req.sent = true;
    this.#pending.set(req.number, req);
    setNumbers(req.frame, req.number, tx?.number ?? 0);
    if (tx !== null) {
      tx.outstanding += 1;
      tx.outstandingBytes += req.frame.length - 13;
    }
    this._write(req.frame);
  }

  /** @internal Refuses a frame past the longest the server takes, before anything is sent: 4 KiB
   * before login, `Welcome`'s after. The server would close the connection, and every
   * transaction on it would fail. */
  _check(frame: Buffer): void {
    const most = this.#phase === 'connecting' ? MAX_EARLY_FRAME : this.limits.frame;
    if (frame.length - 4 > most) {
      throw new RangeError(`a request of ${frame.length - 4} bytes, past the longest frame, ${most}: a large value goes as an upload`);
    }
  }

  /** @internal Sends a request of no transaction, or queues one of `tx`. */
  _request(req: Request): void {
    if (this.#lostWith !== null) {
      req.lost(this.#lostWith);
      return;
    }
    const tx = req.tx;
    try {
      this._check(req.frame);
    } catch (err) {
      // The calls whose frames can be long check before they change a transaction; this is for
      // the rest. A `Begin` refused so leaves its transaction never begun.
      if (req.begins && tx !== null) {
        this.#endTx(tx, null, err as Error);
      }
      req.lost(err as Error);
      return;
    }
    if (tx === null) {
      this.#send(req);
      return;
    }
    if (tx.state === 'ended') {
      req.lost(this._endedError(tx));
      return;
    }
    tx.queue.push(req);
    this.#pump(tx);
  }

  /** @internal Sends a request of `tx` past its queue: a `Resume`, which the server does not queue. */
  _requestNow(req: Request, txNumber: number): void {
    if (this.#lostWith !== null) {
      req.lost(this.#lostWith);
      return;
    }
    req.number = this.#nextNumber();
    req.sent = true;
    this.#pending.set(req.number, req);
    setNumbers(req.frame, req.number, txNumber);
    this._write(req.frame);
  }

  /** @internal Sends a `Cancel` of the request `number`. */
  _cancel(number: number): void {
    if (this.#lostWith === null) {
      this._write(messages.cancel(number));
    }
  }

  /** Sends what `tx` may send now. */
  #pump(tx: TxState): void {
    while (tx.queue.length > 0) {
      const req = tx.queue[0]!;
      if (tx.state === 'held') {
        if (!req.begins) {
          throw new Error('a request queued before its transaction begins');
        }
        if (!tx.placed) {
          if (!this.#takePlace(tx)) {
            return;
          }
        }
      }
      const bytes = req.frame.length - 13;
      if (tx.outstanding >= this.limits.requests) {
        return;
      }
      // The server refuses a request once the bytes waiting before it reach a frame's worth, a
      // request of no bytes among them (`worker.rs`, `Queue::push`).
      if (tx.outstanding > 0 && (tx.outstandingBytes >= this.limits.frame || tx.outstandingBytes + bytes > this.limits.frame)) {
        return;
      }
      tx.queue.shift();
      this.#send(req);
    }
  }

  /** Takes a place for `tx`, or queues it for one: whether it has one. */
  #takePlace(tx: TxState): boolean {
    if (this.#phase !== 'open' && this.#phase !== 'connecting') {
      return false;
    }
    if (this.#lastTx >= MAX_U32) {
      this.#outOfNumbers(tx);
      return false;
    }
    if (this.#placesTaken < this.limits.transactions && this.#waitingForPlace.every((t) => t === tx)) {
      this.#placesTaken += 1;
      tx.placed = true;
      const at = this.#waitingForPlace.indexOf(tx);
      if (at >= 0) {
        this.#waitingForPlace.splice(at, 1);
      }
      return true;
    }
    if (!this.#waitingForPlace.includes(tx)) {
      this.#waitingForPlace.push(tx);
    }
    return false;
  }

  /** `tx` cannot begin: the connection has no transaction numbers left. */
  #outOfNumbers(tx: TxState): void {
    const why = 'the connection has no transaction numbers left';
    this.#endTx(tx, new DbError(libraryFailure(codes.TooManyTransactions, why, { ended: true })), new ConnectionError(why));
  }

  /** A place is free: the first transaction waiting for one takes it. */
  #placeFreed(): void {
    while (this.#waitingForPlace.length > 0 && this.#placesTaken < this.limits.transactions) {
      // After a `Goodbye`, or once closing, no `Begin` goes: what is held fails as the connection
      // ends.
      if (this.#phase !== 'open' && this.#phase !== 'connecting') {
        return;
      }
      const tx = this.#waitingForPlace.shift()!;
      if (tx.state !== 'held' || tx.queue.length === 0) {
        continue;
      }
      if (this.#lastTx >= MAX_U32) {
        // Ending it frees no place, but looks again at those waiting.
        this.#outOfNumbers(tx);
        continue;
      }
      this.#placesTaken += 1;
      tx.placed = true;
      this.#pump(tx);
    }
  }

  /** @internal A new transaction of `database`, its `Begin` (or batch) to be queued by the caller. */
  _transaction(database: string): TxState {
    if (this.#phase !== 'open') {
      throw this.#lostWith ?? new ConnectionError('the connection is closing: it begins no more');
    }
    if (this.#lastTx >= MAX_U32) {
      throw new ConnectionError('the connection has no transaction numbers left');
    }
    const tx = new TxState(database);
    this.#transactions.add(tx);
    return tx;
  }

  /** @internal Whether a held `Begin` can be dropped: true if it was, its transaction ended. */
  _dropHeld(tx: TxState, why: DbError): boolean {
    if (tx.state !== 'held') {
      return false;
    }
    const at = this.#waitingForPlace.indexOf(tx);
    if (at >= 0) {
      this.#waitingForPlace.splice(at, 1);
    }
    this.#endTx(tx, why, why);
    return true;
  }

  /** @internal Takes `req` out of its transaction's queue, if it has not been sent: whether it was. */
  _unqueue(req: Request): boolean {
    if (req.sent || req.tx === null) {
      return false;
    }
    const at = req.tx.queue.indexOf(req);
    if (at < 0 || (at === 0 && req.begins)) {
      return false;
    }
    req.tx.queue.splice(at, 1);
    return true;
  }

  /** @internal The error that a request of the ended `tx` is given, `cause` the server's
   * `NoTransaction` where there was one. */
  _endedError(tx: TxState, cause?: unknown): DbError {
    const why = tx.endedBy ?? new DbError(libraryFailure(codes.NoTransaction, 'the transaction has ended', { ended: true }));
    if (cause === undefined) {
      return why;
    }
    return new DbError(why.failure, { statement: why.statement, cause });
  }

  /** @internal `tx` is over: its place is given back, what it held let go of, and what it had not
   * sent given `queued` (its end's error if none is given). */
  _endTx(tx: TxState, why: DbError | null): void {
    this.#endTx(tx, why, null);
  }

  #endTx(tx: TxState, why: DbError | null, queued: Error | null): void {
    if (tx.state === 'ended') {
      return;
    }
    tx.state = 'ended';
    tx.endedBy = why;
    this.#transactions.delete(tx);
    if (tx.placed) {
      tx.placed = false;
      this.#placesTaken -= 1;
    }
    const at = this.#waitingForPlace.indexOf(tx);
    if (at >= 0) {
      this.#waitingForPlace.splice(at, 1);
    }
    const rest = tx.queue.splice(0);
    const error = queued ?? this._endedError(tx);
    for (const req of rest) {
      req.lost(error);
    }
    const holders = [...tx.holders];
    tx.holders.clear();
    for (const holder of holders) {
      holder.letGo(error);
    }
    tx._settle();
    this.#placeFreed();
    this.#checkIdle();
    // Out of transaction numbers, it begins no more, and is closed once its transactions end.
    if (this.#lastTx >= MAX_U32 && this.#transactions.size === 0 && this.#phase === 'open') {
      void this.close();
    }
  }

  // Numbers held past their answers.

  /** @internal The number `number` is held by `holder` until `_release`. */
  _hold(number: number, holder: Holder, tx: TxState | null): void {
    this.#held.set(number, holder);
    tx?.holders.add(holder);
  }

  /** @internal The number is free again. */
  _release(number: number, holder: Holder, tx: TxState | null): void {
    if (this.#held.get(number) === holder) {
      this.#held.delete(number);
    }
    tx?.holders.delete(holder);
    this.#checkIdle();
  }

  // Uploads at once.

  /** @internal Waits for one of the uploads that may run at once. */
  async _uploadSlot(): Promise<void> {
    while (this.#uploads >= this.limits.uploads) {
      if (this.#lostWith !== null) {
        throw this.#lostWith;
      }
      if (this.#phase !== 'open') {
        throw new ConnectionError('the connection is closing: it begins no more');
      }
      await new Promise<void>((resolve) => this.#uploadWaiters.push(resolve));
    }
    if (this.#lostWith !== null) {
      throw this.#lostWith;
    }
    if (this.#phase !== 'open') {
      throw new ConnectionError('the connection is closing: it begins no more');
    }
    this.#uploads += 1;
  }

  /** @internal An upload being sent has ended. */
  _uploadEnded(): void {
    this.#uploads -= 1;
    this.#uploadWaiters.shift()?.();
    this.#checkIdle();
  }

  /** @internal A commit is in doubt, or no longer. */
  _doubt(by: 1 | -1): void {
    this.#inDoubt += by;
    this.#checkIdle();
  }

  /** @internal Whether the connection is lost, and why. */
  get _lost(): Error | null {
    return this.#lostWith;
  }

  // Receiving.

  #data(chunk: Buffer): void {
    if (this.#phase === 'closed') {
      return;
    }
    this.#reader.push(chunk);
    try {
      for (;;) {
        const raw = this.#reader.next(Math.max(this.limits.frame, MAX_EARLY_FRAME));
        if (raw === null) {
          break;
        }
        this.#lastHeard = Date.now();
        if (raw.request === 0) {
          this.#unasked(raw.transaction, messages.decodeAnswer(raw));
          continue;
        }
        const req = this.#pending.get(raw.request);
        if (req === undefined) {
          throw new ProtocolError(`an answer to request ${raw.request}, which waits for none`);
        }
        const answer = messages.decodeAnswer(raw, req.reading);
        if (answer.kind === 'Ended' || answer.kind === 'Goodbye') {
          throw new ProtocolError(`an unasked message, ${answer.kind}, as an answer`);
        }
        if (req.answer(answer)) {
          this.#answered(req);
        }
      }
    } catch (err) {
      // What the server sent is no message; or the library failed, and the connection's state can
      // no longer be trusted: either way it is closed, and what waits is told why.
      const why =
        err instanceof ProtocolError
          ? new ConnectionError(`the server sent what is no message: ${err.message}`, { cause: err })
          : new ConnectionError(`the library failed on an answer: ${String(err)}`, { cause: err });
      this.#lose(why);
      this.#socket.destroy();
    }
  }

  /** `req` has had its last answer. */
  #answered(req: Request): void {
    this.#pending.delete(req.number);
    const tx = req.tx;
    if (tx !== null) {
      tx.outstanding -= 1;
      tx.outstandingBytes -= req.frame.length - 13;
      if (tx.state !== 'ended') {
        this.#pump(tx);
      }
    }
    this.#checkIdle();
  }

  /** The server's own messages, request 0. */
  #unasked(transaction: number, answer: Answer): void {
    if (answer.kind === 'Ended') {
      const why = new DbError(answer.failure);
      for (const tx of this.#transactions) {
        if (tx.number === transaction && tx.state === 'open') {
          this.#endTx(tx, why, null);
        }
      }
      return;
    }
    if (answer.kind === 'Goodbye') {
      this.#goodbye = new DbError(answer.failure);
      if (this.#phase === 'open' || this.#phase === 'connecting') {
        this.#phase = 'closing';
      }
      return;
    }
    throw new ProtocolError(`a ${answer.kind} of no request`);
  }

  /** The connection is lost: everything that waits fails with `why`. */
  #lose(why: Error): void {
    if (this.#phase === 'closed') {
      return;
    }
    this.#phase = 'closed';
    this.#lostWith = why;
    this.#socket.destroy();
    const pending = [...this.#pending.values()];
    this.#pending.clear();
    for (const req of pending) {
      req.lost(why);
    }
    for (const tx of [...this.#transactions]) {
      this.#endTx(tx, null, why);
    }
    for (const holder of [...this.#held.values()]) {
      holder.letGo(why);
    }
    this.#held.clear();
    for (const wake of this.#uploadWaiters.splice(0)) {
      wake();
    }
    for (const wake of this.#drainWaiters.splice(0)) {
      wake();
    }
    this.#checkIdle();
    this.#settleClosed(this.#closing ? undefined : why);
  }

  #closing = false;

  #checkIdle(): void {
    if (this.#idleWaiters.length === 0) {
      return;
    }
    if (this.#lostWith !== null || (this.#pending.size === 0 && this.#inDoubt === 0 && this.#transactions.size === 0 && this.#uploads === 0)) {
      for (const wake of this.#idleWaiters.splice(0)) {
        wake();
      }
    }
  }

  // Asking.

  /** @internal Sends a request of no transaction, or of `tx`, and gives its one answer: an `Error`
   * is thrown as a `DbError`. */
  _ask(tx: TxState | null, frame: Buffer, ...expected: Answer['kind'][]): Promise<Answer> {
    return new Promise((resolve, reject) => {
      const req: Request = {
        frame,
        tx,
        number: 0,
        sent: false,
        begins: false,
        reading: { integers: this.integers },
        answer: (answer) => {
          if (answer.kind === 'Error') {
            reject(new DbError(answer.failure));
          } else if (expected.length > 0 && !expected.includes(answer.kind)) {
            throw new ProtocolError(`a ${answer.kind} where ${expected.join(' or ')} was asked for`);
          } else {
            resolve(answer);
          }
          return true;
        },
        lost: reject,
      };
      this._request(req);
    });
  }

  /** Sends `Ping`: the round trip, in ms. */
  async ping(): Promise<number> {
    const start = performance.now();
    await this._ask(null, messages.ping(), 'Ok');
    return performance.now() - start;
  }

  // What an application asks.

  /** Begins a transaction on `database`: the transaction at once, its `Begin` sent, or held for a
   * place. Its statements are sent behind it without waiting. */
  begin(database: string, options: BeginOptions = {}): Transaction {
    return new Transaction(this, database, options);
  }

  /** Runs `fn` in a transaction and commits, again from its `Begin` where a failure has **retry**
   * set. */
  transaction<T>(
    database: string,
    fn: (tx: Transaction) => Promise<T> | T,
    options: RetryOptions & { commit?: CommitOptions } = {},
  ): Promise<T> {
    return runTransaction(this, database, fn, options);
  }

  /** Runs statements as one request, in a transaction of their own that the batch begins and
   * commits: sent again as it is on **retry**. */
  batch(database: string, statements: readonly BatchStatement[], options: BatchOptions & RetryOptions = {}): Promise<BatchResults> {
    return connBatch(this, database, statements, options);
  }

  /** A statement alone, in a batch of its own transaction: one round trip. */
  run(database: string, sql: string, params?: Params | null, options: BatchOptions & RetryOptions & { timeout?: number } = {}): Promise<Result> {
    return connRun(this, database, sql, params, options);
  }

  /** Stores what `source` gives as a large value, a parameter of any transaction on `database`
   * on this connection until it is discarded. */
  upload(database: string, source: UploadSource, options: UploadOptions = {}): Promise<Upload> {
    return upload(this, database, source, options);
  }

  /** The administrators' requests. */
  get admin(): Admin {
    return new Admin(this);
  }

  // Ending.

  /**
   * Begins nothing more, rejects what is held and not sent, rolls back every open transaction that
   * has no `Commit` or `Rollback` in flight, waits for every last answer, a commit in doubt until it
   * has an outcome, and then ends the socket. A `signal` stops the wait: the connection is then
   * destroyed. A second call waits with the first, its `signal` stopping it alike.
   */
  close(options: { signal?: AbortSignal } = {}): Promise<void> {
    const signal = options.signal;
    if (this.#phase !== 'closed' && signal !== undefined) {
      if (signal.aborted) {
        this.destroy();
      } else {
        const stop = () => this.destroy();
        signal.addEventListener('abort', stop, { once: true });
        void this.closed.then(() => signal.removeEventListener('abort', stop));
      }
    }
    if (this.#phase === 'closed') {
      return this.#closeCall ?? Promise.resolve();
    }
    // A second call waits for the first: what it rolled back is not rolled back again.
    this.#closeCall ??= this.#closeGracefully();
    return this.#closeCall;
  }

  #closeCall: Promise<void> | null = null;

  async #closeGracefully(): Promise<void> {
    this.#closing = true;
    if (this.#phase === 'open' || this.#phase === 'connecting') {
      this.#phase = 'closing';
    }
    const refused = new ConnectionError('the connection was closed before this was sent');
    for (const tx of [...this.#transactions]) {
      if (tx.state === 'held') {
        this.#endTx(tx, null, refused);
        continue;
      }
      for (const req of tx.queue.splice(0)) {
        req.lost(refused);
      }
      // Its commit or its rollback is waited for if it went, and it is rolled back if not.
      const ending = tx.commitRequest ?? tx.rollbackRequest;
      if (ending?.sent !== true) {
        this._rollbackQuietly(tx);
      }
    }
    for (const wake of this.#uploadWaiters.splice(0)) {
      wake();
    }
    for (const hook of [...this.#closeHooks]) {
      hook();
    }
    const idle = new Promise<void>((resolve) => {
      this.#idleWaiters.push(resolve);
      this.#checkIdle();
    });
    await Promise.race([idle, this.closed]);
    if ((this.#phase as string) !== 'closed') {
      this.#socket.end();
      // The server closes its side once it has read the end; one that does not is not waited for.
      await within(this.closed, 5_000);
      this.destroy();
    }
  }

  readonly #closeHooks = new Set<() => void>();

  /** @internal `hook` is called when `close()` begins, until the function returned is called:
   * uploads being sent are stopped so. */
  _onClose(hook: () => void): () => void {
    this.#closeHooks.add(hook);
    return () => this.#closeHooks.delete(hook);
  }

  /** @internal Sends `Rollback` for `tx`, its answer passed over. */
  _rollbackQuietly(tx: TxState): void {
    tx.ending = 'rollback';
    const req: Request = {
      frame: messages.rollback(),
      tx,
      number: 0,
      sent: false,
      begins: false,
      reading: { integers: this.integers },
      answer: () => {
        this._endTx(tx, null);
        return true;
      },
      lost: () => {},
    };
    tx.rollbackRequest = req;
    this._request(req);
  }

  /** Ends the connection at once: the server rolls back what was open, and a commit in flight is
   * unknown. */
  destroy(): void {
    this.#closing = true;
    this.#lose(new ConnectionError('the connection was destroyed'));
  }
}

/** Connects, makes the TLS handshake where asked, sends `Hello` and logs in. */
export async function connect(options: ConnectOptions): Promise<Connection> {
  const host = options.host ?? '127.0.0.1';
  const port = options.port ?? 5480;
  if (typeof options.profile !== 'string' || typeof options.password !== 'string') {
    throw new TypeError('a profile and a password are needed');
  }
  const secure = options.tls ?? false;
  if (secure === false && !isLoopback(host)) {
    throw new TypeError(`${host} is not a loopback host: a connection to it needs tls`);
  }
  const timeout = options.connectTimeout ?? 10_000;
  const bare = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
  const socket: net.Socket =
    secure === false
      ? net.connect({ host: bare, port })
      : tls.connect({
          host: bare,
          port,
          ...(isIP(bare) === 0 ? { servername: bare } : {}),
          ...secure,
          minVersion: 'TLSv1.3',
        });
  socket.setNoDelay(true);
  const conn = new Connection(socket, options);
  let timer: NodeJS.Timeout | undefined;
  const timedOut = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      reject(new ConnectionError(`connecting to ${host}:${port} took longer than ${timeout} ms`));
      socket.destroy();
    }, timeout);
  });
  const connected = new Promise<void>((resolve, reject) => {
    const event = secure === false ? 'connect' : 'secureConnect';
    socket.once(event, () => resolve());
    socket.once('error', (err) => reject(new ConnectionError(`connecting to ${host}:${port} failed: ${err.message}`, { cause: err })));
    socket.once('close', () => reject(new ConnectionError(`the connection to ${host}:${port} closed`)));
  });
  try {
    await Promise.race([connected, timedOut]);
    socket.setKeepAlive(true, KEEP_ALIVE);
    await Promise.race([conn._handshake(options), timedOut]);
  } catch (err) {
    clearTimeout(timer);
    socket.destroy();
    // A `Goodbye` in place of `Welcome` or before login.
    if (err instanceof ConnectionError && err.failure !== undefined) {
      throw err;
    }
    if (err instanceof DbError && err.code === 'LoginFailed') {
      throw err;
    }
    if (err instanceof DbError) {
      throw new ConnectionError(`the server refused the connection: ${err.message}`, { cause: err, failure: err });
    }
    throw err;
  }
  clearTimeout(timer);
  return conn;
}

/** @internal A failure as a `DbError` of the library's, for a request stopped before it was sent. */
export function cancelledBeforeSent(): DbError {
  return new DbError(libraryFailure(codes.Cancelled, 'the statement was cancelled before it was sent'));
}

export type { Failure };
