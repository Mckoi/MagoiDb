/** A round trip's time, alone: sequential pings and point queries on one connection. */

import { DbServer } from '../test/support/dbserver.js';

const server = await DbServer.start({ name: 'roundtrip', ...(process.env['MEASURE_DIR'] ? { under: process.env['MEASURE_DIR'] } : {}) });
try {
  const conn = await server.connect();
  await conn.admin.createDatabase('shop');
  await conn.run('shop', 'CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)');
  await conn.run('shop', 'INSERT INTO t VALUES (1, 0)');
  const median = async (name: string, one: () => Promise<unknown>) => {
    const times: number[] = [];
    for (let i = 0; i < 3_000; i++) {
      const start = performance.now();
      await one();
      times.push(performance.now() - start);
    }
    times.sort((a, b) => a - b);
    console.log(`${name.padEnd(40)} ${times[1_500]!.toFixed(3)} ms at the median, ${times[2_970]!.toFixed(3)} ms at the 99th`);
  };
  await median('a ping', () => conn.ping());
  await median('a point query, one batch', () => conn.run('shop', 'SELECT n FROM t WHERE id = ?', [1]));
  await median('a point query, three sent together', () => {
    const tx = conn.begin('shop');
    return Promise.all([tx.execute('SELECT n FROM t WHERE id = ?', [1]), tx.commit()]);
  });
  await conn.close();
} finally {
  await server.stop();
}
