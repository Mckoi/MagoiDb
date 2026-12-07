/**
 * Run as a process of its own by `unobserved.test.ts`: a `Begin` refused and a stream's statement
 * refused, with nobody waiting on `began` or `columns`. The process is to go on, and say so.
 */

import { connect } from '../../src/index.js';

const port = Number(process.argv[2]);
const conn = await connect({ host: '127.0.0.1', port, profile: 'ann', password: 'secret' });
// Its Begin is refused; nobody waits on `began`.
conn.begin('nowhere');
// Its statement is refused; nobody waits on `columns`, nor reads a row.
const tx = conn.begin('shop');
tx.query('SELECT nothing');
await new Promise((resolve) => setTimeout(resolve, 500));
conn.destroy();
console.log('went on');
