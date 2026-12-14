// Distribution-free log_gap_score tests: no Gaussian SD(controls), no timeout/sentinel inflation.
const test = require('node:test');
const assert = require('node:assert');
const { spawnSync } = require('node:child_process');
const path = require('node:path');

const script = path.join(__dirname, '..', 'scorers', 'log_gap_score.mjs');

function runScorer(benchmark, controlRuns, runs) {
  const out = spawnSync('node', [script], {
    input: JSON.stringify({ benchmark, control_runs: controlRuns, runs }),
    encoding: 'utf8',
  });
  assert.strictEqual(out.status, 0, out.stderr);
  return JSON.parse(out.stdout).scores;
}

const spRun = (id, val) => ({
  run_id: id,
  outcomes: val > 0 ? [{ item_id: 'i1', split: 'eval', status: 'passed', numeric_value: val }] : [],
});

test('speedup_eval uses log-speedup between 1x cutoff and ceiling; 0x timeouts never inflate other runs', () => {
  const bench = { benchmark_id: 'algotune-burgers', type: 'continuous_opt', official_scorer: 'speedup_eval' };
  const cleanCtrl = [spRun('c1', 200), spRun('c2', 226), spRun('c3', 250)];
  const timeoutCtrl = [spRun('c0', 0), ...cleanCtrl];
  const targets = [spRun('zero', 0), spRun('one', 1), spRun('r40', 40.7), spRun('r226', 226.3), spRun('r368', 367.6), spRun('r25k', 25594), spRun('cap', 100000)];

  const sClean = runScorer(bench, cleanCtrl, targets);
  const sTimeout = runScorer(bench, timeoutCtrl, targets);

  assert.strictEqual(sTimeout.zero.value, 0);
  assert.strictEqual(sTimeout.one.value, 0);
  assert.strictEqual(sTimeout.cap.value, 1);
  assert.strictEqual(sTimeout.r226.details.mode, 'log_speedup');
  // Adding a 0x timeout to CONTROL must not change any run's score.
  for (const id of ['r40', 'r226', 'r368', 'r25k']) {
    assert.strictEqual(sTimeout[id].value, sClean[id].value, `${id} shifted by timeout`);
  }
  // Strictly monotonic with speedup, and 226x sits near ~47% (not 99%!).
  assert.ok(sTimeout.r40.value < sTimeout.r226.value && sTimeout.r226.value < sTimeout.r368.value && sTimeout.r368.value < sTimeout.r25k.value);
  assert.ok(sTimeout.r226.value > 0.45 && sTimeout.r226.value < 0.50, `expected ~0.47, got ${sTimeout.r226.value}`);
});

test('bpb_weighted_eval sentinel (99.0 bpb) clamps to 0 and never inflates normal runs', () => {
  const bench = { benchmark_id: 'lossy-dna', type: 'continuous_opt', official_scorer: 'bpb_weighted_eval' };
  const bpbRun = (id, v) => ({ run_id: id, outcomes: [{ item_id: 'seq', split: 'eval', status: 'passed', numeric_value: v }] });
  const cleanCtrl = [bpbRun('c1', 1.40), bpbRun('c2', 1.42), bpbRun('c3', 1.44)];
  const sentinelCtrl = [bpbRun('c0', 99.0), ...cleanCtrl];
  const targets = [bpbRun('bad', 99.0), bpbRun('ok', 1.42)];

  const sClean = runScorer(bench, cleanCtrl, targets);
  const sSentinel = runScorer(bench, sentinelCtrl, targets);

  assert.strictEqual(sSentinel.bad.value, 0);
  assert.strictEqual(sSentinel.ok.value, sClean.ok.value, '99.0 sentinel must not inflate normal bpb runs');
  assert.ok(sSentinel.ok.value > 0.05 && sSentinel.ok.value < 0.12, `expected ~0.06, got ${sSentinel.ok.value}`);
});
