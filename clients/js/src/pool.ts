/**
 * The pool (section 12 of `docs/js-client-plan.md`): what it pools is places, not connections. A
 * transaction goes on the open connection with the fewest, while it has fewer than
 * `perConnection`; past that on all, another is opened if there are fewer than `max`. It names the
 * public API of the rest of the library alone.
 */

import { EventEmitter } from 'node:events';

import {
  CommitUnknownError,
  ConnectionError,
  DbError,
  PoolTimeoutError,
  connect,
} from './index.js';
import type {
  BatchOptions,
  BatchResults,
  BatchStatement,
  CommitOptions,
  ConnectOptions,
  Connection,
  Params,
  Result,
  RetryOptions,
  Transaction,
  Upload,
  UploadOptions,
  UploadSource,
} from './index.js';

/** How a pool runs: how its connections are made, and its limits. */
export interface PoolOptions extends ConnectOptions {
  /** Connections kept open: 1 by default. */
  min?: number;
  /** Connections at most: 4 by default. */
  max?: number;
  /** Transactions on a connection before another is opened: 8 by default. */
  perConnection?: number;
  /** Transactions open at once in the pool, uploads being sent among them: 32 by default, and no
   * more than the server allows in all. */
  transactions?: number;
  /** How long a transaction waits for a place, in ms: 30 s by default. */
  waitFor?: number;
  /** How long a connection above `min` stays open with no transaction, in ms: 60 s by default. */
  idle?: number;
  /** How long a connection is used before it takes no more, in ms: none by default. */
  maxLifetime?: number;
  /** A kept connection that sent nothing for this long is pinged, in ms: 4 minutes by default, and
   * sooner where the server closes a silent connection sooner than its default 10. */
  pingAfter?: number;
}

/** What a pool carries now. */
export interface PoolStats {
  opening: number;
  open: number;
  closing: number;
  /** Transactions open, uploads being sent among them. */
  transactions: number;
  /** Uploads being sent. */
  uploads: number;
  /** Callers waiting for a place. */
  waiting: number;
}

interface Slot {
  conn: Connection | null;
  state: 'opening' | 'open' | 'closing';
  /** The pool's transactions and uploads being sent on it. */
  placed: number;
  /** Callers of `withConnection` it is lent to. */
  lent: number;
  opened: number;
  idleSince: number;
}

interface Waiter {
  on: Connection | undefined;
  resolve: (slot: Slot) => void;
  reject: (err: unknown) => void;
  timer: NodeJS.Timeout;
  signal: AbortSignal | undefined;
  abort: (() => void) | undefined;
}

const ATTEMPTS = 10;

/** The part of the server's `idleConnection` after which a silent connection is pinged at the
 * latest. */
const PING_WITHIN = 0.4;

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted === true) {
      resolve();
      return;
    }
    const done = () => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal?.addEventListener('abort', done, { once: true });
  });
}

/** A random wait after attempt `attempt`, from 2 ms growing to 250 ms. */
function pause(attempt: number, signal?: AbortSignal): Promise<void> {
  return sleep(Math.random() * Math.min(250, 2 * 2 ** (attempt - 1)), signal);
}

function refusesLogin(err: unknown): boolean {
  return err instanceof DbError && (err.code === 'LoginFailed' || err.code === 'NotAllowed');
}

/** A pool of connections to one server, as one profile. */
export class Pool extends EventEmitter {
  readonly #options: ConnectOptions;
  readonly #min: number;
  readonly #max: number;
  readonly #perConnection: number;
  readonly #cap: number;
  /** The server's own cap, every client's transactions among them, as the last connection opened
   * gave it. */
  #serverCap = Infinity;
  readonly #waitFor: number;
  readonly #idle: number;
  readonly #maxLifetime: number | undefined;
  readonly #pingAfter: number;
  readonly #slots: Slot[] = [];
  readonly #waiters: Waiter[] = [];
  #placed = 0;
  #opening = false;
  #failures = 0;
  #nextOpen = 0;
  #openTimer: NodeJS.Timeout | null = null;
  #ended = false;
  #ending: Promise<void> | null = null;
  readonly #timer: NodeJS.Timeout;

