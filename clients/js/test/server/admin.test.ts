/** The administrators' requests against `magoidb-server`, and each refused to a profile that is no
 * administrator's. */

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';

import { DbError } from '../../src/index.js';
import type { Connection } from '../../src/index.js';
import { DbServer } from '../support/dbserver.js';

let server: DbServer;
let root: Connection;

before(async () => {
  server = await DbServer.start({ name: 'admin' });
  root = await server.connect();
});

after(async () => {
  await root?.close();
  await server?.stop();
});

test("each administrator's request", async () => {
  await root.admin.createDatabase('shop');
  // Made again, it is there already.
  await root.admin.createDatabase('shop');
  await root.admin.putProfile('ann', { password: 'hers' });
  assert.deepEqual(await root.admin.listProfiles(), [
    { name: 'ann', admin: false, enabled: true },
    { name: 'root', admin: true, enabled: true },
  ]);
  const ann = await server.connect({ profile: 'ann', password: 'hers' });
  await ann.run('shop', 'CREATE TABLE t (id INTEGER PRIMARY KEY)');
  await ann.close();
  // The password kept, the profile disabled.
  await root.admin.putProfile('ann', { enabled: false });
  assert.deepEqual((await root.admin.listProfiles())[0], { name: 'ann', admin: false, enabled: false });
  const disabled = await server.connect({ profile: 'ann', password: 'hers' }).catch((err: unknown) => err);
  if (disabled instanceof DbError) {
    assert.equal(disabled.code, 'LoginFailed');
  } else {
    // Or logged in, and refused at its first transaction.
    const conn = disabled as Connection;
    await assert.rejects(conn.run('shop', 'SELECT id FROM t'), (err: unknown) => err instanceof DbError && err.code === 'NotAllowed');
    await conn.close();
  }
  await root.admin.dropProfile('ann');
  await assert.rejects(root.admin.dropProfile('ann'), (err: unknown) => err instanceof DbError && err.code === 'NoProfile');
  await assert.rejects(server.connect({ profile: 'ann', password: 'hers' }), (err: unknown) => err instanceof DbError && err.code === 'LoginFailed');
});

test("each refused to a profile that is no administrator's", async () => {
  await root.admin.putProfile('bob', { password: 'his' });
  const bob = await server.connect({ profile: 'bob', password: 'his' });
  const refused = (err: unknown) => err instanceof DbError && err.code === 'NotAllowed';
  await assert.rejects(bob.admin.createDatabase('other'), refused);
  await assert.rejects(bob.admin.putProfile('eve', { password: 'x' }), refused);
  await assert.rejects(bob.admin.dropProfile('root'), refused);
  await assert.rejects(bob.admin.listProfiles(), refused);
  await assert.rejects(bob.admin.stop(), refused);
  await bob.close();
});

test('the last enabled administrator is neither dropped, disabled nor made an ordinary profile', async () => {
  const last = (err: unknown) => err instanceof DbError && err.code === 'LastAdministrator' && !err.retry;
  await assert.rejects(root.admin.dropProfile('root'), last);
  await assert.rejects(root.admin.putProfile('root', { admin: true, enabled: false }), last);
  await assert.rejects(root.admin.putProfile('root'), last);
  assert.deepEqual(
    (await root.admin.listProfiles()).find((p) => p.name === 'root'),
    { name: 'root', admin: true, enabled: true },
  );
});

test('stop: a Goodbye follows once the server stops', async () => {
  const other = await server.connect();
  await root.admin.stop();
  const why = await other.closed;
  assert.ok(why !== undefined);
  assert.equal((why as { failure?: DbError }).failure?.code, 'Closing');
  assert.equal(await server.exited, 0);
});
