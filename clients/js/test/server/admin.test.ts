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

test('the space used, and how long old versions are kept', async () => {
  await root.admin.createDatabase('kept');
  const space = await root.admin.space();
  assert.ok(Array.isArray(space.groups) && Array.isArray(space.databases));
  assert.ok(space.databases.every((d) => d.since === null));

  const all = { versions: 'forever', atLeast: 100, snapshots: null };
  const days = 90 * 24 * 3600 * 1000;
  const of = async (name: string) => {
    const { databases } = await root.admin.retention();
    const { versions, atLeast, snapshots } = databases.find((d) => d.name === name)!;
    return { versions, atLeast, snapshots };
  };
  const change = { database: 'kept', versions: days };
  const told = await root.admin.retention(change);
  assert.deepEqual(
    told.databases.map((d) => [d.name, d.versions, d.atLeast, d.dropped, d.since]),
    [['kept', days, 100, 0, null]],
  );
  assert.equal(told.later, null);
  assert.deepEqual(await of('kept'), all);
  await root.admin.setRetention(change);
  assert.deepEqual(await of('kept'), { versions: days, atLeast: 100, snapshots: null });
  const { later } = await root.admin.setRetention({ atLeast: 7 });
  assert.deepEqual(later, { ...all, atLeast: 7 });
  assert.deepEqual(await of('kept'), { versions: days, atLeast: 7, snapshots: null });
  const snapshots = { every: 24 * 3600 * 1000, keep: 2 * days, atLeast: 10 };
  const daily = await root.admin.setRetention({ database: 'kept', snapshots });
  assert.deepEqual(daily.databases[0]!.keptSnapshots, { count: 0, since: null });
  assert.deepEqual(await of('kept'), { versions: days, atLeast: 7, snapshots });
  await root.admin.setRetention({ snapshots: null });
  await root.admin.setRetention({ versions: 'forever', atLeast: 100 });
  assert.deepEqual(await of('kept'), all);

  const refused = (code: string) => (err: unknown) => err instanceof DbError && err.code === code && !err.retry;
  await assert.rejects(root.admin.setRetention({ versions: 60_000 }), refused('WindowTooShort'));
  const close = { every: 60_000, keep: days, atLeast: 1 };
  await assert.rejects(root.admin.setRetention({ snapshots: close }), refused('SnapshotsTooClose'));
  await assert.rejects(root.admin.retention({ database: 'none' }), refused('NoDatabase'));
  await assert.rejects(root.admin.retention({ versions: -1 }), RangeError);
});

test("each refused to a profile that is no administrator's", async () => {
  await root.admin.putProfile('bob', { password: 'his' });
  const bob = await server.connect({ profile: 'bob', password: 'his' });
  const refused = (err: unknown) => err instanceof DbError && err.code === 'NotAllowed';
  await assert.rejects(bob.admin.createDatabase('other'), refused);
  await assert.rejects(bob.admin.putProfile('eve', { password: 'x' }), refused);
  await assert.rejects(bob.admin.dropProfile('root'), refused);
  await assert.rejects(bob.admin.listProfiles(), refused);
  await assert.rejects(bob.admin.space(), refused);
  await assert.rejects(bob.admin.retention(), refused);
  await assert.rejects(bob.admin.setRetention({ versions: 'forever' }), refused);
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
