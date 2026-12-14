// a link to one question card (?question=Q4) and a text filter over the question cards (?search=text).
// Opening ?question=<id> renders only that card with a way back to all questions; an unknown id says "No such
// question"; every card carries a copy-link button with the absolute URL; the filter matches the question text,
// title and id case-insensitively, counts "N of M questions" and is kept in the URL.
// Run: node tests/question_links_view.cjs (from the repo root).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const elements = {};
const classSet = () => {
  const s = new Set();
  return {
    add: (c) => s.add(c),
    remove: (c) => s.delete(c),
    contains: (c) => s.has(c),
    toggle: (c, on) => { const want = on === undefined ? !s.has(c) : Boolean(on); if (want) s.add(c); else s.delete(c); return want; },
  };
};
const el = (id) => (elements[id] ||= { id, value: '', innerHTML: '', textContent: '', querySelector: () => null, classList: classSet() });
let cards = [];
const history = { calls: [], pushState(_s, _t, url) { this.calls.push(['push', url]); ctx.location.href = url; },
  replaceState(_s, _t, url) { this.calls.push(['replace', url]); ctx.location.href = url; } };
const ctx = vm.createContext({
  URL,
  URLSearchParams,
  history,
  location: { href: 'https://theorycraft.example.com/' },
  document: {
    addEventListener() {},
    getElementById: el,
    querySelectorAll: (sel) => (sel === '#questions-list [data-question-card]' ? cards : []),
  },
  fetch: async () => ({ ok: true, status: 200, json: async () => ({}) }),
});
vm.runInContext(fs.readFileSync('ui/app.js', 'utf8'), ctx);
const run = (code) => vm.runInContext(code, ctx);

const Q = (id, title, question) => ({ question_id: id, title, status: 'open', question, benchmark_ids: [], theory_ids: [] });
const questions = [
  Q('Q1', 'Requirement Representation', 'What is the best way to specify requirements?'),
  Q('Q4', 'Planning', 'Does explicit PLANNING help an agent finish long tasks?'),
  Q('Q4s', 'Planning (small)', 'Does planning help small models?'),
  Q('Q7', 'Memory', 'Should <agents> keep notes & memories?'),
];
// The rendered cards, as the DOM would hold them, so the filter can hide them.
const cardsFrom = (html) => [...html.matchAll(/data-question-card="([^"]+)"/g)].map((m) => ({ dataset: { questionCard: m[1] }, classList: classSet() }));
const shownIds = () => cards.filter((c) => !c.classList.contains('hidden')).map((c) => c.dataset.questionCard);

