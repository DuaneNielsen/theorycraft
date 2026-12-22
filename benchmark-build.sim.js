// Theorycraft benchmark build manager: tracks the construction of a benchmark, in seven linear steps, against a
// named minimum standard (mvb-v1). It lives in the Benchmarks & Controls tab of the app and over MCP.
//
// The standard merges the BetterBench lifecycle checklist (Reuel et al., NeurIPS 2024) with later work: the Agentic
// Benchmark Checklist (task and outcome validity), SWE-bench Verified's item review, grader control calibration
// (reference / do-nothing / valid alternative / lazy patch), judge validation against independent labels, pilot
// transcript audits, and Miller's error-bar advice.
//
// Steps, in order: writeup, scoring, tasks, grader, pilot, review, sensitivity. The build is linear: at any moment
// it is in exactly one of three states, which the app shows in one box under the tracker:
//   agent_working  an agent is on the current step (its calls are its heartbeat)
//   your_turn      the owner must act, with one default action
//   no_agent       the step is the agent's but no agent is there: never picked up, gone quiet, or signed out;
//                  the box carries a line to paste into an agent
//
// Four kinds of criterion: observed (the ledger measures it), measured (numbers plus an artifact, checked against
// the bar), attested (a written artifact), review (verdicts in a queue, from a person in the app or an agent).
//
// Design draft for review. Thresholds marked OPEN are product-owner decisions, not settled.
const { start, user, call, say, stop, expect, meanwhile } = AgentSim.steps;
const scene = AgentSim.scene;

const MIN_CONTROLS = 10; // stochastic CONTROL batch, as in the benchmark-calibration skill
const BAND = [0.2, 0.75]; // CONTROL operating band, as in the benchmark-calibration skill
const MIN_JUDGE_LABELS = 30; // OPEN: no published floor; reported sets run 39 to 200. No minimum agreement yet.
const MIN_MOVABLE = 0.5; // OPEN: share of items the baseline passes sometimes but not always
const QUIET_AFTER = 10; // OPEN: minutes without a call before an agent counts as gone quiet
const GENERALITY = ['distribution', 'task', 'domain', 'general'];
const CLASSES = ['binary_battery', 'continuous', 'judge_rubric'];
const ENGINES = ['welch_t', 'hodges_lehmann', 'cluster_bootstrap'];
const r3 = (x) => Math.round(x * 1000) / 1000;
const fmt = (m) => String(Math.floor(m / 60)).padStart(2, '0') + ':' + String(m % 60).padStart(2, '0');
const refuse = (code, reason, details = {}) => ({ ok: false, applied: false, code, reason, details });
const has = (v) => v !== undefined && v !== null && String(v).trim() !== '';

const runsOn = (s, b) => s.runs.filter((r) => r.benchmark_id === b.benchmark_id && r.benchmark_rev === b.rev && r.arm === 'CONTROL' && r.model === b.baseline_model);
const controlsOf = (s, b) => runsOn(s, b).filter((r) => r.status === 'ok');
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
    criterion: 'JUDGE-LABELS', verdicts: ['pass', 'fail', 'cant_tell'], needsNote: [],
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

