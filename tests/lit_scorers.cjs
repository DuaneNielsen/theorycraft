// The composite ignores component outcomes; recall_gold reads only component:recall_gold.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const path = require('node:path');

const run = (script, outcomes) => {
  const out = spawnSync('node', [path.join(__dirname, '..', 'scorers', script)], {
    input: JSON.stringify({ runs: [{ run_id: 'r', outcomes }] }), encoding: 'utf8',
  });
  assert.strictEqual(out.status, 0, out.stderr);
  return JSON.parse(out.stdout).scores.r;
};
const outcomes = [
  { item_id: 't1', status: 'passed', numeric_value: 0.6, category: '' },
  { item_id: 't2', status: 'passed', numeric_value: 0.4, category: '' },
  { item_id: 't1:recall', status: 'passed', numeric_value: 1.0, category: 'component:recall_gold' },
  { item_id: 't2:recall', status: 'passed', numeric_value: 0.5, category: 'component:recall_gold' },
];

test('the composite is the mean of the task scores and ignores component outcomes', () => {
  assert.strictEqual(run('lit_discovery_eval.mjs', outcomes).value, 0.5);
});

test('recall_gold is the mean of the recall components only', () => {
  const s = run('recall_gold.mjs', outcomes);
  assert.strictEqual(s.value, 0.75);
  assert.strictEqual(s.details.n_tasks, 2);
});

test('a run with no recall components scores 0 on recall_gold', () => {
  assert.strictEqual(run('recall_gold.mjs', outcomes.slice(0, 2)).value, 0);
});
