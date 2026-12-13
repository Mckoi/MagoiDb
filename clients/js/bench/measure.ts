/**
 * Step 8's measurements (`docs/js-client-plan.md`, section 14), run by hand, on the laptop server:
 * a point query and a one-row commit by 1, 8 and 32 workers, plain and TLS, as three requests
 * waited for, three sent together and one batch; one connection against several for the same
 * transactions; the pool at 1, 2, 4 and 8 connections and `perConnection` 4, 8 and 16; and a large
 * upload read back. The Rust client's numbers beside them come from `server/tests/measure.rs`.
 *
 * ```text
 * npm run build
 * MEASURE_SECONDS=5 MEASURE_DIR=/somewhere MEASURE_UPLOAD_MIB=4096 node dist/bench/measure.js
 * ```
 *
 * `MEASURE_ONLY=<text>` runs the measurements whose name has it; `MAGOIDB_SERVER` names the program.
 */

import { createHash } from 'node:crypto';
import { Readable } from 'node:stream';

import { Reference } from '../src/index.js';
import type { Connection } from '../src/index.js';
import { createPool } from '../src/pool.js';
import { DbServer } from '../test/support/dbserver.js';

const ROWS = 10_000;
const SELECT = 'SELECT n FROM t WHERE id = ?';
const UPDATE = 'UPDATE t SET n = n + 1 WHERE id = ?';
const SECONDS = Number(process.env['MEASURE_SECONDS'] ?? '5');
const ONLY = process.env['MEASURE_ONLY'];

/** Runs `one` by `workers` at once for a while, each on ids of its own: how many a second, and
 * the median and the 99th percentile. */
async function run(name: string, workers: number, one: (worker: number, id: number) => Promise<unknown>): Promise<void> {
  if (ONLY !== undefined && !name.includes(ONLY)) {
    return;
  }
  const begun = performance.now();
  const end = begun + SECONDS * 1_000;
  const times: number[] = [];
  await Promise.all(
    Array.from({ length: workers }, async (_, n) => {
      let id = 1 + n;
      while (performance.now() < end) {
        const start = performance.now();
        await one(n, id);
        times.push(performance.now() - start);
        id = 1 + ((id - 1 + workers) % (Math.floor(ROWS / workers) * workers));
      }
    }),
  );
  // Over the time taken, which the last one of each worker runs past the end.
  const elapsed = (performance.now() - begun) / 1_000;
  if (times.length === 0) {
    console.log(`${name.padEnd(64)} ${String(workers).padStart(2)} workers: none finished`);
    return;
  }
  times.sort((a, b) => a - b);
  const at = (p: number) => times[Math.floor((times.length * p) / 100)]!.toFixed(2);
  const rate = Math.round(times.length / elapsed);
  console.log(`${name.padEnd(64)} ${String(workers).padStart(2)} workers ${String(rate).padStart(7)} a second, ${at(50).padStart(8)} ms ${at(99).padStart(8)} ms`);
}