  /** Use `createPool`. */
  constructor(options: PoolOptions) {
    super();
    const { min, max, perConnection, transactions, waitFor, idle, maxLifetime, pingAfter, ...connectOptions } = options;
    this.#options = connectOptions;
    this.#min = min ?? 1;
    this.#max = Math.max(1, max ?? 4, this.#min);
    this.#perConnection = Math.max(1, perConnection ?? 8);
    this.#cap = Math.max(1, transactions ?? 32);
    this.#waitFor = waitFor ?? 30_000;
    this.#idle = idle ?? 60_000;
    this.#maxLifetime = maxLifetime;
    this.#pingAfter = pingAfter ?? 4 * 60_000;
    this.#timer = setInterval(() => this.#keep(), Math.min(1_000, this.#idle, this.#pingAfter));
    this.#timer.unref();
    this.#want();
  }

  // Connections.

  #openSlots(): Slot[] {
    return this.#slots.filter((slot) => slot.state === 'open');
  }

  /** Whether `slot`'s connection can begin a transaction at all. */
  #open(slot: Slot): boolean {
    if (slot.state !== 'open' || slot.conn === null) {
      return false;
    }
    const state = slot.conn.state;
    return state.canBegin && state.phase === 'open';
  }

  /** Whether a transaction may be placed on `slot`: one past `maxLifetime` takes no more, but those
   * pinned to an upload it holds. */
  #takes(slot: Slot): boolean {
    if (!this.#open(slot)) {
      return false;
    }
    if (this.#maxLifetime !== undefined && Date.now() - slot.opened >= this.#maxLifetime) {
      return false;
    }
    return true;
  }

  /** Why a transaction can never be placed on `on`, an upload's connection: it is lost, not the
   * pool's, or begins no more. `null` if it can, now or once a place is free. */
  #never(on: Connection): Error | null {
    const slot = this.#slots.find((s) => s.conn === on);
    if (slot === undefined) {
      return new ConnectionError(on.state.phase === 'closed' ? "the upload's connection is lost" : "the upload's connection is not one of the pool's");
    }
    if (!this.#open(slot)) {
      return new ConnectionError("the upload's connection begins no more transactions");
    }
    return null;
  }

  /** Opens a connection if one is wanted: below `min`, or with every connection at
   * `perConnection` and a transaction to place (`demand`, or one waiting). One at a time, so that
   * logins do not queue at the server. */
  #want(demand = false): void {
    if (this.#ended || this.#opening || this.#openTimer !== null) {
      return;
    }
    const live = this.#slots.filter((slot) => slot.state !== 'closing').length;
    if (live >= this.#max && live >= this.#min) {
      return;
    }
    const room = this.#openSlots().some((slot) => this.#takes(slot) && slot.placed < this.#perConnection);
    const wanted = live < this.#min || (!room && (demand || this.#waiters.length > 0));
    if (!wanted) {
      return;
    }
    const wait = this.#nextOpen - Date.now();
    if (wait > 0) {
      this.#openTimer = setTimeout(() => {
        this.#openTimer = null;
        this.#want();
      }, wait);
      this.#openTimer.unref();
      return;
    }
    this.#opening = true;
    const slot: Slot = { conn: null, state: 'opening', placed: 0, lent: 0, opened: Date.now(), idleSince: Date.now() };
    this.#slots.push(slot);
    connect(this.#options).then(
      (conn) => {
        this.#opening = false;
        this.#failures = 0;
        if (this.#ended) {
          this.#remove(slot);
          void conn.close();
          return;
        }
        slot.conn = conn;
        slot.state = 'open';
        slot.opened = Date.now();
        slot.idleSince = Date.now();
        // At least 1, or no caller would ever be given a connection.
        this.#serverCap = Math.max(1, conn.limits.serverTransactions);
        void conn.closed.then(() => {
          // Lost or closed: its transactions failed as the connection's do; the pool forgets it.
          this.#remove(slot);
          this.#serve();
          this.#want();
        });
        this.#serve();
        this.#want();
      },
      (err: unknown) => {
        this.#opening = false;
        this.#remove(slot);
        this.#failures += 1;
        if (this.listenerCount('error') > 0) {
          this.emit('error', err);
        }
        if (refusesLogin(err)) {
          // Not waited out: whoever waits is told.
          for (const waiter of this.#waiters.splice(0)) {
            this.#settle(waiter);
            waiter.reject(err);
          }
          this.#nextOpen = Date.now() + 10_000;
          return;
        }
        const bound = Math.min(10_000, 100 * 2 ** (this.#failures - 1));
        this.#nextOpen = Date.now() + bound / 2 + (Math.random() * bound) / 2;
        this.#want();
      },
    );
  }

  #remove(slot: Slot): void {
    const at = this.#slots.indexOf(slot);
    if (at >= 0) {
      this.#slots.splice(at, 1);
    }
  }

  /** Closes `slot`'s connection, once nothing of it is held. */
  #close(slot: Slot): void {
    if (slot.state !== 'open' || slot.conn === null) {
      return;
    }
    slot.state = 'closing';
    void slot.conn.close().then(() => this.#remove(slot));
  }

  /** Whether `slot`'s connection carries nothing a close would lose or wait for. */
  #empty(slot: Slot): boolean {
    if (slot.conn === null || slot.placed > 0 || slot.lent > 0) {
      return false;
    }
    const state = slot.conn.state;
    return state.transactions === 0 && state.uploads === 0 && state.held === 0 && state.inDoubt === 0 && state.waiting === 0;
  }

  /** Every tick: idle connections above `min` closed, kept ones pinged, retired ones closed once
   * empty, and `min` kept open. None is closed with a commit in doubt, an upload or a reference
   * held on it. */
  #keep(): void {
    if (this.#ended) {
      return;
    }
    const now = Date.now();
    for (const slot of this.#openSlots()) {
      const conn = slot.conn!;
      const empty = this.#empty(slot);
      if (!empty) {
        slot.idleSince = now;
      }
      const open = this.#openSlots().length;
      if (empty && !this.#takes(slot)) {
        this.#close(slot);
      } else if (empty && open > this.#min && now - slot.idleSince >= this.#idle) {
        this.#close(slot);
      } else if (now - conn.state.lastSent >= Math.min(this.#pingAfter, PING_WITHIN * conn.limits.idleConnection)) {
        conn.ping().catch(() => {});
      }
    }
    this.#want();
  }

  // Places.

  /** A slot for a transaction, if one may be had now. */
  #place(on: Connection | undefined): Slot | null {
    if (this.#placed >= Math.min(this.#cap, this.#serverCap)) {
      return null;
    }
    if (on !== undefined) {
      // Pinned: past `maxLifetime` too, since the upload keeps the connection open anyway.
      const slot = this.#slots.find((s) => s.conn === on);
      if (slot === undefined || !this.#open(slot) || slot.placed >= on.limits.transactions) {
        return null;
      }
      return slot;
    }
    const taking = this.#openSlots().filter((slot) => this.#takes(slot));
    let best: Slot | null = null;
    for (const slot of taking) {
      if (slot.placed < this.#perConnection && (best === null || slot.placed < best.placed)) {
        best = slot;
      }
    }
    if (best !== null) {
      return best;
    }
    // Past `perConnection` on all: another is opened, and meanwhile the one with the fewest under
    // the server's limit takes it.
    this.#want(true);
    for (const slot of taking) {
      if (slot.placed < slot.conn!.limits.transactions && (best === null || slot.placed < best.placed)) {
        best = slot;
      }
    }
    return best;
  }

  #take(slot: Slot): Slot {
    slot.placed += 1;
    this.#placed += 1;
    return slot;
  }

  #release(slot: Slot): void {
    slot.placed -= 1;
    this.#placed -= 1;
    if (slot.placed === 0) {
      slot.idleSince = Date.now();
    }
    this.#serve();
  }

  #settle(waiter: Waiter): void {
    clearTimeout(waiter.timer);
    if (waiter.abort !== undefined) {
      waiter.signal?.removeEventListener('abort', waiter.abort);
    }
  }

  /** Places the waiters that can be, first come first placed. */
  #serve(): void {
    while (this.#waiters.length > 0) {
      const waiter = this.#waiters[0]!;
      const never = waiter.on === undefined ? null : this.#never(waiter.on);
      if (never !== null) {
        this.#waiters.shift();
        this.#settle(waiter);
        waiter.reject(never);
        continue;
      }
      const slot = this.#place(waiter.on);
      if (slot === null) {
        break;
      }
      this.#waiters.shift();
      this.#settle(waiter);
      waiter.resolve(this.#take(slot));
    }
    this.#want();
  }

  /** Waits for a place, first come first placed, `waitFor` at the longest. */
  #acquire(on: Connection | undefined, signal: AbortSignal | undefined): Promise<Slot> {
    if (this.#ended) {
      return Promise.reject(new ConnectionError('the pool has ended'));
    }
    if (signal?.aborted) {
      return Promise.reject(signal.reason);
    }
    const never = on === undefined ? null : this.#never(on);
    if (never !== null) {
      return Promise.reject(never);
    }
    if (this.#waiters.length === 0) {
      const slot = this.#place(on);
      if (slot !== null) {
        return Promise.resolve(this.#take(slot));
      }
    }
    return new Promise<Slot>((resolve, reject) => {
      const waiter: Waiter = {
        on,
        resolve,
        reject,
        signal,
        abort: undefined,
        timer: setTimeout(() => {
          const at = this.#waiters.indexOf(waiter);
          if (at >= 0) {
            this.#waiters.splice(at, 1);
          }
          this.#settle(waiter);
          reject(new PoolTimeoutError(`no place for a transaction within ${this.#waitFor} ms`));
        }, this.#waitFor),
      };
      if (signal !== undefined) {
        waiter.abort = () => {
          const at = this.#waiters.indexOf(waiter);
          if (at >= 0) {
            this.#waiters.splice(at, 1);
          }
          this.#settle(waiter);
          reject(signal.reason);
        };
        signal.addEventListener('abort', waiter.abort, { once: true });
      }
      this.#waiters.push(waiter);
      this.#want();
    });
  }

  /** A transaction begun on a connection of `slot`, its place given back once it ends. */
  #begin(slot: Slot, database: string): Transaction {
    let tx: Transaction;
    try {
      tx = slot.conn!.begin(database);
    } catch (err) {
      this.#release(slot);
      throw err;
    }
    void tx.done.then(() => this.#release(slot));
    return tx;
  }

  // What an application asks.

  /**
   * Begins a transaction once a place is had and `Began` has come: a `TooManyTransactions` from
   * the server is waited out like a full pool, and a new `Begin` sent.
   */
  async begin(database: string, options: { signal?: AbortSignal } = {}): Promise<Transaction> {
    const deadline = Date.now() + this.#waitFor;
    for (let attempt = 1; ; attempt++) {
      const slot = await this.#acquire(undefined, options.signal);
      const tx = this.#begin(slot, database);
      try {
        await tx.began;
        return tx;
      } catch (err) {
        const full = err instanceof DbError && err.code === 'TooManyTransactions';
        const lost = err instanceof ConnectionError;
        if (!(full || lost)) {
          throw err;
        }
        if (Date.now() >= deadline) {
          throw full ? new PoolTimeoutError(`the server had no room for a transaction within ${this.#waitFor} ms`) : err;
        }
        await pause(attempt, options.signal);
      }
    }
  }

  /**
   * Runs `fn` in a transaction and commits, its statements sent behind its `Begin`. It is run
   * again where a failure has **retry** set, and, on another connection, where its connection was
   * lost before its `Commit` went; a `CommitUnknownError` never is. With `on`, it is placed on that
   * upload's connection, and not run again elsewhere.
   */
  async transaction<T>(
    database: string,
    fn: (tx: Transaction) => Promise<T> | T,
    options: RetryOptions & { on?: Upload; commit?: CommitOptions } = {},
  ): Promise<T> {
    const attempts = options.attempts ?? ATTEMPTS;
    const on = options.on?.connection;
    for (let attempt = 1; ; attempt++) {
      const slot = await this.#acquire(on, options.signal);
      const tx = this.#begin(slot, database);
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
        if (err instanceof CommitUnknownError || attempt >= attempts || options.signal?.aborted === true) {
          throw err;
        }
        const lost = err instanceof ConnectionError && on === undefined;
        const retry = err instanceof DbError && err.retry;
        if (!lost && !retry) {
          throw err;
        }
        await pause(attempt, options.signal);
      }
    }
  }

  /** A batch of its own transaction, on a connection of the pool's: sent again on another where
   * its connection was lost before it was sent. */
  async batch(database: string, statements: readonly BatchStatement[], options: BatchOptions & RetryOptions = {}): Promise<BatchResults> {
    for (let attempt = 1; ; attempt++) {
      const slot = await this.#acquire(undefined, options.signal);
      try {
        return await slot.conn!.batch(database, statements, options);
      } catch (err) {
        if (!(err instanceof ConnectionError) || attempt >= (options.attempts ?? ATTEMPTS)) {
          throw err;
        }
      } finally {
        this.#release(slot);
      }
    }
  }

  /** A statement alone, in a batch of its own transaction. */
  async run(database: string, sql: string, params?: Params | null, options: BatchOptions & RetryOptions & { timeout?: number } = {}): Promise<Result> {
    const statement: BatchStatement = options.timeout === undefined ? { sql, params } : { sql, params, timeout: options.timeout };
    const results = await this.batch(database, [statement], options);
    return results[0]!;
  }

  /** An upload on a connection the pool chooses, counted against `transactions` while it is
   * sent. The `Upload` keeps its connection until it is discarded. */
  async upload(database: string, source: UploadSource, options: UploadOptions = {}): Promise<Upload> {
    const slot = await this.#acquire(undefined, options.signal);
    try {
      return await slot.conn!.upload(database, source, options);
    } finally {
      this.#release(slot);
    }
  }

  /** Lends a connection, still shared, which is not closed until `fn` ends. */
  async withConnection<T>(fn: (conn: Connection) => Promise<T> | T): Promise<T> {
    const slot = await this.#acquire(undefined, undefined);
    // A place was had to find one: it is given back, and the connection lent.
    slot.lent += 1;
    this.#release(slot);
    try {
      return await fn(slot.conn!);
    } finally {
      slot.lent -= 1;
    }
  }

  /** What the pool carries now. */
  stats(): PoolStats {
    let uploads = 0;
    for (const slot of this.#slots) {
      uploads += slot.conn?.state.uploads ?? 0;
    }
    return {
      opening: this.#slots.filter((slot) => slot.state === 'opening').length,
      open: this.#openSlots().length,
      closing: this.#slots.filter((slot) => slot.state === 'closing').length,
      transactions: this.#placed,
      uploads,
      waiting: this.#waiters.length,
    };
  }

  /**
   * Begins nothing more, rejects whoever waits, lets open transactions and the callers of
   * `withConnection` end up to `timeout` ms (10 s by default; then the connections are destroyed),
   * and closes every connection as `close()` does. A second call waits with the first.
   */
  end(options: { timeout?: number } = {}): Promise<void> {
    this.#ending ??= this.#end(options);
    return this.#ending;
  }

  /** Whether a transaction or a caller of `withConnection` is still on `slot`. */
  #busy(slot: Slot): boolean {
    return slot.placed > 0 || slot.lent > 0;
  }

  async #end(options: { timeout?: number }): Promise<void> {
    this.#ended = true;
    clearInterval(this.#timer);
    if (this.#openTimer !== null) {
      clearTimeout(this.#openTimer);
      this.#openTimer = null;
    }
    for (const waiter of this.#waiters.splice(0)) {
      this.#settle(waiter);
      waiter.reject(new ConnectionError('the pool has ended'));
    }
    const timeout = options.timeout ?? 10_000;
    const deadline = Date.now() + timeout;
    while ((this.#placed > 0 || this.#slots.some((slot) => slot.lent > 0)) && Date.now() < deadline) {
      await sleep(Math.min(20, deadline - Date.now()));
    }
    while (this.#opening && Date.now() < deadline) {
      await sleep(10);
    }
    const left = Math.max(0, deadline - Date.now());
    await Promise.all(
      [...this.#slots].map(async (slot) => {
        const conn = slot.conn;
        if (conn === null) {
          return;
        }
        slot.state = 'closing';
        if (left === 0 && this.#busy(slot)) {
          conn.destroy();
          return;
        }
        await conn.close({ signal: AbortSignal.timeout(Math.max(left, 1_000)) });
      }),
    );
    this.#slots.splice(0);
  }
}

/** A pool of connections to one server, as one profile: `min` are opened at once. */
export function createPool(options: PoolOptions): Pool {
  return new Pool(options);
}
