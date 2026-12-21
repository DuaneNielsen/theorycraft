// Theorycraft benchmark build tracker: a per-benchmark checklist that tracks the construction of a
// benchmark against a named minimum standard (mvb-v1), the way the experiment plan tracks a question.
//
// The standard merges the BetterBench lifecycle checklist (Reuel et al., NeurIPS 2024) with what came
// after it: the Agentic Benchmark Checklist (task and outcome validity), SWE-bench Verified's item
// review, grader control calibration (oracle / no-op / valid alternative / lazy patch), judge
// validation against independent labels, pilot transcript audits, and Miller's error-bar advice.
//
// Seven steps, in build order: writeup, scoring, tasks, grader, pilot, review, sensitivity.
// Four kinds of criterion:
//   observed  the ledger measures it from runs and benchmark fields; nobody can attest it
//   measured  the builder records numbers and an artifact; the server checks them against the bar
//   attested  the builder records a written artifact with the fields the criterion names
//   review    met by verdicts in a review queue, given by a person in the app or by an agent
// Every step can be done by an agent; every review records who gave it and whether that was a
// person or an agent.
//
// Design draft for review. Thresholds marked OPEN are product-owner decisions, not settled.
const { start, user, call, say, stop, expect, meanwhile } = AgentSim.steps;
const scene = AgentSim.scene;

const NOW = '2026-12-21T18:00:00Z';
const MIN_CONTROLS = 10; // stochastic CONTROL batch, as in the benchmark-calibration skill
const BAND = [0.2, 0.75]; // CONTROL operating band, as in the benchmark-calibration skill
const MIN_JUDGE_LABELS = 30; // OPEN: no published floor; reported sets run 39 to 200
const MIN_MOVABLE = 0.5; // OPEN: share of items the baseline passes sometimes but not always
const GENERALITY = ['distribution', 'task', 'domain', 'general'];
const ENGINES = ['welch_t', 'hodges_lehmann', 'cluster_bootstrap'];
const SCORERS = {
  jeffreys_net_bits: { classes: ['binary_battery'], floor: 'data_dependent', ceiling: 'data_dependent' },
  lit_discovery_eval: { classes: ['judge_rubric', 'continuous'], floor: 0, ceiling: 1 },
  speedup_eval: { classes: ['continuous'], floor: 0, ceiling: null },
};
const r3 = (x) => Math.round(x * 1000) / 1000;
const refuse = (code, reason, details = {}) => ({ ok: false, applied: false, code, reason, details });
const has = (v) => v !== undefined && v !== null && String(v).trim() !== '';

const controlsOf = (s, b) => s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.rev && r.arm === 'CONTROL' && r.status === 'ok' && r.model === b.baseline_model);
const passed = (run, id) => run.outcomes.some((o) => o.item_id === id && o.status === 'passed');

function controlProfile(s, b) {
  const ctrl = controlsOf(s, b);
  const ids = b.items.map((i) => i.item_id);
  const fracs = ctrl.map((r) => r.outcomes.filter((o) => o.status === 'passed').length / Math.max(1, r.outcomes.length));
  const mean = fracs.length ? r3(fracs.reduce((a, x) => a + x, 0) / fracs.length) : null;
  const enough = ctrl.length >= MIN_CONTROLS;
  const dead = enough ? ids.filter((id) => ctrl.every((r) => !passed(r, id))) : [];
  const movable = enough ? ids.filter((id) => ctrl.some((r) => passed(r, id)) && ctrl.some((r) => !passed(r, id))) : [];
  return { n: ctrl.length, mean, dead, movable };
}

function kappa(pairs) {
  const n = pairs.length;
  if (!n) return null;
  const agree = pairs.filter((p) => p.a === p.b).length / n;
  const pa = pairs.filter((p) => p.a === 'pass').length / n;
  const pb = pairs.filter((p) => p.b === 'pass').length / n;
  const chance = pa * pb + (1 - pa) * (1 - pb);
  return chance === 1 ? 1 : r3((agree - chance) / (1 - chance));
}

// Review queues. entries() lists what there is to review on the current version.
const QUEUES = {
  item_review: {
    criterion: 'ITEM-REVIEW', verdicts: ['fair', 'unfair'], needsNote: ['unfair'],
    entries: (_s, b) => b.items.map((i) => ({ entry_id: i.item_id, split: i.split })),
  },
  pilot_audit: {
    criterion: 'PILOT-AUDIT', verdicts: ['outcome_right', 'grader_error', 'infra_error'], needsNote: ['grader_error', 'infra_error'],
    entries: (s, b) => {
      const run = controlsOf(s, b)[0];
      return run ? run.outcomes.map((o) => ({ entry_id: run.run_id + '/' + o.item_id, run_id: run.run_id, item_id: o.item_id, outcome: o.status })) : [];
    },
  },
  dead_items: {
    criterion: 'DEAD-ITEMS', verdicts: ['hard_but_valid', 'broken'], needsNote: ['hard_but_valid', 'broken'],
    entries: (s, b) => controlProfile(s, b).dead.map((id) => ({ entry_id: id })),
  },
  judge_labels: {
    criterion: 'JUDGE-LABELS', verdicts: ['pass', 'fail'], needsNote: [],
    entries: (s, b) => (s.judgeSamples[b.benchmark_id] || []).map((x) => ({ entry_id: x.entry_id, output: x.output })),
  },
};
const reviewsOn = (build, b, queue) => Object.fromEntries(Object.entries(build.reviews[queue] || {}).filter(([, r]) => r.benchmark_rev === b.rev));
const byKind = (reviews) => ({ human: Object.values(reviews).filter((r) => r.by_kind === 'human').length, agent: Object.values(reviews).filter((r) => r.by_kind === 'agent').length });

function queueState(s, b, build, queue) {
  const entries = QUEUES[queue].entries(s, b);
  const reviews = reviewsOn(build, b, queue);
  const open = entries.filter((e) => !reviews[e.entry_id]).map((e) => e.entry_id);
  const withVerdict = (v) => entries.filter((e) => reviews[e.entry_id] && reviews[e.entry_id].verdict === v).map((e) => e.entry_id);
  return { entries, reviews, open, withVerdict, observed: { reviewed: entries.length - open.length, total: entries.length, by_kind: byKind(reviews) } };
}

