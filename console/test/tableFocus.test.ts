import { test } from 'node:test';
import assert from 'node:assert/strict';
import { regionTabIndex } from '../src/components/tableFocus.ts';

test('a table region is a Tab stop only while the table is wider than it', () => {
  assert.equal(regionTabIndex(801, 800), 0);
  assert.equal(regionTabIndex(800, 800), undefined, 'a table that fits adds no stop');
  assert.equal(regionTabIndex(400, 800), undefined);
});
