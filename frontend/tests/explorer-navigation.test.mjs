import assert from 'node:assert/strict';
import { test } from 'node:test';

import { menuPosition } from '../dist/context-menu.js';
import { explorerDatabases, explorerMenuActions, groupSchemaObjects, qualifiedName, quoteSqlIdentifier, schemaGroups, schemaObjectSql, tableSelectSql } from '../dist/explorer-navigation.js';
import en from '../dist/locales/en.js';

test('PostgreSQL identifiers are quoted before being placed in navigation SQL', () => {
  assert.equal(quoteSqlIdentifier('Mixed Case'), '"Mixed Case"');
  assert.equal(quoteSqlIdentifier('a"b'), '"a""b"');
});

test('routines and sequences open safe SQL templates', () => {
  assert.equal(
    schemaObjectSql('app', { kind: 'function', name: 'calculate' }),
    '-- Add any required arguments before running\nSELECT "app"."calculate"();',
  );
  assert.equal(
    schemaObjectSql('app', { kind: 'procedure', name: 'refresh' }),
    '-- Add any required arguments before running\nCALL "app"."refresh"();',
  );
  assert.equal(
    schemaObjectSql('app', { kind: 'sequence', name: 'item_id_seq' }),
    'SELECT * FROM "app"."item_id_seq";',
  );
  assert.equal(schemaObjectSql('app', { kind: 'trigger', name: 'audit' }), null);
});

test('programming objects are grouped separately from sequences', () => {
  const objects = [
    { kind: 'function', name: 'calculate' },
    { kind: 'sequence', name: 'items_id_seq' },
    { kind: 'procedure', name: 'refresh' },
    { kind: 'trigger', name: 'audit' },
  ];
  const grouped = groupSchemaObjects(objects);
  assert.deepEqual(grouped.programming.map((object) => object.kind), ['function', 'procedure', 'trigger']);
  assert.deepEqual(grouped.sequences.map((object) => object.kind), ['sequence']);
});

test('databases show which one is current, open and selected', () => {
  const databases = [
    { name: 'app', current: true, session_id: 'a' },
    { name: 'sales', current: false, session_id: 'a::sales' },
    { name: 'audit', current: false, session_id: 'a::audit' },
  ];
  const sessions = [{ id: 'a', state: 'connected' }, { id: 'a::sales', state: 'connected' }, { id: 'a::audit', state: 'error' }];
  const items = explorerDatabases(databases, sessions, 'a::sales');
  assert.deepEqual(items.map((item) => item.open), [true, true, false]);
  assert.deepEqual(items.map((item) => item.selected), [false, true, false]);
  assert.deepEqual(items.map((item) => item.current), [true, false, false]);
  assert.deepEqual(explorerDatabases(), []);
});

test('schema groups follow a fixed order and leave out the kinds the schema lacks', () => {
  const groups = schemaGroups(
    [{ name: 'active', kind: 'view' }, { name: 'orders', kind: 'table' }, { name: 'items', kind: 'table' }],
    [{ name: 'orders_id_seq', kind: 'sequence' }, { name: 'total', kind: 'function' }],
  );
  assert.deepEqual(groups.map(({ kind, items }) => [kind, items.length]), [['table', 2], ['view', 1], ['function', 1], ['sequence', 1]]);
  assert.deepEqual(schemaGroups(), []);
});

test('row menus disable what the connection or the object does not allow', () => {
  const disabled = (kind, options) => explorerMenuActions(kind, options).filter((item) => item?.disabled).map((item) => item.id);
  assert.deepEqual(disabled('table'), []);
  assert.deepEqual(disabled('table', { readOnly: true }), ['import', 'editStructure', 'maintenance']);
  assert.deepEqual(disabled('sequence', { readOnly: true }), ['sequenceNext', 'sequenceReset']);
  assert.deepEqual(disabled('function', { extension: true }), ['delete']);
  assert.deepEqual(disabled('database'), ['refresh', 'close']);
  assert.deepEqual(disabled('database', { open: true, current: true }), ['close']);
  assert.deepEqual(disabled('database', { open: true }), []);
  for (const kind of ['table', 'view', 'function', 'procedure', 'trigger', 'sequence', 'database']) {
    for (const item of explorerMenuActions(kind)) if (item) assert.ok(en[`explorer.menu.${item.id}`], item.id);
  }
});

test('copied names are quoted only when needed and generated SELECTs always are', () => {
  assert.equal(qualifiedName('public', 'orders'), 'public.orders');
  assert.equal(qualifiedName('public', 'Order "x"'), 'public."Order ""x"""');
  assert.equal(tableSelectSql('sales', 'a"b'), 'SELECT *\nFROM "sales"."a""b"\nLIMIT 100;');
});

test('the context menu stays inside the window', () => {
  assert.deepEqual(menuPosition(100, 50, 200, 300, 1000, 800), { left: 100, top: 50 });
  assert.deepEqual(menuPosition(990, 790, 200, 300, 1000, 800), { left: 792, top: 492 });
  assert.deepEqual(menuPosition(5, 5, 200, 900, 1000, 800), { left: 8, top: 8 });
});