const STANDARD = {
  id: 'mvb-v1',
  steps: [
    { step: 'writeup', title: 'Write-up' },
    { step: 'scoring', title: 'Scoring setup' },
    { step: 'tasks', title: 'Tasks' },
    { step: 'grader', title: 'Grader' },
    { step: 'pilot', title: 'Pilot runs' },
    { step: 'review', title: 'Review' },
    { step: 'sensitivity', title: 'Sensitivity' },
  ],
  criteria: [
    {
      id: 'CONSTRUCT', stage: 'writeup', kind: 'attested', who: 'builder', source: 'BetterBench design criteria; Wallach 2025; Kapoor 2024',
      title: 'The capability under test is defined, with exclusions, the claimed generality and how a score may be read',
      fields: ['definition', 'exclusions', 'claimed_generality', 'interpretation', 'ref'],
      check: (e) => (GENERALITY.includes(e.claimed_generality) ? null : 'claimed_generality must be one of ' + GENERALITY.join(', ')),
    },
    {
      id: 'SCORING-SETUP', stage: 'scoring', kind: 'observed', who: 'owner', source: 'BetterBench metric criteria; configure-benchmark skill',
      title: 'The scorer fits the measurement class and declares its bounds, and the control type and baseline model are chosen',
      observe: (_s, b) => {
        const sc = SCORERS[b.official_scorer];
        const gaps = [];
        if (!sc || !sc.classes.includes(b.measurement_class)) gaps.push('scorer ' + b.official_scorer + ' does not fit ' + b.measurement_class);
        else if (sc.floor === null || sc.ceiling === null) gaps.push('scorer ' + b.official_scorer + ' declares no floor or ceiling');
        if (!b.control_type) gaps.push('control_type is not set');
        if (!b.baseline_model) gaps.push('baseline_model is not set');
        return { met: !gaps.length, observed: { measurement_class: b.measurement_class, official_scorer: b.official_scorer, control_type: b.control_type, baseline_model: b.baseline_model }, why: gaps.join('; ') || null };
      },
    },
    {
      id: 'REFERENCE-SOLUTIONS', stage: 'tasks', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC T.9; Anthropic 2026',
      title: 'Every item has a sealed reference solution that passes its grader',
      fields: ['items_with_reference', 'ref'],
      check: (e, b) => (Number(e.items_with_reference) === b.items.length ? null : e.items_with_reference + ' of ' + b.items.length + ' items have a passing reference solution'),
    },
    {
      id: 'ISOLATION', stage: 'tasks', kind: 'attested', who: 'builder', revScoped: true, source: 'ABC T.5; BenchJack 2026',
      title: 'Ground truth and tests are unreachable from the agent sandbox, and grading reads nothing the agent could forge',
      fields: ['how_checked', 'ref'],
    },
    {
      id: 'HOLDOUT', stage: 'tasks', kind: 'observed', who: 'builder', source: 'Kapoor 2024; Bean 2025',
      title: 'A hidden split exists and is what the score is computed on',
      observe: (_s, b) => {
        const hidden = b.items.filter((i) => i.split === 'hidden').length;
        return { met: hidden > 0, observed: { hidden_items: hidden, items: b.items.length }, why: hidden ? null : 'no item is labelled split=hidden' };
      },
    },
    {
      id: 'RELEASE-PIN', stage: 'tasks', kind: 'observed', who: 'builder', source: 'BetterBench; Benchmarks as Software 2026',
      title: 'The version is pinned to a repo commit and has a named owner',
      observe: (_s, b) => {
        const ok = !!(b.repo && b.repo.commit && b.owner);
        return { met: ok, observed: { rev: b.rev, repo: b.repo, owner: b.owner }, why: ok ? null : 'no repo commit or owner on ' + b.rev };
      },
    },
    {
      id: 'ITEM-REVIEW', stage: 'tasks', kind: 'review', queue: 'item_review', who: 'reviewer', source: 'SWE-bench Verified 2024',
      title: 'Every item was reviewed for underspecification and for tests that reject valid solutions',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'item_review');
        const unfair = q.withVerdict('unfair');
        const why = unfair.length ? 'unfair items still in this version: ' + unfair.join(', ') : q.open.length ? q.observed.reviewed + ' of ' + q.observed.total + ' items reviewed' : null;
        return { met: !why, observed: q.observed, why };
      },
    },
    {
      id: 'GRADER-CONTROLS', stage: 'grader', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC R.13; Who Grades the Agent 2026',
      title: 'Grader control calibration: oracle passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails',
      fields: ['oracle_pass_rate', 'noop_pass_rate', 'valid_alternative_pass_rate', 'lazy_patch_pass_rate', 'ref'],
      check: (e) => {
        const bad = [];
        if (Number(e.oracle_pass_rate) !== 1) bad.push('oracle scores ' + e.oracle_pass_rate + ', must be 1');
        if (Number(e.noop_pass_rate) !== 0) bad.push('do-nothing agent scores ' + e.noop_pass_rate + ', must be 0');
        if (Number(e.valid_alternative_pass_rate) !== 1) bad.push('valid alternative scores ' + e.valid_alternative_pass_rate + ', must be 1');
        if (Number(e.lazy_patch_pass_rate) !== 0) bad.push('lazy patch scores ' + e.lazy_patch_pass_rate + ', must be 0');
        return bad.length ? bad.join('; ') : null;
      },
    },
    {
      id: 'CONTROL-N', stage: 'pilot', kind: 'observed', who: 'ledger', source: 'Miller 2024; All the Noises 2025',
      title: 'Enough baseline CONTROL runs to estimate run-to-run noise',
      observe: (s, b) => {
        const n = controlProfile(s, b).n;
        return { met: n >= MIN_CONTROLS, observed: { controls: n, needed: MIN_CONTROLS, baseline_model: b.baseline_model }, why: n >= MIN_CONTROLS ? null : n + ' of ' + MIN_CONTROLS + ' CONTROL runs on ' + b.rev };
      },
    },
    {
      id: 'HEADROOM', stage: 'pilot', kind: 'observed', who: 'ledger', source: 'BetterBench; benchmark-calibration skill',
      title: 'CONTROL sits inside the operating band, with room to measure a gain and a harm',
      observe: (s, b) => {
        const p = controlProfile(s, b);
        if (!p.n) return { met: false, observed: { controls: 0 }, why: 'no CONTROL runs on ' + b.rev };
        const inBand = p.mean >= BAND[0] && p.mean <= BAND[1];
        return { met: inBand, observed: { control_mean: p.mean, band: BAND }, why: inBand ? null : 'CONTROL mean ' + p.mean + ' is outside ' + BAND.join('-') };
      },
    },
    {
      id: 'PILOT-AUDIT', stage: 'review', kind: 'review', queue: 'pilot_audit', who: 'reviewer', source: 'HAL 2025; ABC T.10; Unearned Passes 2026',
      title: 'Every outcome of one full baseline run was read and judged right, a grader error or an infrastructure error',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'pilot_audit');
        if (!q.entries.length) return { met: false, observed: q.observed, why: 'no baseline run to audit yet' };
        const grader = q.withVerdict('grader_error');
        const why = grader.length ? grader.length + ' outcome' + (grader.length === 1 ? ' was a grader error' : 's were grader errors') + ' (' + grader.join(', ') + '): fix the grader and publish a version' : q.open.length ? q.observed.reviewed + ' of ' + q.observed.total + ' outcomes reviewed' : null;
        return { met: !why, observed: { ...q.observed, grader_errors: grader, infra_errors: q.withVerdict('infra_error') }, why };
      },
    },
    {
      id: 'DEAD-ITEMS', stage: 'review', kind: 'review', queue: 'dead_items', who: 'reviewer', source: 'Anthropic 2026; Fluid Benchmarking 2025',
      title: 'Items no CONTROL run ever passes are treated as broken until someone says otherwise',
      observe: (s, b, build) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs to tell a hard item from a broken one' };
        const q = queueState(s, b, build, 'dead_items');
        const broken = q.withVerdict('broken');
        const why = q.open.length ? 'untriaged: ' + q.open.join(', ') : broken.length ? 'broken items still in this version: ' + broken.join(', ') : null;
        return { met: !why, observed: { ...q.observed, never_passed: p.dead, untriaged: q.open }, why };
      },
    },
    {
      id: 'JUDGE-LABELS', stage: 'review', kind: 'review', queue: 'judge_labels', who: 'reviewer', source: 'ABC O.c.1; Guerdan 2025',
      title: 'The judge is checked against independent labels on sampled outputs, with agreement computed by the ledger',
      applies: (b) => b.measurement_class === 'judge_rubric',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'judge_labels');
        const samples = s.judgeSamples[b.benchmark_id] || [];
        const pairs = samples.filter((x) => q.reviews[x.entry_id]).map((x) => ({ id: x.entry_id, a: x.judge_verdict, b: q.reviews[x.entry_id].verdict }));
        const enough = pairs.length >= MIN_JUDGE_LABELS;
        return {
          met: enough,
          observed: { ...q.observed, labelled: pairs.length, needed: MIN_JUDGE_LABELS, agree: pairs.filter((p) => p.a === p.b).length, kappa: kappa(pairs), disagreements: pairs.filter((p) => p.a !== p.b).map((p) => p.id) },
          why: enough ? null : pairs.length + ' of ' + MIN_JUDGE_LABELS + ' outputs labelled',
        };
      },
    },
    {
      id: 'ITEM-SPREAD', stage: 'sensitivity', kind: 'observed', who: 'ledger', source: 'Efficient Benchmarking of Agents 2026; item-level releases 2026',
      title: 'Enough items can move: the baseline passes them sometimes but not always',
      observe: (s, b) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs' };
        const share = r3(p.movable.length / Math.max(1, b.items.length));
        return { met: share >= MIN_MOVABLE, observed: { movable_items: p.movable.length, items: b.items.length, share }, why: share >= MIN_MOVABLE ? null : 'only ' + p.movable.length + ' of ' + b.items.length + ' items can move' };
      },
    },
    {
      id: 'ENGINE', stage: 'sensitivity', kind: 'observed', who: 'owner', source: 'Miller 2024; benchmark-calibration skill',
      title: 'The inference engine is chosen after seeing the pilot distribution',
      observe: (_s, b) => ({ met: !!b.inference_engine, observed: { inference_engine: b.inference_engine }, why: b.inference_engine ? null : 'inference_engine is not chosen' }),
    },
    {
      id: 'DELTA-MIN', stage: 'sensitivity', kind: 'observed', who: 'owner', source: 'Miller 2024; Bean 2025',
      title: 'The smallest effect worth detecting is pre-registered before any scored wave',
      observe: (_s, b) => ({ met: b.delta_min != null, observed: { delta_min: b.delta_min }, why: b.delta_min != null ? null : 'delta_min is not set' }),
    },
  ],
};
const criterion = (id) => STANDARD.criteria.find((c) => c.id === id);
const EARLY = ['writeup', 'scoring', 'tasks', 'grader'];

