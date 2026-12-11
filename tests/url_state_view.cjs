// Shareable URLs for every tab. Only the Questions tab used to put its view in
// the address bar; every other tab left the URL at the bare site, so a Benchmark View could not be shared or reloaded.
// Every tab and its selection now live in the query string, the same convention as ?question= / ?search=:
// ?tab=benchmark&model=M&benchmark=B[&theory=][&scorer=][&x=][&y=], ?tab=benchmarks&benchmark=B, ?tab=theories&theory=TH,
// ?tab=scorers&scorer=S, ?tab=runs&run=R[&benchmark=&arm=&status=], ?tab=leaderboard; model = the global MODEL selector.
// Covered: URL -> state, state -> URL, switching pushes (Back/Forward replay it), unknown ids say "No such ...", old
// ?question= links still open the Questions tab, and the copy-link buttons on a single benchmark, theory, run, scorer.
// Run: node tests/url_state_view.cjs (from the repo root).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const elements = {};
const classSet = () => {
  const s = new Set();
  return { add: (c) => s.add(c), remove: (c) => s.delete(c), contains: (c) => s.has(c),
    toggle: (c, on) => { const want = on === undefined ? !s.has(c) : Boolean(on); if (want) s.add(c); else s.delete(c); return want; } };
};
const el = (id) => (elements[id] ||= { id, value: '', innerHTML: '', textContent: '', dataset: {}, querySelector: () => null,
  querySelectorAll: () => [], classList: classSet(), setAttribute() {} });

// A browser history: push adds an entry (dropping any forward ones), replace rewrites the current one, back/forward move.
const BASE = 'https://theorycraft.example.com/';
const history = {
  entries: [BASE], index: 0, calls: [],
  pushState(_s, _t, url) { this.calls.push(['push', url]); this.entries = this.entries.slice(0, this.index + 1); this.entries.push(url); this.index += 1; ctx.location.href = url; },
  replaceState(_s, _t, url) { this.calls.push(['replace', url]); this.entries[this.index] = url; ctx.location.href = url; },
};
const go = async (delta) => { history.index += delta; ctx.location.href = history.entries[history.index]; await ctx.onPopState(); };

