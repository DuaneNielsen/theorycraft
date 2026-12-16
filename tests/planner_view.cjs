// Compact PWA experiment plan tracker UI tests (stepper, run-target progress bars, open decisions).
// Run: testq node --test tests/planner_view.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const appJs = fs.readFileSync('ui/app.js', 'utf8');
const html = fs.readFileSync('ui/index.html', 'utf8');
const swJs = fs.readFileSync('ui/sw.js', 'utf8');
const css = fs.readFileSync('ui/styles.css', 'utf8');

const ctx = vm.createContext({
  document: { addEventListener() {}, getElementById: () => null, querySelectorAll: () => [] },
  fetch: async () => ({ ok: true, status: 200, json: async () => ({}) }),
});
vm.runInContext(appJs, ctx);

// 1. Service worker and index.html cache versions match (v51+).
const swVer = swJs.match(/const CACHE_NAME = 'theorycraft-v(\d+)';/);
assert.ok(swVer && Number(swVer[1]) >= 51, 'CACHE_NAME should be theorycraft-v51 or newer');
assert.match(html, new RegExp(`/styles\\.css\\?v=${swVer[1]}`));
assert.match(html, new RegExp(`/app\\.js\\?v=${swVer[1]}`));

// 2. Empty/null plan renders nothing.
assert.equal(ctx.questionPlanTrackerHtml(null), '');
assert.equal(ctx.questionPlanTrackerHtml({ nodes: [] }), '');

// 3. Full plan renders stepper, run-target progress bar, smoke gate pill, and open decision with recommended button.
const samplePlan = {
  question_id: 'Q5',
  playbook: 'standard-research-loop-v1',
  revision: 2,
  summary: { total_nodes: 3, done: 1 },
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

const out = ctx.questionPlanTrackerHtml(samplePlan);
assert.ok(out.includes('data-plan-tracker="Q5"'), 'tracker container');
assert.ok(out.includes('standard-research-loop-v1'), 'playbook badge');
assert.ok(out.includes('rev 2'), 'revision');
assert.ok(out.includes('1/3 steps done (33%)'), 'completion summary');
assert.ok(out.includes('plan-step-done') && out.includes('Q5-FRAME'), 'done step');
assert.ok(out.includes('plan-step-in-progress') && out.includes('Q5W1-BATCH'), 'in-progress step');
assert.ok(out.includes('plan-step-blocked') && out.includes('Q5W1-PILOT-GATE'), 'blocked step');
assert.ok(out.includes('TH-153') && out.includes('cr-planted-defects'), 'target arm & benchmark');
assert.ok(out.includes('4/6 (2 running)'), 'target count');
assert.ok(out.includes('width:67%'), 'progress bar width');
assert.ok(out.includes('smoke: passed'), 'smoke gate pill');
assert.ok(out.includes('Q5W1-APPROVE') && out.includes('Launch scored wave 1?'), 'open decision rendered');
assert.ok(out.includes('data-plan-answer-key="approve"') && out.includes('Approve ★'), 'recommended option highlighted');
assert.ok(!out.includes('Q5W0-OLD'), 'answered decisions omitted from open decisions block');

// 4. CSS defines tracker classes and app.js listens to plan.* SSE events.
assert.ok(css.includes('.plan-tracker') && css.includes('.plan-stepper') && css.includes('.plan-decision-btn'));
for (const ev of ['plan.updated', 'plan.target_reached', 'plan.alert', 'plan.decision_answered']) {
  assert.ok(appJs.includes(`'${ev}'`), `SSE listener includes ${ev}`);
}

console.log('planner_view ok');
