// Benchmark View errors: picking a benchmark (or a model) while the previous one is
// still loading let the slower, older response land last and paint the wrong benchmark under the new selection, with
// the old benchmark's scorer and runs. Reproduced on a ledger copy: select frontier-spec-ab's neighbours in quick
// succession and the view settles on frontier-spec-ab while the menu says bitemp-policy. Only the newest render may
// paint. Also: a GET that fails with the v2 error envelope ({error: {code, message}}) said "[object Object]", and a
// benchmark id the ledger does not have (a stale link) fell back to another benchmark silently instead of saying so.
// Run: node tests/benchmark_view_race.cjs (from the repo root).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const elements = {};
const el = (id) => (elements[id] ||= { id, value: '', innerHTML: '', textContent: '', dataset: {}, querySelector: () => null,
  classList: { add() {}, remove() {}, contains: () => false, toggle() {} } });

// fetch answers per URL; a benchmark listed in `hold` waits until released, so a test can order the responses.
const hold = {};
const release = {};
const calls = [];
const ranking = (bid) => ({ benchmark_id: bid, version: 'v1', scorer_id: bid + '-scorer', direction: 'higher', points: [], rankings: [] });
const ctx = vm.createContext({
  URL,
  URLSearchParams,
  setTimeout,
  location: { href: 'https://theorycraft.example.com/?tab=benchmark' },
  history: { pushState() {}, replaceState() {} },
  document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
  fetch: async (url, opts = {}) => {
    calls.push(url);
    if (url === '/api/v1/broken') {
      return { ok: false, status: 404, json: async () => ({ error: { code: 'NOT_FOUND', kind: 'NotFound', message: 'theory TH-404 not found' } }) };
    }
    const m = /\/api\/v1\/benchmarks\/([^/]+)\/(score|controls)/.exec(url);
    const bid = m ? decodeURIComponent(m[1]) : '';
    if (m && m[2] === 'score' && hold[bid]) await new Promise((r) => { release[bid] = r; });
    const body = m && m[2] === 'score' ? ranking(bid) : { benchmark_id: bid, models: [] };
    return { ok: true, status: 200, json: async () => body };
  },
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);

const bench = (id) => ({ benchmark_id: id, version: 'v1', status: 'active', official_scorer: id + '-scorer', scorers: [{ scorer_id: id + '-scorer' }] });
ctx.__b = [bench('frontier-spec-ab'), bench('bitemp-policy'), bench('promql')];
run("state.benchmarks = __b; state.theories = []; state.activeTab = 'benchmark'; state.model = 'claude-sonnet-5-5'");

(async () => {
  // --- the slow first benchmark must not overwrite the one picked after it ---
  hold['frontier-spec-ab'] = true;
  run("state.bvBenchmarkId = 'frontier-spec-ab'");
  const slow = ctx.renderBenchmarkSingleView();
  await new Promise((r) => setImmediate(r));
  run("state.bvBenchmarkId = 'bitemp-policy'");
  await ctx.renderBenchmarkSingleView();
  assert.match(el('bv-scatter-card').innerHTML, /<code>bitemp-policy<\/code>/, 'the picked benchmark renders');
  release['frontier-spec-ab']();
  await slow;
  assert.match(el('bv-scatter-card').innerHTML, /<code>bitemp-policy<\/code>/, 'a stale response does not repaint the scatter card');
  assert.doesNotMatch(el('bv-scatter-card').innerHTML, /frontier-spec-ab/);
  assert.match(el('bv-meta').innerHTML, /bitemp-policy \(v1\)/, 'the header names the picked benchmark');
  assert.doesNotMatch(el('bv-leaderboard-card').innerHTML, /frontier-spec-ab/, 'the leaderboard card is the picked benchmark');
  assert.equal(el('bv-benchmark-select').value, 'bitemp-policy', 'the menu keeps the pick');

  // The same for a model switch on one benchmark: the older model's response is dropped.
  hold['promql'] = true;
  run("state.bvBenchmarkId = 'promql'; state.model = 'gpt-6-luna'");
  const slowModel = ctx.renderBenchmarkSingleView();
  await new Promise((r) => setImmediate(r));
  hold['promql'] = false;
  run("state.model = 'gemini-4-neon-medium'");
  await ctx.renderBenchmarkSingleView();
  release['promql']();
  await slowModel;
  assert.match(el('bv-meta').innerHTML, /gemini-4-neon-medium/, 'the newer model stays on screen');
  assert.doesNotMatch(el('bv-meta').innerHTML, /gpt-6-luna/);

  // --- a benchmark the ledger does not have says so, and does not quietly show another one ---
  calls.length = 0;
  run("state.bvBenchmarkId = 'no-such-bench<x>'");
  await ctx.renderBenchmarkSingleView();
  assert.match(el('bv-scatter-card').innerHTML, /No such benchmark: <code>no-such-bench&lt;x&gt;<\/code>/);
  assert.equal(el('bv-leaderboard-card').innerHTML, '');
  assert.equal(calls.length, 0, 'nothing is fetched for an unknown benchmark');
  assert.equal(run('state.bvBenchmarkId'), 'no-such-bench<x>', 'the id stays, so the URL keeps naming what was asked for');

  // --- the v2 error envelope reads as its message, not [object Object] ---
  await assert.rejects(ctx.apiGet('/api/v1/broken'), (err) => err.message === 'theory TH-404 not found' && err.status === 404);

  console.log('benchmark_view_race: ok');
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