const runsList = [{ run_id: 'run-1', benchmark_id: 'promql', benchmark_rev: 'v2', arm: 'CONTROL', status: 'ok' }];
const ctx = vm.createContext({
  URL,
  URLSearchParams,
  setTimeout,
  history,
  location: { href: BASE },
  document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
  fetch: async (url) => {
    if (/\/api\/v1\/runs\/run-404\/outcomes/.test(url)) {
      return { ok: false, status: 404, json: async () => ({ error: { code: 'NOT_FOUND', message: 'unknown run_id: run-404' } }) };
    }
    if (/\/api\/v1\/runs\/[^/?]+\/outcomes/.test(url)) return { ok: true, status: 200, json: async () => ({ outcomes: [], total_matching: 0 }) };
    if (url.startsWith('/api/v1/runs?')) return { ok: true, status: 200, json: async () => ({ runs: runsList, total: 1, next: null }) };
    return { ok: true, status: 200, json: async () => ({}) };
  },
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);

// The heavy tab renders are stubbed: this test is about which tab and selection are shown, not each tab's content.
const rendered = [];
for (const fn of ['renderLeaderboard', 'renderQuestionsView', 'renderBenchmarkSingleView', 'renderBenchmarksView', 'renderTheoriesView']) {
  ctx[fn] = async () => { rendered.push(fn); };
}
const theoryOpened = [];
ctx.__th = [{ theory_id: 'TH-093', name: 'Typed Schema' }];
ctx.__b = [{ benchmark_id: 'promql', version: 'v2', status: 'saturated', type: 't', official_scorer: 'oracle_pass_rate', scorers: [] },
  { benchmark_id: 'bitemp-policy', version: 'v1', status: 'active', type: 't', official_scorer: 'jeffreys_net_bits', scorers: [] }];
run("state.theories = __th; state.benchmarks = __b; state.questions = []");
// Theory cards and benchmark details fetch a lot; the open itself is what matters here.
const realOpenTheory = ctx.openTheoryFlyover;
ctx.openTheoryFlyover = async (id) => { theoryOpened.push(id); return realOpenTheory(id); };
ctx.renderBenchmarkDetailPane = async (id) => {
  const known = ctx.findById(run('state.benchmarks'), 'benchmark_id', id);
  el('benchmark-detail-pane').innerHTML = known ? `detail of ${id}` : ctx.noSuchHtml('benchmark', id);
};
const scorers = [{ scorer_id: 'oracle_pass_rate', benchmarks: [] }, { scorer_id: 'jeffreys_net_bits', benchmarks: [] }];
ctx.__sc = scorers;

(async () => {
  // --- URL -> route ---
  const r = ctx.routeFromUrl(BASE + '?tab=benchmark&model=gpt-6-luna&benchmark=promql&theory=TH-093&scorer=oracle_pass_rate&x=agent_time_s&y=log');
  assert.equal(r.tab, 'benchmark');
  assert.equal(r.model, 'gpt-6-luna');
  assert.equal(r.benchmark, 'promql');
  assert.equal(r.theory, 'TH-093');
  assert.equal(r.x, 'agent_time_s');
  assert.equal(r.y, 'log');
  assert.equal(ctx.routeFromUrl(BASE + '?question=Q4').tab, 'questions', 'an old ?question= link is the Questions tab');
  assert.equal(ctx.routeFromUrl(BASE + '?question=Q4').question, 'Q4');
  assert.equal(ctx.routeFromUrl(BASE + '?tab=nonsense').tab, 'questions', 'an unknown tab falls back to Questions');

  // --- route -> URL: our keys rewritten in a fixed order, other parameters kept, hash dropped ---
  assert.equal(ctx.appUrl({ tab: 'benchmark', model: 'm', benchmark: 'b c' }, BASE + '?keep=1#x'), BASE + '?keep=1&tab=benchmark&model=m&benchmark=b+c');
  assert.equal(ctx.appUrl({ tab: 'questions', question: 'Q4', search: 'dropped' }, BASE + '?tab=runs&run=r'), BASE + '?question=Q4');
  assert.equal(ctx.appUrl({ tab: 'questions' }, BASE + '?tab=runs&run=r'), BASE);

  // --- state -> URL on every tab ---
  const urlOf = (code) => { run(code); return ctx.appUrl(ctx.routeFromState(), BASE); };
  assert.equal(urlOf("state.activeTab = 'questions'; state.qFocus = 'Q4'; state.qSearch = ''; state.model = 'gemini-4-hydrogen-medium'; state.selectedTheoryId = null"), BASE + '?question=Q4',
    'a question link is unchanged by this work');
  assert.equal(urlOf("state.activeTab = 'leaderboard'; state.model = 'gpt-6-luna'"), BASE + '?tab=leaderboard&model=gpt-6-luna');
  assert.equal(urlOf("state.activeTab = 'benchmark'; state.bvBenchmarkId = 'promql'; state.bvTheoryFilter = 'TH-093'; state.scorerOverrides = {}; state.bvXAxis = 'tokens'; state.bvYScale = 'log'"),
    BASE + '?tab=benchmark&model=gpt-6-luna&benchmark=promql&theory=TH-093&y=log');
  assert.equal(urlOf("state.activeTab = 'benchmarks'; state.selectedBenchmarkId = 'promql'"), BASE + '?tab=benchmarks&model=gpt-6-luna&benchmark=promql');
  assert.equal(urlOf("state.activeTab = 'theories'; state.selectedBenchmarkId = null; state.selectedTheoryId = 'TH-093'"), BASE + '?tab=theories&model=gpt-6-luna&theory=TH-093');
  assert.equal(urlOf("state.activeTab = 'scorers'; state.selectedTheoryId = null; state.selectedScorerId = 'jeffreys_net_bits'"), BASE + '?tab=scorers&model=gpt-6-luna&scorer=jeffreys_net_bits');
  assert.equal(urlOf("state.activeTab = 'runs'; state.runsBenchmarkId = 'promql'; state.runsArm = 'CONTROL'; state.runsStatus = ''; state.selectedRunId = 'run-1'"),
    BASE + '?tab=runs&model=gpt-6-luna&benchmark=promql&arm=CONTROL&run=run-1');
  run("state.runsBenchmarkId = ''; state.runsArm = ''; state.selectedRunId = null; state.model = 'gemini-4-hydrogen-medium'");

  // --- switching tabs pushes a history entry; Back and Forward replay the tab and its selection ---
  history.calls.length = 0;
  run("state.activeTab = 'questions'");
  await ctx.switchTab('leaderboard');
  assert.deepEqual(history.calls, [['push', BASE + '?tab=leaderboard&model=gemini-4-hydrogen-medium']]);
  run("state.bvBenchmarkId = 'promql'; state.bvTheoryFilter = ''; state.bvYScale = 'linear'");
  await ctx.switchTab('benchmark');
  assert.equal(ctx.location.href, BASE + '?tab=benchmark&model=gemini-4-hydrogen-medium&benchmark=promql');
  // picking another benchmark is its own step
  run("state.bvBenchmarkId = 'bitemp-policy'");
  ctx.syncUrl(true);
  assert.equal(ctx.location.href, BASE + '?tab=benchmark&model=gemini-4-hydrogen-medium&benchmark=bitemp-policy');
  await ctx.switchTab('theories');
  await ctx.openTheoryFlyover('TH-093');
  assert.equal(ctx.location.href, BASE + '?tab=theories&model=gemini-4-hydrogen-medium&theory=TH-093', 'opening a theory card names it');
  const pushes = history.calls.filter((c) => c[0] === 'push').length;

  await go(-1); // theories, card closed
  assert.equal(run('state.activeTab'), 'theories');
  assert.equal(run('state.selectedTheoryId'), null);
  await go(-1); // Benchmark View on bitemp-policy
  assert.equal(run('state.activeTab'), 'benchmark');
  assert.equal(run('state.bvBenchmarkId'), 'bitemp-policy');
  await go(-1); // Benchmark View on promql
  assert.equal(run('state.bvBenchmarkId'), 'promql');
  assert.equal(rendered[rendered.length - 1], 'renderBenchmarkSingleView');
  await go(-1); // leaderboard
  assert.equal(run('state.activeTab'), 'leaderboard');
  await go(+3); // Forward to the theories tab again, with its card
  assert.equal(run('state.activeTab'), 'theories');
  await go(+1);
  assert.equal(run('state.selectedTheoryId'), 'TH-093', 'Forward reopens the theory card');
  assert.equal(theoryOpened[theoryOpened.length - 1], 'TH-093');
  assert.equal(history.calls.filter((c) => c[0] === 'push').length, pushes, 'Back and Forward add no history entries');

  // --- opening a URL restores the tab, the model and the selection (a reload or a shared link) ---
  const open = async (url) => { history.calls.length = 0; ctx.location.href = url; await ctx.applyRoute(ctx.routeFromUrl(url)); assert.deepEqual(history.calls, [], 'loading a link writes no history'); };
  await open(BASE + '?tab=benchmark&model=claude-sonnet-5-5&benchmark=promql&theory=TH-093&scorer=oracle_pass_rate&x=agent_time_s&y=log');
  assert.equal(run('state.activeTab'), 'benchmark');
  assert.equal(run('state.model'), 'claude-sonnet-5-5');
  assert.equal(el('global-model-select').value, 'claude-sonnet-5-5', 'the MODEL selector shows the linked model');
  assert.equal(run('state.bvBenchmarkId'), 'promql');
  assert.equal(run('state.bvTheoryFilter'), 'TH-093');
  assert.equal(run("state.scorerOverrides['promql']"), 'oracle_pass_rate');
  assert.equal(run('state.bvXAxis'), 'agent_time_s');
  assert.equal(el('bv-y-scale').value, 'log');
  assert.equal(ctx.appUrl(ctx.routeFromState(), BASE), BASE + '?tab=benchmark&model=claude-sonnet-5-5&benchmark=promql&theory=TH-093&scorer=oracle_pass_rate&x=agent_time_s&y=log',
    'the state reads back to the same URL');

  await open(BASE + '?tab=benchmarks&model=gpt-6-luna&benchmark=promql');
  assert.equal(run('state.activeTab'), 'benchmarks');
  assert.equal(run('state.selectedBenchmarkId'), 'promql');
  assert.equal(el('benchmark-detail-pane').innerHTML, 'detail of promql');

  await open(BASE + '?tab=theories&model=gpt-6-luna&theory=TH-093');
  assert.equal(run('state.selectedTheoryId'), 'TH-093');

  run('state.scorersData = __sc');
  ctx.renderScorersView = async () => { rendered.push('renderScorersView'); ctx.scShow(run('state.selectedScorerId')); };
  ctx.scMountTry = () => {};
  await open(BASE + '?tab=scorers&scorer=jeffreys_net_bits');
  assert.equal(run('state.selectedScorerId'), 'jeffreys_net_bits');
  assert.match(el('sc-page').innerHTML, /jeffreys_net_bits/);
  assert.match(el('sc-page').innerHTML, /data-copy-link="https:\/\/theorycraft\.example\.com\/\?tab=scorers&amp;model=gpt-6-luna&amp;scorer=jeffreys_net_bits"/, 'a scorer page has a copy link');

  await open(BASE + '?tab=runs&model=gpt-6-luna&benchmark=promql&arm=CONTROL&run=run-1');
  assert.equal(run('state.runsBenchmarkId'), 'promql');
  assert.equal(run('state.runsArm'), 'CONTROL');
  assert.equal(el('runs-arm-select').value, 'CONTROL');
  assert.equal(run('state.selectedRunId'), 'run-1');
  assert.match(el('run-outcomes-pane').innerHTML, /<h3>run-1<\/h3>/);
  assert.match(el('run-outcomes-pane').innerHTML, /data-copy-link="https:\/\/theorycraft\.example\.com\/\?tab=runs&amp;model=gpt-6-luna&amp;run=run-1"/, 'a run has a copy link');

  await open(BASE + '?question=Q4');
  assert.equal(run('state.activeTab'), 'questions', 'an old question link still opens its card on the Questions tab');
  assert.equal(run('state.qFocus'), 'Q4');

  // --- unknown ids say so ---
  await open(BASE + '?tab=runs&model=gpt-6-luna&run=run-404');
  assert.match(el('run-outcomes-pane').innerHTML, /No such run: <code>run-404<\/code>/);
  await open(BASE + '?tab=theories&theory=TH-999');
  assert.match(el('theory-detail-pane').innerHTML, /No such theory: <code>TH-999<\/code>/);
  await open(BASE + '?tab=scorers&scorer=nope');
  assert.match(el('sc-page').innerHTML, /No such scorer: <code>nope<\/code>/);
  await open(BASE + '?tab=benchmarks&benchmark=nope');
  assert.match(el('benchmark-detail-pane').innerHTML, /No such benchmark: <code>nope<\/code>/);
  // Benchmark View's own unknown-id message is covered in benchmark_view_race.cjs; here: the id survives the load.
  await open(BASE + '?tab=benchmark&benchmark=nope');
  assert.equal(run('state.bvBenchmarkId'), 'nope');
  // A model the selector does not list is still shown, marked.
  const added = [];
  el('global-model-select').options = [{ value: 'gemini-4-hydrogen-medium' }];
  el('global-model-select').insertAdjacentHTML = (_w, html) => added.push(html);
  await open(BASE + '?tab=leaderboard&model=mystery-model');
  assert.equal(run('state.model'), 'mystery-model');
  assert.match(added.join(''), /mystery-model \(not in the model list\)/);

  // --- copy links on single entities ---
  run("state.model = 'gpt-6-luna'; state.bvBenchmarkId = 'promql'; state.bvTheoryFilter = ''; state.bvXAxis = 'tokens'; state.bvYScale = 'linear'; state.scorerOverrides = {}");
  assert.equal(ctx.entityLink(ctx.benchmarkViewRoute()), BASE + '?tab=benchmark&model=gpt-6-luna&benchmark=promql');
  assert.match(ctx.copyLinkButtonHtml('https://x.io/?a=1&b=2', 'theory'), /data-copy-link="https:\/\/x\.io\/\?a=1&amp;b=2" title="Copy a link to this theory">Copy link</);
  const appSrc = fs.readFileSync('ui/app.js', 'utf8');
  assert.match(appSrc, /copyLinkButtonHtml\(entityLink\(benchmarkViewRoute\(\)\), 'benchmark view'\)/, 'Benchmark View header has a copy link');
  assert.match(appSrc, /copyLinkButtonHtml\(entityLink\(\{ tab: 'theories', model: state\.model, theory: th\.theory_id \}\), 'theory'\)/, 'a theory card has a copy link');
  assert.match(appSrc, /copyLinkButtonHtml\(entityLink\(\{ tab: 'benchmarks', model: state\.model, benchmark: bench\.benchmark_id \}\), 'benchmark'\)/, 'a benchmark detail has a copy link');

  // The shell cache was bumped for this change.
  const cacheVersion = Number(/CACHE_NAME = 'theorycraft-v(\d+)'/.exec(fs.readFileSync('ui/sw.js', 'utf8'))?.[1]);
  assert.ok(cacheVersion >= 32, 'sw.js cache is v32 or later');
  console.log('url_state_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
