/**
 * `magoidb-server` as a process, for the tests: a scratch directory, `magoidb-server profile`, then
 * `--listen 127.0.0.1:0`, the port read from its line. The program is `MAGOIDB_SERVER`, or the one
 * built in `server/target/release/`; without it a test fails.
 */

import { spawn } from 'node:child_process';
import type { ChildProcess } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

import { connect } from '../../src/index.js';
import type { ConnectOptions, Connection } from '../../src/index.js';
import { CERTS, ROOT } from './paths.js';

/** The administrator every test server has. */
export const ROOT_PROFILE = 'root';
export const ROOT_PASSWORD = 'secret';

/** The program, or why there is none. */
export function program(): string {
  const named = process.env['MAGOIDB_SERVER'];
  if (named !== undefined && named !== '') {
    if (!existsSync(named)) {
      throw new Error(`MAGOIDB_SERVER names ${named}, which is not there`);
    }
    return named;
  }
  const built = join(ROOT, 'server', 'target', 'release', process.platform === 'win32' ? 'magoidb-server.exe' : 'magoidb-server');
  if (!existsSync(built)) {
    throw new Error(`no magoidb-server: build it in server/ with cargo build --release, or name one with MAGOIDB_SERVER (looked for ${built})`);
  }
  return built;
}

/** Runs the program to its end with `input`: what it printed. */
function run(args: string[], input: string): Promise<{ code: number | null; stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(program(), args, { stdio: ['pipe', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (b: Buffer) => (stdout += b.toString()));
    child.stderr.on('data', (b: Buffer) => (stderr += b.toString()));
    child.on('error', reject);
    child.on('close', (code) => resolve({ code, stdout, stderr }));
    child.stdin.end(input);
  });
}

export interface ServeOptions {
  /** With the tests' certificate, for `localhost` and `127.0.0.1`. */
  tls?: boolean;
  /** A name for its directory. */
  name?: string;
  /** Where its directory is made: the system's temporary directory by default. */
  under?: string;
}

/** A `magoidb-server` that runs, killed by `stop()`. */
export class DbServer {
  readonly dir: string;
  readonly tls: boolean;
  port = 0;
  #child: ChildProcess | null = null;
  #exited: Promise<number | null> = Promise.resolve(null);
  /** What it wrote to standard error. */
  stderr = '';

  private constructor(dir: string, tls: boolean) {
    this.dir = dir;
    this.tls = tls;
  }

  /** A new system in a scratch directory, its administrator made, served. */
  static async start(options: ServeOptions = {}): Promise<DbServer> {
    const dir = mkdtempSync(join(options.under ?? tmpdir(), `magoidb-${options.name ?? 'test'}-`));
    try {
      const made = await run(['profile', join(dir, 'data'), ROOT_PROFILE], `${ROOT_PASSWORD}\n`);
      if (made.code !== 0) {
        throw new Error(`magoidb-server profile failed: ${made.stderr}`);
      }
      const server = new DbServer(dir, options.tls ?? false);
      await server.serve(0);
      return server;
    } catch (err) {
      // What it made goes; the process, if one began, was killed by `serve`.
      rmSync(dir, { recursive: true, force: true, maxRetries: 10 });
      throw err;
    }
  }

  get data(): string {
    return join(this.dir, 'data');
  }

  /** Serves on `port`, 0 for any. */
  async serve(port: number): Promise<void> {
    const args = [this.data, '--listen', `127.0.0.1:${port}`];
    if (this.tls) {
      args.push('--cert', join(CERTS, 'server.pem'), '--key', join(CERTS, 'server.key'));
    }
    const child = spawn(program(), args, { stdio: ['ignore', 'pipe', 'pipe'] });
    this.#child = child;
    this.#exited = new Promise((resolve) => child.on('exit', (code) => resolve(code)));
    child.stderr!.on('data', (b: Buffer) => (this.stderr += b.toString()));
    // Its standard output is read for as long as it runs, so that it never waits on a full pipe.
    const lines = createInterface({ input: child.stdout! });
    try {
      const listening = await new Promise<string>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`magoidb-server did not say where it listens: ${this.stderr}`)), 30_000);
        lines.once('line', (line) => {
          clearTimeout(timer);
          resolve(line);
        });
        child.once('exit', (code) => {
          clearTimeout(timer);
          reject(new Error(`magoidb-server ended, ${code}: ${this.stderr}`));
        });
      });
      const found = /^listening on 127\.0\.0\.1:(\d+)$/.exec(listening.trim());
      if (found === null) {
        throw new Error(`magoidb-server said ${listening}`);
      }
      this.port = Number(found[1]);
    } catch (err) {
      // Neither left running nor read.
      lines.close();
      await this.kill();
      throw err;
    }
  }

  /** What `connect` is given to log in as the administrator. */
  options(changes: Partial<ConnectOptions> = {}): ConnectOptions {
    return {
      host: '127.0.0.1',
      port: this.port,
      profile: ROOT_PROFILE,
      password: ROOT_PASSWORD,
      ...(this.tls ? { tls: { ca: readFileSync(join(CERTS, 'ca.pem')) } } : {}),
      ...changes,
    };
  }

  connect(changes: Partial<ConnectOptions> = {}): Promise<Connection> {
    return connect(this.options(changes));
  }

  /** A database made, through a connection of its own. */
  async createDatabase(name: string): Promise<void> {
    const conn = await this.connect();
    try {
      await conn.admin.createDatabase(name);
    } finally {
      await conn.close();
    }
  }

  /** Kills the process: nothing is waited for. */
  async kill(): Promise<void> {
    this.#child?.kill('SIGKILL');
    await this.#exited;
    this.#child = null;
  }

  /** Killed, and served again on the same port. */
  async restart(): Promise<void> {
    await this.kill();
    for (let attempt = 0; ; attempt++) {
      try {
        await this.serve(this.port);
        return;
      } catch (err) {
        if (attempt >= 50) {
          throw err;
        }
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
    }
  }

  /** Whether it has exited, and its code. */
  get exited(): Promise<number | null> {
    return this.#exited;
  }

  /** Killed, and its directory removed. */
  async stop(): Promise<void> {
    await this.kill();
    for (let attempt = 0; attempt < 20; attempt++) {
      try {
        rmSync(this.dir, { recursive: true, force: true });
        return;
      } catch {
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
  }
}
