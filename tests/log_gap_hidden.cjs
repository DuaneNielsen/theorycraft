// log_gap_score on a pass/fail suite uses the hidden split only when the suite has one, whatever the official scorer.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const path = require('node:path');

const script = path.join(__dirname, '..', 'scorers', 'log_gap_score.mjs');
const run = (id, outcomes) => ({ run_id: id, outcomes });
const hv = (hiddenPass, visiblePass) => [
  ...Array.from({ length: 10 }, (_, i) => ({ item_id: 'h' + i, split: 'hidden', status: i < hiddenPass ? 'passed' : 'failed' })),
  ...Array.from({ length: 10 }, (_, i) => ({ item_id: 'v' + i, split: 'visible', status: i < visiblePass ? 'passed' : 'failed' })),
];
const rawX = (official, outcomes) => {
  const input = {
    benchmark: { benchmark_id: 'b', type: 'spec_fidelity', official_scorer: official },
    control_runs: [run('c1', hv(5, 5)), run('c2', hv(5, 5))],
    runs: [run('r', outcomes)],
  };
  const out = spawnSync('node', [script], { input: JSON.stringify(input), encoding: 'utf8' });
  assert.strictEqual(out.status, 0, out.stderr);
  return JSON.parse(out.stdout).scores.r.details.raw_x;
};

for (const official of ['hidden_s_test', 'jeffreys_net_bits']) {
  test('hidden split only under ' + official, () => {
    assert.strictEqual(rawX(official, hv(8, 0)), 0.8);
  });
}

test('no hidden outcomes: every outcome counts', () => {
  assert.strictEqual(rawX('jeffreys_net_bits', hv(8, 0).map((o) => ({ ...o, split: 'eval' }))), 0.4);
});