(async () => {
  // --- URL helpers ---
  assert.deepEqual({ ...ctx.questionRouteFromUrl('https://x.io/?question=Q4') }, { question: 'Q4', search: '' });
  assert.deepEqual({ ...ctx.questionRouteFromUrl('https://x.io/?search=Plan%20ning') }, { question: '', search: 'Plan ning' });
  assert.deepEqual({ ...ctx.questionRouteFromUrl('https://x.io/') }, { question: '', search: '' });
  assert.equal(ctx.questionLink('Q4', 'https://theorycraft.example.com/?search=plan#x'), 'https://theorycraft.example.com/?question=Q4',
    'a card link is absolute, names only its question, and drops the filter and the hash');
  assert.equal(ctx.questionLink('Q 4&x', 'https://t.io/'), 'https://t.io/?question=Q+4%26x', 'ids are URL-encoded');
  assert.equal(ctx.questionsUrl({ search: 'a b' }, 'https://t.io/?question=Q1'), 'https://t.io/?search=a+b');
  assert.equal(ctx.questionsUrl({}, 'https://t.io/?question=Q1&search=z&other=1'), 'https://t.io/?other=1', 'other parameters survive');

  // --- the filter's match: id, title and question text, case-insensitive; blank matches all ---
  assert.ok(ctx.questionMatches(questions[1], 'planning'));
  assert.ok(ctx.questionMatches(questions[1], '  LONG TASKS '));
  assert.ok(ctx.questionMatches(questions[1], 'q4'), 'the id matches');
  assert.ok(ctx.questionMatches(questions[0], 'representation'), 'the title matches');
  assert.ok(!ctx.questionMatches(questions[0], 'planning'));
  assert.ok(ctx.questionMatches(questions[0], ''));
  assert.ok(ctx.questionMatches({ question_id: 'Q9' }, 'q9'), 'a question with no text or title still matches its id');
  assert.equal(ctx.questionsCountText(2, 4, 'plan'), '2 of 4 questions');
  assert.equal(ctx.questionsCountText(4, 4, ''), '4 questions');
  assert.equal(ctx.questionsCountText(1, 1, ''), '1 question');

  run('state.benchmarks = []; state.theories = []; state.collapsedQuestions = new Set(["Q4"])');
  ctx.__qs = questions;
  run('state.questions = __qs');

  // --- the full list: every card, each with a copy-link button and an id that links to the one-card view ---
  run("state.qFocus = ''; state.qSearch = ''");
  await ctx.renderQuestionsView();
  let html = el('questions-list').innerHTML;
  assert.deepEqual(cardsFrom(html).map((c) => c.dataset.questionCard), ['Q1', 'Q4', 'Q4s', 'Q7']);
  for (const q of questions) {
    assert.ok(html.includes(`data-copy-question-link="${q.question_id}"`), `${q.question_id} has a copy-link button`);
    assert.ok(html.includes(`href="?question=${q.question_id}" data-open-question="${q.question_id}"`), `${q.question_id} id links to its card`);
  }
  assert.ok(html.includes('bench-card question-collapsed" data-question-card="Q4"'), 'folds still apply in the full list');
  assert.match(el('questions-meta').innerHTML, /4 research questions/);
  assert.ok(!el('q-filters').classList.contains('hidden'), 'the filter bar shows on the full list');

  // --- the text filter: narrows as you type, counts, clears ---
  cards = cardsFrom(html);
  run("state.qSearch = 'PLANNING'");
  ctx.applyQuestionSearch();
  assert.deepEqual(shownIds(), ['Q4', 'Q4s']);
  assert.equal(el('q-f-count').textContent, '2 of 4 questions');
  assert.ok(el('q-f-none').classList.contains('hidden'));
  run("state.qSearch = 'q7'");
  ctx.applyQuestionSearch();
  assert.deepEqual(shownIds(), ['Q7']);
  run("state.qSearch = 'nothing like this'");
  ctx.applyQuestionSearch();
  assert.deepEqual(shownIds(), []);
  assert.equal(el('q-f-count').textContent, '0 of 4 questions');
  assert.ok(!el('q-f-none').classList.contains('hidden'), 'no match says so');
  run("state.qSearch = ''");
  ctx.applyQuestionSearch();
  assert.deepEqual(shownIds(), ['Q1', 'Q4', 'Q4s', 'Q7']);
  assert.equal(el('q-f-count').textContent, '4 questions');

  // A filtered view renders filtered (a shared ?search= link), with the box holding the text.
  run("state.qSearch = 'small'");
  await ctx.renderQuestionsView();
  cards = cardsFrom(el('questions-list').innerHTML);
  ctx.applyQuestionSearch();
  assert.deepEqual(shownIds(), ['Q4s']);
  assert.equal(el('q-f-text').value, 'small');

  // The filter is kept in the URL (replaced as you type, so Back is not one step per key).
  history.calls.length = 0;
  ctx.location.href = 'https://theorycraft.example.com/';
  run("state.activeTab = 'questions'; state.qFocus = ''; state.qSearch = 'long tasks'");
  ctx.syncQuestionsUrl();
  assert.deepEqual(history.calls, [['replace', 'https://theorycraft.example.com/?search=long+tasks']]);
  assert.deepEqual({ ...ctx.questionRouteFromUrl(ctx.location.href) }, { question: '', search: 'long tasks' }, 'a reload reads it back');

  // --- the benchmark chips sit below the fold, not in the header ---
  const chip = '<button type="button" class="mini-chip" data-open-benchmark-view="lossy-dna">lossy-dna ↗</button>';
  const head = ctx.questionCardHeadHtml(questions[1], { isCollapsed: true, nBenches: 1, bestHeaderHtml: '<span class="best-bar">BEST</span>' });
  assert.ok(!head.includes('data-open-benchmark-view'), 'the card header carries no benchmark chips');
  assert.ok(head.includes('1 benchmark</span>') && head.includes('best-bar') && head.includes('data-copy-question-link="Q4"'),
    'the header keeps the count, the BEST bar and Copy link');
  assert.equal(ctx.questionBenchmarksHtml(''), '', 'no chips, no label');
  const below = ctx.questionBenchmarksHtml(chip);
  assert.match(below, /<span class="q-benchmarks-label">Benchmarks<\/span>/);
  assert.ok(below.includes('data-open-benchmark-view="lossy-dna"'), 'the chip keeps its open-benchmark link');
  // Rendered: a question with an active benchmark puts the chip in the expandable body, after the question text.
  ctx.__bq = [{ ...questions[1], benchmark_ids: ['lossy-dna'] }];
  run("state.questions = __bq; state.benchmarks = [{ benchmark_id: 'lossy-dna', status: 'active', version: '1', type: 't' }]; state.qFocus = ''; state.qSearch = ''");
  await ctx.renderQuestionsView();
  const bhtml = el('questions-list').innerHTML;
  const headEnd = bhtml.indexOf('class="question-text"');
  const bodyAt = bhtml.indexOf('class="question-body');
  const chipAt = bhtml.indexOf('data-open-benchmark-view="lossy-dna"');
  assert.ok(headEnd > 0 && bodyAt > headEnd, 'the question text precedes the body');
  assert.ok(chipAt > bodyAt, 'the benchmark chip is inside the expandable body, not the header');
  assert.ok(bhtml.indexOf('q-benchmarks-label') > bodyAt && bhtml.indexOf('q-benchmarks-label') < bhtml.indexOf('<table'), 'labelled "Benchmarks", above the table');
  assert.ok(bhtml.slice(0, bodyAt).indexOf('data-open-benchmark-view') === -1, 'nothing before the body opens a benchmark');
  ctx.__qs2 = questions;
  run('state.questions = __qs2; state.benchmarks = []');

  // --- theory rows: the method title leads (id is the tooltip), then Paper / Code links; models fold into the row ---
  const links = ctx.theoryLinksHtml(
    { reference_url: 'https://arxiv.org/abs/2601.00001', reference_citation: 'Kim 2026' },
    { repo: 'forge/jdoe/research', commit: 'abc1234', url: 'http://forge:8929/jdoe/research/-/tree/abc1234' });
  assert.match(links, /href="https:\/\/arxiv.org\/abs\/2601.00001"[^>]*title="Kim 2026"[^>]*>Paper ↗<\/a>/);
  assert.match(links, /href="http:\/\/forge:8929\/jdoe\/research\/-\/tree\/abc1234"[^>]*title="forge\/jdoe\/research@abc1234"[^>]*>Code ↗<\/a>/);
  assert.equal(ctx.theoryLinksHtml({ reference_url: '' }, null), '', 'no paper and no code: no links, no placeholder');
  assert.equal(ctx.theoryLinksHtml({ reference_url: 'javascript:alert(1)' }, { url: '' }), '', 'only http(s) targets are linked');
  assert.ok(!ctx.theoryLinksHtml({ reference_url: 'https://p.io/x' }, null).includes('Code'), 'Code is omitted when there is no code');
  assert.ok(!ctx.theoryLinksHtml(null, { url: 'https://github.com/o/n/tree/c' }).includes('Paper'), 'Paper is omitted when there is no paper');
  // latest treatment run with a linkable code_ref per theory; controls kept apart
  const lc = ctx.latestCodeRefs([
    { theory_id: 'TH-1', arm: 'TH-1', created_at: '2026-12-01', code_ref: { repo: 'a/b', commit: 'old', url: 'https://github.com/a/b/tree/old' } },
    { theory_id: 'TH-1', arm: 'TH-1', created_at: '2026-12-05', code_ref: { repo: 'a/b', commit: 'new', url: 'https://github.com/a/b/tree/new' } },
    { theory_id: 'TH-1', arm: 'TH-1', created_at: '2026-12-09', code_ref: null },
    { theory_id: 'TH-2', arm: 'TH-2', created_at: '2026-12-09', code_ref: { repo: 'x/y', commit: 'c', url: null } },
    { theory_id: null, arm: 'CONTROL', created_at: '2026-12-03', code_ref: { repo: 'c/d', commit: 'k', url: 'https://github.com/c/d/tree/k' } },
  ]);
  assert.equal(lc.byTheory['TH-1'].commit, 'new', 'the newest run with code wins');
  assert.equal(lc.byTheory['TH-2'], undefined, 'a code_ref with no link target is skipped');
  assert.equal(lc.control.commit, 'k');
  // code in a monorepo: the run's code_ref carries its path, the Code link opens that folder at the commit
  const mono = ctx.latestCodeRefs([{ theory_id: 'TH-7', arm: 'TH-7', created_at: '2026-12-10', code_ref: { repo: 'DuaneNielsen/theorycraft-experiments',
    commit: 'abc1234', path: 'theories/TH-7', url: 'https://github.com/DuaneNielsen/theorycraft-experiments/tree/abc1234/theories/TH-7' } }]);
  assert.equal(mono.byTheory['TH-7'].path, 'theories/TH-7');
  const monoLinks = ctx.theoryLinksHtml(null, mono.byTheory['TH-7']);
  assert.match(monoLinks, /href="https:\/\/github.com\/DuaneNielsen\/theorycraft-experiments\/tree\/abc1234\/theories\/TH-7"[^>]*title="DuaneNielsen\/theorycraft-experiments@abc1234 theories\/TH-7"[^>]*>Code ↗<\/a>/);
  assert.equal(lc.byTheory['TH-1'].path, null, 'a run at the repo root has no path');
  const modelsRow = ctx.rowModelsHtml('TH-093', ['a', 'b'], (m) => '<i>' + m + '</i>');
  assert.match(modelsRow, /class="q-row-models"><span class="theory-id">TH-093<\/span><i>a<\/i><i>b<\/i>/);
  const codeInfo = { at: Date.now(), byTheory: { 'TH-093': { repo: 'o/n', commit: 'c0ffee', url: 'https://github.com/o/n/tree/c0ffee' } },
    control: { repo: 'o/ctrl', commit: 'beef', url: 'https://github.com/o/ctrl/tree/beef' } };
  ctx.__rc = codeInfo;
  ctx.__tq = [{ ...questions[1], theory_ids: ['TH-093', 'TH-094'] }];
  ctx.__th = [{ theory_id: 'TH-093', name: 'Typed Schema + Invariants TOML', status: 'testing', reference_url: 'https://arxiv.org/abs/1', reference_citation: 'A paper' },
    { theory_id: 'TH-094', name: 'Plain Prose', status: 'testing' }];
  run('state.questions = __tq; state.theories = __th; state.runCode = __rc; state.benchmarks = []; state.qFocus = ""; state.qSearch = ""; state.collapsedQuestions = new Set()');
  await ctx.renderQuestionsView();
  const thtml = el('questions-list').innerHTML;
  const row93 = thtml.slice(thtml.indexOf('data-toggle-q-row="Q4::TH-093"'), thtml.indexOf('data-q-detail="Q4::TH-093"'));
  const detail93 = thtml.slice(thtml.indexOf('data-q-detail="Q4::TH-093"'), thtml.indexOf('data-toggle-q-row="Q4::TH-094"'));
  assert.ok(row93.includes('>Typed Schema + Invariants TOML</span>'), 'the row leads with the method title');
  assert.ok(row93.includes('class="theory-id"') && />TH-093</.test(row93), 'the row shows the compact TH-093 id');
  assert.ok(row93.includes('title="TH-093 · open theory card'), 'the id is the title tooltip');
  assert.ok(row93.includes('data-open-theory-flyover="TH-093"') && row93.indexOf('data-open-theory-flyover') < row93.indexOf('Paper ↗'), 'the flyover link sits on the title, before the links');
  assert.ok(row93.indexOf('Paper ↗') < row93.indexOf('Code ↗') && row93.includes('title="A paper"') && row93.includes('title="o/n@c0ffee"'), 'Paper then Code');
  assert.ok(!row93.includes('q-row-models') && !row93.includes('mini-chip" style="font-size:10.5px'), 'no model chips under the name');
  assert.ok(detail93.includes('class="q-row-models"><span class="theory-id">TH-093</span>'), 'the id heads the expanded part');
  const row94 = thtml.slice(thtml.indexOf('data-toggle-q-row="Q4::TH-094"'), thtml.indexOf('data-q-detail="Q4::TH-094"'));
  assert.ok(!row94.includes('q-theory-links') && !row94.includes('Paper') && !row94.includes('Code ↗'), 'a theory with neither link shows no placeholder');
  const ctrlRow = thtml.slice(thtml.indexOf('[CONTROL]'), thtml.indexOf('[CONTROL]') + 700);
  assert.ok(ctrlRow.includes('Baseline') && ctrlRow.includes('Code ↗') && !ctrlRow.includes('Paper'), 'the CONTROL row shows Baseline and Code only');
  run('state.runCode = { at: Date.now(), byTheory: {}, control: null }');
  await ctx.renderQuestionsView();
  assert.ok(!/Code ↗/.test(el('questions-list').innerHTML), 'control runs without code: no Code link');
  ctx.__qs3 = questions;
  run('state.questions = __qs3; state.theories = []; state.runCode = null');

  // --- one card: ?question=Q4 renders only Q4 (expanded), a way back, no filter bar ---
  run("state.qFocus = 'Q4'; state.qSearch = ''");
  await ctx.renderQuestionsView();
  html = el('questions-list').innerHTML;
  assert.deepEqual(cardsFrom(html).map((c) => c.dataset.questionCard), ['Q4'], 'only the linked card, not Q4s');
  assert.ok(html.includes('Does explicit PLANNING help an agent finish long tasks?'));
  assert.ok(html.includes('<div class="question-body">'), 'a linked card opens expanded even if this browser folded it');
  assert.match(el('questions-meta').innerHTML, /Question Q4/);
  assert.match(el('questions-meta').innerHTML, /data-q-show-all[^>]*>← All questions</);
  assert.ok(el('q-filters').classList.contains('hidden'), 'the filter bar hides on a one-card view');

  // Case-insensitive id in a hand-typed link resolves to the real id.
  run("state.qFocus = 'q7'");
  await ctx.renderQuestionsView();
  html = el('questions-list').innerHTML;
  assert.deepEqual(cardsFrom(html).map((c) => c.dataset.questionCard), ['Q7']);
  assert.ok(html.includes('Should &lt;agents&gt; keep notes &amp; memories?'), 'question text stays escaped');
  assert.equal(run('state.qFocus'), 'Q7');

  // Opening a card pushes its URL (a real history step, so Back returns to the list), and back to all clears it.
  history.calls.length = 0;
  ctx.location.href = 'https://theorycraft.example.com/?search=plan';
  await ctx.openQuestion('Q4');
  assert.deepEqual(history.calls, [['push', 'https://theorycraft.example.com/?question=Q4']]);
  assert.deepEqual(cardsFrom(el('questions-list').innerHTML).map((c) => c.dataset.questionCard), ['Q4']);
  await ctx.openQuestion('');
  assert.equal(ctx.location.href, 'https://theorycraft.example.com/');
  assert.deepEqual(cardsFrom(el('questions-list').innerHTML).map((c) => c.dataset.questionCard), ['Q1', 'Q4', 'Q4s', 'Q7']);

  // --- unknown id: a clear message and the way back, no cards ---
  run("state.qFocus = 'Q99<x>'");
  await ctx.renderQuestionsView();
  html = el('questions-list').innerHTML;
  assert.equal(cardsFrom(html).length, 0);
  assert.match(html, /No such question: <code>Q99&lt;x&gt;<\/code>/);
  assert.match(html, /data-q-show-all[^>]*>Show all questions</);
  assert.match(el('questions-meta').innerHTML, /← All questions/);

  // An unknown id on a ledger with no questions still says no such question (not "no questions defined").
  ctx.__none = [];
  run("state.questions = __none; state.qFocus = 'Q4'");
  await ctx.renderQuestionsView();
  assert.match(el('questions-list').innerHTML, /No such question: <code>Q4<\/code>/);

  // Leaving the questions tab takes the question view out of the address bar; the URL names the new tab instead
  // (every tab has a URL now, see url_state_view.cjs).
  ctx.location.href = 'https://theorycraft.example.com/?question=Q4';
  run("state.activeTab = 'runs'");
  ctx.syncQuestionsUrl();
  assert.equal(ctx.location.href, 'https://theorycraft.example.com/?tab=runs&model=gemini-4-hydrogen-medium');

  // The page wires the filter bar above the cards, and the shell cache was bumped for this change.
  const page = fs.readFileSync('ui/index.html', 'utf8');
  assert.ok(page.indexOf('id="q-f-text"') > page.indexOf('id="questions-meta"') && page.indexOf('id="q-f-text"') < page.indexOf('id="questions-list"'),
    'the search box sits above the question cards');
  assert.match(page, /id="q-f-clear"/);
  assert.match(page, /id="q-f-count"/);
  const cacheVersion = Number(/CACHE_NAME = 'theorycraft-v(\d+)'/.exec(fs.readFileSync('ui/sw.js', 'utf8'))?.[1]);
  assert.ok(cacheVersion >= 30, 'sw.js cache is v30 or later');
  console.log('question_links_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
