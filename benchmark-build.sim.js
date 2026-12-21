// Theorycraft benchmark build tracker: a per-benchmark checklist that tracks the construction of a
// benchmark against a named minimum standard (mvb-v1), the way the experiment plan tracks a question.
//
// The standard merges the BetterBench lifecycle checklist (Reuel et al., NeurIPS 2024) with what came
// after it: the Agentic Benchmark Checklist (task and outcome validity), SWE-bench Verified's human
// item review, grader control calibration (oracle / no-op / valid alternative / lazy patch), judge
// validation against human labels, pilot transcript audits, and Miller's error-bar and power advice.
//
// Three kinds of criterion:
//   observed  the ledger measures it from runs and benchmark fields; nobody can attest it
//   measured  the builder records numbers and an artifact; the server checks them against the bar
//   attested  the builder records a written artifact with the fields the criterion names
//
// Design draft for review. Thresholds marked OPEN are product-owner decisions, not settled.
const { start, user, call, say, stop, expect } = AgentSim.steps;
const scene = AgentSim.scene;

const MIN_CONTROLS = 10; // stochastic CONTROL batch, as in the benchmark-calibration skill
const BAND = [0.2, 0.75]; // CONTROL operating band, as in the benchmark-calibration skill
const MAX_INVALID = 0.1; // share of pilot trajectories lost to infrastructure (Inspect Evals checklist)
const MIN_JUDGE_LABELS = 30; // OPEN: no published floor; reported sets run 39 to 200
const GENERALITY = ['distribution', 'task', 'domain', 'general'];
const r3 = (x) => Math.round(x * 1000) / 1000;
const refuse = (code, reason, details = {}) => ({ ok: false, applied: false, code, reason, details });
const has = (v) => v !== undefined && v !== null && String(v).trim() !== '';

const controlsOf = (s, b) => s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.rev && r.arm === 'CONTROL' && r.status === 'ok');
const passed = (run, id) => run.outcomes.some((o) => o.item_id === id && o.status === 'passed');

function controlProfile(s, b) {
  const ctrl = controlsOf(s, b);
  const fracs = ctrl.map((r) => r.outcomes.filter((o) => o.status === 'passed').length / Math.max(1, r.outcomes.length));
  const mean = fracs.length ? r3(fracs.reduce((a, x) => a + x, 0) / fracs.length) : null;
  const dead = ctrl.length >= MIN_CONTROLS ? b.items.map((i) => i.item_id).filter((id) => ctrl.every((r) => !passed(r, id))) : [];
  return { n: ctrl.length, mean, dead };
}

