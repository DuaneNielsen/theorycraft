// Generates tests/fixtures/pooled_lift_expected.json: the Questions view's pooled logit lift of each fixture question
// (tests/fixtures/pooled_lift_questions.json), computed by the viewer's own JavaScript as it was before the ledger took
// it over. tests/pooled_lift_viewer.rs checks the ledger's port (src/pooled_lift.rs) against the output.
//
// The functions logitClamped, sampleVarOf, medianOf and metaPoolLogitLift come from ui/app.js at ab13513354ac itself (run
// in a vm); the study, verdict and ordering lines were inline in renderQuestionsView and are copied below verbatim
// (app.js ab13513354ac lines 1148-1174, 1239-1291, 1353-1357 and 1440), with logGapByKey, MODELS and activeQSet built
// from the fixture.
//
// Regenerate (from the repo root): node tests/pooled_lift_expected.cjs [path/to/app.js]
// With no path it reads app.js at ab13513354ac through git show.
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const appJs = process.argv[2]
  ? fs.readFileSync(process.argv[2], 'utf8')
  : execFileSync('git', ['show', 'ab13513354ac:ui/app.js'], { encoding: 'utf8', maxBuffer: 64 << 20 });
const ctx = vm.createContext({
  URL,
  URLSearchParams,
  location: { href: 'https://theorycraft.test/' },
  document: { addEventListener() {}, getElementById: () => ({ classList: { add() {}, remove() {}, toggle() {} } }), querySelectorAll: () => [] },
  fetch: async () => ({ ok: true, status: 200, json: async () => ({}) }),
});
vm.runInContext(appJs, ctx);
const { logitClamped, sampleVarOf, medianOf, metaPoolLogitLift } = ctx;
for (const [n, f] of Object.entries({ logitClamped, sampleVarOf, medianOf, metaPoolLogitLift })) {
  if (typeof f !== 'function') throw new Error(n + ' is not defined by this app.js');
}

const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, 'fixtures', 'pooled_lift_questions.json'), 'utf8'));

function viewerPooling(q) {
  const MODELS = q.models.map((id) => ({ id }));
  const logGapByKey = {};
  const benchActive = {};
  for (const b of q.benchmarks) {
    benchActive[b.benchmark_id] = b.active;
    for (const m of MODELS) {
      const ranking = b.rankings[m.id];
      if (ranking === undefined) continue;
      logGapByKey[`${b.benchmark_id}::${m.id}`] = { modelId: m.id, isLogGap: b.is_log_gap, ranking };
    }
  }
  const rawQBenches = q.benchmarks.map((b) => b.benchmark_id);
  const qTheories = q.theory_ids;

  // --- app.js ab13513354ac, renderQuestionsView (verbatim from here) ---
  const benchCtrlMed = {};
  for (const bid of rawQBenches) {
    let hardest = Infinity;
    for (const m of MODELS) {
      const entry = logGapByKey[`${bid}::${m.id}`];
      const ranking = entry && entry.ranking;
      if (!ranking || !ranking.control_n) continue;
      const cVals = (ranking.control_values || []).filter((v) => Number.isFinite(v));
      const cMed = ranking.control_median !== null && ranking.control_median !== undefined ? ranking.control_median : medianOf(cVals);
      if (Number.isFinite(cMed) && cMed < hardest) hardest = cMed;
    }
    benchCtrlMed[bid] = hardest;
  }
  const qBenches = [...rawQBenches].sort((a, b) => {
    const da = benchCtrlMed[a];
    const db = benchCtrlMed[b];
    if (da !== db) return da - db;
    return a.localeCompare(b);
  });
  const activeQSet = new Set(qBenches.filter((bid) => benchActive[bid]));

  const theoryRowObjs = qTheories.map((tid) => {
    let allMinVals = [];
    let allMaxVals = [];
    const dlStudies = [];
    for (const bid of qBenches) {
      for (const m of MODELS) {
        const entry = logGapByKey[`${bid}::${m.id}`];
        const ranking = entry && entry.ranking;
        const row = ranking && (ranking.rankings || []).find((r) => r.theory_id === tid);
        if (!row) continue;
        const vals = row.treatment_values || [];
        const ctrlVals = (ranking && ranking.control_values) || [];
        if (entry.isLogGap && vals.length > 0 && ctrlVals.length > 0 && activeQSet.has(bid)) {
          allMinVals.push(Math.min(...vals));
          allMaxVals.push(Math.max(...vals));
          const cLogits = ctrlVals.map(logitClamped);
          const tLogits = vals.map(logitClamped);
          const cMean = cLogits.reduce((a, b) => a + b, 0) / cLogits.length;
          const tMean = tLogits.reduce((a, b) => a + b, 0) / tLogits.length;
          const logitDelta = tMean - cMean;
          const varC = Math.max(sampleVarOf(cLogits), 0.04);
          const varT = tLogits.length >= 2 ? Math.max(sampleVarOf(tLogits), 0.04) : varC;
          const vJ = varT / tLogits.length + varC / cLogits.length;
          dlStudies.push({ bid: `${bid}::${m.id}`, delta: logitDelta, variance: vJ, n: vals.length });
        }
      }
    }
    const pooledRaw = metaPoolLogitLift(dlStudies);
    const hasPoweredStudy = dlStudies.some((s) => (s.n || 0) >= 2);
    const pooled = pooledRaw
      ? { ...pooledRaw, verdict: hasPoweredStudy ? pooledRaw.verdict : 'NEEDS_RUNS' }
      : null;
    const aggMin = allMinVals.length > 0 ? Math.min(...allMinVals) : null;
    const aggMax = allMaxVals.length > 0 ? Math.max(...allMaxVals) : null;
    const aggMid = aggMin !== null && aggMax !== null ? 0.5 * (aggMin + aggMax) : -1;
    const sortScore = pooled ? (hasPoweredStudy ? pooled.delta : -500 + pooled.delta) : -999;
    return { tid, pooled, hasPoweredStudy, dlStudies, min: aggMin, max: aggMax, mid: aggMid, sortScore };
  });
  theoryRowObjs.sort((a, b) => b.sortScore - a.sortScore || b.mid - a.mid);
  // --- end of the verbatim lines ---

  const lead = theoryRowObjs.find((o) => o.pooled) || null;
  return {
    question_id: q.question_id,
    benchmark_order: qBenches,
    lead: lead ? lead.tid : null,
    theories: theoryRowObjs.map((o) => ({
      theory_id: o.tid,
      pooled: o.pooled
        ? { k: o.pooled.k, delta: o.pooled.delta, se: o.pooled.se, ci90: o.pooled.ci90, tau2: o.pooled.tau2, i2_pct: o.pooled.i2Pct, verdict: o.pooled.verdict, weights_pct: o.pooled.weightsPct }
        : null,
      has_powered_study: o.hasPoweredStudy,
      sort_score: o.sortScore,
      treatment_min: o.min,
      treatment_max: o.max,
      treatment_mid: o.mid,
      studies: o.dlStudies.map((s) => ({ study: s.bid, delta: s.delta, variance: s.variance, n: s.n })),
    })),
  };
}

const out = { _doc: 'Generated by tests/pooled_lift_expected.cjs from the viewer JavaScript at ab13513354ac; do not edit by hand.', questions: fixture.questions.map(viewerPooling) };
fs.writeFileSync(path.join(__dirname, 'fixtures', 'pooled_lift_expected.json'), JSON.stringify(out, null, 2) + '\n');
console.log('wrote tests/fixtures/pooled_lift_expected.json:', out.questions.map((q) => q.question_id + ' lead ' + q.lead).join(', '));
