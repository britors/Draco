import test from 'node:test';
import assert from 'node:assert/strict';
import { WINDOW_MS, addSample, linePath, niceMaximum, transactionRates } from '../dist/dashboard-charts.js';

test('transactions become a pace per second between two samples', () => {
  const rates = transactionRates([{ at: 0, commits: 100, rollbacks: 2 }, { at: 5000, commits: 150, rollbacks: 2 }, { at: 9000, commits: 170, rollbacks: 6 }]);
  assert.deepEqual(rates.map(({ commits, rollbacks }) => [commits, rollbacks]), [[null, null], [10, 0], [5, 1]]);
});

test('a statistics reset or a long pause has no pace instead of a false one', () => {
  assert.equal(transactionRates([{ at: 0, commits: 100, rollbacks: 0 }, { at: 5000, commits: 3, rollbacks: 0 }])[1].commits, null);
  assert.equal(transactionRates([{ at: 0, commits: 100, rollbacks: 0 }, { at: 60000, commits: 200, rollbacks: 0 }])[1].commits, null);
});

test('only the samples inside the window are kept', () => {
  const kept = addSample([{ at: 0 }, { at: 1000 }], { at: WINDOW_MS + 500 });
  assert.deepEqual(kept.map(({ at }) => at), [1000, WINDOW_MS + 500]);
});

test('the scale ends on a round number that fits the data', () => {
  assert.deepEqual([0, 3, 4.2, 11, 47, 100, 101].map(niceMaximum), [4, 4, 5, 20, 50, 100, 200]);
});

test('missing samples and pauses break the line', () => {
  const same = (value) => value;
  assert.equal(linePath([{ at: 0, v: 1 }, { at: 5000, v: 2 }, { at: 10000, v: null }, { at: 15000, v: 3 }, { at: 60000, v: 4 }], 'v', same, same), 'M0.0 1.0L5000.0 2.0M15000.0 3.0M60000.0 4.0');
});
