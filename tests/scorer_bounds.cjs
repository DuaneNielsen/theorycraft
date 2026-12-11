// The scorer interface: every plugin declares its meaningful zero in --describe, and a data_dependent scorer returns it per run.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const dir = path.join(__dirname, '..', 'scorers');
const plugins = fs.readdirSync(dir).filter((f) => f.endsWith('.mjs'));

test('every scorer plugin declares a valid floor_kind in --describe', () => {
  for (const f of plugins) {
    const out = spawnSync('node', [path.join(dir, f), '--describe'], { encoding: 'utf8' });
    assert.strictEqual(out.status, 0, f + ': ' + out.stderr);
    const d = JSON.parse(out.stdout);
    assert.ok(['fixed', 'data_dependent', 'none'].includes(d.floor_kind), f + ' floor_kind ' + d.floor_kind);
    if (d.floor_kind === 'fixed') {
      assert.ok(Number.isFinite(d.floor) && Number.isFinite(d.ceiling) && d.floor !== d.ceiling, f + ' fixed bounds');
    }
  }
});

test('the bounded scorers declare their scale, speedup_eval declares none', () => {
  const d = (f) => JSON.parse(spawnSync('node', [path.join(dir, f), '--describe'], { encoding: 'utf8' }).stdout);
  assert.deepStrictEqual([d('overall_pass_rate.mjs').floor, d('overall_pass_rate.mjs').ceiling], [0, 1]);
  assert.deepStrictEqual([d('bpb_weighted_eval.mjs').floor, d('bpb_weighted_eval.mjs').ceiling], [2, 0]);
  assert.strictEqual(d('speedup_eval.mjs').floor_kind, 'none');
  assert.strictEqual(d('jeffreys_net_bits.mjs').floor_kind, 'data_dependent');
});

test('jeffreys_net_bits returns floor = all-fail bits and ceiling = all-pass bits over the scored items', () => {
  const priors = {
    h1: { item_id: 'h1', n_controls: 4, k_passed: 3, p_hat: 0.75, pass_bits: 0.5, fail_bits: -2 },
    h2: { item_id: 'h2', n_controls: 4, k_passed: 1, p_hat: 0.25, pass_bits: 2, fail_bits: -0.5 },
    v1: { item_id: 'v1', n_controls: 4, k_passed: 2, p_hat: 0.5, pass_bits: 1, fail_bits: -1 },
  };
  const ctrl = { run_id: 'c', outcomes: [
    { item_id: 'h1', split: 'hidden', status: 'passed' }, { item_id: 'h2', split: 'hidden', status: 'failed' },
    { item_id: 'v1', split: 'visible', status: 'passed' } ] };
  const run = { run_id: 'r', outcomes: [
    { item_id: 'h1', split: 'hidden', status: 'passed' }, { item_id: 'h2', split: 'hidden', status: 'passed' },
    { item_id: 'v1', split: 'visible', status: 'passed' } ] };
  const out = spawnSync('node', [path.join(dir, 'jeffreys_net_bits.mjs')], {
    input: JSON.stringify({ priors, control_runs: [ctrl], runs: [run, ctrl] }), encoding: 'utf8' });
  assert.strictEqual(out.status, 0, out.stderr);
  const s = JSON.parse(out.stdout).scores;
  assert.strictEqual(s.r.floor, -2.5);
  assert.strictEqual(s.r.ceiling, 2.5);
  assert.strictEqual(s.r.value, 2.5);
  assert.strictEqual(s.c.floor, -2.5); // one scale for every run of the comparison
  assert.strictEqual(s.c.value, 0); // +0.5 for h1, -0.5 for h2; v1 is visible and unscored
});
