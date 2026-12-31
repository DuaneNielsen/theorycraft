// Experiment Plan link in Questions view + Planned Queue status bars, question/scope filters,
// and running-first sorting in the Runs panel.
// Run: testq node tests/planner_view.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const appJs = fs.readFileSync('ui/app.js', 'utf8');
const html = fs.readFileSync('ui/index.html', 'utf8');
const swJs = fs.readFileSync('ui/sw.js', 'utf8');
const css = fs.readFileSync('ui/styles.css', 'utf8');

const elements = {};
const classSet = () => {
  const s = new Set();
  return {
    add: (c) => s.add(c),
    remove: (c) => s.delete(c),
    contains: (c) => s.has(c),
    toggle: (c, on) => {
      const want = on === undefined ? !s.has(c) : Boolean(on);
      if (want) s.add(c);
      else s.delete(c);
      return want;
    },
  };
};
const el = (id) =>
  (elements[id] ||= {
    id,
    value: '',
    innerHTML: '',
    textContent: '',
    dataset: {},
    querySelector: () => null,
    querySelectorAll: () => [],
    classList: classSet(),
    setAttribute() {},
  });

const samplePlanQ5 = {
  question_id: 'Q5',
  playbook: 'standard-research-loop-v1',
  revision: 2,
  summary: { total_nodes: 3, by_status: { done: 1 } },
  nodes: [
    { node_id: 'Q5-FRAME', kind: 'custom', title: 'Frame Q5', status: 'done', ready: false, run_targets: [] },
    {
      node_id: 'Q5W1-BATCH',
      kind: 'scored_wave',
      title: 'Scored wave 1',
      status: 'in_progress',
      ready: false,
      run_targets: [
        {
          target_id: 'T1',
          arm: 'TH-153',
          benchmark_id: 'cr-planted-defects',
          target_n: 6,
          observed: { ok: 4, running: 2, failed: 0, remaining: 2 },
          gates: { smoke: 'passed', canary: 'not_required' },
        },
      ],
    },
    { node_id: 'Q5W1-PILOT-GATE', kind: 'pilot_gate', title: 'Pilot gate', status: 'blocked', ready: false, run_targets: [] },
  ],
  decisions: [
    {
      decision_id: 'Q5W1-APPROVE',
      node_id: 'Q5W1-PILOT-GATE',
      question_text: 'Launch scored wave 1?',
      status: 'open',
      recommended: 'approve',
      options: [
        { key: 'approve', label: 'Approve', text: 'Run 6/arm' },
        { key: 'hold', label: 'Hold', text: 'Recalibrate' },
      ],
    },
    {
      decision_id: 'Q5W0-OLD',
      node_id: 'Q5-FRAME',
      question_text: 'Already answered',
      status: 'answered',
      answer_key: 'yes',
      options: [],
    },
  ],
};

const sampleRuns = [
  { run_id: 'run-ok-newest', benchmark_id: 'cr-planted-defects', benchmark_rev: 'v1', arm: 'TH-153', status: 'ok', created_at: '2026-12-16T12:00:00Z' },
  { run_id: 'run-running-older', benchmark_id: 'cr-planted-defects', benchmark_rev: 'v1', arm: 'TH-153', status: 'running', created_at: '2026-12-16T10:00:00Z', tags: { question: 'Q5' } },
  { run_id: 'run-running-newer', benchmark_id: 'other-bench', benchmark_rev: 'v1', arm: 'TH-153', status: 'running', created_at: '2026-12-16T11:00:00Z', tags: { question: 'Q5' } },
  { run_id: 'run-other-q', benchmark_id: 'unrelated-bench', benchmark_rev: 'v1', arm: 'CONTROL', status: 'ok', created_at: '2026-12-16T13:00:00Z', tags: { question: 'Q9' } },
];

