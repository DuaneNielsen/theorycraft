// Multi-user viewer: certified counts and reproductions on leaderboard rows, uncertified controls flagged, the
// certified-only toggle reaching the ledger, and the controls views on get_controls_summary's one-benchmark shape.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const calls = [];
const replies = {};
const ctx = vm.createContext({
  document: { addEventListener() {} },
  fetch: async (path, init = {}) => {
    calls.push({ path, method: init.method || 'GET', body: init.body ? JSON.parse(init.body) : null });
    const reply = replies[path] || replies[path.split('?')[0]] || {};
    return { ok: true, status: 200, json: async () => reply };
  },
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);

(async () => {
  // Row cells: certified of total, reproductions, uncertified controls
  const none = ctx.certifiedRunsHtml({ n_treatment: 2, certified_runs: 0 });
  assert.match(none, /cert-none[^>]*>0 of 2 runs certified</);
  assert.match(ctx.certifiedRunsHtml({ n_treatment: 3, certified_runs: 3 }), /cert-all[^>]*>3 of 3 runs certified</);
  assert.match(ctx.certifiedRunsHtml({ n_treatment: 3, certified_runs: 1 }), /cert-part[^>]*>1 of 3 runs certified</);
  assert.match(ctx.certifiedRunsHtml({ certified_runs: 2 }), />2 certified</);
  assert.equal(ctx.reproducedByHtml([]), '');
  assert.equal(ctx.reproducedByHtml(undefined), '');
  assert.match(ctx.reproducedByHtml(['duane', 'kim']), /reproduced by duane, kim/);
  assert.match(ctx.reproducedByHtml(['<b>x']), /&lt;b&gt;x/);
  assert.equal(ctx.uncertifiedControlsHtml([], 4), '');
  assert.match(ctx.uncertifiedControlsHtml(['kim-ctrl-0'], 4), /1 of 4 controls uncertified/);
  assert.match(ctx.uncertifiedControlsHtml(['kim-ctrl-0'], 4), /title="[^"]*kim-ctrl-0/);
  assert.equal(ctx.uncertifiedBadgeHtml(0), '');
  assert.match(ctx.uncertifiedBadgeHtml(2), /\+2 uncertified/);

  // A leaderboard card shows them on the rows and the baseline, and keeps the low-n cells
  const bench = { benchmark_id: 'frontier-spec-ab', version: 'v1', status: 'active', type: 'x', official_scorer: 's', scorers: [] };
  const ranking = {
    is_official_scorer: true, direction: 'higher', control_n: 4, control_values: [1, 2, 3, 4], control_median: 2.5,
    uncertified_controls: ['kim-ctrl-0'],
    rankings: [
      { rank: 1, theory_id: 'TH-300', name: 'ana theory', n_treatment: 1, treatment_median: 398, treatment_values: [398], certified_runs: 0, reproduced_by: ['kim'], verdict: 'NEEDS_RUNS' },
      { rank: 2, theory_id: 'TH-104', name: 'duane theory', n_treatment: 3, treatment_median: 400, treatment_values: [390, 400, 420], certified_runs: 3, reproduced_by: [], verdict: 'SIGNIFICANT_GAIN' },
    ],
  };
  run('state.lbSigOnly = false');
  const card = ctx.buildLeaderboardCardHtml(bench, ranking, null, null, { showAll: true });
  assert.match(card, /0 of 1 runs certified/);
  assert.match(card, /3 of 3 runs certified/);
  assert.match(card, /reproduced by kim/);
  assert.equal((card.match(/1 of 4 controls uncertified/g) || []).length, 2, 'flagged on the header pill and the baseline row');
  assert.ok(card.includes(ctx.leaderboardNCellHtml(1, 398, [398])), 'the n=1 row keeps the low-n cell (n and median only)');
  assert.ok(card.includes(ctx.leaderboardNCellHtml(3, 400, [390, 400, 420])));
  const clean = ctx.buildLeaderboardCardHtml(bench, { ...ranking, uncertified_controls: undefined }, null, null, { showAll: true });
  assert.doesNotMatch(clean, /controls uncertified/);

  // The certified-only toggle reaches the ledger and is part of the cache key
  replies['/api/v1/benchmarks/b1/score'] = { rankings: [] };
  await ctx.fetchBenchmarkRanking('b1', 's', 'm');
  assert.equal(calls.at(-1).body.certified_only, undefined, 'off by default: the request is unchanged');
  run('state.lbCertifiedOnly = true');
  await ctx.fetchBenchmarkRanking('b1', 's', 'm');
  assert.equal(calls.at(-1).body.certified_only, true);
  assert.ok(run("'b1::s::m::certified' in state.rankingCache && 'b1::s::m' in state.rankingCache"));
  run('state.lbCertifiedOnly = false');

  // Controls: one call per benchmark, every model in the answer
  replies['/api/v1/benchmarks/lossy-dna/controls'] = {
    benchmark_id: 'lossy-dna', version: 'v1', scorer_id: 'bits', certified_only: false,
    models: [{ model: 'a', n_ok: 4, variance_band: 'low' }, { model: 'b', n_ok: 0, variance_band: 'missing' }],
  };
  const sum = await ctx.fetchBenchmarkControls('lossy-dna', { model: 'a', certifiedOnly: true });
  assert.equal(calls.at(-1).path, '/api/v1/benchmarks/lossy-dna/controls?model=a&certified_only=true');
  assert.equal(ctx.controlsForModel(sum, 'a').benchmark_id, 'lossy-dna');
  assert.equal(ctx.controlsForModel(sum, 'zzz'), null);

  calls.length = 0;
  replies['/api/v1/benchmarks/lossy-dna/controls'] = { benchmark_id: 'lossy-dna', models: [{ model: 'a', n_ok: 4, variance_band: 'low' }] };
  replies['/api/v1/benchmarks/lossy-dna/controls?certified_only=true'] = { benchmark_id: 'lossy-dna', models: [{ model: 'a', n_ok: 3, variance_band: 'low' }] };
  const byModel = await ctx.fetchBenchmarkControlsByModel('lossy-dna', false);
  assert.equal(calls.length, 2, 'one summary over all controls, one over the certified ones; never one per model');
  assert.equal(byModel.a.n_ok, 4);
  assert.equal(byModel.a.n_uncertified, 1);
  assert.equal((await ctx.fetchBenchmarkControlsByModel('lossy-dna', true)).a.n_uncertified, 0);
  assert.ok(calls.every((c) => !c.path.startsWith('/api/v1/controls')), 'the per-model controls route is no longer used');

  const html = fs.readFileSync('ui/index.html', 'utf8');
  assert.match(html, /id="lb-certified-only"/);
  // The shell cache was bumped to v27 with this change; later viewer changes bump it further.
  const cacheVersion = Number(/CACHE_NAME = 'theorycraft-v(\d+)'/.exec(fs.readFileSync('ui/sw.js', 'utf8'))?.[1]);
  assert.ok(cacheVersion >= 27, 'sw.js cache is v27 or later');
  const app = fs.readFileSync('ui/app.js', 'utf8');
  assert.doesNotMatch(app, /\/api\/v1\/controls\?/);
  console.log('multi_user_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