// The standard. stage order is the build order; pilot_ready needs design + tasks + grader.
const STANDARD = {
  id: 'mvb-v1',
  stages: ['design', 'tasks', 'grader', 'pilot', 'statistics', 'longevity', 'release'],
  criteria: [
    {
      id: 'CONSTRUCT', stage: 'design', kind: 'attested', source: 'BetterBench D1-D3; Wallach 2025; Kapoor 2024',
      title: 'The capability under test is defined, with exclusions, the claimed generality and how a score may be read',
      fields: ['definition', 'exclusions', 'claimed_generality', 'interpretation', 'ref'],
      check: (e) => (GENERALITY.includes(e.claimed_generality) ? null : 'claimed_generality must be one of ' + GENERALITY.join(', ')),
    },
    {
      id: 'REFERENCE-SOLUTIONS', stage: 'tasks', kind: 'measured', revScoped: true, source: 'ABC T.9; Anthropic 2026',
      title: 'Every item has a sealed reference solution that passes its grader',
      fields: ['items_with_reference', 'ref'],
      check: (e, b) => (Number(e.items_with_reference) === b.items.length ? null : e.items_with_reference + ' of ' + b.items.length + ' items have a passing reference solution'),
    },
    {
      id: 'TASK-REVIEW', stage: 'tasks', kind: 'measured', revScoped: true, source: 'SWE-bench Verified 2024',
      title: 'Every item was reviewed independently for underspecification and for tests that reject valid solutions',
      fields: ['reviewers_per_item', 'items_reviewed', 'items_dropped', 'ref'],
      check: (e, b) => (Number(e.reviewers_per_item) < 2 ? 'needs at least 2 independent reviewers per item' : Number(e.items_reviewed) !== b.items.length ? e.items_reviewed + ' of ' + b.items.length + ' items reviewed' : null),
    },
    {
      id: 'ISOLATION', stage: 'tasks', kind: 'attested', revScoped: true, source: 'ABC T.5; BenchJack 2026',
      title: 'Ground truth and tests are unreachable from the agent sandbox, and grading reads nothing the agent could forge',
      fields: ['how_checked', 'ref'],
    },
    {
      id: 'GRADER-CONTROLS', stage: 'grader', kind: 'measured', revScoped: true, source: 'ABC R.13; Who Grades the Agent 2026',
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
      id: 'JUDGE-VALIDATION', stage: 'grader', kind: 'measured', revScoped: true, source: 'ABC O.c.1; Guerdan 2025',
      title: 'The judge is validated against human-labelled trajectories, with n and chance-corrected agreement reported',
      applies: (b) => b.measurement_class === 'judge_rubric',
      fields: ['n_labelled', 'kappa', 'judge_prompt_rev', 'ref'],
      check: (e) => (Number(e.n_labelled) < MIN_JUDGE_LABELS ? 'n_labelled is ' + e.n_labelled + ', needs at least ' + MIN_JUDGE_LABELS : null),
    },
    {
      id: 'PILOT-AUDIT', stage: 'pilot', kind: 'measured', revScoped: true, source: 'HAL 2025; ABC T.10; Inspect Evals checklist',
      title: 'Pilot transcripts were read and each failure classified as agent, grader or infrastructure error',
      fields: ['trajectories_read', 'agent_error', 'grader_error', 'infra_error', 'ref'],
      check: (e) => {
        if (Number(e.grader_error) > 0) return e.grader_error + ' failures were grader errors: fix the grader, publish a version and audit again';
        const share = Number(e.infra_error) / Math.max(1, Number(e.trajectories_read));
        return share > MAX_INVALID ? 'infrastructure lost ' + r3(share) + ' of trajectories, the limit is ' + MAX_INVALID : null;
      },
    },
    {
      id: 'DEAD-ITEMS', stage: 'pilot', kind: 'observed', triage: true, source: 'Anthropic 2026; Fluid Benchmarking 2025',
      title: 'Items no CONTROL run ever passes are treated as broken until triaged',
      observe: (s, b, build) => {
        const p = controlProfile(s, b);
        if (p.n < MIN_CONTROLS) return { met: false, observed: { controls: p.n }, why: 'needs ' + MIN_CONTROLS + ' CONTROL runs to tell a hard item from a broken one' };
        const triaged = build.triage || {};
        const open = p.dead.filter((id) => !triaged[id]);
        const broken = p.dead.filter((id) => triaged[id] && triaged[id].verdict === 'broken');
        const why = open.length ? 'untriaged: ' + open.join(', ') : broken.length ? 'broken items still in this version: ' + broken.join(', ') : null;
        return { met: !why, observed: { never_passed: p.dead, untriaged: open }, why };
      },
    },
    {
      id: 'HEADROOM', stage: 'pilot', kind: 'observed', source: 'BetterBench D8; benchmark-calibration skill',
      title: 'CONTROL sits inside the operating band, with room to measure a gain and a harm',
      observe: (s, b) => {
        const p = controlProfile(s, b);
        if (!p.n) return { met: false, observed: { controls: 0 }, why: 'no CONTROL runs on ' + b.rev };
        const inBand = p.mean >= BAND[0] && p.mean <= BAND[1];
        return { met: inBand, observed: { control_mean: p.mean, band: BAND }, why: inBand ? null : 'CONTROL mean ' + p.mean + ' is outside ' + BAND.join('-') };
      },
    },
    {
      id: 'CONTROL-N', stage: 'statistics', kind: 'observed', source: 'Miller 2024; All the Noises 2025',
      title: 'Enough CONTROL runs to estimate run-to-run noise',
      observe: (s, b) => {
        const n = controlProfile(s, b).n;
        return { met: n >= MIN_CONTROLS, observed: { controls: n, needed: MIN_CONTROLS }, why: n >= MIN_CONTROLS ? null : n + ' of ' + MIN_CONTROLS + ' CONTROL runs' };
      },
    },
    {
      id: 'DELTA-MIN', stage: 'statistics', kind: 'observed', source: 'Miller 2024; Bean 2025',
      title: 'The smallest effect worth detecting is pre-registered before any scored wave',
      observe: (_s, b) => ({ met: b.delta_min != null, observed: { delta_min: b.delta_min }, why: b.delta_min != null ? null : 'delta_min is not set' }),
    },
    {
      id: 'HOLDOUT', stage: 'longevity', kind: 'observed', source: 'Kapoor 2024; Bean 2025',
      title: 'A hidden split exists and is what the score is computed on',
      observe: (_s, b) => {
        const hidden = b.items.filter((i) => i.split === 'hidden').length;
        return { met: hidden > 0, observed: { hidden_items: hidden, items: b.items.length }, why: hidden ? null : 'no item is labelled split=hidden' };
      },
    },
    {
      id: 'CANARY', stage: 'longevity', kind: 'attested', source: 'BetterBench I5; UK AISI standard',
      title: 'Benchmark data carries a canary string and is kept off crawlable surfaces',
      fields: ['canary', 'ref'],
    },
    {
      id: 'RETIREMENT', stage: 'longevity', kind: 'attested', source: 'When Benchmarks Plateau 2026',
      title: 'The conditions under which this benchmark is revised or retired are written down now',
      fields: ['criteria', 'ref'],
    },
    {
      id: 'RELEASE-PIN', stage: 'release', kind: 'observed', source: 'BetterBench I1, M3; Benchmarks as Software 2026',
      title: 'The version is pinned to a repo commit and has a named owner',
      observe: (_s, b) => {
        const ok = !!(b.repo && b.repo.commit && b.owner);
        return { met: ok, observed: { rev: b.rev, repo: b.repo, owner: b.owner }, why: ok ? null : 'no repo commit or owner on ' + b.rev };
      },
    },
  ],
};
const criterion = (id) => STANDARD.criteria.find((c) => c.id === id);

