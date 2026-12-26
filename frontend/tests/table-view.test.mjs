import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';
import en from '../dist/locales/en.js';
import { nextTableSort, TABLE_FILTER_OPERATORS, tableFilterLabel, tableFilterNeedsValue } from '../dist/table-view.js';

test('a header click cycles through ascending, descending and no sort', () => {
  const first = nextTableSort(null, 'name');
  assert.deepEqual(first, { column: 'name', descending: false });
  const second = nextTableSort(first, 'name');
  assert.deepEqual(second, { column: 'name', descending: true });
  assert.equal(nextTableSort(second, 'name'), null);
  assert.deepEqual(nextTableSort(second, 'id'), { column: 'id', descending: false });
});

test('filter operators match the backend and have a label', async () => {
  const rust = await readFile(new URL('../../draco-core/src/postgres/queries/browse_edit.rs', import.meta.url), 'utf8');
  const variants = rust.match(/enum BrowseOperator \{([\s\S]*?)\}/)[1].match(/\w+/g).map((name) => name.replace(/(?!^)([A-Z])/g, '_$1').toLowerCase());
  assert.deepEqual(TABLE_FILTER_OPERATORS, variants);
  for (const operator of TABLE_FILTER_OPERATORS) assert.ok(en[`table.operator.${operator}`]);
  assert.equal(tableFilterNeedsValue('is_null'), false);
  assert.equal(tableFilterLabel({ column: 'id', operator: 'equals', value: '7' }, 'equals'), 'id equals “7”');
  assert.equal(tableFilterLabel({ column: 'id', operator: 'is_null', value: '' }, 'is null'), 'id is null');
});
