import assert from 'node:assert/strict';
import { test } from 'node:test';
import { explainTree } from '../dist/explain-plan.js';

const plan = (node) => [{ Plan: node }];

test('each step carries its own cost and the expensive ones are marked', () => {
  const rows = explainTree(plan({
    'Node Type': 'Hash Join', 'Join Type': 'Left', 'Total Cost': 100, 'Plan Rows': 10, 'Hash Cond': '(a.id = b.id)',
    Plans: [
      { 'Node Type': 'Seq Scan', 'Relation Name': 'pedidos', Alias: 'a', 'Total Cost': 80, 'Plan Rows': 1000, Filter: '(x > 1)' },
      { 'Node Type': 'Index Scan', 'Relation Name': 'clientes', Alias: 'clientes', 'Index Name': 'clientes_pkey', 'Total Cost': 5, 'Plan Rows': 1 },
    ],
  }));
  assert.deepEqual(rows.map((row) => [row.depth, row.name, row.target, row.ownCost, row.weight]), [
    [0, 'Hash Join Left', '', 15, 'notable'],
    [1, 'Seq Scan', 'pedidos (a)', 80, 'expensive'],
    [1, 'Index Scan', 'clientes · clientes_pkey', 5, ''],
  ]);
  assert.deepEqual(rows[1].conditions, [{ label: 'Filter', text: '(x > 1)' }]);
  assert.equal(rows.reduce((sum, row) => sum + row.share, 0), 1);
});

test('a step under LIMIT counts only for what will be read', () => {
  const rows = explainTree(plan({
    'Node Type': 'Nested Loop', 'Total Cost': 40, 'Plan Rows': 1,
    Plans: [
      { 'Node Type': 'Limit', 'Total Cost': 10, 'Plan Rows': 1, Plans: [{ 'Node Type': 'Seq Scan', 'Total Cost': 1000, 'Plan Rows': 9 }] },
      { 'Node Type': 'Seq Scan', 'Total Cost': 20, 'Plan Rows': 1 },
    ],
  }));
  assert.deepEqual(rows.map((row) => Math.round(row.ownCost)), [10, 0, 10, 20]);
});

test('names tell aggregates, parallel steps and writes apart', () => {
  const name = (node) => explainTree(plan({ 'Total Cost': 1, ...node }))[0].name;
  assert.equal(name({ 'Node Type': 'Aggregate', Strategy: 'Hashed' }), 'Hash Aggregate');
  assert.equal(name({ 'Node Type': 'Seq Scan', 'Parallel Aware': true }), 'Parallel Seq Scan');
  assert.equal(name({ 'Node Type': 'ModifyTable', Operation: 'Update' }), 'Update');
});

test('a single step is not marked and a missing plan gives no tree', () => {
  assert.equal(explainTree(plan({ 'Node Type': 'Result', 'Total Cost': 0.01 }))[0].weight, '');
  for (const value of [null, [], [{}], 'text', [{ Plan: 'Utility Statement' }]]) assert.equal(explainTree(value), null);
});