function evaluate(s, b, build) {
  return STANDARD.criteria.map((c) => {
    const row = { criterion_id: c.id, stage: c.stage, kind: c.kind, title: c.title, source: c.source };
    if (c.applies && !c.applies(b)) return { ...row, status: 'n/a', why: 'does not apply to a ' + b.measurement_class + ' benchmark' };
    const waiver = build.waivers[c.id];
    if (waiver) return { ...row, status: 'waived', waived_by: waiver.by, why: waiver.reason };
    if (c.kind === 'observed') {
      const o = c.observe(s, b, build);
      return { ...row, status: o.met ? 'met' : 'unmet', observed: o.observed, why: o.why };
    }
    const ev = build.evidence[c.id];
    if (!ev) return { ...row, status: 'unmet', why: 'no evidence recorded', needs: c.fields };
    if (c.revScoped && ev.benchmark_rev !== b.rev) return { ...row, status: 'stale', why: 'evidence is for ' + ev.benchmark_rev + ', the benchmark is at ' + b.rev, evidence: ev };
    return { ...row, status: 'met', evidence: ev };
  });
}

function readiness(rows) {
  const blocks = (r) => r.status === 'unmet' || r.status === 'stale';
  const early = ['design', 'tasks', 'grader'];
  const blocking = rows.filter(blocks);
  const level = !blocking.length ? 'scored_ready' : blocking.some((r) => early.includes(r.stage)) ? 'draft' : 'pilot_ready';
  return {
    readiness: level,
    waived: rows.filter((r) => r.status === 'waived').map((r) => r.criterion_id),
    blocking: blocking.map((r) => r.criterion_id),
    next: blocking.length ? { criterion_id: blocking[0].criterion_id, why: blocking[0].why } : null,
  };
}

function view(s, b) {
  const build = s.builds[b.benchmark_id];
  const rows = evaluate(s, b, build);
  return { benchmark_id: b.benchmark_id, benchmark_rev: b.rev, standard: build.standard, ...readiness(rows), criteria: rows };
}

function need(s, a) {
  const b = s.benchmarks[a.benchmark_id];
  if (!b) throw new Error('404 unknown benchmark: ' + a.benchmark_id);
  return b;
}

const ITEMS = ['vis_01', 'vis_02', 'hid_01', 'hid_02', 'hid_03', 'hid_04'];
const items = () => ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible' }));
// vis_01 always passes, hid_04 never does, the rest pass on alternate runs: CONTROL mean 0.5.
const pilotOutcomes = (i) => ITEMS.map((id, j) => ({ item_id: id, status: id === 'vis_01' || (id !== 'hid_04' && (i + j) % 2 === 0) ? 'passed' : 'failed' }));

function freshWorld() {
  return {
    benchmarks: {
      'promql-fix': { benchmark_id: 'promql-fix', owner: 'duane', measurement_class: 'binary_battery', rev: 'v1', repo: { repo: 'duane/promql-fix', commit: 'a1b2c3d' }, delta_min: null, items: items() },
      'lit-review': { benchmark_id: 'lit-review', owner: 'duane', measurement_class: 'judge_rubric', rev: 'v1', repo: { repo: 'duane/lit-review', commit: 'e4f5a6b' }, delta_min: null, items: items() },
    },
    runs: [],
    builds: {},
  };
}

