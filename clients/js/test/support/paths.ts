/** Where the repository's files are, found from this file's place. */

import { existsSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

function findRoot(): string {
  // A copy of the package elsewhere, as the deliberate breaks are run, names the repository.
  const named = process.env['DBCLIENT_ROOT'];
  if (named !== undefined && named !== '') {
    return named;
  }
  let dir = dirname(fileURLToPath(import.meta.url));
  for (;;) {
    if (existsSync(join(dir, 'server', 'vectors', 'client.txt'))) {
      return dir;
    }
    const up = resolve(dir, '..');
    if (up === dir) {
      throw new Error('no repository above the tests');
    }
    dir = up;
  }
}

/** The repository's root. */
export const ROOT = findRoot();

export const VECTORS = join(ROOT, 'server', 'vectors');
export const PROTOCOL_DOC = join(ROOT, 'docs', 'client-implementors', 'sql-protocol.md');
export const CERTS = join(ROOT, 'server', 'tests', 'certs');
export const PACKAGE = join(ROOT, 'clients', 'js');
