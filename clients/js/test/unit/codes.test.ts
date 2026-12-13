/** The codes, against the table of section 8 of the protocol document, read from the file. */

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

import { codeName, codes } from '../../src/protocol/codes.js';
import { DbError } from '../../src/errors.js';
import { PROTOCOL_DOC } from '../support/paths.js';

/** The codes the document's table lists, by name. */
function documented(): Map<string, number> {
  const text = readFileSync(PROTOCOL_DOC, 'utf8').replace(/\r/g, '');
  const section = text.split('\n## 8. Error Codes\n')[1];
  assert.ok(section !== undefined, 'section 8 of the protocol document');
  const found = new Map<string, number>();
  for (const line of section.split('\n')) {
    const row = /^\| (\d+)(?: to (\d+))? \| ([^|]*) \|/.exec(line);
    if (row === null) {
      continue;
    }
    const names = [...row[3]!.matchAll(/`(\w+)`/g)].map((name) => name[1]!);
    const first = Number(row[1]);
    const last = row[2] === undefined ? first : Number(row[2]);
    if (names.length === 0) {
      continue;
    }
    assert.equal(names.length, last - first + 1, line);
    names.forEach((name, i) => found.set(name, first + i));
  }
  return found;
}

test('every code is the one the protocol document gives', () => {
  const doc = documented();
  assert.ok(doc.size > 50, `the table read: ${doc.size} codes`);
  assert.deepEqual(Object.fromEntries(doc), { ...codes });
});

test('a code the library does not know is a DbError all the same, its code its number', () => {
  const err = new DbError({ code: 777, ended: false, retry: true, text: 'new', span: null, details: [] });
  assert.equal(err.code, '777');
  assert.equal(err.number, 777);
  assert.equal(err.retry, true);
  assert.equal(codeName(400), 'Conflict');
});
