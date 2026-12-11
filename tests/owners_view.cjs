// Owners and submitters in the viewer: each question and benchmark shows its owner and each
// run its submitter, as a readable name with the user id on hover; a folded question card still shows its full text.
// Run: node tests/owners_view.cjs (tests/multi_user_names.rs runs it under cargo test).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const elements = {};
const el = (id) => (elements[id] ||= { id, innerHTML: '', textContent: '', querySelector: () => null, classList: { add() {}, remove() {} } });
const ctx = vm.createContext({
  document: { addEventListener() {}, getElementById: el, querySelectorAll: () => [] },
  fetch: async () => ({ ok: true, status: 200, json: async () => ({}) }),
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);
const LEGACY = 'user_01EXAMPLE00000000000000000';

(async () => {
  // A person: the name, the id on hover; the id when no name is recorded; nothing when nobody is on record.
  assert.equal(ctx.personHtml('user_kim', 'Kim Lee'), '<span class="person-chip" title="user_kim">Kim Lee</span>');
  assert.match(ctx.personHtml(LEGACY, LEGACY, 'owner'), new RegExp(`title="${LEGACY}"><span class="person-label">owner</span> ${LEGACY}<`));
  assert.match(ctx.personHtml(LEGACY, null), new RegExp(`>${LEGACY}</span>$`));
  assert.equal(ctx.personHtml(null, null), '');
  assert.match(ctx.personHtml('<x>', '<b>'), /title="&lt;x&gt;">&lt;b&gt;</);
  assert.equal(ctx.submitterTip({ submitted_by: 'user_kim', submitted_by_name: 'Kim' }), '\nSubmitted by: Kim (user_kim)');
  assert.equal(ctx.submitterTip({ submitted_by: 'user_kim', submitted_by_name: 'user_kim' }), '\nSubmitted by: user_kim');
  assert.equal(ctx.submitterTip({}), '');

  // Leaderboard: the benchmark's owner on the card, each row's submitters, reproductions by name.
  const bench = { benchmark_id: 'frontier-spec-ab', version: 'v1', status: 'active', type: 'x', official_scorer: 's', scorers: [],
    owner: 'user_ana', owner_name: 'Ana' };
  const ranking = { is_official_scorer: true, direction: 'higher', control_n: 2, control_values: [1, 2], control_median: 1.5,
    rankings: [{ rank: 1, theory_id: 'TH-1', name: 't', n_treatment: 2, treatment_median: 3, treatment_values: [3, 3],
      certified_runs: 1, reproduced_by: ['user_kim'], submitters: [{ id: 'user_ana', name: 'Ana' }, { id: 'user_kim', name: 'Kim' }],
      verdict: 'NOISE' }] };
  run('state.lbSigOnly = false');
  const card = ctx.buildLeaderboardCardHtml(bench, ranking, null, null, { showAll: true });
  assert.match(card, /<span class="person-chip" title="user_ana"><span class="person-label">owner<\/span> Ana<\/span>/);
  assert.match(card, /submitted by<\/span> <span class="person-chip" title="user_ana">Ana<\/span> <span class="person-chip" title="user_kim">Kim<\/span>/);
  assert.match(card, /reproduced by <span title="user_kim">Kim<\/span>/);
  assert.match(ctx.reproducedByHtml(['duane', 'kim']), /reproduced by duane, kim</, 'ids alone still render as before');

  // The questions view: the owner in the header and the question text under the title, folded or not.
  const q = { question_id: 'Q1', title: 'Requirement Representation', status: 'open', owner: LEGACY, owner_name: LEGACY,
    question: 'What is the best way to specify requirements so that an agent builds the right thing?', benchmark_ids: [], theory_ids: [] };
  const q2 = { ...q, question_id: 'Q2', title: 'Second', owner: 'user_kim', owner_name: 'Kim Lee', question: 'Does planning help?' };
  run('state.benchmarks = []; state.theories = []');
  ctx.__qs = [q, q2];
  run('state.questions = __qs; state.collapsedQuestions = new Set(["Q1"])');
  await ctx.renderQuestionsView();
  const html = el('questions-list').innerHTML;
  const cardOf = (id) => html.slice(html.indexOf(`data-question-card="${id}"`), html.indexOf('</article>', html.indexOf(`data-question-card="${id}"`)));
  const folded = cardOf('Q1');
  assert.match(folded, /^data-question-card="Q1"/);
  assert.ok(html.includes('bench-card question-collapsed" data-question-card="Q1"'), 'Q1 is folded');
  const textAt = folded.indexOf('<div class="question-text">What is the best way to specify requirements so that an agent builds the right thing?</div>');
  const bodyAt = folded.indexOf('<div class="question-body hidden">');
  assert.ok(textAt > 0, 'the folded card shows the full question text');
  assert.ok(bodyAt > textAt, 'the text sits above the folded (hidden) body, not inside it');
  assert.ok(folded.indexOf('Requirement Representation') < textAt, 'under the title');
  assert.match(folded, new RegExp(`<span class="person-chip" title="${LEGACY}"><span class="person-label">owner</span> ${LEGACY}</span>`));
  const open = cardOf('Q2');
  assert.ok(!open.includes('question-collapsed') && open.includes('<div class="question-body">'), 'Q2 is expanded');
  assert.ok(open.indexOf('<div class="question-text">Does planning help?</div>') < open.indexOf('<div class="question-body">'));
  assert.match(open, /title="user_kim"><span class="person-label">owner<\/span> Kim Lee</);
  console.log('owners_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