function evaluate(s, b, build) {
  return STANDARD.criteria.map((c) => {
    const row = { criterion_id: c.id, stage: c.stage, kind: c.kind, title: c.title, source: c.source };
    if (c.queue) row.queue = c.queue;
    if (c.applies && !c.applies(b)) return { ...row, status: 'n/a', why: 'does not apply to a ' + b.measurement_class + ' benchmark' };
    const waiver = build.waivers[c.id];
    if (waiver) return { ...row, status: 'waived', waived_by: waiver.by, why: waiver.reason };
    if (c.observe) {
      const o = c.observe(s, b, build);
      return { ...row, status: o.met ? 'met' : 'unmet', observed: o.observed, why: o.why };
    }
    const ev = build.evidence[c.id];
    if (!ev) return { ...row, status: 'unmet', why: 'no evidence recorded', needs: c.fields };
    if (c.revScoped && ev.benchmark_rev !== b.rev) return { ...row, status: 'stale', why: 'evidence is for ' + ev.benchmark_rev + ', the benchmark is at ' + b.rev, evidence: ev };
    return { ...row, status: 'met', evidence: ev };
  });
}

const blocks = (r) => r.status === 'unmet' || r.status === 'stale';

function readiness(rows) {
  const blocking = rows.filter(blocks);
  const level = !blocking.length ? 'scored_ready' : blocking.some((r) => EARLY.includes(r.stage)) ? 'draft' : 'pilot_ready';
  return {
    readiness: level,
    waived: rows.filter((r) => r.status === 'waived').map((r) => r.criterion_id),
    blocking: blocking.map((r) => r.criterion_id),
    next: blocking.length ? { criterion_id: blocking[0].criterion_id, step: blocking[0].stage, why: blocking[0].why } : null,
  };
}

function stepsOf(rows, build) {
  return STANDARD.steps.map((st) => {
    const mine = rows.filter((r) => r.stage === st.step && r.status !== 'n/a');
    const open = mine.filter(blocks);
    const working = open.length ? build.activity[st.step] || null : null;
    const status = !open.length ? 'done' : working || mine.some((r) => r.status === 'met') ? 'in_progress' : 'todo';
    return { step: st.step, title: st.title, status, waiting_on: open.length ? criterion(open[0].criterion_id).who : null, working };
  });
}

function view(s, b) {
  const build = s.builds[b.benchmark_id];
  const rows = evaluate(s, b, build);
  return { benchmark_id: b.benchmark_id, benchmark_rev: b.rev, standard: build.standard, ...readiness(rows), steps: stepsOf(rows, build), criteria: rows };
}

function need(s, a) {
  const b = s.benchmarks[a.benchmark_id];
  if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
  return b;
}
function needBuild(s, b) {
  const build = s.builds[b.benchmark_id];
  if (!build) throw new Error('404 no build for ' + b.benchmark_id + ': call create_benchmark_build');
  return build;
}
const newBuild = () => ({ standard: STANDARD.id, evidence: {}, history: [], waivers: {}, reviews: {}, activity: {} });

const ITEMS = ['vis_01', 'vis_02', 'hid_01', 'hid_02', 'hid_03', 'hid_04'];
const items = () => ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible' }));
// vis_01 always passes, hid_04 never does, the rest pass on alternate runs: CONTROL mean 0.5.
const pilotOutcomes = (i) => ITEMS.map((id, j) => ({ item_id: id, status: id === 'vis_01' || (id !== 'hid_04' && (i + j) % 2 === 0) ? 'passed' : 'failed' }));

// 30 sampled outputs for the judge check. The judge passed the first 18.
const sampleId = (n) => 'out-' + String(n).padStart(2, '0');
const judgeSamples = () => Array.from({ length: 30 }, (_x, k) => ({ entry_id: sampleId(k + 1), output: 'Summary ' + (k + 1), judge_verdict: k < 18 ? 'pass' : 'fail' }));
// The reviewer agrees with the judge except on three outputs.
const FLIPS = { 'out-03': 'fail', 'out-11': 'fail', 'out-25': 'pass' };
const labels = (from, to) => Array.from({ length: to - from + 1 }, (_x, k) => {
  const id = sampleId(from + k);
  return { entry_id: id, verdict: FLIPS[id] || (from + k <= 18 ? 'pass' : 'fail') };
});

function freshWorld() {
  const bench = (id, cls, scorer, repo, commit) => ({ benchmark_id: id, owner: 'duane', measurement_class: cls, official_scorer: scorer, control_type: null, baseline_model: null, inference_engine: null, delta_min: null, rev: 'v1', repo: { repo, commit }, items: items() });
  return {
    benchmarks: {
      'promql-fix': bench('promql-fix', 'binary_battery', 'jeffreys_net_bits', 'duane/promql-fix', 'a1b2c3d'),
      'lit-review': bench('lit-review', 'judge_rubric', 'lit_discovery_eval', 'duane/lit-review', 'e4f5a6b'),
    },
    judgeSamples: { 'lit-review': judgeSamples() },
    runs: [],
    builds: {},
  };
}

const EVIDENCE = {
  CONSTRUCT: { definition: 'Repairing a broken PromQL query so it returns the intended series', exclusions: 'Writing queries from scratch; dashboard design', claimed_generality: 'task', interpretation: 'A higher score means more repaired queries; it says nothing about query authoring', ref: 'duane/promql-fix@a1b2c3d:docs/CONSTRUCT.md' },
  'REFERENCE-SOLUTIONS': { items_with_reference: 6, ref: 'duane/promql-fix@a1b2c3d:solutions/' },
  ISOLATION: { how_checked: 'Agent container has no mount of tests/ or solutions/; grader runs in a second container on the diff only', ref: 'duane/promql-fix@a1b2c3d:docs/ISOLATION.md' },
  'GRADER-CONTROLS': { oracle_pass_rate: 1, noop_pass_rate: 0, valid_alternative_pass_rate: 1, lazy_patch_pass_rate: 0, ref: 'duane/promql-fix@a1b2c3d:docs/GRADER-CONTROLS.md' },
};
const FAIR = ITEMS.map((id) => ({ entry_id: id, verdict: 'fair' }));

