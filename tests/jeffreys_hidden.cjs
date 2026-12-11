// jeffreys_net_bits scores the hidden split only when a suite has one (as hidden_s_test did); otherwise every outcome.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const path = require('node:path');

const script = path.join(__dirname, '..', 'scorers', 'jeffreys_net_bits.mjs');
const priors = {
  h1: { item_id: 'h1', n_controls: 4, k_passed: 2, p_hat: 0.5, pass_bits: 1, fail_bits: -1 },
  v1: { item_id: 'v1', n_controls: 4, k_passed: 2, p_hat: 0.5, pass_bits: 1, fail_bits: -1 },
};
const score = (outcomes) => {
  const input = { priors, control_runs: [], runs: [{ run_id: 'r', outcomes }] };
  const out = spawnSync('node', [script], { input: JSON.stringify(input), encoding: 'utf8' });
  assert.strictEqual(out.status, 0, out.stderr);
  return JSON.parse(out.stdout).scores.r.value;
};

test('a suite with a hidden split ignores visible outcomes', () => {
  assert.strictEqual(score([
    { item_id: 'h1', split: 'hidden', status: 'passed' },
    { item_id: 'v1', split: 'visible', status: 'passed' },
  ]), 1);
});

test('a suite with only eval outcomes scores them all', () => {
  assert.strictEqual(score([
    { item_id: 'h1', split: 'eval', status: 'passed' },
    { item_id: 'v1', split: 'eval', status: 'passed' },
  ]), 2);
});
