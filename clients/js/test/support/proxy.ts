/**
 * A proxy in the tests, between a client and a server: it records what clients send, where asked,
 * and cuts connections when asked, or at random.
 */

import * as net from 'node:net';

interface Pair {
  client: net.Socket;
  server: net.Socket;
  /** What the client sent, if the proxy records. */
  sent: Buffer[];
}

export class Proxy {
  readonly server: net.Server;
  readonly pairs: Pair[] = [];
  #open = new Set<Pair>();
  #target: () => number;
  #record: boolean;
  #cutter: NodeJS.Timeout | null = null;
  /** Connections cut so far. */
  cuts = 0;

  private constructor(server: net.Server, target: () => number, record: boolean) {
    this.server = server;
    this.#target = target;
    this.#record = record;
  }

  /** A proxy to the port `target` gives, asked at each connection. With `record`, what clients
   * send is kept in `pairs`, every byte for as long as the proxy lives; without, `pairs` stays
   * empty, for a long soak. */
  static async start(target: () => number, options: { record?: boolean } = {}): Promise<Proxy> {
    const server = net.createServer();
    const proxy = new Proxy(server, target, options.record ?? false);
    server.on('connection', (client) => proxy.#take(client));
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    return proxy;
  }

  get port(): number {
    return (this.server.address() as net.AddressInfo).port;
  }

  #take(client: net.Socket): void {
    const server = net.connect({ host: '127.0.0.1', port: this.#target() });
    const pair: Pair = { client, server, sent: [] };
    if (this.#record) {
      this.pairs.push(pair);
    }
    this.#open.add(pair);
    client.setNoDelay(true);
    server.setNoDelay(true);
    client.on('data', (chunk: Buffer) => {
      if (this.#record) {
        pair.sent.push(chunk);
      }
      server.write(chunk);
    });
    server.on('data', (chunk: Buffer) => client.write(chunk));
    const end = () => {
      this.#open.delete(pair);
      client.destroy();
      server.destroy();
    };
    client.on('end', () => server.end());
    server.on('end', () => client.end());
    client.on('close', end);
    server.on('close', end);
    client.on('error', end);
    server.on('error', end);
  }

  /** The connections open now. */
  get open(): number {
    return this.#open.size;
  }

  /** Cuts every connection open now. */
  cutAll(): void {
    for (const pair of [...this.#open]) {
      this.#cut(pair);
    }
  }

  #cut(pair: Pair): void {
    this.cuts += 1;
    this.#open.delete(pair);
    pair.client.destroy();
    pair.server.destroy();
  }

  /** Cuts a connection at random, every `every` ms on average, until `stop`. */
  cutRandomly(every: number): void {
    const next = () => {
      this.#cutter = setTimeout(() => {
        const open = [...this.#open];
        if (open.length > 0) {
          this.#cut(open[Math.floor(Math.random() * open.length)]!);
        }
        next();
      }, Math.random() * 2 * every);
    };
    next();
  }

  stop(): void {
    if (this.#cutter !== null) {
      clearTimeout(this.#cutter);
      this.#cutter = null;
    }
  }

  async close(): Promise<void> {
    this.stop();
    this.cutAll();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }
}
