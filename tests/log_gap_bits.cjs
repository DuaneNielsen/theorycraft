// log_gap_score on a binary battery is measured in jeffreys bits: zero-skill is the all-fail total, the limit is the all-pass total.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const path = require('node:path');

const script = path.join(__dirname, '..', 'scorers', 'log_gap_score.mjs');
// four hidden items with distinct control pass probabilities, plus a visible one that must be ignored
const priors = {
  a: { item_id: 'a', pass_bits: 0.5, fail_bits: -1.5 },
  b: { item_id: 'b', pass_bits: 1.0, fail_bits: -1.0 },
  c: { item_id: 'c', pass_bits: 2.0, fail_bits: -0.5 },
  d: { item_id: 'd', pass_bits: 3.0, fail_bits: -0.25 },
  v: { item_id: 'v', pass_bits: 9.0, fail_bits: -9.0 },
};
const outs = (passed) => [
  ...['a', 'b', 'c', 'd'].map((id) => ({ item_id: id, split: 'hidden', status: passed.includes(id) ? 'passed' : 'failed' })),
  { item_id: 'v', split: 'visible', status: 'passed' },
];
const run = (id, passed) => ({ run_id: id, outcomes: outs(passed) });
const score = (benchmark, runs) => {
  const input = { benchmark, priors, control_runs: [run('c1', ['a', 'b']), run('c2', ['a', 'c'])], runs };
  const out = spawnSync('node', [script], { input: JSON.stringify(input), encoding: 'utf8' });
  assert.strictEqual(out.status, 0, out.stderr);
  return JSON.parse(out.stdout).scores;
};
const bench = { benchmark_id: 'b', type: 'spec_fidelity', official_scorer: 'jeffreys_net_bits', measurement_class: 'binary_battery' };

test('bounds are the all-fail and all-pass bit totals over the scored hidden items', () => {
  const s = score(bench, [run('allpass', ['a', 'b', 'c', 'd']), run('allfail', [])]);
  assert.strictEqual(s.allpass.details.mode, 'bits');
  assert.strictEqual(s.allpass.details.zero_skill_xs, -3.25);
  assert.strictEqual(s.allpass.details.limit_xe, 6.5);
  assert.strictEqual(s.allpass.value, 1);
  assert.strictEqual(s.allfail.value, 0);
});

test('a negative-bit run keeps progress above the all-fail floor instead of clamping to zero', () => {
  const s = score(bench, [run('some', ['a'])]); // 0.5 -1 -0.5 -0.25 = -1.25 bits, above the -3.25 floor
  assert.strictEqual(s.some.details.raw_x, -1.25);
  assert.ok(s.some.value > 0 && s.some.value < 1, JSON.stringify(s.some));
});

test('a pass-rate benchmark keeps the flat pass-rate mode', () => {
  const s = score({ benchmark_id: 'b', type: 'spec_fidelity', official_scorer: 'overall_pass_rate', measurement_class: null }, [run('p', ['a', 'b'])]);
  assert.strictEqual(s.p.details.mode, 'pass_rate');
});