async function main(): Promise<void> {
  const under = process.env['MEASURE_DIR'];
  const plain = await DbServer.start({ name: 'measure', ...(under === undefined ? {} : { under }) });
  const tls = await DbServer.start({ name: 'measure-tls', tls: true, ...(under === undefined ? {} : { under }) });
  try {
    for (const server of [plain, tls]) {
      const conn = await server.connect();
      await conn.admin.createDatabase('shop');
      await conn.transaction('shop', async (tx) => {
        await tx.execute('CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)');
        for (let from = 1; from <= ROWS; from += 1_000) {
          const values = Array.from({ length: 1_000 }, (_, i) => `(${from + i}, 0)`).join(', ');
          await tx.execute(`INSERT INTO t VALUES ${values}`);
        }
      });
      await conn.close();
    }
    for (const [what, sql] of [
      ['a point query', SELECT],
      ['a one-row commit', UPDATE],
    ] as const) {
      for (const workers of [1, 8, 32]) {
        for (const [server, how] of [
          [plain, 'plain'],
          [tls, 'TLS'],
        ] as const) {
          // A connection for each worker, as the Rust client has.
          const conns: Connection[] = [];
          for (let i = 0; i < workers; i++) {
            conns.push(await server.connect());
          }
          await run(`${what}, ${how}, three requests waited for`, workers, async (n, id) => {
            const tx = conns[n]!.begin('shop');
            await tx.began;
            await tx.execute(sql, [id]);
            await tx.commit();
          });
          await run(`${what}, ${how}, three sent together`, workers, async (n, id) => {
            const tx = conns[n]!.begin('shop');
            await Promise.all([tx.execute(sql, [id]), tx.commit()]);
          });
          await run(`${what}, ${how}, one batch`, workers, (n, id) => conns[n]!.run('shop', sql, [id]));
          // The same transactions on one connection.
          await run(`${what}, ${how}, three sent together, one connection`, workers, async (_, id) => {
            const tx = conns[0]!.begin('shop');
            await Promise.all([tx.execute(sql, [id]), tx.commit()]);
          });
          await run(`${what}, ${how}, one batch, one connection`, workers, (_, id) => conns[0]!.run('shop', sql, [id]));
          for (const conn of conns) {
            await conn.close();
          }
        }
      }
    }
    // The pool, 32 workers: commits, which a disk that syncs may pace whatever the pool does, and
    // point queries, which it does not.
    for (const max of [1, 2, 4, 8]) {
      for (const perConnection of [4, 8, 16]) {
        const names = ['a one-row commit', 'a point query'].map((what) => `${what}, pool of ${max}, ${perConnection} a connection`);
        if (ONLY !== undefined && !names.some((name) => `${name}, run`.includes(ONLY))) {
          continue;
        }
        const pool = createPool({ ...plain.options(), min: max, max, perConnection, transactions: 32 });
        // Its connections opened before it is measured: `min` is all of them.
        for (let i = 0; i < 3_000 && pool.stats().open < max; i++) {
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
        for (const [name, sql] of [
          [names[0]!, UPDATE],
          [names[1]!, SELECT],
        ] as const) {
          await run(name, 32, (_, id) => pool.transaction('shop', (tx) => tx.execute(sql, [id])));
          await run(`${name}, run`, 32, (_, id) => pool.run('shop', sql, [id]));
        }
        console.log(`  ${JSON.stringify(pool.stats())}`);
        await pool.end();
      }
    }
    // A large upload, read back.
    const mib = Number(process.env['MEASURE_UPLOAD_MIB'] ?? '0');
    if (mib > 0 && (ONLY === undefined || 'upload'.includes(ONLY))) {
      const conn = await plain.connect();
      await conn.run('shop', 'CREATE TABLE files (id INTEGER PRIMARY KEY, data BLOB)');
      const piece = Buffer.alloc(1 << 20, 7);
      const sent = createHash('sha256');
      const start = performance.now();
      const upload = await conn.upload(
        'shop',
        Readable.from(
          (function* () {
            for (let i = 0; i < mib; i++) {
              sent.update(piece);
              yield piece;
            }
          })(),
        ),
      );
      const uploaded = performance.now() - start;
      await conn.run('shop', 'INSERT INTO files VALUES (1, ?)', [upload]);
      const stored = performance.now() - start - uploaded;
      const tx = conn.begin('shop');
      const { rows } = await tx.execute('SELECT data FROM files WHERE id = 1', [], { references: true });
      const ref = rows[0]![0] as Reference;
      const read = createHash('sha256');
      const readStart = performance.now();
      for await (const bytes of ref.stream()) {
        read.update(bytes as Buffer);
      }
      const readBack = performance.now() - readStart;
      await tx.rollback();
      const same = sent.digest('hex') === read.digest('hex');
      const rate = (ms: number) => ((mib / ms) * 1_000).toFixed(0);
      console.log(
        `an upload of ${mib} MiB: sent in ${(uploaded / 1_000).toFixed(1)} s (${rate(uploaded)} MiB/s), stored in ${(stored / 1_000).toFixed(1)} s, read back in ${(readBack / 1_000).toFixed(1)} s (${rate(readBack)} MiB/s), ${same ? 'the same' : 'NOT THE SAME'}`,
      );
      const used = process.memoryUsage();
      console.log(`  the process: rss ${(used.rss / (1 << 20)).toFixed(0)} MiB, heap ${(used.heapUsed / (1 << 20)).toFixed(0)} MiB`);
      await upload.discard();
      await conn.close();
    }
  } finally {
    await plain.stop();
    await tls.stop();
  }
}

await main();
