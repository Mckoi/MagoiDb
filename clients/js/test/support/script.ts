/**
 * A scripted server, over `net`: what a real one will not do on demand. A test gives a script that
 * reads what the client sends and answers as it likes.
 */

import assert from 'node:assert/strict';
import * as net from 'node:net';
import { afterEach } from 'node:test';

import { encodeAnswer, takeRequest } from './server-codec.js';
import type { ClientFrame, ClientMessage, ServerMessage } from './server-codec.js';

export const MiB = 1 << 20;

/** A `Welcome` as the real server sends it, `changes` aside. */
export function welcome(changes: Partial<Extract<ServerMessage, { kind: 'Welcome' }>> = {}): ServerMessage {
  return {
    kind: 'Welcome',
    version: 1,
    frame: 64 * MiB,
    transactions: 32,
    requests: 64,
    results: BigInt(64 * MiB),
    ahead: MiB,
    upload: (1n << 64n) - 1n,
    uploads: 4,
    serverTransactions: 64,
    requestBytes: BigInt(64 * MiB),
    idleTransaction: 5 * 60_000,
    idleConnection: 10 * 60_000,
    ...changes,
  };
}

/** The client's side of one connection, as the script sees it. */
export class Peer {
  readonly socket: net.Socket;
  /** Every frame the client sent, in order. */
  readonly received: ClientFrame[] = [];
  #buffer = { bytes: Buffer.alloc(0) };
  #unread: ClientFrame[] = [];
  #waiters: (() => void)[] = [];
  #ended = false;
  /** Why what the client sent was no frame, if it was not. */
  malformed: unknown = null;
  /** Settles once the client's side has ended or closed. */
  readonly closed: Promise<void>;

  constructor(socket: net.Socket) {
    this.socket = socket;
    socket.setNoDelay(true);
    this.closed = new Promise((resolve) => {
      socket.on('close', () => {
        this.#ended = true;
        this.#wake();
        resolve();
      });
      socket.on('end', () => {
        this.#ended = true;
        this.#wake();
      });
    });
    socket.on('error', () => {});
    socket.on('data', (chunk: Buffer) => {
      this.#buffer.bytes = Buffer.concat([this.#buffer.bytes, chunk]);
      try {
        for (;;) {
          const frame = takeRequest(this.#buffer);
          if (frame === null) {
            break;
          }
          this.received.push(frame);
          this.#unread.push(frame);
        }
      } catch (err) {
        // What is no frame ends the script's reading, as a server would close the connection.
        this.malformed = err;
        socket.destroy();
      }
      this.#wake();
    });
  }

  #wake(): void {
    for (const wake of this.#waiters.splice(0)) {
      wake();
    }
  }

  /** Whether the client's side has ended. */
  get ended(): boolean {
    return this.#ended;
  }