const EARLY_EVIDENCE = {
  CONSTRUCT: { definition: 'Repairing a broken PromQL query so it returns the intended series', exclusions: 'Writing queries from scratch; dashboard design', claimed_generality: 'task', interpretation: 'A higher score means more repaired queries; it says nothing about query authoring', ref: 'duane/promql-fix@a1b2c3d:docs/CONSTRUCT.md' },
  'REFERENCE-SOLUTIONS': { items_with_reference: 6, ref: 'duane/promql-fix@a1b2c3d:solutions/' },
  'TASK-REVIEW': { reviewers_per_item: 2, items_reviewed: 6, items_dropped: 2, ref: 'duane/promql-fix@a1b2c3d:docs/REVIEW.md' },
  ISOLATION: { how_checked: 'Agent container has no mount of tests/ or solutions/; grader runs in a second container on the diff only', ref: 'duane/promql-fix@a1b2c3d:docs/ISOLATION.md' },
  'GRADER-CONTROLS': { oracle_pass_rate: 1, noop_pass_rate: 0, valid_alternative_pass_rate: 1, lazy_patch_pass_rate: 0, ref: 'duane/promql-fix@a1b2c3d:docs/GRADER-CONTROLS.md' },
};

function pilotedWorld() {
  const s = freshWorld();
  s.builds['promql-fix'] = { standard: STANDARD.id, evidence: {}, waivers: {}, triage: {} };
  for (const [id, e] of Object.entries(EARLY_EVIDENCE)) s.builds['promql-fix'].evidence[id] = { ...e, benchmark_rev: 'v1', recorded_by: 'duane' };
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push({ run_id: 'pilot-' + (i + 1), benchmark_id: 'promql-fix', benchmark_rev: 'v1', arm: 'CONTROL', stage: 'pilot', status: 'ok', outcomes: pilotOutcomes(i) });
  return s;
}

const row = (last, id) => (last.criteria || []).find((c) => c.criterion_id === id) || {};

