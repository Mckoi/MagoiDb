/**
 * Every `js` snippet of `README.md`, run as written, in order, against `magoidb-server` (plain loopback
 * for snippets without `tls:`, and TLS for snippets with `tls:`): each a program of its own,
 * importing `magoidb` by its name. What a `console.log` line's comment says it prints is checked
 * against stdout.
 */

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { after, before, test } from 'node:test';

import { DbServer } from '../support/dbserver.js';
import { CERTS, PACKAGE } from '../support/paths.js';

let plainServer: DbServer;
let tlsServer: DbServer;
let cwd: string;

/** The `js` blocks of the README, in order. */
function snippets(): string[] {
  const text = readFileSync(join(PACKAGE, 'README.md'), 'utf8').replace(/\r/g, '');
  return [...text.matchAll(/```js\n([\s\S]*?)```/g)].map((found) => found[1]!);
}

/** What the comments of a snippet's `console.log` lines say they print, in order. */
function expected(snippet: string): string[] {
  const said: string[] = [];
  for (const line of snippet.split('\n')) {
    const found = /console\.log\(.*\);\s*\/\/ (.*)$/.exec(line);
    if (found !== null && !found[1]!.includes('...')) {
      said.push(found[1]!.trim());
    }
  }
  return said;
}

/** Whether this Node takes `await using` as it is: from 24 on. */
const DISPOSES = Number(process.versions.node.split('.')[0]) >= 24;

/** `file` with `await using` lowered by the package's own TypeScript, as the guide says Node 22 needs:
 * the file it was written to. */
function lowered(file: string, dir: string): Promise<string> {
  const tsc = join(PACKAGE, 'node_modules', 'typescript', 'bin', 'tsc');
  const args = [tsc, '--ignoreConfig', '--noCheck', '--allowJs', '--target', 'ES2022', '--module', 'nodenext'];
  args.push('--moduleResolution', 'nodenext', '--lib', 'es2024,esnext.disposable', '--rootDir', dirname(file), '--outDir', dir, file);
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, args, { stdio: ['ignore', 'pipe', 'pipe'] });
    let said = '';
    child.stdout.on('data', (b: Buffer) => (said += b.toString()));
    child.stderr.on('data', (b: Buffer) => (said += b.toString()));
    child.on('close', (code) => (code === 0 ? resolve(join(dir, basename(file))) : reject(new Error(`tsc: ${said}`))));
  });
}

function run(file: string): Promise<{ code: number | null; out: string; err: string }> {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [file], { cwd, env: { ...process.env, DB_PASSWORD: 'hers' }, stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    child.stdout.on('data', (b: Buffer) => (out += b.toString()));
    child.stderr.on('data', (b: Buffer) => (err += b.toString()));
    const timer = setTimeout(() => child.kill(), 120_000);
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, out, err });
    });
  });
}

async function seed(server: DbServer): Promise<void> {
  const conn = await server.connect({ host: 'localhost' });
  await conn.admin.putProfile('ann', { password: 'hers', admin: true });
  await conn.admin.createDatabase('shop');
  await conn.batch('shop', [
    { sql: 'CREATE TABLE stock (id INTEGER PRIMARY KEY, n INTEGER, price REAL)' },
    { sql: 'CREATE TABLE orders (id INTEGER PRIMARY KEY, item INTEGER, total REAL)' },
    { sql: 'CREATE TABLE carts (id INTEGER PRIMARY KEY)' },
    { sql: 'CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL)' },
    { sql: 'CREATE TABLE transfers (id TEXT PRIMARY KEY)' },
    { sql: 'CREATE TABLE files (name TEXT PRIMARY KEY, data BLOB)' },
  ]);
  await conn.batch('shop', [
    { sql: 'INSERT INTO stock VALUES (7, 10, 2.5)' },
    { sql: 'INSERT INTO carts VALUES (5)' },
    { sql: 'INSERT INTO accounts VALUES (1, 100), (2, 100)' },
  ]);
  await conn.close();
}

before(async () => {
  [plainServer, tlsServer] = await Promise.all([
    DbServer.start({ name: 'readme', tls: false }),
    DbServer.start({ name: 'readme-tls', tls: true }),
  ]);
  await Promise.all([seed(plainServer), seed(tlsServer)]);
  cwd = mkdtempSync(join(tmpdir(), 'magoidb-readme-'));
  copyFileSync(join(CERTS, 'ca.pem'), join(cwd, 'ca.pem'));
});

after(async () => {
  await Promise.all([plainServer?.stop(), tlsServer?.stop()]);
  if (cwd) {
    rmSync(cwd, { recursive: true, force: true });
  }
});

test('every snippet of the README runs as written, and prints what its comments say', async () => {
  const all = snippets();
  assert.ok(all.length >= 10, `${all.length} snippets`);
  // Inside the package, so that 'magoidb' is found by its own name.
  const dir = join(PACKAGE, 'dist', 'readme');
  mkdirSync(dir, { recursive: true });
  for (const [i, snippet] of all.entries()) {
    const server = /\btls:/.test(snippet) ? tlsServer : plainServer;
    const program = snippet.replaceAll("host: 'localhost'", `host: 'localhost', port: ${server.port}`);
    const file = join(dir, `snippet-${i + 1}.mjs`);
    writeFileSync(file, program);
    const disposes = program.includes('await using');
    const ran = await run(disposes && !DISPOSES ? await lowered(file, join(dir, 'lowered')) : file);
    assert.equal(ran.code, 0, `snippet ${i + 1} failed:\n${ran.err}\n${ran.out}`);
    const lines = ran.out.split(/\r?\n/).map((line) => line.trim());
    let at = 0;
    for (const said of expected(snippet)) {
      const found = lines.indexOf(said, at);
      assert.ok(found >= 0, `snippet ${i + 1} did not print ${said}; it printed:\n${ran.out}`);
      at = found + 1;
    }
  }
});
