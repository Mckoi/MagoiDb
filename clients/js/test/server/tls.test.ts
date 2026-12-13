/** TLS against `magoidb-server` with the tests' certificates. */

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { after, before, test } from 'node:test';

import { ConnectionError, connect } from '../../src/index.js';
import { decodeRequests } from '../support/server-codec.js';
import { DbServer, ROOT_PASSWORD, ROOT_PROFILE } from '../support/dbserver.js';
import { CERTS } from '../support/paths.js';
import { Proxy } from '../support/proxy.js';

let server: DbServer;

before(async () => {
  server = await DbServer.start({ name: 'tls', tls: true });
});

after(async () => {
  await server?.stop();
});

test('TLS 1.3 with the authority, by name and by address', async () => {
  for (const host of ['localhost', '127.0.0.1']) {
    const conn = await server.connect({ host });
    await conn.admin.createDatabase('shop');
    const tx = conn.begin('shop');
    await tx.execute('CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)');
    await tx.commit();
    await conn.close();
  }
});

test('a server whose certificate the authority given did not sign is refused', async () => {
  const ca = readFileSync(join(CERTS, 'other-ca.pem'));
  await assert.rejects(server.connect({ tls: { ca } }), (err: unknown) => {
    assert.ok(err instanceof ConnectionError, String(err));
    assert.match(String((err.cause as { code?: string }).code), /UNABLE_TO_VERIFY|SELF_SIGNED|CERT/);
    return true;
  });
});

test('plain text to a TLS port fails before the password goes: no Login is sent', async () => {
  const proxy = await Proxy.start(() => server.port, { record: true });
  await assert.rejects(
    connect({ host: '127.0.0.1', port: proxy.port, profile: ROOT_PROFILE, password: ROOT_PASSWORD, tls: false, connectTimeout: 5_000 }),
    ConnectionError,
  );
  const sent = Buffer.concat(proxy.pairs.flatMap((pair) => pair.sent));
  const frames = decodeRequests(sent);
  assert.deepEqual(frames.map((frame) => frame.message.kind), ['Hello']);
  assert.ok(!sent.includes(Buffer.from(ROOT_PASSWORD)));
  await proxy.close();
});