AgentSim.define({
  name: 'Theorycraft benchmark build tracker',
  server: 'theorycraft',
  harness: 'claude-code',
  harnessOptions: { version: '2.1.331', protocol: '2025-11-25', optIns: [], auth: 'claude.ai' },

  intent: {
    summary: 'A checklist per benchmark that tracks its construction against a named minimum standard. The ledger fills in what it can measure; the builder supplies evidence for the rest; readiness is derived and shown, never asserted.',
    personas: [
      {
        name: 'Benchmark builder',
        role: 'Owner of a new benchmark, working through an agent',
        description: 'Has tasks and a grader and wants to know whether results on them will mean anything before spending scored trials.',
        goals: ['See what is missing, in build order', 'Have the ledger measure what it already can', 'Know when the benchmark is fit for scored waves'],
        pains: ['A benchmark that looked fine until a do-nothing agent scored on it', 'Finding a broken item after a wave was spent on it'],
      },
    ],
  },

  requirements: {
    'BUILD-STANDARD': 'Starting a build turns a named, versioned standard into one criterion per requirement, grouped by build stage, each citing its source. A criterion that cannot apply to the benchmark\'s measurement class is n/a.',
    'BUILD-OBSERVED': 'A criterion the ledger can measure (CONTROL count and operating band, delta_min, hidden split, pinned version) is observed from the ledger on every read and cannot be attested.',
    'BUILD-EVIDENCE': 'Any other criterion is met only by recorded evidence carrying every field it names, including an artifact ref. Measured evidence is checked against the bar; evidence that fails it, or lacks a field, is refused with HTTP 200 {ok:false, applied:false} and nothing changes.',
    'BUILD-REV-SCOPED': 'Evidence about tasks, the grader and the pilot is recorded against the benchmark version it was gathered on. Publishing a new version turns it stale, and observed criteria read only the new version\'s runs.',
    'BUILD-READINESS': 'Readiness is derived, never set: draft until the design, task and grader criteria are met, then pilot_ready, then scored_ready when nothing is unmet or stale. Each read names what blocks and what to do next.',
    'BUILD-ITEM-TRIAGE': 'Once the CONTROL batch is in, every item no CONTROL run passed is listed as suspected broken until the builder triages it as hard_but_valid or broken; a broken item blocks until a version without it is published.',
    'BUILD-WAIVER': 'Only the benchmark\'s owner waives a criterion, with a reason. A waived criterion stops blocking but reads as waived, never as met, and readiness lists it.',
    'BUILD-FILTER': 'Readiness is a label, not a gate: a scored run on a benchmark that is not scored_ready is accepted and labelled below_standard, so pages can filter on it.',
  },

  worlds: {
    '1. Starting a benchmark build': () => freshWorld(),
    '2. From pilot to scored-ready': () => pilotedWorld(),
  },

  tools: {
    create_benchmark_build: {
      implements: ['BUILD-STANDARD', 'BUILD-OBSERVED', 'BUILD-READINESS'],
      doc: 'Start tracking a benchmark\'s construction against a standard (default mvb-v1). Answers the full checklist with what the ledger already observes.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' starts a build for ' + b.benchmark_id, { owner: b.owner });
        if (s.builds[b.benchmark_id]) return refuse('already_exists', b.benchmark_id + ' already has a build', {});
        if (a.standard && a.standard !== STANDARD.id) return refuse('unknown_standard', 'known standards: ' + STANDARD.id, {});
        s.builds[b.benchmark_id] = { standard: STANDARD.id, evidence: {}, waivers: {}, triage: {} };
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    read_benchmark_build: {
      implements: ['BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-ITEM-TRIAGE', 'BUILD-REV-SCOPED'],
      doc: 'Read a benchmark\'s build checklist: every criterion with its status, evidence or live observation, plus derived readiness, what blocks and the next step.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a) {
        const b = need(s, a);
        if (!s.builds[b.benchmark_id]) throw new Error('404 no build for ' + b.benchmark_id + ': call create_benchmark_build');
        return view(s, b);
      },
    },
    record_build_evidence: {
      implements: ['BUILD-EVIDENCE', 'BUILD-ITEM-TRIAGE', 'BUILD-OBSERVED'],
      doc: 'Record the evidence for one criterion against the current benchmark version. Measured evidence is checked against the bar. For DEAD-ITEMS pass triage: [{item_id, verdict: hard_but_valid|broken, note}].',
      example: { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: EARLY_EVIDENCE['GRADER-CONTROLS'] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = s.builds[b.benchmark_id];
        if (!build) throw new Error('404 no build for ' + b.benchmark_id);
        const c = criterion(a.criterion_id);
        if (!c) throw new Error('404 unknown criterion: ' + a.criterion_id);
        if (c.applies && !c.applies(b)) return refuse('not_applicable', c.id + ' does not apply to a ' + b.measurement_class + ' benchmark', {});
        if (c.triage) {
          const p = controlProfile(s, b);
          const list = Array.isArray(a.triage) ? a.triage : [];
          const bad = list.find((t) => !p.dead.includes(t.item_id) || !['hard_but_valid', 'broken'].includes(t.verdict) || !has(t.note));
          if (!list.length || bad) return refuse('evidence_fails_criterion', 'triage needs item_id (one of ' + (p.dead.join(', ') || 'none') + '), verdict hard_but_valid or broken, and a note', { never_passed: p.dead });
          for (const t of list) build.triage[t.item_id] = { verdict: t.verdict, note: t.note, by: ctx.agent, benchmark_rev: b.rev };
          return { ok: true, applied: true, ...view(s, b) };
        }
        if (c.kind === 'observed') return refuse('observed_criterion', c.id + ' is measured from the ledger and cannot be attested: ' + (c.observe(s, b, build).why || 'it is already met'), {});
        const e = a.evidence || {};
        const missing = c.fields.filter((f) => !has(e[f]));
        if (missing.length) return refuse('missing_evidence_fields', c.id + ' needs: ' + missing.join(', '), { missing });
        const problem = c.check ? c.check(e, b) : null;
        if (problem) return refuse('evidence_fails_criterion', c.id + ': ' + problem, { criterion_id: c.id });
        build.evidence[c.id] = { ...e, benchmark_rev: b.rev, recorded_by: ctx.agent };
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    waive_build_criterion: {
      implements: ['BUILD-WAIVER'],
      doc: 'Owner only: waive one criterion with a reason. It stops blocking and reads as waived.',
      example: { benchmark_id: 'promql-fix', criterion_id: 'CANARY', reason: 'Items are generated per run from a seed; there is no static data to mark.' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = s.builds[b.benchmark_id];
        if (!build) throw new Error('404 no build for ' + b.benchmark_id);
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
        s.runs.push({ run_id: a.run_id, benchmark_id: b.benchmark_id, benchmark_rev: b.rev, arm: a.arm, stage: a.stage || 'scored', status: 'ok', outcomes: a.outcomes || [], below_standard: below });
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
      tests: 'BUILD-WAIVER',
      label: 'every waiver names who waived it and why',
      check: (_ev, s) => Object.values(s.builds).every((bd) => Object.values(bd.waivers).every((w) => has(w.by) && has(w.reason))),
    },
  ],

  scenes: {
    '1. Starting a benchmark build': [
      scene(
        'Start a build: the standard becomes a checklist and the ledger fills in what it knows',
        [
          start('duane', { agent: 'duane' }),
          user('I have the tasks and a grader for promql-fix. Is it good enough to run theories on yet?'),
          call('create_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-STANDARD', 'mvb-v1 arrives as 15 criteria in seven stages, each citing its source; judge validation is n/a for a test battery', (_s, last) => last.standard === 'mvb-v1' && last.criteria.length === 15 && last.criteria.every((c) => has(c.source) && STANDARD.stages.includes(c.stage)) && row(last, 'JUDGE-VALIDATION').status === 'n/a'),
          expect('BUILD-OBSERVED', 'the hidden split and the pinned version are already met, read from the ledger with no evidence recorded', (s, last) => row(last, 'HOLDOUT').status === 'met' && row(last, 'HOLDOUT').observed.hidden_items === 4 && row(last, 'RELEASE-PIN').status === 'met' && Object.keys(s.builds['promql-fix'].evidence).length === 0),
          expect('BUILD-READINESS', 'readiness is draft and the next step is the first unmet criterion in build order, the construct', (_s, last) => last.readiness === 'draft' && last.next.criterion_id === 'CONSTRUCT'),
          say('Not yet. I started a build for promql-fix against the minimum standard (mvb-v1): 14 criteria apply and 2 are already met from the ledger, the hidden split and the pinned version. It is at **draft**. The first gap is a written definition of what the benchmark measures.'),
          stop(),
        ],
        [
          scene(
            'Record the design, task and grader evidence and reach pilot-ready',
            [
              user('The docs are in the repo at a1b2c3d. Record what we have.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'CONSTRUCT', evidence: EARLY_EVIDENCE.CONSTRUCT }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'REFERENCE-SOLUTIONS', evidence: EARLY_EVIDENCE['REFERENCE-SOLUTIONS'] }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'TASK-REVIEW', evidence: EARLY_EVIDENCE['TASK-REVIEW'] }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'ISOLATION', evidence: EARLY_EVIDENCE.ISOLATION }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: EARLY_EVIDENCE['GRADER-CONTROLS'] }),
              expect('BUILD-EVIDENCE', 'each criterion is met by evidence that names its artifact and the version it was gathered on', (_s, last) => ['CONSTRUCT', 'REFERENCE-SOLUTIONS', 'TASK-REVIEW', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(last, id).status === 'met' && has(row(last, id).evidence.ref) && row(last, id).evidence.benchmark_rev === 'v1')),
              expect('BUILD-READINESS', 'with design, tasks and grader met the build is pilot_ready, and the next step is the CONTROL pilot', (_s, last) => last.readiness === 'pilot_ready' && row(last, last.next.criterion_id).stage === 'pilot'),
              say('promql-fix is **pilot-ready**: the construct, reference solutions, item review, isolation and grader controls are all recorded against v1. Next is the CONTROL pilot, 10 runs, so the ledger can measure headroom and spot items nothing passes.'),
              stop(),
            ],
          ),
          scene(
            'A grader that passes a do-nothing agent is refused',
            [
              user('Record the grader controls: oracle 1.0, the no-op agent got 0.17, alternative 1.0, lazy patch 0.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: { ...EARLY_EVIDENCE['GRADER-CONTROLS'], noop_pass_rate: 0.17 } }),
              expect('BUILD-EVIDENCE', 'the evidence is refused with evidence_fails_criterion naming the do-nothing score, and nothing is stored', (s, last) => last.ok === false && last.applied === false && last.code === 'evidence_fails_criterion' && /do-nothing agent scores 0.17/.test(last.reason) && !s.builds['promql-fix'].evidence['GRADER-CONTROLS']),
              say('I can\'t record that as passing. A do-nothing agent scores 0.17 on promql-fix, which means one item in six passes with no work done. The grader needs fixing before any score on this benchmark means anything.'),
              stop(),
            ],
          ),
          scene(
            'Evidence without an artifact is refused',
            [
              user('Just mark the construct as done, it\'s about fixing PromQL.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'CONSTRUCT', evidence: { definition: 'Fixing PromQL' } }),
              expect('BUILD-EVIDENCE', 'the evidence is refused with missing_evidence_fields listing exclusions, claimed_generality, interpretation and ref', (_s, last) => last.ok === false && last.code === 'missing_evidence_fields' && last.details.missing.join() === 'exclusions,claimed_generality,interpretation,ref'),
              say('The construct needs four more things before it counts: what is out of scope, how general a claim the benchmark supports, how a score may be read, and the file that holds all this.'),
              stop(),
            ],
          ),
          scene(
            'A criterion the ledger measures cannot be attested',
            [
              user('Mark headroom as fine, I know the baseline lands around half.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'HEADROOM', evidence: { control_mean: 0.5, ref: 'trust me' } }),
              expect('BUILD-OBSERVED', 'the attestation is refused with observed_criterion, saying there are no CONTROL runs on v1', (_s, last) => last.ok === false && last.code === 'observed_criterion' && /no CONTROL runs on v1/.test(last.reason)),
              say('Headroom is read from the CONTROL runs in the ledger, and there are none on v1 yet. It turns green by itself once the pilot runs land in the band.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'A judge-scored benchmark must validate its judge',
        [
          start('duane', { agent: 'duane' }),
          user('Start a build for lit-review too. I checked the judge against 12 summaries I labelled, kappa 0.8.'),
          call('create_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-STANDARD', 'for a judge_rubric benchmark the judge-validation criterion applies and is unmet', (_s, last) => row(last, 'JUDGE-VALIDATION').status === 'unmet'),
          call('record_build_evidence', { benchmark_id: 'lit-review', criterion_id: 'JUDGE-VALIDATION', evidence: { n_labelled: 12, kappa: 0.8, judge_prompt_rev: 'j3', ref: 'duane/lit-review@e4f5a6b:docs/JUDGE.md' } }),
          expect('BUILD-EVIDENCE', '12 labelled trajectories is under the floor of 30, so the evidence is refused', (_s, last) => last.ok === false && last.code === 'evidence_fails_criterion' && /at least 30/.test(last.reason)),
          say('The build is started. The judge validation doesn\'t count yet: 12 labelled summaries is under the floor of 30, so the agreement figure is too noisy to lean on. 18 more labels would do it.'),
          stop(),
        ],
      ),
    ],
    '2. From pilot to scored-ready': [
      scene(
        'After the pilot: the ledger has measured the controls and found an item nothing passes',
        [
          start('duane', { agent: 'duane' }),
          user('The 10 pilot CONTROL runs on promql-fix are in. Where does the build stand?'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-OBSERVED', 'CONTROL count and headroom are met from the 10 pilot runs (mean 0.5, inside 0.2-0.75) with no evidence recorded for them', (s, last) => row(last, 'CONTROL-N').status === 'met' && row(last, 'HEADROOM').status === 'met' && row(last, 'HEADROOM').observed.control_mean === 0.5 && !s.builds['promql-fix'].evidence.HEADROOM),
          expect('BUILD-ITEM-TRIAGE', 'hid_04, which 0 of 10 CONTROL runs passed, is listed as untriaged and blocks', (_s, last) => row(last, 'DEAD-ITEMS').status === 'unmet' && row(last, 'DEAD-ITEMS').observed.untriaged.join() === 'hid_04'),
          expect('BUILD-READINESS', 'the build is pilot_ready with five criteria blocking, the pilot audit first', (_s, last) => last.readiness === 'pilot_ready' && last.blocking.join() === 'PILOT-AUDIT,DEAD-ITEMS,DELTA-MIN,CANARY,RETIREMENT' && last.next.criterion_id === 'PILOT-AUDIT'),
          say('promql-fix is **pilot-ready**, with five things left before scored waves.\n\n- **Measured and fine:** 10 CONTROL runs, mean pass rate 0.5, inside the 0.2 to 0.75 band.\n- **Needs a look:** hid_04 passed in 0 of 10 runs. It is either hard or broken, and someone has to say which.\n- **Still to do:** the pilot transcript audit, delta_min, a canary string and written retirement criteria.'),
          stop(),
        ],
        [
          scene(
            'Finish the standard: audit, triage, pre-register, longevity',
            [
              user('I read all 60 pilot transcripts: 27 agent errors, no grader errors, 3 infra timeouts. hid_04 is hard but the reference solution passes it. Set delta_min to 0.9 bits, canary and retirement notes are in docs/.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'PILOT-AUDIT', evidence: { trajectories_read: 60, agent_error: 27, grader_error: 0, infra_error: 3, ref: 'duane/promql-fix@a1b2c3d:docs/PILOT-AUDIT.md' } }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'DEAD-ITEMS', triage: [{ item_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no CONTROL run attempted' }] }),
              expect('BUILD-ITEM-TRIAGE', 'triaged as hard_but_valid with a note, hid_04 stops blocking and stays listed as never passed', (_s, last) => row(last, 'DEAD-ITEMS').status === 'met' && row(last, 'DEAD-ITEMS').observed.never_passed.join() === 'hid_04'),
              call('set_delta_min', { benchmark_id: 'promql-fix', delta_min: 0.9 }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'CANARY', evidence: { canary: 'promql-fix-canary-7c1e', ref: 'duane/promql-fix@a1b2c3d:docs/CANARY.md' } }),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'RETIREMENT', evidence: { criteria: 'Revise when CONTROL mean on the newest baseline model passes 0.85; retire if a contamination probe recalls a hidden item', ref: 'duane/promql-fix@a1b2c3d:docs/RETIREMENT.md' } }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready with no next step', (_s, last) => last.readiness === 'scored_ready' && last.blocking.length === 0 && last.next === null),
              expect('BUILD-OBSERVED', 'delta_min reads as met from the benchmark field, set by set_delta_min, not from evidence', (s, last) => row(last, 'DELTA-MIN').status === 'met' && row(last, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'a scored run on the scored_ready benchmark carries below_standard: false', (_s, last) => last.ok === true && last.below_standard === false && last.build_readiness === 'scored_ready'),
              say('promql-fix is **scored-ready** on v1: all 14 applicable criteria are met, none waived. The first scored CONTROL run is recorded and counts in full.'),
              stop(),
            ],
            [
              scene(
                'A new benchmark version makes task, grader and pilot evidence stale',
                [
                  user('I tightened two task prompts. Publish that as v2 at f7e8d9c.'),
                  call('create_benchmark_version', { benchmark_id: 'promql-fix', rev: 'v2', commit: 'f7e8d9c' }),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-REV-SCOPED', 'evidence gathered on v1 reads as stale on v2, while the construct, which is not version-scoped, stays met', (_s, last) => ['REFERENCE-SOLUTIONS', 'TASK-REVIEW', 'ISOLATION', 'GRADER-CONTROLS', 'PILOT-AUDIT'].every((id) => row(last, id).status === 'stale') && row(last, 'CONSTRUCT').status === 'met'),
                  expect('BUILD-REV-SCOPED', 'observed criteria read only v2 runs: there are none, so CONTROL count and headroom are unmet again', (_s, last) => row(last, 'CONTROL-N').status === 'unmet' && row(last, 'CONTROL-N').observed.controls === 0 && row(last, 'HEADROOM').status === 'unmet'),
                  expect('BUILD-READINESS', 'readiness falls back to draft', (_s, last) => last.readiness === 'draft'),
                  say('v2 is published, and the build is back to **draft**. Everything measured on v1 is now stale: reference solutions, item review, isolation, grader controls and the pilot audit, and v2 has no CONTROL runs yet. The construct, canary and retirement criteria carry over.'),
                  stop(),
                ],
              ),
            ],
          ),
          scene(
            'A scored run on a below-standard benchmark is accepted and labelled',
            [
              user('Never mind the rest for now, record the first scored CONTROL run.'),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'the run is accepted and labelled below_standard, with the readiness it was recorded at', (s, last) => last.ok === true && last.below_standard === true && last.build_readiness === 'pilot_ready' && s.runs.some((r) => r.run_id === 'w1-control-1' && r.below_standard === true)),
              say('Recorded. The run is labelled **below standard**, because promql-fix is still pilot-ready with five criteria open. It will rank, and anyone filtering to benchmarks that meet the standard won\'t see it.'),
              stop(),
            ],
          ),
          scene(
            'A pilot audit that found grader errors is refused',
            [
              user('Record the audit: 60 transcripts, 25 agent errors, 2 grader errors, 3 infra.'),
              call('record_build_evidence', { benchmark_id: 'promql-fix', criterion_id: 'PILOT-AUDIT', evidence: { trajectories_read: 60, agent_error: 25, grader_error: 2, infra_error: 3, ref: 'duane/promql-fix@a1b2c3d:docs/PILOT-AUDIT.md' } }),
              expect('BUILD-EVIDENCE', 'the audit is refused because 2 failures were the grader\'s, and nothing is stored', (s, last) => last.ok === false && last.code === 'evidence_fails_criterion' && /2 failures were grader errors/.test(last.reason) && !s.builds['promql-fix'].evidence['PILOT-AUDIT']),
              say('The audit can\'t pass with grader errors in it: 2 of the failures were the grader rejecting correct work. Fix the grader, publish a new version and audit that.'),
              stop(),
            ],
          ),
          scene(
            'The owner waives a criterion with a reason',
            [
              user('Waive the canary. The items are generated per run from a seed, there\'s no static data to mark.'),
              call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'CANARY', reason: 'Items are generated per run from a seed; there is no static data to mark.' }),
              expect('BUILD-WAIVER', 'CANARY reads as waived by duane with the reason, is listed under waived, and no longer blocks', (_s, last) => row(last, 'CANARY').status === 'waived' && row(last, 'CANARY').waived_by === 'duane' && last.waived.join() === 'CANARY' && !last.blocking.includes('CANARY')),
              say('The canary criterion is waived on promql-fix, with your reason on record. It shows as waived, not as met, wherever readiness is shown.'),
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
