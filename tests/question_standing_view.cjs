// The Questions view shows where each theory stands, as the ledger says it (GET /api/v1/questions/{id}): the standing, how
// many of the question's benchmarks it was tested on and the next step, in the ledger's rank order. The browser judges
// nothing. Without that answer (an older ledger, a failed read) the row keeps its pooled verdict.
// Run: node tests/question_standing_view.cjs (tests/question_links_view.rs runs it under cargo test).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const NEXT = 'For rae, who owns Q-W: run TH-1 on promql, 3 more runs on m1, and record each with record_run { benchmark_id: "promql", outcomes: [...] }.';
const at = (rank, theory_id, standing, standing_reason, tested, untested_on, next_step = null) =>
  ({ rank, theory_id, name: theory_id, standing, standing_reason, coverage: { tested, of: 2, untested_on }, next_step });
const question = {
  question_id: 'Q-W',
  baselines: [{ benchmark_id: 'spec', model: 'm1' }, { benchmark_id: 'promql', model: 'm1' }],
  theories: [
    at(1, 'TH-1', 'Promising lead', 'Clear gain on spec; not yet run on promql.', 1, ['promql'], NEXT),
    at(2, 'TH-2', 'Mixed', 'Clear gain on spec; no clear effect on promql.', 2, []),
    at(3, 'TH-9', 'Harmful', 'Clear harm on <spec>; not yet run on promql.', 1, ['promql']),
  ],
};
// The pooled lift would put TH-2 first.
const lift = { question_id: 'Q-W', lead: 'TH-2', theories: ['TH-2', 'TH-1', 'TH-3'].map((theory_id, i) => ({ theory_id, rank: i + 1, pooled: null, studies: [] })) };

async function render(answer, certifiedOnly = false) {
  const elements = {};
  const calls = [];
  const el = (id) => (elements[id] ||= { id, innerHTML: '', textContent: '', value: '', querySelector: () => null, classList: { add() {}, remove() {}, toggle() {} } });
  const ctx = vm.createContext({
    URL,
    URLSearchParams,
    location: { href: 'https://theorycraft.test/' },
    document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
    fetch: async (url) => {
      calls.push(String(url));
      const json = (body, status = 200) => ({ ok: status < 400, status, json: async () => body });
      if (String(url).includes('/pooled-lift')) return json(lift);
      if (/\/questions\/Q-W(\?|$)/.test(url)) return answer ? json(answer) : json({ error: { message: 'no scorer' } }, 500);
      return json({});
    },
  });
  vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
  ctx.__state = {
    benchmarks: ['spec', 'promql'].map((benchmark_id) => ({ benchmark_id, status: 'active', official_scorer: 's', scorers: [{ scorer_id: 's' }] })),
    theories: ['TH-1', 'TH-2', 'TH-3'].map((theory_id) => ({ theory_id, name: theory_id })),
    questions: [{ question_id: 'Q-W', title: 'Wide', status: 'open', question: 'Wide?', benchmark_ids: ['spec', 'promql'], theory_ids: ['TH-3', 'TH-2', 'TH-1'] }],
  };
  vm.runInContext(`state.benchmarks = __state.benchmarks; state.theories = __state.theories; state.questions = __state.questions; state.lbCertifiedOnly = ${certifiedOnly}`, ctx);
  await ctx.renderQuestionsView();
  const html = elements['questions-list'].innerHTML;
  const cut = (attr, tid) => {
    const from = html.indexOf(`${attr}="Q-W::${tid}"`);
    assert.ok(from > 0, `${tid} has a row: ${html.slice(0, 400)}`);
    return html.slice(from, html.indexOf('</tr>', from));
  };
  return {
    html,
    calls,
    order: [...html.matchAll(/data-toggle-q-row="Q-W::(TH-\d)"/g)].map((m) => m[1]),
    row: (tid) => cut('data-toggle-q-row', tid),
    detail: (tid) => cut('data-q-detail', tid),
  };
}

(async () => {
  const v = await render(question);
  assert.ok(v.calls.includes('/api/v1/questions/Q-W'), v.calls.join('\n'));
  assert.deepEqual(v.order, ['TH-1', 'TH-2', 'TH-9', 'TH-3'], 'the ledger ranking; a theory it ranks shows though it is not linked; one with no run is last');
  assert.match(v.html, />Standing<\/span><\/th>/);
  assert.ok(!v.html.includes('Notable Result'));

  assert.match(v.row('TH-1'), /standing-promising" title="Clear gain on spec; not yet run on promql\.">Promising lead</);
  assert.match(v.row('TH-1'), /title="Not tested on: promql">Tested on 1 of 2</);
  assert.match(v.row('TH-1'), />Next: promql</);
  assert.match(v.detail('TH-1'), /<dt>Next step<\/dt><dd>For rae, who owns Q-W: run TH-1 on promql.*&quot;promql&quot;/, 'the whole next step, escaped');
  assert.match(v.detail('TH-1'), /<dt>Pooled verdict<\/dt>/);

  assert.match(v.row('TH-2'), /standing-mixed[^>]*>Mixed</);
  assert.match(v.row('TH-2'), /Tested on 2 of 2</);
  assert.ok(!v.row('TH-2').includes('Next:') && !v.detail('TH-2').includes('Next step'), 'nothing more to run');
  assert.match(v.row('TH-9'), /standing-harmful" title="Clear harm on &lt;spec&gt;/, 'the reason is escaped');

  assert.ok(!v.detail('TH-9').includes('Pooled verdict'), 'the pooled lift does not cover a theory that is not linked');

  assert.match(v.row('TH-3'), /standing-needs[^>]*>Needs runs</);
  assert.match(v.row('TH-3'), /Tested on 0 of 2</);
  assert.match(v.detail('TH-3'), /No runs on m1 on this question&#39;s benchmarks yet\./);

  const certified = await render(question, true);
  assert.ok(certified.calls.includes('/api/v1/questions/Q-W?certified_only=true'), certified.calls.join('\n'));

  for (const answer of [null, { question_id: 'Q-W', theory_ids: ['TH-1'] }]) {
    const old = await render(answer);
    assert.deepEqual(old.order, ['TH-2', 'TH-1', 'TH-3'], 'the pooled order');
    assert.match(old.html, /<th>Pooled Verdict<\/th>/);
    assert.ok(old.row('TH-1').includes('NEEDS_RUNS') && !old.html.includes('standing-pill'));
  }
  console.log('question_standing_view: ok');
})().catch((e) => { console.error(e); process.exit(1); });