function judgePairs(s, b, build) {
  const reviews = reviewsOn(build, b, 'judge_labels');
  return (s.judgeSamples[b.benchmark_id] || []).filter((x) => reviews[x.entry_id] && reviews[x.entry_id].verdict !== 'cant_tell').map((x) => ({ id: x.entry_id, a: x.judge_verdict, b: reviews[x.entry_id].verdict }));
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
      title: 'The capability under test is defined, with exclusions, the claimed generality and how a score may be read, and the owner has accepted it',
      fields: ['definition', 'exclusions', 'claimed_generality', 'interpretation', 'ref'],
      check: (e) => (GENERALITY.includes(e.claimed_generality) ? null : 'claimed_generality must be one of ' + GENERALITY.join(', ')),
    },
    {
      id: 'SCORING-SETUP', stage: 'scoring', kind: 'observed', who: 'owner', source: 'BetterBench metric criteria; configure-benchmark skill',
      title: 'The scorer fits the measurement type and declares its bounds, and the control type and baseline model are chosen',
      observe: (s, b) => {
        const sc = s.scorers[b.official_scorer];
        const gaps = [];
        if (!b.measurement_class) gaps.push('measurement type is not set');
        if (!b.official_scorer) gaps.push('official scorer is not set');
        else if (!sc || !sc.classes.includes(b.measurement_class)) gaps.push('scorer ' + b.official_scorer + ' does not fit ' + b.measurement_class);
        if (!b.control_type) gaps.push('control_type is not set');
        if (!b.baseline_model) gaps.push('baseline_model is not set');
        return { met: !gaps.length, observed: { measurement_class: b.measurement_class, official_scorer: b.official_scorer, control_type: b.control_type, baseline_model: b.baseline_model }, why: gaps.join('; ') || null };
      },
    },
    {
      id: 'REFERENCE-SOLUTIONS', stage: 'tasks', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC T.9; Anthropic 2026',
      title: 'Every item has a sealed reference solution that passes its grader',
      fields: ['items_with_reference', 'ref'],
      check: (e, b) => (!b.items.length ? 'the benchmark has no items yet' : Number(e.items_with_reference) === b.items.length ? null : e.items_with_reference + ' of ' + b.items.length + ' items have a passing reference solution'),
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
      id: 'ITEM-REVIEW', stage: 'tasks', kind: 'review', queue: 'item_review', who: 'builder', source: 'SWE-bench Verified 2024',
      title: 'Every item was reviewed for underspecification and for tests that reject valid solutions',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'item_review');
        const unfair = q.withVerdict('unfair');
        const why = unfair.length ? 'unfair items still in this version: ' + unfair.join(', ') : q.open.length || !q.entries.length ? q.observed.reviewed + ' of ' + q.observed.total + ' items reviewed' : null;
        return { met: !why, observed: q.observed, why };
      },
    },
    {
      id: 'GRADER-CONTROLS', stage: 'grader', kind: 'measured', who: 'builder', revScoped: true, source: 'ABC R.13; Who Grades the Agent 2026',
      title: 'Grader controls: the reference solution passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails',
      fields: ['oracle_pass_rate', 'noop_pass_rate', 'valid_alternative_pass_rate', 'lazy_patch_pass_rate', 'ref'],
      check: (e) => {
        const bad = [];
        if (Number(e.oracle_pass_rate) !== 1) bad.push('reference solution scores ' + e.oracle_pass_rate + ', must be 1');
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
        const running = runsOn(s, b).filter((r) => r.status === 'running').map((r) => ({ run_id: r.run_id, phase: r.phase, items_done: r.items_done, items_total: b.items.length, passed_so_far: r.partial.filter((o) => o.status === 'passed').length, last_update: fmt(r.last_update), stalled: s.now - r.last_update > QUIET_AFTER }));
        return { met: n >= MIN_CONTROLS, observed: { controls: n, needed: MIN_CONTROLS, baseline_model: b.baseline_model, running }, why: n >= MIN_CONTROLS ? null : n + ' of ' + MIN_CONTROLS + ' CONTROL runs on ' + b.rev };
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
      title: 'Check the grader: every outcome of one full baseline run was read and judged right, a grader error or an infrastructure error',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'pilot_audit');
        if (!q.entries.length) return { met: false, observed: q.observed, why: 'no baseline run to audit yet' };
        const grader = q.withVerdict('grader_error');
        const why = grader.length ? grader.length + ' outcome' + (grader.length === 1 ? ' was a grader error' : 's were grader errors') + ' (' + grader.join(', ') + '): fix the grader and publish a version' : q.open.length ? q.observed.reviewed + ' of ' + q.observed.total + ' outcomes reviewed' : null;
        return { met: !why, observed: { ...q.observed, grader_right: q.withVerdict('outcome_right').length, grader_errors: grader, infra_errors: q.withVerdict('infra_error') }, why };
      },
    },
    {
      id: 'DEAD-ITEMS', stage: 'review', kind: 'review', queue: 'dead_items', who: 'reviewer', source: 'Anthropic 2026; Fluid Benchmarking 2025',
      title: 'Never-passed items: an item no CONTROL run passes is treated as broken until someone says otherwise',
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
      title: 'Check the judge: sampled outputs are labelled blind and the ledger scores the judge against the labels',
      applies: (b) => b.measurement_class === 'judge_rubric',
      observe: (s, b, build) => {
        const q = queueState(s, b, build, 'judge_labels');
        const pairs = judgePairs(s, b, build);
        const enough = pairs.length >= MIN_JUDGE_LABELS;
        const skipped = q.withVerdict('cant_tell').length;
        // Agreement is withheld until the labelling is finished, so early results cannot sway later labels.
        const result = enough ? { agree: pairs.filter((p) => p.a === p.b).length, kappa: kappa(pairs), disagreements: pairs.filter((p) => p.a !== p.b).map((p) => p.id) } : { agree: null, kappa: null, disagreements: null };
        return { met: enough, observed: { ...q.observed, labelled: pairs.length, needed: MIN_JUDGE_LABELS, skipped, ...result }, why: enough ? null : pairs.length + ' of ' + MIN_JUDGE_LABELS + ' outputs labelled' };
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
const stepNo = (step) => STANDARD.steps.findIndex((x) => x.step === step) + 1;

function evaluate(s, b, build) {
  return STANDARD.criteria.map((c) => {
    const row = { criterion_id: c.id, stage: c.stage, kind: c.kind, title: c.title, source: c.source };
    if (c.queue) row.queue = c.queue;
    if (c.applies && !c.applies(b)) return { ...row, status: 'n/a', why: 'does not apply to this measurement type' };
    const waiver = build.waivers[c.id];
    if (waiver) return { ...row, status: 'waived', waived_by: waiver.by, why: waiver.reason };
    if (c.observe) {
      const o = c.observe(s, b, build);
      return { ...row, status: o.met ? 'met' : 'unmet', observed: o.observed, why: o.why };
    }
    const ev = build.evidence[c.id];
    if (!ev) return { ...row, status: 'unmet', why: 'no evidence recorded', needs: c.fields };
    if (c.revScoped && ev.benchmark_rev !== b.rev) return { ...row, status: 'stale', why: 'evidence is for ' + ev.benchmark_rev + ', the benchmark is at ' + b.rev, evidence: ev };
    if (c.id === 'CONSTRUCT' && !build.writeup.accepted) return { ...row, status: 'unmet', why: build.writeup.pending ? 'the owner asked for a change' : 'the draft awaits the owner', evidence: ev };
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

// The one box under the tracker: agent working, your turn, or no agent.
function turnOf(s, b, build, rows) {
  const r = rows.find(blocks);
  if (!r) return { state: 'done', text: 'All seven steps are done.' };
  const c = criterion(r.criterion_id);
  let turn = c.who === 'owner' ? 'you' : c.who === 'reviewer' ? (build.handed[c.queue] ? 'agent' : 'you') : 'agent';
  let action = r.why;
  if (c.id === 'CONSTRUCT') {
    if (build.writeup.pending) action = 'Apply the owner\'s change: ' + build.writeup.pending.text;
    else if (build.evidence.CONSTRUCT) { turn = 'you'; action = 'Read the draft write-up: ask for a change, or accept it.'; }
    else action = 'Draft the write-up from the repo.';
  }
  const base = { step: r.stage, step_no: stepNo(r.stage), criterion_id: c.id };
  if (turn === 'you') return { state: 'your_turn', ...base, action, can_hand_to_agent: c.who === 'reviewer' };
  const resume = 'Resume the Theorycraft benchmark build for ' + b.benchmark_id + ': read the build and carry on from step ' + base.step_no + '.';
  if (build.signed_out) return { state: 'no_agent', reason: 'signed_out', ...base, since: fmt(build.signed_out.at), refused_calls: build.signed_out.refused, paste: resume };
  if (!build.agent) return { state: 'no_agent', reason: 'never', ...base, paste: 'Work on the Theorycraft benchmark build for ' + b.benchmark_id + ': read the build and do the next step.' };
  if (s.now - build.agent.last_seen > QUIET_AFTER) return { state: 'no_agent', reason: 'quiet', ...base, last_seen: fmt(build.agent.last_seen), was_doing: build.agent.note, paste: resume };
  return { state: 'agent_working', ...base, by: build.agent.by, since: fmt(build.agent.since), note: build.agent.note, doing: action };
}

// Any call an agent makes on a build is its heartbeat. Calls the app makes for a person (as: human) are not.
function touch(s, b, a, ctx) {
  const build = s.builds[b.benchmark_id];
  if (!build || (a && a.as === 'human')) return;
  const fresh = !build.agent || build.signed_out || s.now - build.agent.last_seen > QUIET_AFTER;
  build.agent = { by: ctx.agent, since: fresh ? s.now : build.agent.since, last_seen: s.now, note: fresh ? '' : build.agent.note };
  build.signed_out = null;
}

function stepsOf(rows) {
  const first = rows.find(blocks);
  return STANDARD.steps.map((st) => {
    const open = rows.filter((r) => r.stage === st.step && blocks(r));
    return { step: st.step, title: st.title, status: !open.length ? 'done' : first && first.stage === st.step ? 'current' : 'todo' };
  });
}

function view(s, b) {
  const build = s.builds[b.benchmark_id];
  const rows = evaluate(s, b, build);
  const rev = build.evidence.CONSTRUCT ? build.evidence.CONSTRUCT.revision : 0;
  return {
    benchmark_id: b.benchmark_id, benchmark_rev: b.rev, owner: b.owner, standard: build.standard, ...readiness(rows),
    now: turnOf(s, b, build, rows), steps: stepsOf(rows),
    writeup: { revision: rev, rounds_of_changes: Math.max(0, rev - 1), accepted: build.writeup.accepted, pending: build.writeup.pending },
    criteria: rows,
  };
}
const turnState = (s, id) => view(s, s.benchmarks[id]).now;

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
const newBuild = () => ({ standard: STANDARD.id, evidence: {}, history: [], waivers: {}, reviews: {}, handed: {}, writeup: { accepted: false, pending: null }, agent: null, signed_out: null });

const ITEMS = ['vis_01', 'vis_02', 'hid_01', 'hid_02', 'hid_03', 'hid_04'];
const items = () => ITEMS.map((id) => ({ item_id: id, split: id.startsWith('hid') ? 'hidden' : 'visible' }));
// vis_01 always passes, hid_04 never does, the rest pass on alternate runs: CONTROL mean 0.5.
const pilotOutcomes = (i) => ITEMS.map((id, j) => ({ item_id: id, status: id === 'vis_01' || (id !== 'hid_04' && (i + j) % 2 === 0) ? 'passed' : 'failed' }));

// 34 sampled outputs for the judge check (a few spare, for outputs the reviewer cannot call).
const sampleId = (n) => 'out-' + String(n).padStart(2, '0');
const judgePasses = (n) => n <= 18 || n === 31 || n === 32;
const judgeSamples = () => Array.from({ length: 34 }, (_x, k) => ({ entry_id: sampleId(k + 1), output: 'Summary ' + (k + 1), judge_verdict: judgePasses(k + 1) ? 'pass' : 'fail' }));
// The reviewer agrees with the judge except on three outputs, and cannot call one.
const FLIPS = { 'out-03': 'fail', 'out-11': 'fail', 'out-25': 'pass', 'out-07': 'cant_tell' };
const labels = (from, to) => Array.from({ length: to - from + 1 }, (_x, k) => {
  const id = sampleId(from + k);
  return { entry_id: id, verdict: FLIPS[id] || (judgePasses(from + k) ? 'pass' : 'fail') };
});

const SCORERS = () => ({
  jeffreys_net_bits: { classes: ['binary_battery'], floor: 'data_dependent', ceiling: 'data_dependent' },
  lit_discovery_eval: { classes: ['judge_rubric', 'continuous'], floor: 0, ceiling: 1 },
  speedup_eval: { classes: ['continuous'], floor: 0, ceiling: 'unbounded' },
});

function freshWorld() {
  const bench = (id, cls, scorer, repo, commit) => ({ benchmark_id: id, owner: 'duane', measures: null, measurement_class: cls, official_scorer: scorer, control_type: null, baseline_model: null, inference_engine: null, delta_min: null, rev: 'v1', repo: { repo, commit }, items: items() });
  return {
    now: 642, // 10:42
    scorers: SCORERS(),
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
const stamp = (e, rev) => ({ ...e, benchmark_rev: 'v1', recorded_by: 'duane', revision: rev || 1 });

function pilotedWorld() {
  const s = freshWorld();
  s.now = 780; // 13:00
  const b = s.benchmarks['promql-fix'];
  b.control_type = 'stochastic';
  b.baseline_model = 'sonnet-5';
  const build = (s.builds['promql-fix'] = newBuild());
  for (const [id, e] of Object.entries(EVIDENCE)) build.evidence[id] = stamp(e);
  build.writeup.accepted = true;
  build.agent = { by: 'duane', since: 665, last_seen: 780, note: 'Running the pilot' };
  build.reviews.item_review = Object.fromEntries(ITEMS.map((id) => [id, { verdict: 'fair', note: null, by: 'duane', by_kind: 'agent', benchmark_rev: 'v1', at: 700 }]));
  for (let i = 0; i < MIN_CONTROLS; i++) s.runs.push({ run_id: 'pilot-' + (i + 1), benchmark_id: 'promql-fix', benchmark_rev: 'v1', arm: 'CONTROL', model: 'sonnet-5', stage: 'pilot', status: 'ok', outcomes: pilotOutcomes(i), partial: [], last_update: 775 });
  return s;
}

// 11:33. promql-fix: the agent was writing reference solutions and was last seen at 11:19.
// lit-review: the agent's sign-in expired at 11:30 and three of its calls were refused.
function troubleWorld() {
  const s = freshWorld();
  s.now = 693;
  const b = s.benchmarks['promql-fix'];
  b.control_type = 'stochastic';
  b.baseline_model = 'sonnet-5';
  const build = (s.builds['promql-fix'] = newBuild());
  build.evidence.CONSTRUCT = stamp(EVIDENCE.CONSTRUCT);
  build.writeup.accepted = true;
  build.agent = { by: 'duane', since: 665, last_seen: 679, note: 'Writing reference solutions (3 of 6)' };
  const lit = (s.builds['lit-review'] = newBuild());
  lit.agent = { by: 'duane', since: 670, last_seen: 688, note: 'Drafting the write-up' };
  lit.signed_out = { at: 690, refused: 3 };
  return s;
}

const row = (last, id) => (last.criteria || []).find((c) => c.criterion_id === id) || {};
const stepOf = (last, step) => (last.steps || []).find((x) => x.step === step) || {};
const ev = (id, evidence) => ({ benchmark_id: 'promql-fix', criterion_id: id, evidence: evidence || EVIDENCE[id] });

AgentSim.define({
  name: 'Theorycraft benchmark build manager',
  server: 'theorycraft',
  harness: 'claude-code',
  harnessOptions: { version: '2.1.331', protocol: '2025-11-25', optIns: [], auth: 'claude.ai' },

  intent: {
    summary: 'A build per benchmark that tracks its construction, in seven linear steps, against a named minimum standard. An agent does the building and can do the reviewing; the owner works from the Benchmarks tab of the app. At every moment the build says one of three things: an agent is working, it is your turn, or no agent is there. Readiness is derived and shown, never asserted.',
    personas: [
      {
        name: 'Benchmark owner',
        role: 'Owns a new benchmark and works through the app and an agent',
        description: 'Has an idea for a benchmark and wants to know whether results on it will mean anything before spending scored trials.',
        goals: ['Hand the building to an agent and know when to come back', 'See at a glance whether it is waiting on me', 'Review by clicking through a queue, or hand that to an agent'],
        pains: ['A build that looks busy when the agent stopped an hour ago', 'A benchmark that looked fine until a do-nothing agent scored on it'],
      },
      {
        name: 'Builder or reviewer agent',
        role: 'Builds the benchmark, or reviews another agent\'s work on it',
        description: 'Drafts the write-up, builds tasks and grader, runs the pilot, and works the review queues. A second agent looking at the judge often spots problems the builder missed.',
        goals: ['Know exactly what the current step needs', 'Give verdicts through the same queue a person would use'],
        pains: ['An instruction sent from the app that never reaches it'],
      },
    ],
  },

  requirements: {
    'BUILD-CREATE': 'A benchmark can be created from the app with a name, a sentence on what it should measure and, optionally, a repo. The creator is its owner and its build starts at once. The measurement type and scorer are set later, in the scoring step.',
    'BUILD-STANDARD': 'A build turns a named, versioned standard into criteria grouped into seven steps in build order (write-up, scoring setup, tasks, grader, pilot runs, review, sensitivity), each citing its source. A criterion that cannot apply to the benchmark\'s measurement type is n/a.',
    'BUILD-TURN': 'The build is linear. Every read names the current step and exactly one state: agent_working, your_turn (with the one default action, and whether it can be handed to an agent), no_agent, or done. Review steps are the owner\'s turn unless handed to an agent.',
    'BUILD-PRESENCE': 'An agent\'s calls on a build are its heartbeat. When the current step is the agent\'s and no agent has ever called, none has called for 10 minutes, or its sign-in expired, the state is no_agent with the reason, what it was doing, when it was last seen, and a line to paste into an agent. The next agent call makes it agent_working again; recorded work is kept.',
    'BUILD-OBSERVED': 'A criterion the ledger can measure (scoring setup, hidden split, pinned version, CONTROL count and operating band, item spread, inference engine, delta_min) is observed from the ledger on every read and cannot be attested.',
    'BUILD-EVIDENCE': 'An attested or measured criterion is met only by recorded evidence carrying every field it names, including an artifact ref. Measured evidence is checked against the bar; evidence that fails it, or lacks a field, is refused with HTTP 200 {ok:false, applied:false} and nothing changes.',
    'BUILD-WRITEUP': 'The agent drafts the write-up from the repo; it is then the owner\'s turn. The owner either asks for a change, which hands the turn back to the agent with the instruction attached, or accepts it. Each new draft needs accepting again. The number of rounds of changes is kept.',
    'BUILD-SCORING': 'Scoring is set up before anything is built: the scorer must fit the measurement type, and the owner chooses the control type and the baseline model. A scorer that does not fit is refused with class_scorer_mismatch. A new scorer, designed with an agent, must declare its floor and ceiling; registered for a benchmark, it is selected on it automatically.',
    'BUILD-RUN-STATUS': 'A run is recorded as running and sends status updates (phase, items done, outcomes so far). The pilot step shows each running run, when it last reported and whether it has stalled. Outcomes of a run that has not completed count towards nothing.',
    'BUILD-REVIEW': 'Review criteria are met by verdicts in a review queue (item review, check the grader, never-passed items, check the judge). A person in the app or an agent over MCP gives them through the same call; every verdict records who gave it and whether that was a person or an agent, and each criterion reports the mix.',
    'BUILD-JUDGE-CHECK': 'For a judge-scored benchmark, sampled outputs are labelled blind as pass, fail or cannot tell; a cannot-tell does not count. The judge\'s verdicts and the agreement stay hidden until 30 outputs are labelled; then the ledger reports agreement and kappa and names the outputs where reviewer and judge disagree.',
    'BUILD-ITEM-TRIAGE': 'Once the CONTROL batch is in, every item no CONTROL run passed enters a queue as suspected broken until it is triaged as hard_but_valid or broken, with a note; a broken item blocks until a version without it is published.',
    'BUILD-REV-SCOPED': 'Evidence and reviews about tasks, the grader and the pilot belong to the benchmark version they were gathered on. Publishing a new version turns evidence stale, stops counting old reviews, and observed criteria read only the new version\'s runs. The accepted write-up and the scoring setup carry over.',
    'BUILD-READINESS': 'Readiness is derived, never set: draft until the write-up, scoring, task and grader criteria are met, then pilot_ready, then scored_ready when nothing is unmet or stale. Each read names what blocks and the next step.',
    'BUILD-WAIVER': 'Only the benchmark\'s owner waives a criterion, with a reason. A waived criterion stops blocking but reads as waived, never as met, and readiness lists it.',
    'BUILD-FILTER': 'Readiness is a label, not a gate: a scored run on a benchmark that is not scored_ready is accepted and labelled below_standard, so pages can filter on it.',
  },

  worlds: {
    '1. Starting a benchmark build': () => freshWorld(),
    '2. From pilot to version 1': () => pilotedWorld(),
    '3. When the agent is not there': () => troubleWorld(),
  },

  tools: {
    create_benchmark: {
      implements: ['BUILD-CREATE'],
      doc: 'Create a benchmark and start its build. benchmark_id and measures (one sentence) are required; repo is optional. The caller is the owner.',
      example: { benchmark_id: 'sql-tune', measures: 'Whether an agent can speed up a slow SQL query without changing its result' },
      run(s, a, ctx) {
        if (!has(a.benchmark_id) || !has(a.measures)) return refuse('missing_fields', 'a benchmark needs a name and a sentence on what it should measure', {});
        if (s.benchmarks[a.benchmark_id]) return refuse('already_exists', a.benchmark_id + ' already exists', {});
        const b = (s.benchmarks[a.benchmark_id] = { benchmark_id: String(a.benchmark_id), owner: ctx.agent, measures: String(a.measures), measurement_class: null, official_scorer: null, control_type: null, baseline_model: null, inference_engine: null, delta_min: null, rev: 'v1', repo: has(a.repo) ? { repo: String(a.repo), commit: null } : null, items: [] });
        s.builds[b.benchmark_id] = newBuild();
        touch(s, b, a, ctx);
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    create_benchmark_build: {
      implements: ['BUILD-STANDARD', 'BUILD-OBSERVED', 'BUILD-READINESS'],
      doc: 'Start a build for a benchmark that already exists, against a standard (default mvb-v1). Answers the steps and the full checklist, with what the ledger already observes.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' starts a build for ' + b.benchmark_id, { owner: b.owner });
        if (s.builds[b.benchmark_id]) return refuse('already_exists', b.benchmark_id + ' already has a build', {});
        if (a.standard && a.standard !== STANDARD.id) return refuse('unknown_standard', 'known standards: ' + STANDARD.id, {});
        s.builds[b.benchmark_id] = newBuild();
        touch(s, b, a, ctx);
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    read_benchmark_build: {
      implements: ['BUILD-TURN', 'BUILD-PRESENCE', 'BUILD-OBSERVED', 'BUILD-READINESS', 'BUILD-REV-SCOPED', 'BUILD-ITEM-TRIAGE', 'BUILD-RUN-STATUS'],
      doc: 'Read a build: the current step and whose turn it is (now), each step\'s status, the write-up\'s revision and any change the owner asked for, every criterion with its status and evidence, reviews or live observation, derived readiness and what blocks.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        needBuild(s, b);
        touch(s, b, a, ctx);
        return view(s, b);
      },
    },
    set_build_activity: {
      implements: ['BUILD-PRESENCE'],
      doc: 'Say in a few words what you are doing on the current step. The app shows it in the agent-working box.',
      example: { benchmark_id: 'promql-fix', note: 'Writing reference solutions' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        build.agent.note = String(a.note || '');
        return { ok: true, applied: true, now: view(s, b).now };
      },
    },
    record_build_evidence: {
      implements: ['BUILD-EVIDENCE', 'BUILD-WRITEUP', 'BUILD-OBSERVED'],
      doc: 'Record the evidence for one attested or measured criterion against the current benchmark version. Measured evidence is checked against the bar. Recording the write-up (CONSTRUCT) again makes a new draft for the owner to accept.',
      example: { benchmark_id: 'promql-fix', criterion_id: 'GRADER-CONTROLS', evidence: EVIDENCE['GRADER-CONTROLS'] },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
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
        build.history.push({ criterion_id: c.id, revision, by: ctx.agent, at: s.now });
        if (c.id === 'CONSTRUCT') build.writeup = { accepted: false, pending: null };
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    request_writeup_change: {
      implements: ['BUILD-WRITEUP', 'BUILD-TURN'],
      doc: 'Owner only: ask for a change to the draft write-up, in words. The turn goes back to the agent with the instruction attached. The app sends this when the owner presses Send.',
      example: { benchmark_id: 'promql-fix', text: 'Alerting rules should be out of scope too.', as: 'human' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' asks for changes to this write-up', { owner: b.owner });
        if (!build.evidence.CONSTRUCT) return refuse('no_draft', 'there is no draft write-up yet', {});
        if (!has(a.text)) return refuse('missing_text', 'say what to change', {});
        touch(s, b, a, ctx);
        build.writeup = { accepted: false, pending: { text: String(a.text), by: ctx.agent, at: fmt(s.now) } };
        return { ok: true, applied: true, now: view(s, b).now };
      },
    },
    accept_writeup: {
      implements: ['BUILD-WRITEUP'],
      doc: 'Owner only: accept the current draft write-up ("Looks right"). The write-up step is then done.',
      example: { benchmark_id: 'promql-fix' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' accepts this write-up', { owner: b.owner });
        if (!build.evidence.CONSTRUCT) return refuse('no_draft', 'there is no draft write-up yet', {});
        if (build.writeup.pending) return refuse('change_pending', 'a change was asked for and has not been applied yet', { pending: build.writeup.pending });
        touch(s, b, a, ctx);
        build.writeup.accepted = true;
        return { ok: true, applied: true, ...view(s, b) };
      },
    },
    configure_benchmark: {
      implements: ['BUILD-SCORING', 'BUILD-OBSERVED'],
      doc: 'Owner only. Sets any of measurement_class, official_scorer, control_type (stochastic or deterministic), baseline_model and inference_engine. Stands in for the ledger\'s existing PATCH routes under /api/v1/benchmarks/{benchmark_id}/.',
      example: { benchmark_id: 'promql-fix', control_type: 'stochastic', baseline_model: 'sonnet-5' },
      run(s, a, ctx) {
        const b = need(s, a);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' configures ' + b.benchmark_id, { owner: b.owner });
        touch(s, b, a, ctx);
        if (a.measurement_class && !CLASSES.includes(a.measurement_class)) return refuse('unknown_class', 'measurement types: ' + CLASSES.join(', '), {});
        const cls = a.measurement_class || b.measurement_class;
        if (a.official_scorer) {
          const sc = s.scorers[a.official_scorer];
          if (!sc || !sc.classes.includes(cls)) return refuse('class_scorer_mismatch', a.official_scorer + ' does not score a ' + cls + ' benchmark', { fits: Object.keys(s.scorers).filter((k) => s.scorers[k].classes.includes(cls)) });
        }
        if (a.inference_engine && !ENGINES.includes(a.inference_engine)) return refuse('unknown_engine', 'engines: ' + ENGINES.join(', '), {});
        for (const k of ['measurement_class', 'official_scorer', 'control_type', 'baseline_model', 'inference_engine']) if (has(a[k])) b[k] = String(a[k]);
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, measurement_class: b.measurement_class, official_scorer: b.official_scorer, control_type: b.control_type, baseline_model: b.baseline_model, inference_engine: b.inference_engine };
      },
    },
    register_scorer: {
      implements: ['BUILD-SCORING'],
      doc: 'Register a new scorer: scorer_id, the measurement types it scores (classes), and its floor and ceiling (a number, data_dependent or unbounded). With for_benchmark, the benchmark\'s owner gets it selected on that benchmark at once. Stands in for the build-scorer flow (implement, preview, promote).',
      example: { scorer_id: 'promql_repair_bits', classes: ['binary_battery'], floor: 0, ceiling: 'data_dependent', for_benchmark: 'promql-fix' },
      run(s, a, ctx) {
        if (!has(a.scorer_id) || !Array.isArray(a.classes) || !a.classes.length) return refuse('missing_fields', 'a scorer needs an id and the measurement types it scores', {});
        if (s.scorers[a.scorer_id]) return refuse('already_exists', a.scorer_id + ' is already registered', {});
        if (!has(a.floor) || !has(a.ceiling)) return refuse('scorer_bounds_missing', 'a scorer must declare its floor and its ceiling', { missing: ['floor', 'ceiling'].filter((k) => !has(a[k])) });
        let b = null;
        if (has(a.for_benchmark)) {
          b = need(s, { benchmark_id: a.for_benchmark });
          if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' changes the scorer of ' + b.benchmark_id, { owner: b.owner });
          if (!a.classes.includes(b.measurement_class)) return refuse('class_scorer_mismatch', a.scorer_id + ' would not score a ' + b.measurement_class + ' benchmark', {});
        }
        s.scorers[a.scorer_id] = { classes: a.classes.map(String), floor: a.floor, ceiling: a.ceiling, registered_by: ctx.agent };
        if (b) { b.official_scorer = String(a.scorer_id); touch(s, b, a, ctx); }
        return { ok: true, applied: true, scorer_id: a.scorer_id, selected_on: b ? b.benchmark_id : null };
      },
    },
    read_review_queue: {
      implements: ['BUILD-REVIEW', 'BUILD-JUDGE-CHECK', 'BUILD-ITEM-TRIAGE'],
      doc: 'List what there is to review on the current version, per queue (item_review, pilot_audit, dead_items, judge_labels), with the verdicts allowed and what is already reviewed. For judge_labels the judge\'s verdicts stay hidden until 30 outputs are labelled.',
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        touch(s, b, a, ctx);
        const names = a.queue ? [a.queue] : Object.keys(QUEUES);
        if (names.some((n) => !QUEUES[n])) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        const reveal = judgePairs(s, b, build).length >= MIN_JUDGE_LABELS;
        const judged = Object.fromEntries((s.judgeSamples[b.benchmark_id] || []).map((x) => [x.entry_id, x.judge_verdict]));
        const queues = names.filter((n) => { const c = criterion(QUEUES[n].criterion); return !c.applies || c.applies(b); }).map((n) => {
          const q = queueState(s, b, build, n);
          return {
            queue: n, criterion_id: QUEUES[n].criterion, verdicts: QUEUES[n].verdicts, pending: q.open.length, handed_to_agent: !!build.handed[n], ...q.observed,
            entries: q.entries.map((e) => {
              const r = q.reviews[e.entry_id];
              const out = { ...e, reviewed: !!r };
              if (r) Object.assign(out, { verdict: r.verdict, by: r.by, by_kind: r.by_kind });
              if (r && n === 'judge_labels' && reveal) out.judge_verdict = judged[e.entry_id];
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
        touch(s, b, a, ctx);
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
        for (const r of list) build.reviews[a.queue][r.entry_id] = { verdict: r.verdict, note: r.note || null, by: ctx.agent, by_kind: kind, benchmark_rev: b.rev, at: s.now };
        const v = view(s, b);
        return { ok: true, applied: true, queue: a.queue, recorded: list.length, by_kind: kind, criterion: v.criteria.find((x) => x.criterion_id === c.id), readiness: v.readiness, blocking: v.blocking, next: v.next, now: v.now };
      },
    },
    hand_review_to_agent: {
      implements: ['BUILD-TURN'],
      doc: 'Owner only: hand one review queue to an agent ("Hand to an agent" in the app). That review is then the agent\'s turn; the owner can still review any entry.',
      example: { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' },
      run(s, a, ctx) {
        const b = need(s, a);
        const build = needBuild(s, b);
        if (b.owner !== ctx.agent) return refuse('not_owner', 'only ' + b.owner + ' hands a review on', { owner: b.owner });
        if (!QUEUES[a.queue]) return refuse('unknown_queue', 'queues: ' + Object.keys(QUEUES).join(', '), {});
        touch(s, b, a, ctx);
        build.handed[a.queue] = true;
        return { ok: true, applied: true, queue: a.queue, now: view(s, b).now };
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
        touch(s, b, a, ctx);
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
        touch(s, b, a, ctx);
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
        touch(s, b, a, ctx);
        b.rev = String(a.rev);
        b.repo = { ...b.repo, commit: String(a.commit) };
        b.items = b.items.filter((i) => !(a.drop_items || []).includes(i.item_id));
        return { ok: true, applied: true, benchmark_id: b.benchmark_id, rev: b.rev, items: b.items.length };
      },
    },
    record_run: {
      implements: ['BUILD-FILTER', 'BUILD-RUN-STATUS'],
      doc: 'Record a run. status is running (at the start, with no outcomes) or ok. A scored run on a benchmark that is not scored_ready is accepted and labelled below_standard.',
      example: { run_id: 'r1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'pilot', status: 'running' },
      run(s, a, ctx) {
        const b = need(s, a);
        touch(s, b, a, ctx);
        const build = s.builds[b.benchmark_id];
        const level = build ? readiness(evaluate(s, b, build)).readiness : 'no_build';
        const below = a.stage === 'scored' && level !== 'scored_ready';
        const status = a.status === 'running' ? 'running' : 'ok';
        s.runs.push({ run_id: a.run_id, benchmark_id: b.benchmark_id, benchmark_rev: b.rev, arm: a.arm, model: a.model || b.baseline_model, stage: a.stage || 'scored', status, outcomes: status === 'ok' ? a.outcomes || [] : [], partial: [], phase: status === 'running' ? 'starting' : 'done', items_done: 0, last_update: s.now, below_standard: below });
        return { ok: true, applied: true, run_id: a.run_id, status, benchmark_rev: b.rev, below_standard: below, build_readiness: level };
      },
    },
    update_run_status: {
      implements: ['BUILD-RUN-STATUS', 'BUILD-PRESENCE'],
      doc: 'A running run reports where it is: phase, items_done and the outcomes graded so far. Sent every so often and whenever something changes; it is also the run\'s heartbeat. Outcomes so far count towards nothing until the run completes.',
      example: { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: [{ item_id: 'vis_01', status: 'passed' }] },
      run(s, a, ctx) {
        const run = s.runs.find((r) => r.run_id === a.run_id);
        if (!run) throw new Error('404 unknown run: ' + a.run_id);
        if (run.status !== 'running') return refuse('run_not_running', a.run_id + ' is ' + run.status, {});
        Object.assign(run, { phase: String(a.phase || run.phase), items_done: Number(a.items_done || 0), partial: a.outcomes || run.partial, last_update: s.now });
        touch(s, s.benchmarks[run.benchmark_id], a, ctx);
        return { ok: true, applied: true, run_id: run.run_id, phase: run.phase, items_done: run.items_done, last_update: fmt(run.last_update) };
      },
    },
    complete_run: {
      implements: ['BUILD-RUN-STATUS'],
      doc: 'Complete a running run with its final outcomes. Only now does it count.',
      example: { run_id: 'pilot-1', outcomes: pilotOutcomes(0) },
      run(s, a, ctx) {
        const run = s.runs.find((r) => r.run_id === a.run_id);
        if (!run) throw new Error('404 unknown run: ' + a.run_id);
        if (run.status !== 'running') return refuse('run_not_running', a.run_id + ' is ' + run.status, {});
        Object.assign(run, { status: 'ok', outcomes: a.outcomes || [], partial: [], phase: 'done', last_update: s.now });
        const b = s.benchmarks[run.benchmark_id];
        touch(s, b, a, ctx);
        return { ok: true, applied: true, run_id: run.run_id, status: 'ok', controls_on_rev: controlsOf(s, b).length };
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
      tests: 'BUILD-TURN',
      label: 'every build is in exactly one of agent_working, your_turn, no_agent or done',
      check: (_ev, s) => Object.keys(s.builds).every((id) => ['agent_working', 'your_turn', 'no_agent', 'done'].includes(turnState(s, id).state)),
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
        'New benchmark from the app: nobody is on it until an agent is told',
        [
          start('duane', { agent: 'duane' }),
          meanwhile('Duane presses New benchmark in the app, fills in the name and what it should measure, and creates it', (w) => {
            w.call('create_benchmark', { benchmark_id: 'sql-tune', measures: 'Whether an agent can speed up a slow SQL query without changing its result', as: 'human' }, 'duane');
          }),
          expect('BUILD-CREATE', 'the benchmark exists with duane as owner, a build already started, and no measurement type or scorer yet', (s) => s.benchmarks['sql-tune'].owner === 'duane' && !!s.builds['sql-tune'] && s.benchmarks['sql-tune'].measurement_class === null && s.benchmarks['sql-tune'].official_scorer === null),
          expect('BUILD-PRESENCE', 'the first step is the agent\'s but no agent has touched the build: the state is no_agent, never picked up, with a line to paste', (s) => { const n = turnState(s, 'sql-tune'); return n.state === 'no_agent' && n.reason === 'never' && n.step === 'writeup' && /benchmark build for sql-tune/.test(n.paste); }),
          user('Work on the Theorycraft benchmark build for sql-tune: read the build and do the next step.'),
          call('read_benchmark_build', { benchmark_id: 'sql-tune' }),
          expect('BUILD-PRESENCE', 'the agent\'s first call flips the build to agent_working, by duane\'s agent, since 10:42', (_s, last) => last.now.state === 'agent_working' && last.now.by === 'duane' && last.now.since === '10:42'),
          expect('BUILD-TURN', 'the read names the current step (1, write-up) and what to do on it', (_s, last) => last.now.step === 'writeup' && last.now.step_no === 1 && /Draft the write-up/.test(last.now.doing) && stepOf(last, 'writeup').status === 'current' && stepOf(last, 'scoring').status === 'todo'),
          say('I have picked up the build for sql-tune. It is at step 1 of 7, the write-up, which is mine to draft. The app now shows me as working on it; I will tell you when the draft is ready for you to read.'),
          stop(),
        ],
      ),
      scene(
        'Start a build on an existing benchmark: the steps appear and the ledger fills in what it knows',
        [
          start('duane', { agent: 'duane' }),
          user('I want to turn promql-fix into a proper benchmark. Where do we start?'),
          call('create_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-STANDARD', 'mvb-v1 arrives as 16 criteria in seven steps, each citing its source; the judge check is n/a for a test battery', (_s, last) => last.standard === 'mvb-v1' && last.criteria.length === 16 && last.steps.map((x) => x.step).join() === 'writeup,scoring,tasks,grader,pilot,review,sensitivity' && last.criteria.every((c) => has(c.source)) && row(last, 'JUDGE-LABELS').status === 'n/a'),
          expect('BUILD-OBSERVED', 'the hidden split and the pinned version are already met, read from the ledger with no evidence recorded', (s, last) => row(last, 'HOLDOUT').status === 'met' && row(last, 'HOLDOUT').observed.hidden_items === 4 && row(last, 'RELEASE-PIN').status === 'met' && Object.keys(s.builds['promql-fix'].evidence).length === 0),
          expect('BUILD-SCORING', 'scoring setup is unmet and says what is missing: the control type and the baseline model', (_s, last) => row(last, 'SCORING-SETUP').status === 'unmet' && row(last, 'SCORING-SETUP').why === 'control_type is not set; baseline_model is not set'),
          expect('BUILD-TURN', 'the build is on step 1 with the agent working', (_s, last) => last.now.state === 'agent_working' && last.now.step === 'writeup'),
          expect('BUILD-READINESS', 'readiness is draft and the next step is the write-up', (_s, last) => last.readiness === 'draft' && last.next.criterion_id === 'CONSTRUCT' && last.next.step === 'writeup'),
          say('I started a build for promql-fix against the minimum standard. It has seven steps: write-up, scoring setup, tasks, grader, pilot runs, review and sensitivity. Two things are already ticked from the ledger, the hidden split and the pinned version. I am on step 1 now, drafting the write-up from the repo.'),
          stop(),
        ],
        [
          scene(
            'The agent drafts the write-up and it becomes the owner\'s turn',
            [
              user('Go ahead.'),
              call('set_build_activity', { benchmark_id: 'promql-fix', note: 'Drafting the write-up from README.md and tasks/' }),
              expect('BUILD-PRESENCE', 'the agent-working box carries the note of what the agent is doing', (_s, last) => last.now.state === 'agent_working' && /Drafting the write-up/.test(last.now.note)),
              call('record_build_evidence', ev('CONSTRUCT')),
              expect('BUILD-WRITEUP', 'the draft is recorded as revision 1 with all five fields, and is not met yet: it awaits the owner', (_s, last) => row(last, 'CONSTRUCT').status === 'unmet' && /awaits the owner/.test(row(last, 'CONSTRUCT').why) && row(last, 'CONSTRUCT').evidence.revision === 1 && has(row(last, 'CONSTRUCT').evidence.interpretation)),
              expect('BUILD-TURN', 'the state is now your_turn on the write-up, with the default action to read the draft; it cannot be handed to an agent', (_s, last) => last.now.state === 'your_turn' && last.now.step === 'writeup' && /ask for a change, or accept it/.test(last.now.action) && last.now.can_hand_to_agent === false),
              say('The draft write-up for promql-fix is ready for you:\n\n- **Measures:** repairing a broken PromQL query so it returns the intended series.\n- **Out of scope:** writing queries from scratch; dashboard design.\n- **Claim:** this task only.\n- **Reading a score:** more repaired queries; it says nothing about query authoring.\n\nIt is your turn: tell me what to change, here or in the app, or accept it.'),
              stop(),
            ],
            [
              scene(
                'The owner sends a change from the app and the turn goes back to the agent',
                [
                  meanwhile('Duane types "Alerting rules should be out of scope too." in the app and presses Send', (w) => {
                    w.call('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Alerting rules should be out of scope too.', as: 'human' }, 'duane');
                  }),
                  expect('BUILD-TURN', 'pressing Send hands the turn back: the state is agent_working and what it is doing is the owner\'s instruction', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && /Alerting rules should be out of scope too/.test(n.doing); }),
                  user('I sent you a change from the app.'),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-WRITEUP', 'the agent reads the pending change with who asked and when', (_s, last) => last.writeup.pending.text === 'Alerting rules should be out of scope too.' && last.writeup.pending.by === 'duane' && last.writeup.pending.at === '10:42'),
                  call('record_build_evidence', ev('CONSTRUCT', { ...EVIDENCE.CONSTRUCT, exclusions: 'Writing queries from scratch; dashboard design; alerting rules' })),
                  expect('BUILD-WRITEUP', 'the revised draft is revision 2 after 1 round of changes, the instruction is cleared, and it awaits the owner again', (_s, last) => row(last, 'CONSTRUCT').evidence.revision === 2 && /alerting rules/.test(row(last, 'CONSTRUCT').evidence.exclusions) && last.writeup.rounds_of_changes === 1 && last.writeup.pending === null && row(last, 'CONSTRUCT').status === 'unmet'),
                  expect('BUILD-TURN', 'it is the owner\'s turn again, with the same action as before', (_s, last) => last.now.state === 'your_turn' && /ask for a change, or accept it/.test(last.now.action)),
                  say('Done: alerting rules are now out of scope. The revised write-up is back with you to read; ask for another change or accept it.'),
                  stop(),
                ],
                [
                  scene(
                    'Accepted, scoring set up, built to pilot-ready, and the first pilot run reports as it goes',
                    [
                      user('Looks right. Stochastic control, Sonnet as the baseline. Then build the rest and start the pilot.'),
                      call('accept_writeup', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-WRITEUP', 'accepting meets the write-up criterion and the step is done', (_s, last) => row(last, 'CONSTRUCT').status === 'met' && last.writeup.accepted === true && stepOf(last, 'writeup').status === 'done'),
                      call('configure_benchmark', { benchmark_id: 'promql-fix', control_type: 'stochastic', baseline_model: 'sonnet-5' }),
                      call('record_build_evidence', ev('REFERENCE-SOLUTIONS')),
                      expect('BUILD-SCORING', 'scoring setup is met from the benchmark fields: the scorer fits a test battery, control type and baseline are chosen', (_s, last) => row(last, 'SCORING-SETUP').status === 'met' && row(last, 'SCORING-SETUP').observed.baseline_model === 'sonnet-5' && stepOf(last, 'scoring').status === 'done'),
                      call('record_build_evidence', ev('ISOLATION')),
                      call('submit_review', { benchmark_id: 'promql-fix', queue: 'item_review', reviews: FAIR }),
                      expect('BUILD-REVIEW', 'the agent reviews all six items for fairness through the queue; the criterion reports six reviews by an agent, none by a person', (_s, last) => last.ok === true && last.by_kind === 'agent' && last.criterion.status === 'met' && last.criterion.observed.by_kind.agent === 6 && last.criterion.observed.by_kind.human === 0),
                      call('record_build_evidence', ev('GRADER-CONTROLS')),
                      expect('BUILD-EVIDENCE', 'each built criterion is met by evidence that names its artifact and the version it was gathered on', (_s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(last, id).status === 'met' && has(row(last, id).evidence.ref) && row(last, id).evidence.benchmark_rev === 'v1')),
                      expect('BUILD-READINESS', 'with write-up, scoring, tasks and grader met the build is pilot_ready, on step 5 with the agent working', (_s, last) => last.readiness === 'pilot_ready' && last.next.criterion_id === 'CONTROL-N' && last.now.state === 'agent_working' && last.now.step === 'pilot'),
                      call('record_run', { run_id: 'pilot-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'pilot', status: 'running' }),
                      call('update_run_status', { run_id: 'pilot-1', phase: 'agent working', items_done: 3, outcomes: pilotOutcomes(0).slice(0, 3) }),
                      call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                      expect('BUILD-RUN-STATUS', 'the pilot step shows pilot-1 running: its phase, 3 of 6 items done, 2 passed so far, last report 10:42, not stalled', (_s, last) => { const r = row(last, 'CONTROL-N').observed.running[0]; return r.run_id === 'pilot-1' && r.phase === 'agent working' && r.items_done === 3 && r.items_total === 6 && r.passed_so_far === 2 && r.last_update === '10:42' && r.stalled === false; }),
                      expect('BUILD-RUN-STATUS', 'the outcomes so far count towards nothing: there are still 0 CONTROL runs and no headroom reading', (_s, last) => row(last, 'CONTROL-N').observed.controls === 0 && row(last, 'HEADROOM').observed.controls === 0),
                      call('complete_run', { run_id: 'pilot-1', outcomes: pilotOutcomes(0) }),
                      expect('BUILD-RUN-STATUS', 'once the run completes it counts: 1 CONTROL run on v1', (_s, last) => last.ok === true && last.status === 'ok' && last.controls_on_rev === 1),
                      say('promql-fix is **pilot-ready** and the pilot has started.\n\n- **Write-up:** accepted.\n- **Scoring:** jeffreys_net_bits, stochastic control, Sonnet as the baseline.\n- **Tasks and grader:** all six items have a passing reference solution, I reviewed each for fairness, and the grader passed its four controls.\n- **Pilot:** 1 of 10 baseline runs is in. Each run reports as it goes, so you can watch them in the app.\n\nI will tell you when all 10 are in.'),
                      stop(),
                    ],
                  ),
                ],
              ),
            ],
          ),
          scene(
            'A grader that passes a do-nothing agent is refused',
            [
              user('Record the grader controls: reference 1.0, the do-nothing agent got 0.17, alternative 1.0, lazy patch 0.'),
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
            'A scorer that does not fit the measurement type is refused',
            [
              user('Score it with lit_discovery_eval.'),
              call('configure_benchmark', { benchmark_id: 'promql-fix', official_scorer: 'lit_discovery_eval' }),
              expect('BUILD-SCORING', 'the change is refused with class_scorer_mismatch and names the scorer that fits a test battery', (s, last) => last.ok === false && last.code === 'class_scorer_mismatch' && last.details.fits.join() === 'jeffreys_net_bits' && s.benchmarks['promql-fix'].official_scorer === 'jeffreys_net_bits'),
              say('That scorer is for judge-scored and continuous benchmarks. promql-fix is a pass/fail test battery, so it stays on jeffreys_net_bits.'),
              stop(),
            ],
          ),
          scene(
            'The owner designs their own scorer with the agent and it is selected automatically',
            [
              user('I want my own scorer for this one: credit for a repaired query, a penalty when the fix changes the labels.'),
              call('register_scorer', { scorer_id: 'promql_repair_bits', classes: ['binary_battery'], floor: 0, for_benchmark: 'promql-fix' }),
              expect('BUILD-SCORING', 'a scorer that declares no ceiling is refused with scorer_bounds_missing and is not registered', (s, last) => last.ok === false && last.code === 'scorer_bounds_missing' && last.details.missing.join() === 'ceiling' && !s.scorers.promql_repair_bits),
              call('register_scorer', { scorer_id: 'promql_repair_bits', classes: ['binary_battery'], floor: 0, ceiling: 'data_dependent', for_benchmark: 'promql-fix' }),
              expect('BUILD-SCORING', 'with both bounds declared it is registered and already selected on promql-fix', (s, last) => last.ok === true && last.selected_on === 'promql-fix' && s.benchmarks['promql-fix'].official_scorer === 'promql_repair_bits'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-SCORING', 'the scoring step shows the new scorer and no complaint about it; only the control type and baseline are still missing', (_s, last) => row(last, 'SCORING-SETUP').observed.official_scorer === 'promql_repair_bits' && row(last, 'SCORING-SETUP').why === 'control_type is not set; baseline_model is not set'),
              say('Your scorer is registered as promql_repair_bits and is already selected on promql-fix; the app shows it in the scoring step. It scores a pass/fail battery, floors at 0, and its ceiling depends on how many items there are. Two choices are still yours in that step: the control type and the baseline model.'),
              stop(),
            ],
          ),
        ],
      ),
      scene(
        'Checking the judge: 30 blind labels, with the judge\'s verdicts hidden until the end',
        [
          start('duane', { agent: 'duane' }),
          user('Start a build for lit-review and check its judge for me.'),
          call('create_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-STANDARD', 'for a judge-scored benchmark the judge check applies and is unmet at 0 of 30', (_s, last) => row(last, 'JUDGE-LABELS').status === 'unmet' && /0 of 30/.test(row(last, 'JUDGE-LABELS').why)),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'the queue offers 34 sampled outputs, takes pass, fail or cant_tell, and shows no judge verdict', (_s, last) => last.queues[0].entries.length === 34 && last.queues[0].verdicts.join() === 'pass,fail,cant_tell' && last.queues[0].entries.every((e) => !('judge_verdict' in e))),
          call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', reviews: labels(1, 12) }),
          expect('BUILD-JUDGE-CHECK', 'after 12 outputs, one of them a cannot-tell, 11 count: the check is unmet at 11 of 30 and no agreement is shown yet', (_s, last) => last.criterion.status === 'unmet' && /11 of 30/.test(last.criterion.why) && last.criterion.observed.skipped === 1 && last.criterion.observed.agree === null && last.criterion.observed.disagreements === null),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'the judge\'s verdicts stay hidden on the outputs already labelled', (_s, last) => last.queues[0].entries.filter((e) => e.reviewed).length === 12 && last.queues[0].entries.every((e) => !('judge_verdict' in e))),
          call('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', reviews: labels(13, 31) }),
          expect('BUILD-JUDGE-CHECK', 'at 30 counted labels the check is met and the result appears: 27 agree, kappa above 0.7, three disagreements named', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.labelled === 30 && last.criterion.observed.agree === 27 && last.criterion.observed.kappa > 0.7 && last.criterion.observed.disagreements.join() === 'out-03,out-11,out-25'),
          expect('BUILD-REVIEW', 'all 31 verdicts, the cannot-tell included, are recorded as given by an agent', (_s, last) => last.criterion.observed.by_kind.agent === 31 && last.criterion.observed.by_kind.human === 0),
          call('read_review_queue', { benchmark_id: 'lit-review', queue: 'judge_labels' }),
          expect('BUILD-JUDGE-CHECK', 'now the judge\'s verdict shows beside each labelled output', (_s, last) => last.queues[0].entries.filter((e) => e.reviewed).every((e) => 'judge_verdict' in e) && last.queues[0].entries.find((e) => e.entry_id === 'out-03').judge_verdict === 'pass'),
          say('I labelled 30 sampled lit-review outputs without seeing the judge\'s verdicts, and skipped one I could not call. We agree on 27 of 30, so the judge check is met.\n\nThe three disagreements are worth a look:\n\n- **out-03 and out-11:** the judge passed them; I failed both because the summary states a result the paper does not report.\n- **out-25:** the judge failed it; I passed it, since it names the result and how it was measured.\n\nThe first two suggest the judge is lenient on invented claims. The labels are mine, an agent\'s; you can re-label any of them in the app.'),
          stop(),
        ],
      ),
    ],
    '2. From pilot to version 1': [
      scene(
        'After the pilot: the ledger has measured the baseline and the review is the owner\'s turn',
        [
          start('duane', { agent: 'duane' }),
          user('The 10 baseline runs on promql-fix are in. Where does the build stand?'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-OBSERVED', 'CONTROL count, headroom and item spread are met from the 10 pilot runs (mean 0.5 in band, 4 of 6 items can move) with no evidence recorded', (s, last) => row(last, 'CONTROL-N').status === 'met' && row(last, 'HEADROOM').observed.control_mean === 0.5 && row(last, 'ITEM-SPREAD').status === 'met' && row(last, 'ITEM-SPREAD').observed.movable_items === 4 && !s.builds['promql-fix'].evidence.HEADROOM),
          expect('BUILD-ITEM-TRIAGE', 'hid_04, which 0 of 10 CONTROL runs passed, is listed as untriaged and blocks', (_s, last) => row(last, 'DEAD-ITEMS').status === 'unmet' && row(last, 'DEAD-ITEMS').observed.untriaged.join() === 'hid_04'),
          expect('BUILD-TURN', 'the build is on step 6, review, and it is the owner\'s turn; this one can be handed to an agent', (_s, last) => last.now.state === 'your_turn' && last.now.step === 'review' && last.now.step_no === 6 && last.now.can_hand_to_agent === true && stepOf(last, 'pilot').status === 'done'),
          expect('BUILD-READINESS', 'the build is pilot_ready with four criteria blocking, checking the grader first', (_s, last) => last.readiness === 'pilot_ready' && last.blocking.join() === 'PILOT-AUDIT,DEAD-ITEMS,ENGINE,DELTA-MIN' && last.next.criterion_id === 'PILOT-AUDIT'),
          say('promql-fix is **pilot-ready**, with four things left before version 1.\n\n- **Measured and fine:** 10 baseline runs, mean pass rate 0.5, inside the 0.2 to 0.75 band. 4 of 6 items can move.\n- **Review, your turn:** check the grader on one full baseline run, and decide on hid_04, which passed in 0 of 10 runs.\n- **Your settings:** the inference engine and delta_min.\n\nYou can do the reviews in the app, or I can do them.'),
          stop(),
        ],
        [
          scene(
            'Finish version 1: the agent does both reviews and the owner\'s settings go in',
            [
              user('Do the reviews. Use hodges_lehmann and set delta_min to 0.9 bits.'),
              call('set_build_activity', { benchmark_id: 'promql-fix', note: 'Checking the grader on pilot-1 and looking at hid_04' }),
              call('read_review_queue', { benchmark_id: 'promql-fix', queue: 'pilot_audit' }),
              expect('BUILD-REVIEW', 'the grader check holds the six outcomes of one full baseline run, passes and failures alike', (_s, last) => last.queues[0].entries.length === 6 && last.queues[0].entries.every((e) => e.run_id === 'pilot-1') && last.queues[0].entries.filter((e) => e.outcome === 'passed').length === 3),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-REVIEW', 'with all six outcomes judged right the grader check is met: 6 right, no grader errors', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.grader_right === 6 && last.criterion.observed.grader_errors.length === 0),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Reference solution passes; needs a subquery rewrite no baseline run attempted' }] }),
              expect('BUILD-ITEM-TRIAGE', 'triaged as hard_but_valid with a note, hid_04 stops blocking and stays listed as never passed', (_s, last) => last.criterion.status === 'met' && last.criterion.observed.never_passed.join() === 'hid_04'),
              expect('BUILD-TURN', 'with review done the build moves to step 7 and it is the owner\'s turn for the two settings', (_s, last) => last.now.state === 'your_turn' && last.now.step === 'sensitivity' && last.now.can_hand_to_agent === false),
              call('configure_benchmark', { benchmark_id: 'promql-fix', inference_engine: 'hodges_lehmann' }),
              call('set_delta_min', { benchmark_id: 'promql-fix', delta_min: 0.9 }),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-READINESS', 'nothing is unmet or stale, so the build is scored_ready, every step is done and the state is done', (_s, last) => last.readiness === 'scored_ready' && last.blocking.length === 0 && last.next === null && last.steps.every((x) => x.status === 'done') && last.now.state === 'done'),
              expect('BUILD-OBSERVED', 'engine and delta_min read as met from the benchmark fields, not from evidence', (s, last) => row(last, 'ENGINE').observed.inference_engine === 'hodges_lehmann' && row(last, 'DELTA-MIN').observed.delta_min === 0.9 && !s.builds['promql-fix'].evidence['DELTA-MIN']),
              call('record_run', { run_id: 'w1-control-1', benchmark_id: 'promql-fix', arm: 'CONTROL', stage: 'scored', outcomes: pilotOutcomes(0) }),
              expect('BUILD-FILTER', 'a scored run on the scored_ready benchmark carries below_standard: false', (_s, last) => last.ok === true && last.below_standard === false && last.build_readiness === 'scored_ready'),
              say('promql-fix **version 1 is complete** and ready for scored waves: all 15 applicable criteria are met, none waived.\n\n- **Grader check:** I read all six outcomes of pilot-1; each pass and each failure was the right call.\n- **hid_04:** hard but valid. The reference solution passes; it needs a subquery rewrite no baseline run tried.\n- **Settings:** hodges_lehmann, delta_min 0.9 bits.\n\nBoth reviews are recorded as mine, an agent\'s. The first scored baseline run is in and counts in full.'),
              stop(),
            ],
            [
              scene(
                'A new benchmark version makes evidence stale and stops counting old reviews',
                [
                  user('I tightened two task prompts. Publish that as v2 at f7e8d9c.'),
                  call('create_benchmark_version', { benchmark_id: 'promql-fix', rev: 'v2', commit: 'f7e8d9c' }),
                  call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
                  expect('BUILD-REV-SCOPED', 'evidence gathered on v1 reads as stale on v2, while the accepted write-up and the scoring setup carry over', (_s, last) => ['REFERENCE-SOLUTIONS', 'ISOLATION', 'GRADER-CONTROLS'].every((id) => row(last, id).status === 'stale') && row(last, 'CONSTRUCT').status === 'met' && row(last, 'SCORING-SETUP').status === 'met'),
                  expect('BUILD-REV-SCOPED', 'reviews given on v1 no longer count: item review is back to 0 of 6', (_s, last) => row(last, 'ITEM-REVIEW').status === 'unmet' && row(last, 'ITEM-REVIEW').observed.reviewed === 0),
                  expect('BUILD-REV-SCOPED', 'observed criteria read only v2 runs: there are none, so CONTROL count and headroom are unmet again', (_s, last) => row(last, 'CONTROL-N').status === 'unmet' && row(last, 'CONTROL-N').observed.controls === 0 && row(last, 'HEADROOM').status === 'unmet'),
                  expect('BUILD-READINESS', 'readiness falls back to draft and the build is back on step 3 with the agent working', (_s, last) => last.readiness === 'draft' && last.now.state === 'agent_working' && last.now.step === 'tasks' && stepOf(last, 'writeup').status === 'done' && stepOf(last, 'scoring').status === 'done'),
                  say('v2 is published, and the build is back to **draft** at step 3. The write-up and scoring setup carry over. Everything gathered on v1 has to be redone on v2: reference solutions, isolation, the item review, grader controls, the baseline runs and the reviews that follow them. I am starting on the tasks now.'),
                  stop(),
                ],
              ),
            ],
          ),
          scene(
            'The owner hands the grader check to an agent from the app',
            [
              meanwhile('Duane presses "Hand to an agent" on the grader check in the app', (w) => {
                w.call('hand_review_to_agent', { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' }, 'duane');
              }),
              expect('BUILD-TURN', 'the review is now the agent\'s turn: the state is agent_working on step 6', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'agent_working' && n.step === 'review'; }),
              user('I handed you the grader check in the app.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: ITEMS.map((id) => ({ entry_id: 'pilot-1/' + id, verdict: 'outcome_right' })) }),
              expect('BUILD-TURN', 'when the agent finishes the handed check, the next review was not handed on, so it is the owner\'s turn again', (_s, last) => last.criterion.status === 'met' && last.now.state === 'your_turn' && last.now.criterion_id === 'DEAD-ITEMS' && last.now.can_hand_to_agent === true),
              say('The grader check is done: I read all six outcomes of pilot-1 and the grader called each one right. The next review is yours: hid_04 passed in 0 of 10 runs and needs a decision, hard or broken. You can hand that to me as well.'),
              stop(),
            ],
          ),
          scene(
            'A grader check that finds a grader error is recorded and blocks',
            [
              user('Check the grader on pilot-1.'),
              call('submit_review', { benchmark_id: 'promql-fix', queue: 'pilot_audit', reviews: [{ entry_id: 'pilot-1/hid_02', verdict: 'grader_error', note: 'The agent returned the right three series; the grader compares label order and rejected them' }] }),
              expect('BUILD-REVIEW', 'the verdict is recorded with its note, and the check is unmet naming the outcome that was a grader error', (s, last) => last.ok === true && last.criterion.status === 'unmet' && /1 outcome was a grader error \(pilot-1\/hid_02\)/.test(last.criterion.why) && s.builds['promql-fix'].reviews.pilot_audit['pilot-1/hid_02'].by_kind === 'agent'),
              say('I stopped at the fourth outcome. On hid_02 the agent returned the right three series, but the grader compares label order and rejected them. That is a grader error, so the check can\'t pass on this version: the grader needs fixing and a new version published.'),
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
            'The owner decides the never-passed item in the app',
            [
              meanwhile('Duane opens the review in the app and marks hid_04 as hard but valid', (w) => {
                w.call('submit_review', { benchmark_id: 'promql-fix', queue: 'dead_items', as: 'human', reviews: [{ entry_id: 'hid_04', verdict: 'hard_but_valid', note: 'Checked the reference solution by hand' }] }, 'duane');
              }),
              user('I looked at hid_04 in the app. What is left?'),
              call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
              expect('BUILD-REVIEW', 'the never-passed item is met by a review recorded as given by a person', (_s, last) => row(last, 'DEAD-ITEMS').status === 'met' && row(last, 'DEAD-ITEMS').observed.by_kind.human === 1 && row(last, 'DEAD-ITEMS').observed.by_kind.agent === 0),
              say('Your decision on hid_04 is in: hard but valid, recorded as yours. Three things are left: the grader check on one baseline run, the inference engine and delta_min.'),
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
          user('Waive the grader check on promql-fix so we can get going.'),
          call('waive_build_criterion', { benchmark_id: 'promql-fix', criterion_id: 'PILOT-AUDIT', reason: 'In a hurry' }),
          expect('BUILD-WAIVER', 'ana is refused with not_owner and no waiver is stored', (s, last) => last.ok === false && last.code === 'not_owner' && last.details.owner === 'duane' && !s.builds['promql-fix'].waivers['PILOT-AUDIT']),
          say('I can\'t waive that. promql-fix belongs to duane, and only the owner waives a criterion.'),
          stop(),
        ],
      ),
    ],
    '3. When the agent is not there': [
      scene(
        'The agent went quiet mid-step: the build says so, and a pasted line resumes it',
        [
          start('duane', { agent: 'duane' }),
          expect('BUILD-PRESENCE', 'at 11:33, 14 minutes after the agent\'s last call, the build reads no_agent: gone quiet, last seen 11:19, with what it was doing and a line to paste', (s) => { const n = turnState(s, 'promql-fix'); return n.state === 'no_agent' && n.reason === 'quiet' && n.last_seen === '11:19' && /Writing reference solutions/.test(n.was_doing) && n.step === 'tasks' && /carry on from step 3/.test(n.paste); }),
          user('Resume the Theorycraft benchmark build for promql-fix: read the build and carry on from step 3.'),
          call('read_benchmark_build', { benchmark_id: 'promql-fix' }),
          expect('BUILD-PRESENCE', 'the first call makes it agent_working again, since 11:33, with the earlier work still recorded', (_s, last) => last.now.state === 'agent_working' && last.now.since === '11:33' && last.now.step === 'tasks' && row(last, 'CONSTRUCT').status === 'met'),
          call('record_build_evidence', ev('REFERENCE-SOLUTIONS')),
          expect('BUILD-EVIDENCE', 'the resumed agent records the reference solutions and the criterion is met', (_s, last) => row(last, 'REFERENCE-SOLUTIONS').status === 'met'),
          say('I have picked the build for promql-fix back up at step 3. Nothing was lost: the accepted write-up and the scoring setup were already recorded. All six reference solutions now pass; the sandbox check and the fairness review are next.'),
          stop(),
        ],
      ),
      scene(
        'The agent was signed out: the build says so until it reconnects',
        [
          start('duane', { agent: 'duane' }),
          expect('BUILD-PRESENCE', 'the build reads no_agent: signed out since 11:30 with 3 calls refused, and a line to paste once it is signed in again', (s) => { const n = turnState(s, 'lit-review'); return n.state === 'no_agent' && n.reason === 'signed_out' && n.since === '11:30' && n.refused_calls === 3 && /benchmark build for lit-review/.test(n.paste); }),
          user('I signed you back in. Resume the Theorycraft benchmark build for lit-review: read the build and carry on from step 1.'),
          call('read_benchmark_build', { benchmark_id: 'lit-review' }),
          expect('BUILD-PRESENCE', 'with a working sign-in the next call clears it: agent_working on step 1', (_s, last) => last.now.state === 'agent_working' && last.now.step === 'writeup'),
          say('I am signed in again and back on the lit-review build at step 1, the write-up. The three calls that were refused changed nothing, so I am redoing them now.'),
          stop(),
        ],
      ),
    ],
  },
});