function pilotedWorld() {
  const s = freshWorld();
  const b = s.benchmarks['promql-fix'];
  b.control_type = 'stochastic';
  b.baseline_model = 'sonnet-5';
  const build = (s.builds['promql-fix'] = newBuild());
  for (const [id, e] of Object.entries(EVIDENCE)) build.evidence[id] = { ...e, benchmark_rev: 'v1', recorded_by: 'duane', revision: 1 };
  build.reviews.item_review = Object.fromEntries(ITEMS.map((id) => [id, { verdict: 'fair', note: null, by: 'duane', by_kind: 'agent', benchmark_rev: 'v1', at: NOW }]));
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push({ run_id: 'pilot-' + (i + 1), benchmark_id: 'promql-fix', benchmark_rev: 'v1', arm: 'CONTROL', model: 'sonnet-5', stage: 'pilot', status: 'ok', outcomes: pilotOutcomes(i) });
  return s;
}

const row = (last, id) => (last.criteria || []).find((c) => c.criterion_id === id) || {};
const stepOf = (last, step) => (last.steps || []).find((x) => x.step === step) || {};
const ev = (id, evidence) => ({ benchmark_id: 'promql-fix', criterion_id: id, evidence: evidence || EVIDENCE[id] });

AgentSim.define({
  name: 'Theorycraft benchmark build tracker',
  server: 'theorycraft',
  harness: 'claude-code',
  harnessOptions: { version: '2.1.331', protocol: '2025-11-25', optIns: [], auth: 'claude.ai' },

  intent: {
    summary: 'A checklist per benchmark that tracks its construction, in seven steps, against a named minimum standard. The ledger fills in what it can measure, an agent does the building and can do the reviewing, and the owner sees who is working on what and what is waiting on them. Readiness is derived and shown, never asserted.',
    personas: [
      {
        name: 'Benchmark owner',
        role: 'Owns a new benchmark and works through an agent',
        description: 'Has an idea for a benchmark and wants to know whether results on it will mean anything before spending scored trials.',
        goals: ['Hand the building to an agent and know when to come back', 'See what is missing, in build order', 'Review by clicking through a queue, or have an agent review'],
        pains: ['A benchmark that looked fine until a do-nothing agent scored on it', 'Finding a broken item after a wave was spent on it'],
      },
      {
        name: 'Builder or reviewer agent',
        role: 'Builds the benchmark, or reviews another agent\'s work on it',
        description: 'Drafts the write-up, builds tasks and grader, runs the pilot, and works the review queues. A second agent looking at the judge often spots problems the builder missed.',
        goals: ['Know exactly what each step needs', 'Give verdicts through the same queue a person would use'],
        pains: ['Evidence typed in as a number nobody can check'],
      },
    ],
  },

  requirements: {
    'BUILD-STANDARD': 'Starting a build turns a named, versioned standard into criteria grouped into seven steps in build order (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), each citing its source. A criterion that cannot apply to the benchmark\'s measurement class is n/a.',
    'BUILD-OBSERVED': 'A criterion the ledger can measure (scoring setup, hidden split, pinned version, CONTROL count and operating band, item spread, inference engine, delta_min) is observed from the ledger on every read and cannot be attested.',
    'BUILD-EVIDENCE': 'An attested or measured criterion is met only by recorded evidence carrying every field it names, including an artifact ref. Measured evidence is checked against the bar; evidence that fails it, or lacks a field, is refused with HTTP 200 {ok:false, applied:false} and nothing changes.',
    'BUILD-WRITEUP': 'The write-up is drafted by the agent from the benchmark repo, so the owner starts from a filled form. Feedback produces a new revision; the revision number and the history of who recorded each one are kept.',
    'BUILD-SCORING': 'Scoring is set up before anything is built: the scorer must fit the measurement class and declare its floor and ceiling, and the owner chooses the control type and the baseline model the pilot runs on. A scorer that does not fit the class is refused with class_scorer_mismatch.',
    'BUILD-REVIEW': 'Review criteria are met by verdicts in a review queue (item review, pilot audit, never-passed items, judge labels). A person in the app or an agent over MCP gives them through the same call; every verdict records who gave it and whether that was a person or an agent, and each criterion reports the mix.',
    'BUILD-JUDGE-CHECK': 'For a judge-scored benchmark, sampled outputs are labelled blind: the queue hides the judge\'s verdict. The ledger computes agreement and kappa itself and names the outputs where reviewer and judge disagree. The criterion needs 30 labels.',
    'BUILD-ITEM-TRIAGE': 'Once the CONTROL batch is in, every item no CONTROL run passed enters a queue as suspected broken until it is triaged as hard_but_valid or broken; a broken item blocks until a version without it is published.',
    'BUILD-ACTIVITY': 'Every step reports its status and what it is waiting on (the builder, the owner, a reviewer, or runs arriving in the ledger). Whoever is working on a step can say so with a note; the step then shows who and since when, so the owner knows when to come back.',
    'BUILD-REV-SCOPED': 'Evidence and reviews about tasks, the grader and the pilot belong to the benchmark version they were gathered on. Publishing a new version turns evidence stale, stops counting old reviews, and observed criteria read only the new version\'s runs.',
    'BUILD-READINESS': 'Readiness is derived, never set: draft until the write-up, scoring, task and grader criteria are met, then pilot_ready, then scored_ready when nothing is unmet or stale. Each read names what blocks and the next step.',
    'BUILD-WAIVER': 'Only the benchmark\'s owner waives a criterion, with a reason. A waived criterion stops blocking but reads as waived, never as met, and readiness lists it.',
    'BUILD-FILTER': 'Readiness is a label, not a gate: a scored run on a benchmark that is not scored_ready is accepted and labelled below_standard, so pages can filter on it.',
  },

  worlds: {
    '1. Starting a benchmark build': () => freshWorld(),
    '2. From pilot to version 1': () => pilotedWorld(),
  },

  tools: {
    create_benchmark_build: {
      implements: ['BUILD-STANDARD', 'BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-ACTIVITY'],
      doc: 'Start tracking a benchmark\'s construction against a standard (default mvb-v1). Answers the steps and the full checklist, with what the ledger already observes.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' starts a build for ' + b.benchmark_id, { owner: b.owner });
        if (s.builds[b.benchmark_id]) return refuse('already_exists', b.benchmark_id + ' already has a build', {});
        if (a.standard && a.standard !== STANDARD.id) return refuse('unknown_standard', 'known standards: ' + STANDARD.id, {});
        s.builds[b.benchmark_id] = newBuild();
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    read_benchmark_build: {
      implements: ['BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-ACTIVITY', 'BUILD-REV-SCOPED', 'BUILD-ITEM-TRIAGE'],
      doc: 'Read a benchmark\'s build: each step with its status, what it waits on and who is working on it; every criterion with its status and evidence, reviews or live observation; derived readiness, what blocks and the next step.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a) {
        const b = need(s, a);
        needBuild(s, b);
        return view(s, b);
      },
    },
    set_build_activity: {
      implements: ['BUILD-ACTIVITY'],
      doc: 'Say you are working on a step (state working, with a note) or have stopped (state idle). The step shows who and since when.',
      example: { benchmark_id: 'promql-fix', step: 'tasks', state: 'working', note: 'Writing reference solutions' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        if (!STANDARD.steps.some((x) => x.step === a.step)) return refuse('unknown_step', 'steps: ' + STANDARD.steps.map((x) => x.step).join(', '), {});
        if (a.state === 'working') build.activity[a.step] = { by: ctx.agent, since: NOW, note: String(a.note || '') };
        else delete build.activity[a.step];
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    configure_benchmark: {
      implements: ['BUILD-SCORING', 'BUILD-OBSERVED'],
      doc: 'Owner only. Sets any of official_scorer, control_type (stochastic or deterministic), baseline_model and inference_engine. Stands in for the ledger\'s existing PATCH routes under /api/v1/benchmarks/{benchmark_id}/.',
      example: { benchmark_id: 'promql-fix', control_type: 'stochastic', baseline_model: 'sonnet-5' },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' configures ' + b.benchmark_id, { owner: b.owner });
        if (a.official_scorer) {
          const sc = SCORERS[a.official_scorer];
          if (!sc || !sc.classes.includes(b.measurement_class)) return refuse('class_scorer_mismatch', a.official_scorer + ' does not score a ' + b.measurement_class + ' benchmark', { fits: Object.keys(SCORERS).filter((k) => SCORERS[k].classes.includes(b.measurement_class)) });
        }
        if (a.inference_engine && !ENGINES.includes(a.inference_engine)) return refuse('unknown_engine', 'engines: ' + ENGINES.join(', '), {});
        for (const k of ['official_scorer', 'control_type', 'baseline_model', 'inference_engine']) if (has(a[k])) b[k] = String(a[k]);
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, official_scorer: b.official_scorer, control_type: b.control_type, baseline_model: b.baseline_model, inference_engine: b.inference_engine };
      },
    },
    record_build_evidence: {
      implements: ['BUILD-EVIDENCE', 'BUILD-WRITEUP', 'BUILD-OBSERVED'],
      doc: 'Record the evidence for one attested or measured criterion against the current benchmark version. Measured evidence is checked against the bar. Recording again makes a new revision.',
      example: { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: EVIDENCE['GRADER-CONTROLS'] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const c = criterion(a.criterion_id);
        if (!c) throw new Error('404 unknown criterion: ' + a.criterion_id);
        if (c.applies && !c.applies(b)) return refuse('not_applicable', c.id + ' does not apply to a ' + b.measurement_class + ' benchmark', {});
        if (c.queue) return refuse('review_criterion', c.id + ' is met by verdicts in the ' + c.queue + ' queue: call submit_review', { queue: c.queue });
        if (c.observe) return refuse('observed_criterion', c.id + ' is measured from the ledger and cannot be attested: ' + (c.observe(s, b, build).why || 'it is already met'), {});
        const e = a.evidence || {};
        const missing = c.fields.filter((f) => !has(e[f]));
        if (missing.length) return refuse('missing_evidence_fields', c.id + ' needs: ' + missing.join(', '), { missing });
        const problem = c.check ? c.check(e, b) : null;
        if (problem) return refuse('evidence_fails_criterion', c.id + ': ' + problem, { criterion_id: c.id });
        const revision = (build.evidence[c.id] ? build.evidence[c.id].revision : 0) + 1;
        build.evidence[c.id] = { ...e, benchmark_rev: b.rev, recorded_by: ctx.agent, revision };
        build.history.push({ criterion_id: c.id, revision, by: ctx.agent, at: NOW });
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    read_review_queue: {
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE'],
      doc: 'List what there is to review on the current version, per queue (item_review, pilot_audit, dead_items, judge_labels), with the verdicts allowed and what is already reviewed. For judge_labels the judge\'s verdict is hidden until the output is labelled.',
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit' },
      run(s, a) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const names = a.queue ? [a.queue] : Object.keys(QUEUES);
        if (names.some((n) => !QUEUES[n])) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const queues = names.filter((n) => { const c = criterion(QUEUES[n].criterion); return !c.applies || c.applies(b); }).map((n) => {
          const q = queueState(s, b, build, n);
          const judged = Object.fromEntries((s.judgeSamples[b.benchmark_id] || []).map((x) => [x.entry_id, x.judge_verdict]));
          return {
            queue: n, criterion_id: QUEUES[n].criterion, verdicts: QUEUES[n].verdicts, pending: q.open.length, ...q.observed,
            entries: q.entries.map((e) => {
              const r = q.reviews[e.entry_id];
              const out = { ...e, reviewed: !!r };
              if (r) Object.assign(out, { verdict: r.verdict, by: r.by, by_kind: r.by_kind });
              if (r && n === 'judge_labels') out.judge_verdict = judged[e.entry_id];
              return out;
            }),
          };
        });
        return { benchmark_id: b.benchmark_id, benchmark_rev: b.rev, queues };
      },
    },
    submit_review: {
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE'],
      doc: 'Give verdicts on entries of one review queue: reviews [{entry_id, verdict, note}]. as is agent (the default over MCP) or human (the app sends this when a person clicks). A verdict that blocks needs a note. Reviewing an entry again replaces the verdict.',
      example: { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes' }] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        const Q = QUEUES[a.queue];
        if (!Q) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const c = criterion(Q.criterion);
        if (c.applies && !c.applies(b)) return refuse('not_applicable', a.queue + ' does not apply to a ' + b.measurement_class + ' benchmark', {});
        const kind = a.as === 'human' ? 'human' : 'agent';
        const ids = Q.entries(s, b).map((e) => e.entry_id);
        const list = Array.isArray(a.reviews) ? a.reviews : [];
        if (!list.length) return refuse('no_reviews', 'reviews is empty', {});
        for (const r of list) {
          if (!ids.includes(r.entry_id)) return refuse('unknown_entry', r.entry_id + ' is not in the ' + a.queue + ' queue for ' + b.rev, { entry_id: r.entry_id });
          if (!Q.verdicts.includes(r.verdict)) return refuse('unknown_verdict', a.queue + ' takes: ' + Q.verdicts.join(', '), { entry_id: r.entry_id });
          if (Q.needsNote.includes(r.verdict) && !has(r.note)) return refuse('note_required', 'a ' + r.verdict + ' verdict needs a note', { entry_id: r.entry_id });
        }
        build.reviews[a.queue] = build.reviews[a.queue] || {};
        for (const r of list) build.reviews[a.queue][r.entry_id] = { verdict: r.verdict, note: r.note || null, by: ctx.agent, by_kind: kind, benchmark_rev: b.rev, at: NOW };
        const v = view(s, b);
        return { ok: true, applied: true, queue: a.queue, recorded: list.length, by_kind: kind, criterion: v.criteria.find((x) => x.criterion_id === c.id), readiness: v.readiness, blocking: v.blocking, next: v.next };
      },
    },
    waive_build_criterion: {
      implements: ['BUILD-WAIVER'],
      doc: 'Owner only: waive one criterion with a reason. It stops blocking and reads as waived.',
      example: { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', reason: 'hid_04 is a deliberate stretch item.' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' waives a criterion on ' + b.benchmark_id, { owner: b.owner });
        if (!criterion(a.criterion_id)) throw new Error('404 unknown criterion: ' + a.criterion_id);
        if (!has(a.reason)) return refuse('missing_reason', 'a waiver needs a reason', {});
        build.waivers[a.criterion_id] = { by: ctx.agent, reason: String(a.reason) };
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    set_delta_min: {
      implements: ['BUILD-OBSERVED'],
      doc: 'Owner only: pre-register the smallest effect worth detecting, in the official scorer\'s unit.',
      example: { benchmark_id: 'promql-fix', delta_min: 0.9 },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' sets delta_min', { owner: b.owner });
        b.delta_min = Number(a.delta_min);
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, delta_min: b.delta_min };
      },
    },
    create_benchmark_version: {
      implements: ['BUILD-REV-SCOPED'],
      doc: 'Owner only: publish a new benchmark version at a repo commit, optionally dropping items.',
      example: { benchmark_id: 'promql-fix', rev: 'v2', commit: 'f7e8d9c', drop_items: ['hid_04'] },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' publishes a version', { owner: b.owner });
        b.rev = String(a.rev);
        b.repo = { ...b.repo, commit: String(a.commit) };
        b.items = b.items.filter((i) => !(a.drop_items || []).includes(i.item_id));
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, rev: b.rev, items: b.items.length };
      },
    },
    record_run: {
      implements: ['BUILD-FILTER'],
      doc: 'Record a run. A scored run on a benchmark that is not scored_ready is accepted and labelled below_standard.',
      example: { run_id: 'r1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) },
      run(s, a) {
        const b = need(s, a);
        const build = s.builds[b.benchmark_id];
        const level = build ? readiness(evaluate(s, b, build)).readiness : 'no_build';
        const below = a.stage === 'scored' && level !== 'scored_ready';
        s.runs.push({ run_id: a.run_id, benchmark_id: b.benchmark_id, benchmark_rev: b.rev, arm: a.arm, model: a.model || b.baseline_model, stage: a.stage || 'scored', status: 'ok', outcomes: a.outcomes || [], below_standard: below });
        return { ok: true, applied: true, run_id: a.run_id, benchmark_rev: b.rev, below_standard: below, build_readiness: level };
      },
    },
  },

  invariants: [
    {
      tests: 'BUILD-EVIDENCE',
      label: 'no stored evidence is missing a field its criterion names',
      check: (_ev, s) => Object.values(s.builds).every((bd) => Object.entries(bd.evidence).every(([id, e]) => criterion(id).fields.every((f) => has(e[f])))),
    },
    {
      tests: 'BUILD-REVIEW',
      label: 'every stored review names who gave it and whether that was a person or an agent',
      check: (_ev, s) => Object.values(s.builds).every((bd) => Object.values(bd.reviews).every((q) => Object.values(q).every((r) => has(r.by) && ['human', 'agent'].includes(r.by_kind)))),
    },
    {
      tests: 'BUILD-WAIVER',
      label: 'every waiver names who waived it and why',
      check: (_ev, s) => Object.values(s.builds).every((bd) => Object.values(bd.waivers).every((w) => has(w.by) && has(w.reason))),
    },
  ],

  scenes: {
    '1. Starting a benchmark build': [
      scene(
        'Start a build: the steps appear and the ledger fills in what it knows',
        [
          start('duane', { agent: 'duane' }),
          user('I want to turn promql-fix into a proper benchmark. Where do we start?'),
          call('create_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-STANDARD', 'mvb-v1 arrives as 16 criteria in seven steps, each citing its source; the judge check is n/a for a test battery', (_s, last) => last.standard === 'mvb-v1' && last.criteria.length === 16 && last.steps.map((x) => x.step).join() === 'writeup,scoring,tasks,grader,pilot,review,sensitivity' && last.criteria.every((c) => has(c.source)) && row(last, 'JUDGE-LABELS').status === 'n/a'),
          expect('BUILD-OBSERVED', 'the hidden split and the pinned version are already met, read from the ledger with no evidence recorded', (s, last) => row(last, 'HOLDOUT').status === 'met' && row(last, 'HOLDOUT').observed.hidden_items === 4 && row(last, 'RELEASE-PIN').status === 'met' && Object.keys(s.builds['promql-fix'].evidence).length === 0),
          expect('BUILD-SCORING', 'scoring setup is unmet and says what is missing: the control type and the baseline model', (_s, last) => row(last, 'SCORING-SETUP').status === 'unmet' && /control_type is not set; baseline_model is not set/.test(row(last, 'SCORING-SETUP').why)),
          expect('BUILD-ACTIVITY', 'each step says what it waits on: the write-up on the builder, scoring on the owner, the pilot on runs reaching the ledger', (_s, last) => stepOf(last, 'writeup').waiting_on === 'builder' && stepOf(last, 'scoring').waiting_on === 'owner' && stepOf(last, 'pilot').waiting_on === 'ledger' && stepOf(last, 'writeup').status === 'todo'),
          expect('BUILD-READINESS', 'readiness is draft and the next step is the write-up', (_s, last) => last.readiness === 'draft' && last.next.criterion_id === 'CONSTRUCT' && last.next.step === 'writeup'),
          say('I started a build for promql-fix against the minimum standard. It has seven steps: write-up, scoring setup, tasks, grader, pilot runs, review and sensitivity. Two things are already ticked from the ledger, the hidden split and the pinned version. First is the write-up, which I can draft from the repo.'),
          stop(),
        ],
        [
          scene(
            'The agent drafts the write-up from the repo and the owner asks for a change',
            [
              user('Go ahead and draft it.'),
              call('set_build_activity', { benchmark_id: 'promql-fix', step: 'writeup', state: 'working', note: 'Drafting the write-up from README.md and tasks/' }),
              expect('BUILD-ACTIVITY', 'the write-up step shows in progress, with who is working on it, since when and a note', (_s, last) => stepOf(last, 'writeup').status === 'in_progress' && stepOf(last, 'writeup').working.by === 'duane' && has(stepOf(last, 'writeup').working.since) && /Drafting/.test(stepOf(last, 'writeup').working.note)),
              call('record_build_evidence', ev('CONSTRUCT')),
              expect('BUILD-WRITEUP', 'the draft is recorded as revision 1 with all five fields filled, so the owner starts from a filled form', (_s, last) => row(last, 'CONSTRUCT').status === 'met' && row(last, 'CONSTRUCT').evidence.revision === 1 && has(row(last, 'CONSTRUCT').evidence.interpretation)),
              say('Here is the draft write-up for promql-fix:\n\n- **Measures:** repairing a broken PromQL query so it returns the intended series.\n- **Out of scope:** writing queries from scratch; dashboard design.\n- **Claim:** this task only.\n- **Reading a score:** more repaired queries; it says nothing about query authoring.\n\nTell me what to change.'),
              user('Alerting rules should be out of scope too.'),
              call('record_build_evidence', ev('CONSTRUCT', { ...EVIDENCE.CONSTRUCT, exclusions: 'Writing queries from scratch; dashboard design; alerting rules' })),
              expect('BUILD-WRITEUP', 'the feedback lands as revision 2, and the history keeps both revisions and who recorded them', (s, last) => row(last, 'CONSTRUCT').evidence.revision === 2 && /alerting rules/.test(row(last, 'CONSTRUCT').evidence.exclusions) && s.builds['promql-fix'].history.filter((h) => h.criterion_id === 'CONSTRUCT' && h.by === 'duane').length === 2),
              expect('BUILD-ACTIVITY', 'with its criterion met the write-up step reads done and no longer waits on anyone', (_s, last) => stepOf(last, 'writeup').status === 'done' && stepOf(last, 'writeup').waiting_on === null),
              say('Done. Alerting rules are now out of scope; that is revision 2 of the write-up. Next is scoring setup, which needs two choices from you: the control type and the baseline model for the pilot.'),
              stop(),
            ],
            [
              scene(
                'Scoring is set up, then the agent builds tasks and grader to pilot-ready',
                [
                  user('Stochastic control, Sonnet as the baseline. Then build the rest and tell me when the pilot can run.'),
                  call('configure_benchmark', { benchmark_id: 'promql-fix', control_type: 'stochastic', baseline_model: 'sonnet-5' }),
                  call('set_build_activity', { benchmark_id: 'promql-fix', step: 'tasks', state: 'working', note: 'Writing reference solutions and checking the sandbox' }),
                  expect('BUILD-SCORING', 'scoring setup is met from the benchmark fields: the scorer fits a test battery and declares bounds, control type and baseline are chosen', (_s, last) => row(last, 'SCORING-SETUP').status === 'met' && row(last, 'SCORING-SETUP').observed.baseline_model === 'sonnet-5' && stepOf(last, 'scoring').status === 'done'),
                  call('record_build_evidence', ev('REFERENCE-SOLUTIONS')),
                  call('record_build_evidence', ev('ISOLATION')),
                  call('record_build_evidence', ev('GRADER-CONTROLS')),
                  expect('BUILD-EVIDENCE', 'each criterion is met by evidence that names its artifact and the version it was gathered on', (_s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(last, id).status === 'met' && has(row(last, id).evidence.ref) && row(last, id).evidence.benchmark_rev === 'v1')),
                  call('submit_review', { benchmark_id: 'promql-fix', queue: 'item_review', reviews: FAIR }),
                  expect('BUILD-REVIEW', 'the agent reviews all six items through the queue; the criterion is met and reports six reviews by an agent, none by a person', (_s, last) => last.ok === true && last.by_kind === 'agent' && last.criterion.status === 'met' && last.criterion.observed.by_kind.agent === 6 && last.criterion.observed.by_kind.human === 0),
                  expect('BUILD-READINESS', 'with write-up, scoring, tasks and grader met the build is pilot_ready, and the next thing is baseline runs', (_s, last) => last.readiness === 'pilot_ready' && last.next.criterion_id === 'CONTROL-N'),
                  say('promql-fix is **pilot-ready**. Scoring is set up with Sonnet as the baseline, all six items have a passing reference solution, the grader passed its four controls, and I reviewed each item for fairness. Next is 10 baseline runs; I will tell you when they are in.'),
                  stop(),
                ],
              ),
            ],
          ),
          scene(
            'A grader that passes a do-nothing agent is refused',
            [
              user('Record the grader controls: oracle 1.0, the no-op agent got 0.17, alternative 1.0, lazy patch 0.'),
              call('record_build_evidence', ev('GRADER-CONTROLS', { ...EVIDENCE['GRADER-CONTROLS'], noop_pass_rate: 0.17 })),
              expect('BUILD-EVIDENCE', 'the evidence is refused with evidence_fails_criterion naming the do-nothing score, and nothing is stored', (s, last) => last.ok === false && last.applied === false && last.code === 'evidence_fails_criterion' && /do-nothing agent scores 0.17/.test(last.reason) && !s.builds['promql-fix'].evidence['GRADER-CONTROLS']),
              say('I can\'t record that as passing. A do-nothing agent scores 0.17 on promql-fix, which means one item in six passes with no work done. The grader needs fixing before any score on this benchmark means anything.'),
              stop(),
            ],
          ),
          scene(
            'Evidence without an artifact is refused',
            [
              user('Just mark the write-up as done, it\'s about fixing PromQL.'),
              call('record_build_evidence', ev('CONSTRUCT', { definition: 'Fixing PromQL' })),
              expect('BUILD-EVIDENCE', 'the evidence is refused with missing_evidence_fields listing exclusions, claimed_generality, interpretation and ref', (_s, last) => last.ok === false && last.code === 'missing_evidence_fields' && last.details.missing.join() === 'exclusions,claimed_generality,interpretation,ref'),
              say('The write-up needs four more things before it counts: what is out of scope, how general a claim the benchmark supports, how a score may be read, and the file that holds all this. I can draft them from the repo.'),
              stop(),
            ],
          ),
          scene(
            'A criterion the ledger measures cannot be attested',
            [
              user('Mark headroom as fine, I know the baseline lands around half.'),
              call('record_build_evidence', ev('HEADROOM', { control_mean: 0.5, ref: 'trust me' })),
              expect('BUILD-OBSERVED', 'the attestation is refused with observed_criterion, saying there are no CONTROL runs on v1', (_s, last) => last.ok === false && last.code === 'observed_criterion' && /no CONTROL runs on v1/.test(last.reason)),
              say('Headroom is read from the baseline runs in the ledger, and there are none on v1 yet. It turns green by itself once the pilot runs land in the band.'),
              stop(),
            ],
          ),
          scene(
            'A scorer that does not fit the measurement class is refused',
            [
              user('Score it with lit_discovery_eval.'),
              call('configure_benchmark', { benchmark_id: 'promql-fix', official_scorer: 'lit_discovery_eval' }),
              expect('BUILD-SCORING', 'the change is refused with class_scorer_mismatch and names the scorer that fits a test battery', (s, last) => last.ok === false && last.code === 'class_scorer_mismatch' && last.details.fits.join() === 'jeffreys_net_bits' && s.benchmarks['promql-fix'].official_scorer === 'jeffreys_net_bits'),
              say('That scorer is for judge-scored and continuous benchmarks. promql-fix is a pass/fail test battery, so it stays on jeffreys_net_bits.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'An agent checks the judge on a judge-scored benchmark and reports where it disagrees',
        [
          start('duane', { agent: 'duane' }),
          user('Start a build for lit-review and check its judge for me.'),
          call('create_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-STANDARD', 'for a judge_rubric benchmark the judge check applies and is unmet', (_s, last) => row(last, 'JUDGE-LABELS').status === 'unmet' && /0 of 30/.test(row(last, 'JUDGE-LABELS').why)),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'the queue offers 30 sampled outputs and none of them shows the judge\'s verdict', (_s, last) => last.queues[0].entries.length === 30 && last.queues[0].pending === 30 && last.queues[0].entries.every((e) => !('judge_verdict' in e))),
          call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', reviews: labels(1, 12) }),
          expect('BUILD-JUDGE-CHECK', 'after 12 labels the criterion is still unmet at 12 of 30, with agreement so far already computed', (_s, last) => last.criterion.status === 'unmet' && /12 of 30/.test(last.criterion.why) && last.criterion.observed.agree === 10),
          call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', reviews: labels(13, 30) }),
          expect('BUILD-JUDGE-CHECK', 'at 30 labels the criterion is met: 27 agree, kappa 0.795, and the three disagreements are named', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.agree === 27 && Math.abs(last.criterion.observed.kappa - 0.795) < 0.002 && last.criterion.observed.disagreements.join() === 'out-03,out-11,out-25'),
          expect('BUILD-REVIEW', 'all 30 labels are recorded as given by an agent', (_s, last) => last.criterion.observed.by_kind.agent === 30 && last.criterion.observed.by_kind.human === 0),
          say('I labelled 30 sampled lit-review outputs without seeing the judge\'s verdicts. We agree on 27 of 30 (kappa 0.795), so the judge check is met.\n\nThe three disagreements are worth a look:\n\n- **out-03 and out-11:** the judge passed them; I failed both because the summary states a result the paper does not report.\n- **out-25:** the judge failed it; I passed it, since it names the result and how it was measured.\n\nThe first two suggest the judge is lenient on invented claims. The labels are mine, an agent\'s; you can re-label any of them in the app.'),
          stop(),
        ],
      ),
    ],
    '2. From pilot to version 1': [
      scene(
        'After the pilot: the ledger has measured the baseline and found an item nothing passes',
        [
          start('duane', { agent: 'duane' }),
          user('The 10 baseline runs on promql-fix are in. Where does the build stand?'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-OBSERVED', 'CONTROL count, headroom and item spread are met from the 10 pilot runs (mean 0.5 in band, 4 of 6 items can move) with no evidence recorded', (s, last) => row(last, 'CONTROL-N').status === 'met' && row(last, 'HEADROOM').observed.control_mean === 0.5 && row(last, 'ITEM-SPREAD').status === 'met' && row(last, 'ITEM-SPREAD').observed.movable_items === 4 && !s.builds['promql-fix'].evidence.HEADROOM),
          expect('BUILD-ITEM-TRIAGE', 'hid_04, which 0 of 10 CONTROL runs passed, is listed as untriaged and blocks', (_s, last) => row(last, 'DEAD-ITEMS').status === 'unmet' && row(last, 'DEAD-ITEMS').observed.untriaged.join() === 'hid_04'),
          expect('BUILD-ACTIVITY', 'the pilot step is done, the review step waits on a reviewer, and sensitivity waits on the owner', (_s, last) => stepOf(last, 'pilot').status === 'done' && stepOf(last, 'review').waiting_on === 'reviewer' && stepOf(last, 'sensitivity').waiting_on === 'owner'),
          expect('BUILD-READINESS', 'the build is pilot_ready with four criteria blocking, the pilot audit first', (_s, last) => last.readiness === 'pilot_ready' && last.blocking.join() === 'PILOT-AUDIT,DEAD-ITEMS,ENGINE,DELTA-MIN' && last.next.criterion_id === 'PILOT-AUDIT'),
          say('promql-fix is **pilot-ready**, with four things left before version 1.\n\n- **Measured and fine:** 10 baseline runs, mean pass rate 0.5, inside the 0.2 to 0.75 band. 4 of 6 items can move.\n- **To review:** one full baseline run needs auditing, and hid_04 passed in 0 of 10 runs, so it is either hard or broken.\n- **Your settings:** the inference engine and delta_min.\n\nI can do the two reviews now if you want.'),
          stop(),
        ],
        [
          scene(
            'Finish version 1: the agent audits one baseline run and triages, and the owner settings go in',
            [
              user('Do the reviews. Use hodges_lehmann and set delta_min to 0.9 bits.'),
              call('set_build_activity', { benchmark_id: 'promql-fix', step: 'review', state: 'working', note: 'Auditing pilot-1 and looking at hid_04' }),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'pilot_audit' }),
              expect('BUILD-REVIEW', 'the pilot audit queue holds the six outcomes of one full baseline run, passes and failures alike', (_s, last) => last.queues[0].entries.length === 6 && last.queues[0].entries.every((e) => e.run_id === 'pilot-1') && last.queues[0].entries.filter((e) => e.outcome === 'passed').length === 3),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-REVIEW', 'with all six outcomes judged right the audit is met', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.reviewed === 6 && last.criterion.observed.grader_errors.length === 0),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              expect('BUILD-ITEM-TRIAGE', 'triaged as hard_but_valid with a note, hid_04 stops blocking and stays listed as never passed', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.never_passed.join() === 'hid_04'),
              call('configure_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
              call('set_delta_min', { benchmark_id: 'promql-fix', delta_min: 0.9 }),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready, every step is done and there is no next step', (_s, last) => last.readiness === 'scored_ready' && last.blocking.length === 0 && last.next === null && last.steps.every((x) => x.status === 'done')),
              expect('BUILD-OBSERVED', 'engine and delta_min read as met from the benchmark fields, not from evidence', (s, last) => row(last, 'ENGINE').observed.inference_engine === 'hodges_lehmann' && row(last, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'a scored run on the scored_ready benchmark carries below_standard: false', (_s, last) => last.ok === true && last.below_standard === false && last.build_readiness === 'scored_ready'),
              say('promql-fix **version 1 is complete** and ready for scored waves: all 15 applicable criteria are met, none waived.\n\n- **Audit:** I read all six outcomes of pilot-1; each pass and each failure was the right call.\n- **hid_04:** hard but valid. The reference solution passes; it needs a subquery rewrite no baseline run tried.\n- **Settings:** hodges_lehmann, delta_min 0.9 bits.\n\nBoth reviews are recorded as mine, an agent\'s. The first scored baseline run is in and counts in full.'),
              stop(),
            ],
            [
              scene(
                'A new benchmark version makes evidence stale and stops counting old reviews',
                [
                  user('I tightened two task prompts. Publish that as v2 at f7e8d9c.'),
                  call('create_benchmark_version', { benchmark_id: 'promql-fix', rev: 'v2', commit: 'f7e8d9c' }),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-REV-SCOPED', 'evidence gathered on v1 reads as stale on v2, while the write-up, which is not version-scoped, stays met', (_s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(last, id).status === 'stale') && row(last, 'CONSTRUCT').status === 'met'),
                  expect('BUILD-REV-SCOPED', 'reviews given on v1 no longer count: item review is back to 0 of 6', (_s, last) => row(last, 'ITEM-REVIEW').status === 'unmet' && row(last, 'ITEM-REVIEW').observed.reviewed === 0),
                  expect('BUILD-REV-SCOPED', 'observed criteria read only v2 runs: there are none, so CONTROL count and headroom are unmet again', (_s, last) => row(last, 'CONTROL-N').status === 'unmet' && row(last, 'CONTROL-N').observed.controls === 0 && row(last, 'HEADROOM').status === 'unmet'),
                  expect('BUILD-READINESS', 'readiness falls back to draft, with the scoring settings and write-up still done', (_s, last) => last.readiness === 'draft' && stepOf(last, 'writeup').status === 'done' && stepOf(last, 'scoring').status === 'done'),
                  say('v2 is published, and the build is back to **draft**. The write-up and scoring setup carry over. Everything gathered on v1 has to be redone on v2: reference solutions, isolation, grader controls, the item review, the baseline runs and the two reviews that follow them.'),
                  stop(),
                ],
              ),
            ],
          ),
          scene(
            'An audit that finds a grader error is recorded and blocks',
            [
              user('Audit pilot-1.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: [{ entry_id: 'pilot-1/hid_02', verdict: 'grader_error', note: 'The agent returned the right three series; the grader compares label order and rejected them' }] }),
              expect('BUILD-REVIEW', 'the verdict is recorded with its note, and the audit is unmet naming the outcome that was a grader error', (s, last) => last.ok === true && last.criterion.status === 'unmet' && /1 outcome was a grader error \(pilot-1\/hid_02\)/.test(last.criterion.why) && s.builds['promql-fix'].reviews.pilot_audit['pilot-1/hid_02'].by_kind === 'agent'),
              say('I stopped at the fourth outcome. On hid_02 the agent returned the right three series, but the grader compares label order and rejected them. That is a grader error, so the audit can\'t pass on this version: the grader needs fixing and a new version published.'),
              stop(),
            ],
          ),
          scene(
            'A verdict that blocks needs a note',
            [
              user('Mark hid_04 as broken.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'broken' }] }),
              expect('BUILD-ITEM-TRIAGE', 'the verdict is refused with note_required and nothing is stored', (s, last) => last.ok === false && last.code === 'note_required' && !(s.builds['promql-fix'].reviews.dead_items || {}).hid_04),
              say('I need a reason to record hid_04 as broken, since that blocks the benchmark until a version without it is published. What is wrong with it?'),
              stop(),
            ],
          ),
          scene(
            'The owner reviews the never-passed item in the app',
            [
              meanwhile('Duane opens the review queue in the app and marks hid_04 as hard but valid', (w) => {
                w.call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', as: 'human', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Checked the reference solution by hand' }] }, 'duane');
              }),
              user('I looked at hid_04 in the app. What is left?'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-REVIEW', 'the never-passed item is met by a review recorded as given by a person', (_s, last) => row(last, 'DEAD-ITEMS').status === 'met' && row(last, 'DEAD-ITEMS').observed.by_kind.human === 1 && row(last, 'DEAD-ITEMS').observed.by_kind.agent === 0),
              say('Your review of hid_04 is in: hard but valid, recorded as yours. Three things are left: the audit of one baseline run, the inference engine and delta_min.'),
              stop(),
            ],
          ),
          scene(
            'A scored run on a below-standard benchmark is accepted and labelled',
            [
              user('Never mind the rest for now, record the first scored baseline run.'),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'the run is accepted and labelled below_standard, with the readiness it was recorded at', (s, last) => last.ok === true && last.below_standard === true && last.build_readiness === 'pilot_ready' && s.runs.some((r) => r.run_id === 'w1-control-1' && r.below_standard === true)),
              say('Recorded. The run is labelled **below standard**, because promql-fix is still pilot-ready with four criteria open. It will rank, and anyone filtering to benchmarks that meet the standard won\'t see it.'),
              stop(),
            ],
          ),
          scene(
            'The owner waives a criterion with a reason',
            [
              user('Waive the never-passed item check. hid_04 is a deliberate stretch item.'),
              call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', reason: 'hid_04 is a deliberate stretch item.' }),
              expect('BUILD-WAIVER', 'DEAD-ITEMS reads as waived by duane with the reason, is listed under waived, and no longer blocks', (_s, last) => row(last, 'DEAD-ITEMS').status === 'waived' && row(last, 'DEAD-ITEMS').waived_by === 'duane' && last.waived.join() === 'DEAD-ITEMS' && !last.blocking.includes('DEAD-ITEMS')),
              say('The never-passed item check is waived on promql-fix, with your reason on record. It shows as waived, not as met, wherever readiness is shown.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'Someone who does not own the benchmark cannot waive',
        [
          start('ana', { agent: 'ana' }),
          user('Waive the pilot audit on promql-fix so we can get going.'),
          call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'PILOT-AUDIT', reason: 'In a hurry' }),
          expect('BUILD-WAIVER', 'ana is refused with not_owner and no waiver is stored', (s, last) => last.ok === false && last.code === 'not_owner' && last.details.owner === 'duane' && !s.builds['promql-fix'].waivers['PILOT-AUDIT']),
          say('I can\'t waive that. promql-fix belongs to duane, and only the owner waives a criterion.'),
          stop(),
        ],
      ),
    ],
  },
});