  /** The next frame the client sends. */
  async next(timeout = 10_000): Promise<ClientFrame> {
    const start = Date.now();
    for (;;) {
      const frame = this.#unread.shift();
      if (frame !== undefined) {
        return frame;
      }
      if (this.#ended) {
        throw new Error('the client ended its side with no frame more');
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new Error('no frame came in time');
      }
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, left);
        this.#waiters.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  /** The next frame, which is to be a `kind`. */
  async expect<K extends ClientMessage['kind']>(kind: K, timeout?: number): Promise<ClientFrame & { message: Extract<ClientMessage, { kind: K }> }> {
    const frame = await this.next(timeout);
    assert.equal(frame.message.kind, kind, `a ${kind} expected, a ${frame.message.kind} came`);
    return frame as ClientFrame & { message: Extract<ClientMessage, { kind: K }> };
  }

  /** Whether a frame comes within `ms`: the frame, or `null`. */
  async maybe(ms: number): Promise<ClientFrame | null> {
    try {
      return await this.next(ms);
    } catch {
      return null;
    }
  }

  /** The frames not read yet. */
  get unread(): number {
    return this.#unread.length;
  }

  send(message: ServerMessage, request: number, transaction = 0): void {
    this.socket.write(encodeAnswer(message, request, transaction));
  }

  raw(bytes: Buffer): void {
    this.socket.write(bytes);
  }

  ok(frame: ClientFrame): void {
    this.send({ kind: 'Ok' }, frame.request, frame.transaction);
  }

  error(frame: ClientFrame, code: number, text: string, flags: { ended?: boolean; retry?: boolean; details?: [string, string][] } = {}): void {
    this.send({ kind: 'Error', failure: { code, text, ...flags } }, frame.request, frame.transaction);
  }

  /** `Hello` and `Login`, answered. */
  async handshake(changes: Parameters<typeof welcome>[0] = {}): Promise<void> {
    const hello = await this.expect('Hello');
    this.send(welcome(changes), hello.request);
    const login = await this.expect('Login');
    this.ok(login);
  }

  /** Answers what still comes until the client ends its side: a `Begin` `Began`, an `Execute`
   * `Done`, a `Commit` `Committed`, anything else `Ok`. */
  async rest(): Promise<void> {
    for (;;) {
      let frame: ClientFrame;
      try {
        frame = await this.next(60_000);
      } catch {
        return;
      }
      if (frame.message.kind === 'Commit') {
        this.send({ kind: 'Committed', index: 1n }, frame.request, frame.transaction);
      } else if (frame.message.kind === 'Begin') {
        this.send({ kind: 'Began' }, frame.request, frame.transaction);
      } else if (frame.message.kind === 'Execute') {
        this.send({ kind: 'Done', changed: 0n }, frame.request, frame.transaction);
      } else if (frame.message.kind !== 'Data' && frame.message.kind !== 'Finish' && frame.message.kind !== 'Cancel') {
        this.ok(frame);
      }
    }
  }

  /** Cuts the connection. */
  cut(): void {
    this.socket.destroy();
  }
}

/** Scripted servers not yet closed. */
const open = new Set<Scripted>();

// A test that fails before its `done()` leaves its server open, and its sockets and the client's
// with it, which would keep the file running until the runner's timeout: whatever is left is closed
// after each test, so that the file ends with the failure at once.
afterEach(async () => {
  for (const scripted of [...open]) {
    await scripted.close();
  }
});

/** A scripted server: each connection is given to `script`, in order. */
export class Scripted {
  readonly server: net.Server;
  readonly peers: Peer[] = [];
  /** Failures of the scripts, which `done` throws. */
  readonly failures: unknown[] = [];

  private constructor(server: net.Server) {
    this.server = server;
  }

  static async start(script: (peer: Peer, index: number) => Promise<void>): Promise<Scripted> {
    const sockets = new Set<net.Socket>();
    const server = net.createServer();
    const scripted = new Scripted(server);
    const running: Promise<void>[] = [];
    server.on('connection', (socket) => {
      sockets.add(socket);
      socket.on('close', () => sockets.delete(socket));
      const peer = new Peer(socket);
      const index = scripted.peers.length;
      scripted.peers.push(peer);
      running.push(
        script(peer, index).catch((err: unknown) => {
          scripted.failures.push(err);
          // The client is not left waiting for a script that failed.
          peer.cut();
        }),
      );
    });
    scripted.#running = running;
    scripted.#sockets = sockets;
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    open.add(scripted);
    return scripted;
  }

  #running: Promise<void>[] = [];
  #sockets = new Set<net.Socket>();

  get port(): number {
    return (this.server.address() as net.AddressInfo).port;
  }

  /** What `connect` is given, but for what a test adds. */
  get options(): { host: string; port: number; profile: string; password: string } {
    return { host: '127.0.0.1', port: this.port, profile: 'ann', password: 'secret' };
  }

  /** Waits for every script, and closes the server: a script's failure is thrown. */
  async done(): Promise<void> {
    await Promise.all(this.#running);
    await this.close();
    if (this.failures.length > 0) {
      throw this.failures[0];
    }
  }

  /** Closes the server and cuts every connection, once. */
  async close(): Promise<void> {
    if (!open.delete(this)) {
      return;
    }
    for (const socket of this.#sockets) {
      socket.destroy();
    }
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }
}
