/** No promise of the library's ends the process unobserved. */

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { Scripted } from '../support/script.js';

test("tx.began and a stream's columns failing with nobody waiting leave the process going on", async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    const refused = await peer.expect('Begin');
    peer.error(refused, 202, 'no database "nowhere"', { ended: true });
    const begin = await peer.expect('Begin');
    peer.send({ kind: 'Began' }, begin.request, begin.transaction);
    const query = await peer.expect('Execute');
    peer.error(query, 314, 'no column "nothing"');
    await peer.closed;
  });
  const child = join(dirname(fileURLToPath(import.meta.url)), '..', 'support', 'unobserved-child.js');
  const ran = await new Promise<{ code: number | null; out: string; err: string }>((resolve) => {
    const process_ = spawn(process.execPath, [child, String(server.port)], { stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    process_.stdout.on('data', (b: Buffer) => (out += b.toString()));
    process_.stderr.on('data', (b: Buffer) => (err += b.toString()));
    process_.on('close', (code) => resolve({ code, out, err }));
  });
  assert.equal(ran.code, 0, ran.err);
  assert.equal(ran.out.trim(), 'went on');
  await server.done();
});

test('a connection closed and a pool ended keep the process alive no longer', async () => {
  const server = await Scripted.start(async (peer) => {
    await peer.handshake();
    await peer.rest();
  });
  const child = join(dirname(fileURLToPath(import.meta.url)), '..', 'support', 'exit-child.js');
  const start = performance.now();
  const ran = await new Promise<{ code: number | null; out: string; err: string; ended: number }>((resolve) => {
    let ended = 0;
    const process_ = spawn(process.execPath, [child, String(server.port)], { stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    process_.stdout.on('data', (b: Buffer) => {
      out += b.toString();
      ended ||= performance.now();
    });
    process_.stderr.on('data', (b: Buffer) => (err += b.toString()));
    process_.on('close', (code) => resolve({ code, out, err, ended }));
  });
  const lingered = performance.now() - ran.ended;
  assert.equal(ran.code, 0, ran.err);
  assert.equal(ran.out.trim(), 'ended');
  assert.ok(lingered < 1_500, `the process lived on for ${lingered.toFixed(0)} ms after its work ended`);
  assert.ok(performance.now() - start < 10_000);
  await server.close();
});