const ctx = vm.createContext({
  URL,
  URLSearchParams,
  location: { href: 'https://theorycraft.example.com/' },
  history: { pushState() {}, replaceState() {} },
  document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
  fetch: async (url) => {
    if (url.startsWith('/api/v1/questions/Q5/plan')) {
      return { ok: true, status: 200, json: async () => samplePlanQ5 };
    }
    if (url.startsWith('/api/v1/questions/')) {
      return { ok: false, status: 404, json: async () => ({}) };
    }
    if (url.startsWith('/api/v1/runs?')) {
      return { ok: true, status: 200, json: async () => ({ runs: sampleRuns, total: sampleRuns.length, next: null }) };
    }
    return { ok: true, status: 200, json: async () => ({}) };
  },
});
vm.runInContext(appJs, ctx);
const run = (code) => vm.runInContext(code, ctx);

(async () => {
  // 1. Service worker and index.html cache versions bumped to v52; Runs toolbar has new controls.
  assert.match(swJs, /const CACHE_NAME = 'theorycraft-v57';/);
  // The page of a topic its agent leaves as it is says so, and why; any other page says nothing about it.
  assert.equal(run('agentLeftHtml(null)'), '');
  const left = run(`agentLeftHtml({ reason: 'You said <b>later</b>.', at: '2026-12-31T19:00:00Z' })`);
  assert.ok(left.includes('Your agent leaves this as it is') && left.includes('You said &lt;b&gt;later&lt;/b&gt;.'), left);
  assert.match(html, /\/styles\.css\?v=52/);
  assert.match(html, /\/app\.js\?v=52/);
  assert.ok(html.includes('id="runs-question"'), 'Runs toolbar has question filter');
  assert.ok(html.includes('id="runs-scope"'), 'Runs toolbar has scope filter');
  assert.ok(html.includes('id="runs-planned-queue"'), 'Runs view has planned queue container');

  // 2. Questions view renders compact click-through link and does NOT render bulky .plan-tracker inline.
  assert.ok(!appJs.includes('data-plan-tracker='), 'Questions view no longer renders bulky .plan-tracker inline');
  const noPlanLink = ctx.questionPlanLinkHtml('Q5', null);
  assert.ok(noPlanLink.includes('href="?tab=runs&amp;question=Q5"'), 'no-plan link navigates to ?tab=runs&question=Q5');
  assert.ok(noPlanLink.includes('View Runs →'), 'no-plan link label');

  const withPlanLink = ctx.questionPlanLinkHtml('Q5', samplePlanQ5);
  assert.ok(withPlanLink.includes('data-open-question-runs="Q5"'), 'plan link click handler hook');
  assert.ok(withPlanLink.includes('Plan &amp; Runs · 2 running · 2 queued →'), 'plan link summary');
  assert.ok(withPlanLink.includes('1 decision'), 'open decision badge on link');

  const donePlanLink = ctx.questionPlanLinkHtml('Q5', {
    question_id: 'Q5',
    summary: { total_nodes: 3, by_status: { done: 3 } },
    nodes: [{ node_id: 'N1', status: 'done', run_targets: [] }],
    decisions: [],
  });
  assert.ok(donePlanLink.includes('Plan &amp; Runs · 3/3 steps →'), 'completed plan falls back to step count');

  // 3. Planned Queue in Runs view renders status bars, smoke gate pills, question chips, and open decisions.
  const allQueueHtml = ctx.runsPlannedQueueHtml([samplePlanQ5], { questionId: '', scope: 'all' });
  assert.ok(allQueueHtml.includes('data-runs-planned-queue'), 'planned queue container');
  assert.ok(allQueueHtml.includes('<span class="mini-chip">Q5</span>'), 'question chip shown when viewing All');
  assert.ok(allQueueHtml.includes('TH-153') && allQueueHtml.includes('cr-planted-defects'), 'target arm & benchmark');
  assert.ok(allQueueHtml.includes('4/6 (2 running, 2 remaining)'), 'target progress count');
  assert.ok(allQueueHtml.includes('width:67%'), 'ok progress bar width');
  assert.ok(allQueueHtml.includes('smoke: passed'), 'smoke gate pill');
  assert.ok(allQueueHtml.includes('Q5W1-APPROVE') && allQueueHtml.includes('Launch scored wave 1?'), 'open decision rendered');
  assert.ok(allQueueHtml.includes('data-plan-answer-key="approve"') && allQueueHtml.includes('Approve ★'), 'recommended option highlighted');
  assert.ok(!allQueueHtml.includes('Q5W0-OLD'), 'answered decisions omitted');

  // Completed scope hides planned queue completely.
  assert.equal(ctx.runsPlannedQueueHtml([samplePlanQ5], { questionId: 'Q5', scope: 'completed' }), '');

  // 4. Running-first sorting and question matching.
  const sorted = ctx.sortRunsForLedger(sampleRuns);
  assert.deepEqual(
    Array.from(sorted.map((r) => r.run_id)),
    ['run-running-newer', 'run-running-older', 'run-other-q', 'run-ok-newest'],
    'running runs sorted to top (newest first), then completed (newest first)'
  );

  const questions = [{ question_id: 'Q5', title: 'Code Review', benchmark_ids: ['cr-planted-defects'] }];
  assert.equal(ctx.runMatchesQuestion(sampleRuns[0], 'Q5', questions), true, 'matches by benchmark_ids without tags.question');
  assert.equal(ctx.runMatchesQuestion(sampleRuns[2], 'Q5', questions), true, 'matches by tags.question');
  assert.equal(ctx.runMatchesQuestion(sampleRuns[3], 'Q5', questions), false, 'excludes unrelated question');

  // 5. End-to-end ?tab=runs&question=Q5 route + renderRunsLedgerView().
  ctx.__qs = questions;
  run('state.questions = __qs');
  await ctx.applyRoute(ctx.routeFromUrl('https://theorycraft.example.com/?tab=runs&question=Q5'));
  assert.equal(run('state.activeTab'), 'runs');
  assert.equal(run('state.runsQuestionId'), 'Q5');
  assert.equal(el('runs-question').value, 'Q5');
  assert.ok(!el('runs-planned-queue').classList.contains('hidden'), 'planned queue visible in default all scope');
  assert.ok(el('runs-planned-queue').innerHTML.includes('TH-153'), 'planned queue shows Q5 target');

  const tableHtml = el('runs-table-wrap').innerHTML;
  assert.ok(!tableHtml.includes('run-other-q'), 'Q5 filter excludes unrelated runs');
  const idxRunNew = tableHtml.indexOf('run-running-newer');
  const idxRunOld = tableHtml.indexOf('run-running-older');
  const idxOk = tableHtml.indexOf('run-ok-newest');
  assert.ok(idxRunNew > 0 && idxRunOld > idxRunNew && idxOk > idxRunOld, 'running rows rendered ahead of completed rows');

  // Filtering to completed hides planned queue and hides running runs.
  run("state.runsScope = 'completed'");
  await ctx.renderRunsLedgerView();
  assert.ok(el('runs-planned-queue').classList.contains('hidden'), 'planned queue hidden in completed scope');
  assert.equal(el('runs-planned-queue').innerHTML, '');
  assert.ok(el('runs-table-wrap').innerHTML.includes('run-ok-newest'), 'completed run shown');
  assert.ok(!el('runs-table-wrap').innerHTML.includes('run-running-newer'), 'running run hidden in completed scope');

  // Filtering to planned shows planned queue and only running runs.
  run("state.runsScope = 'planned'");
  await ctx.renderRunsLedgerView();
  assert.ok(!el('runs-planned-queue').classList.contains('hidden'), 'planned queue visible in planned scope');
  assert.ok(el('runs-table-wrap').innerHTML.includes('run-running-newer'), 'running run shown in planned scope');
  assert.ok(!el('runs-table-wrap').innerHTML.includes('run-ok-newest'), 'completed run hidden in planned scope');

  // 5b. Answering a decision: a refusal comes back with HTTP 200 and ok: false, and is shown beside the buttons.
  let sent = null;
  const answerWith = async (status, body, { key = 'approve', typed = '' } = {}) => {
    const msg = { textContent: '' };
    const parts = { '[data-plan-decision-msg]': msg, '[data-plan-decision-note]': { value: typed } };
    const btn = {
      dataset: { planAnswerQ: 'Q5', planAnswerId: 'Q5W1-APPROVE', planAnswerKey: key },
      disabled: false,
      closest: () => ({ querySelector: (what) => parts[what] ?? null }),
    };
    const { fetch } = ctx;
    let posted = null;
    ctx.fetch = async (url, init) => {
      if (init?.method !== 'POST') return fetch(url, init);
      posted = { url, body: JSON.parse(init.body) };
      return { ok: status < 400, status, json: async () => body };
    };
    await ctx.answerPlanDecision(btn);
    ctx.fetch = fetch;
    assert.equal(posted.url, '/api/v1/questions/Q5/plan/decisions/Q5W1-APPROVE/answer');
    assert.equal(posted.body.answer_key, key);
    sent = posted.body;
    return { shown: msg.textContent, disabled: btn.disabled };
  };
  const refusal = { ok: false, applied: false, code: 'not_owner', reason: 'Q5 is owned by rae; only the owner answers its plan decisions' };
  assert.deepEqual(await answerWith(200, refusal), { shown: `not_owner: ${refusal.reason}`, disabled: false }, 'a refusal is shown and the button works again');
  assert.deepEqual(await answerWith(401, { error: { message: 'sign in first' } }), { shown: 'sign in first', disabled: false });
  assert.deepEqual(await answerWith(200, { ok: true, applied: true }), { shown: '', disabled: true }, 'an answer that was taken shows no message');
  // What is recorded is what the person chose, with their own note or none.
  for (const key of ['approve', 'hold', 'reject']) {
    await answerWith(200, { ok: true, applied: true }, { key, typed: '  ' });
    assert.deepEqual(sent, { answer_key: key }, `${key} without a note sends no note`);
  }
  await answerWith(200, { ok: true, applied: true }, { key: 'hold', typed: ' Smoke cost twice the estimate. ' });
  assert.deepEqual(sent, { answer_key: 'hold', answer_note: 'Smoke cost twice the estimate.' });
  // The card offers the note, and a note half typed survives the page drawing itself again.
  const card = () => ctx.runsPlannedQueueHtml([samplePlanQ5], { questionId: 'Q5' });
  assert.match(card(), /<input[^>]*data-plan-decision-note="Q5\/Q5W1-APPROVE"[^>]*placeholder="Add a note \(optional\)"[^>]*value=""/);
  ctx.keepPlanDecisionNote({ dataset: { planDecisionNote: 'Q5/Q5W1-APPROVE' }, value: 'Wait for "w1"' });
  assert.ok(card().includes('value="Wait for &quot;w1&quot;"'), 'the half-typed note is still in the field');
  await answerWith(200, { ok: true, applied: true });
  assert.ok(card().includes('value=""'), 'an answer that was taken clears the note');
  // Every write of the app goes through apiPost, which reads ok: false as a failure.
  assert.equal(appJs.match(/method: '(POST|PUT|PATCH|DELETE)'/g).length, 1, 'only apiPost sends a write');

  // 6. CSS defines queue & link classes and app.js listens to plan.* SSE events.
  assert.ok(css.includes('.q-plan-runs-link') && css.includes('.runs-plan-queue') && css.includes('.plan-decision-btn'));
  for (const ev of ['plan.updated', 'plan.target_reached', 'plan.alert', 'plan.decision_answered']) {
    assert.ok(appJs.includes(`'${ev}'`), `SSE listener includes ${ev}`);
  }

  console.log('planner_view ok');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
