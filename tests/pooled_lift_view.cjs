// The Questions view renders the ledger's pooled logit lift: the meta lift, CI90, I², verdict, each study's lift
// and weight and the theory order come from GET /api/v1/questions/{id}/pooled-lift (the service function question_answer
// uses too); the viewer computes none of them. Run: node tests/pooled_lift_view.cjs (tests/pooled_lift_viewer.rs runs it
// under cargo test).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const elements = {};
const el = (id) => (elements[id] ||= { id, innerHTML: '', textContent: '', value: '', querySelector: () => null, classList: { add() {}, remove() {}, toggle() {} } });
const calls = [];
// A ranking the viewer could pool itself: if it still did, the lift would be about +1.39 logit, not the server's +0.43.
const ranking = { control_n: 3, control_values: [0.2, 0.25, 0.3], control_median: 0.25, rankings: [
  { theory_id: 'TH-1', treatment_values: [0.5, 0.55], treatment_median: 0.525, n_treatment: 2, verdict: 'SIGNIFICANT_GAIN' },
  { theory_id: 'TH-2', treatment_values: [0.6, 0.65], treatment_median: 0.625, n_treatment: 2, verdict: 'SIGNIFICANT_GAIN' },
] };
const lift = { question_id: 'Q1', lead: 'TH-2', theories: [
  { theory_id: 'TH-2', rank: 1, pooled: { k: 1, delta: 0.4321, se: 0.2, ci90: [0.1111, 0.7531], tau2: 0, i2_pct: 42.4, verdict: 'SIGNIFICANT_GAIN' },
    has_powered_study: true, sort_score: 0.4321, treatment_min: 0.6, treatment_max: 0.65, treatment_mid: 0.625,
    studies: [{ benchmark_id: 'bm-gap', model: 'gemini-4-hydrogen-medium', delta: 1.2345, variance: 0.05, n: 2, weight_pct: 63.2 }] },
  { theory_id: 'TH-1', rank: 2, pooled: { k: 1, delta: -0.25, se: 0.1, ci90: [-0.41, -0.09], tau2: 0, i2_pct: 0, verdict: 'SIGNIFICANT_HARM' },
    has_powered_study: true, sort_score: -0.25, treatment_min: 0.5, treatment_max: 0.55, treatment_mid: 0.525,
    studies: [{ benchmark_id: 'bm-gap', model: 'gemini-4-hydrogen-medium', delta: -0.25, variance: 0.01, n: 2, weight_pct: 100 }] },
] };
const ctx = vm.createContext({
  URL,
  URLSearchParams,
  location: { href: 'https://theorycraft.test/' },
  document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
  fetch: async (url, opts) => {
    calls.push(String(url));
    const json = (body, status = 200) => ({ ok: status < 400, status, json: async () => body });
    if (String(url).includes('/pooled-lift')) return json(lift);
    if (String(url).endsWith('/api/v1/benchmarks/bm-gap/score')) {
      const body = JSON.parse(opts.body);
      return body.model === 'gemini-4-hydrogen-medium' ? json(ranking) : json({ control_n: 0, control_values: [], rankings: [] });
    }
    return json({});
  },
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);

(async () => {
  assert.equal(typeof ctx.metaPoolLogitLift, 'undefined', 'the viewer no longer pools in JavaScript');
  ctx.__state = {
    benchmarks: [{ benchmark_id: 'bm-gap', version: 'v1', status: 'active', type: 'x', official_scorer: 'log_gap_score', scorers: [{ scorer_id: 'log_gap_score' }] }],
    theories: [{ theory_id: 'TH-1', name: 'first theory', status: 'testing' }, { theory_id: 'TH-2', name: 'second theory', status: 'testing' }],
    questions: [{ question_id: 'Q1', title: 'Lift', status: 'open', question: 'Which lifts?', benchmark_ids: ['bm-gap'], theory_ids: ['TH-1', 'TH-2'] }],
  };
  run('state.benchmarks = __state.benchmarks; state.theories = __state.theories; state.questions = __state.questions; state.lbCertifiedOnly = false');
  await ctx.renderQuestionsView();
  const html = el('questions-list').innerHTML;
  assert.ok(calls.some((u) => u === '/api/v1/questions/Q1/pooled-lift'), calls.join('\n'));

  // The server's order: TH-2 leads although the question lists TH-1 first.
  const rowAt = (tid) => html.indexOf('data-toggle-q-row="Q1::' + tid + '"');
  assert.ok(rowAt('TH-2') > 0 && rowAt('TH-1') > rowAt('TH-2'), 'TH-2 (rank 1) is rendered above TH-1');
  // The server's pooled lift, CI90 and I² (not the +1.39 the rankings would give).
  assert.match(html, /<strong>\+0\.43<\/strong> <span style="font-size:11px;">\[\+0\.11, \+0\.75\]<\/span>/);
  assert.match(html, /<strong>-0\.25<\/strong>/);
  assert.match(html, /I²=42%/);
  // Each study's logit lift and weight are the server's.
  assert.match(html, /\+1\.23 logit/);
  assert.match(html, />63%</);
  assert.ok(!/\+1\.39/.test(html), 'no figure computed in the browser');

  // The certified-only toggle asks the ledger for the certified pooling.
  calls.length = 0;
  run('state.lbCertifiedOnly = true');
  await ctx.renderQuestionsView();
  assert.ok(calls.includes('/api/v1/questions/Q1/pooled-lift?certified_only=true'), calls.join('\n'));

  // A question whose sole benchmark uses a data_dependent official scorer (e.g. theories_extracted) renders its
  // benchmark chip with normalized CONTROL progress (not 18500%), shows Opus 5.5 runs, and shows the server's lift.
  const q4Ctx = vm.createContext({
    URL,
    URLSearchParams,
    location: { href: 'https://theorycraft.test/' },
    document: { addEventListener() {}, getElementById: (id) => (q4Els[id] ||= { id, innerHTML: '', textContent: '', value: '', querySelector: () => null, classList: { add() {}, remove() {}, toggle() {} } }), querySelectorAll: () => [] },
    fetch: async (url, opts) => {
      const json = (body, status = 200) => ({ ok: status < 400, status, json: async () => body });
      if (String(url).includes('/pooled-lift')) {
        return json({
          question_id: 'Q4',
          scorer_id: 'theories_extracted',
          benchmark_order: [{ benchmark_id: 'theory-yield-q4', control_median_hardest: 0.0977 }],
          lead: 'TH-111',
          theories: [
            {
              theory_id: 'TH-111', rank: 1,
              pooled: { k: 1, delta: 0.65, se: 0.2, ci90: [0.32, 0.98], tau2: 0, i2_pct: 0, verdict: 'SIGNIFICANT_GAIN' },
              has_powered_study: true, sort_score: 0.65, treatment_min: 0.1278, treatment_max: 0.2102, treatment_mid: 0.169,
              studies: [{ benchmark_id: 'theory-yield-q4', model: 'claude-sonnet-5-5', delta: 0.65, variance: 0.04, n: 3, weight_pct: 100 }],
            },
            { theory_id: 'TH-117', rank: 2, pooled: null, has_powered_study: false, sort_score: -999, treatment_min: null, treatment_max: null, treatment_mid: -1, studies: [] },
          ],
        });
      }
      if (String(url).endsWith('/api/v1/benchmarks/theory-yield-q4/score')) {
        const body = JSON.parse(opts.body);
        if (body.model === 'claude-sonnet-5-5') {
          return json({ control_n: 3, control_values: [180, 185, 195], control_median: 185, rankings: [
            { theory_id: 'TH-111', treatment_values: [242, 350, 398], treatment_median: 350, n_treatment: 3, verdict: 'SIGNIFICANT_GAIN' },
          ] });
        }
        if (body.model === 'claude-opus-5-5') {
          return json({ control_n: 0, control_values: [], control_median: null, rankings: [
            { theory_id: 'TH-117', treatment_values: [1064, 1122, 1227], treatment_median: 1122, n_treatment: 3, verdict: 'NEEDS_RUNS' },
          ] });
        }
        return json({ control_n: 0, control_values: [], rankings: [] });
      }
      return json({});
    },
  });
  const q4Els = {};
  vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), q4Ctx);
  q4Ctx.__state = {
    benchmarks: [{ benchmark_id: 'theory-yield-q4', version: 'pool-v3', status: 'active', type: 'literature_discovery', official_scorer: 'theories_extracted', scorers: [{ scorer_id: 'theories_extracted' }] }],
    theories: [{ theory_id: 'TH-111', name: 'Snowball', status: 'testing' }, { theory_id: 'TH-117', name: 'Opus', status: 'testing' }],
    questions: [{ question_id: 'Q4', title: 'Lit Discovery', status: 'open', question: 'Lit?', benchmark_ids: ['theory-yield-q4'], theory_ids: ['TH-111', 'TH-117'] }],
  };
  vm.runInContext('state.benchmarks = __state.benchmarks; state.theories = __state.theories; state.questions = __state.questions; state.lbCertifiedOnly = false', q4Ctx);
  await q4Ctx.renderQuestionsView();
  const q4Html = q4Els['questions-list'].innerHTML;
  assert.match(q4Html, /CONTROL 10%/, 'chip tooltip uses normalized control progress, not 18500%');
  assert.ok(!/18500%/.test(q4Html), 'raw count is never multiplied by 100 as a percentage');
  assert.match(q4Html, /<strong>\+0\.65<\/strong>/, 'TH-111 pooled lift renders');
  assert.match(q4Html, /Opus 5\.5/, 'claude-opus-5-5 runs render in drill-down');
  assert.match(q4Html, /1\.1k|1122/, 'TH-117 raw median renders');

  // Question-scoped verdict & coverage: global theory.status ('accepted'/'rejected') must NOT leak into the Question view;
  // partial coverage and 0-run theories render NEEDS_RUNS + coverage chip.
  const q5Els = {};
  const q5Ctx = vm.createContext({
    URL,
    URLSearchParams,
    location: { href: 'https://theorycraft.test/' },
    document: { addEventListener() {}, getElementById: (id) => (q5Els[id] ||= { id, innerHTML: '', textContent: '', value: '', querySelector: () => null, classList: { add() {}, remove() {}, toggle() {} } }), querySelectorAll: () => [] },
    fetch: async (url, opts) => {
      const json = (body, status = 200) => ({ ok: status < 400, status, json: async () => body });
      if (String(url).includes('/pooled-lift')) {
        return json({
          question_id: 'Q5',
          scorer_id: 'log_gap_score',
          benchmark_order: [
            { benchmark_id: 'bm-1', control_median_hardest: 0.25 },
            { benchmark_id: 'bm-2', control_median_hardest: 0.35 },
          ],
          lead: 'TH-FULL',
          theories: [
            {
              theory_id: 'TH-FULL', rank: 1,
              pooled: { k: 2, delta: 0.9, se: 0.2, ci90: [0.57, 1.23], tau2: 0, i2_pct: 0, verdict: 'SIGNIFICANT_GAIN' },
              has_powered_study: true, coverage: { covered: 2, total: 2, full: true },
              sort_score: 0.9, treatment_min: 0.55, treatment_max: 0.7, treatment_mid: 0.625,
              studies: [
                { benchmark_id: 'bm-1', model: 'claude-sonnet-5-5', delta: 0.85, variance: 0.04, n: 3, weight_pct: 50 },
                { benchmark_id: 'bm-2', model: 'claude-sonnet-5-5', delta: 0.95, variance: 0.04, n: 3, weight_pct: 50 },
              ],
            },
            {
              theory_id: 'TH-PARTIAL', rank: 2,
              pooled: { k: 1, delta: 1.5, se: 0.2, ci90: [1.17, 1.83], tau2: 0, i2_pct: 0, verdict: 'NEEDS_RUNS' },
              has_powered_study: true, coverage: { covered: 1, total: 2, full: false },
              sort_score: -248.5, treatment_min: 0.8, treatment_max: 0.85, treatment_mid: 0.825,
              studies: [{ benchmark_id: 'bm-1', model: 'claude-sonnet-5-5', delta: 1.5, variance: 0.04, n: 3, weight_pct: 100 }],
            },
            {
              theory_id: 'TH-ZERO', rank: 3,
              pooled: null, has_powered_study: false, coverage: { covered: 0, total: 2, full: false },
              sort_score: -999, treatment_min: null, treatment_max: null, treatment_mid: -1,
              studies: [],
            },
          ],
        });
      }
      if (String(url).includes('/api/v1/benchmarks/bm-1/score')) {
        const body = JSON.parse(opts.body);
        if (body.model === 'claude-sonnet-5-5') {
          return json({ control_n: 3, control_values: [0.2, 0.25, 0.3], control_median: 0.25, rankings: [
            { theory_id: 'TH-FULL', treatment_values: [0.55, 0.6, 0.58], treatment_median: 0.58, n_treatment: 3, verdict: 'SIGNIFICANT_GAIN' },
            { theory_id: 'TH-PARTIAL', treatment_values: [0.8, 0.85, 0.82], treatment_median: 0.82, n_treatment: 3, verdict: 'SIGNIFICANT_GAIN' },
          ] });
        }
        return json({ control_n: 0, control_values: [], rankings: [] });
      }
      if (String(url).includes('/api/v1/benchmarks/bm-2/score')) {
        const body = JSON.parse(opts.body);
        if (body.model === 'claude-sonnet-5-5') {
          return json({ control_n: 3, control_values: [0.3, 0.35, 0.4], control_median: 0.35, rankings: [
            { theory_id: 'TH-FULL', treatment_values: [0.65, 0.7, 0.68], treatment_median: 0.68, n_treatment: 3, verdict: 'SIGNIFICANT_GAIN' },
          ] });
        }
        return json({ control_n: 0, control_values: [], rankings: [] });
      }
      return json({});
    },
  });
  vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), q5Ctx);
  q5Ctx.__state = {
    benchmarks: [
      { benchmark_id: 'bm-1', version: 'v1', status: 'active', type: 'x', official_scorer: 'log_gap_score', scorers: [{ scorer_id: 'log_gap_score' }] },
      { benchmark_id: 'bm-2', version: 'v1', status: 'active', type: 'x', official_scorer: 'log_gap_score', scorers: [{ scorer_id: 'log_gap_score' }] },
    ],
    theories: [
      { theory_id: 'TH-FULL', name: 'Full coverage', status: 'accepted' },
      { theory_id: 'TH-PARTIAL', name: 'Partial coverage', status: 'accepted' },
      { theory_id: 'TH-ZERO', name: 'No runs yet', status: 'accepted' },
    ],
    questions: [{ question_id: 'Q5', title: 'Coverage', status: 'open', question: 'Q5?', benchmark_ids: ['bm-1', 'bm-2'], theory_ids: ['TH-FULL', 'TH-PARTIAL', 'TH-ZERO'] }],
  };
  vm.runInContext('state.benchmarks = __state.benchmarks; state.theories = __state.theories; state.questions = __state.questions; state.lbCertifiedOnly = false', q5Ctx);
  await q5Ctx.renderQuestionsView();
  const q5Html = q5Els['questions-list'].innerHTML;
  assert.ok(!/status-accepted/.test(q5Html), 'global accepted status pill must never appear in the Question view');
  assert.match(q5Html, /1\/2 active benchmarks covered/, 'partial-coverage tooltip mentions covered/total');
  assert.match(q5Html, />1 \/ 2</, 'partial-coverage chip renders');
  assert.match(q5Html, /0\/2 active benchmarks covered/, 'zero-run tooltip mentions 0/total');
  assert.match(q5Html, />0 \/ 2</, 'zero-run coverage chip renders');
  console.log('pooled_lift_view: ok');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
