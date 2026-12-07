/**
 * Run as a process of its own by `unobserved.test.ts`: a connection and a pool used and ended. Once
 * they are, nothing of the library's is to keep the process alive.
 */

import { connect } from '../../src/index.js';
import { createPool } from '../../src/pool.js';

const port = Number(process.argv[2]);
const options = { host: '127.0.0.1', port, profile: 'ann', password: 'secret' };
const conn = await connect(options);
await conn.transaction('shop', (tx) => tx.execute('UPDATE t SET n = 1 WHERE id = 1'));
await conn.close();
const pool = createPool(options);
await pool.transaction('shop', (tx) => tx.execute('UPDATE t SET n = 2 WHERE id = 1'));
await pool.end();
console.log('ended');
