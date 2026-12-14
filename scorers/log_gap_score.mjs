#!/usr/bin/env node
/**
 * FantasticML Log-Gap Closure Scorer (arXiv:2612.03329, Eq. 1).
 *
 * Normalizes any benchmark (pass/fail, bits-per-base, speedup multiplier) onto a single
 * anchor-free [0, 1] progress scale without heuristic SOTA anchors:
 *
 *   s(x) = max(0, ln((g(x_s) + f) / (g(x) + f)) / ln((g(x_s) + f) / f))
 *
 * where:
 *   x_s = zero-skill value (0.0 for pass rates, 2.0 bpb for raw DNA, 1.0 inverse-speedup)
 *   x_e = attainable physical limit (1.0 for pass rates, 0.0 bpb, 0.0 inverse-speedup)
 *   g(x) = |x_e - x| remaining gap to the limit
 *   f   = noise floor estimated from repeated CONTROL run-to-run SD (with sampling-error floor)
 */
import fs from 'node:fs';

if (process.argv.includes('--describe')) {
  process.stdout.write(JSON.stringify({
    scorer_id: 'log_gap_score',
    direction: 'higher',
    unit: 'log_gap_0_1',
    description: 'Distribution-free Log-Gap / Log-Speedup progress score [0, 1] using benchmark resolution floor (never agent-run SD).',
    explanation: "Puts every benchmark on one distribution-free 0 to 1 progress scale without Gaussian assumptions. For bounded benchmarks (pass rate 0..1, binary battery net bits all-fail..all-pass, DNA bits per base 2.0..0.0), applies FantasticML Eq. 1: s = clamp(ln((g0 + f) / (g + f)) / ln((g0 + f) / f), 0, 1), where f is the benchmark's evaluator resolution floor (half a test flip, or 0.005 bpb) — never the SD of agent control runs, so timeouts and failure sentinels never inflate scores. For multiplicative speedup benchmarks (speedup_eval), uses log-speedup between a 1x cutoff (<=1x or 0x timeout scores 0) and a ceiling C (default 100,000x): s = clamp(ln(max(1, speedup)) / ln(C), 0, 1).",
    doc: {"tagline":"Puts every benchmark on one distribution-free 0 to 1 progress scale, with zero Gaussian assumptions and no distortion from timeouts or sentinels.","inputs":[{"field":"outcomes[]","type":"list","meaning":"Read as a pass rate, net bits, bits per base, or multiplicative speedup, depending on the benchmark."},{"field":"benchmark.type / official_scorer / measurement_class","type":"text","meaning":"Choose the raw measure: binary battery -> bits, DNA -> bpb, speedup -> log_speedup, pass/fail -> pass_rate."}],"steps":[{"title":"Take the raw value x","text":"Pass rate (hidden split only when present), net bits, weighted bits per base, or mean speedup."},{"title":"Apply the distribution-free scale","text":"Bounded metrics use FantasticML Eq. 1 with the evaluator resolution floor f (half a test flip or 0.005 bpb). Multiplicative speedups use log-speedup between 1x cutoff (0%) and ceiling C (default 100,000x = 100%).","formula":"bounded: s = ln((g(x_s) + f) / (g(x) + f)) / ln((g(x_s) + f) / f)\nspeedup: s = ln(max(1, x)) / ln(C)\nvalue = clamp(s, 0, 1)"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"Progress from floor (0) to ceiling/limit (1)."},{"field":"details.mode","type":"text","meaning":"Which raw measure was used: pass_rate, bits, bpb or log_speedup."},{"field":"details.raw_x","type":"number","meaning":"The run's raw value x."},{"field":"details.zero_skill_xs / limit_xe","type":"number","meaning":"The floor and ceiling/limit of the scale for this mode."},{"field":"details.noise_floor_f","type":"number","meaning":"The benchmark evaluator's resolution floor (not agent-run SD)."}],"edge_cases":["Timeouts (0x) and out-of-bounds sentinels (e.g. 99 bpb) score 0 and never affect any other run's score.","Scores are model-independent: the same solution always gets the same progress score regardless of which model produced it."],"example":{"cell":"status","attrs":[],"benchmark":{"type":"spec_fidelity","official_scorer":"overall_pass_rate","measurement_class":"continuous"},"items":[{"id":"t1"},{"id":"t2"},{"id":"t3"},{"id":"t4"},{"id":"t5"},{"id":"t6"},{"id":"t7"},{"id":"t8"},{"id":"t9"},{"id":"t10"}],"control":["ppfpfpffpp","pfpppfpfpp","ppfpfpfppf","pfppfpppfp"],"runs":["pppppfpppp","ppfpfpffpp"]}},
    floor_kind: 'fixed', floor: 0, ceiling: 1, // the value is itself a progress score
  }));
  process.exit(0);
}

const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const bench = payload.benchmark || {};
const benchId = String(bench.benchmark_id || '');
const benchType = String(bench.type || 'spec_fidelity');
const officialScorer = String(bench.official_scorer || '');
const measurementClass = String(bench.measurement_class || '');

// A binary test battery is scored in jeffreys_net_bits (information gained against the CONTROL pass
// probabilities), so its log-gap progress is measured in bits too, not on the flat pass rate: zero-skill is the
// all-fail total (sum of fail_bits, strongly negative), the limit is the all-pass total (sum of pass_bits), both over
// the scored items (the hidden split only when a run has one, as jeffreys_net_bits does).
const priors = payload.priors || {};
function scoredOutcomes(run) {
  const all = run.outcomes || [];
  const hidden = all.filter((o) => o.split === 'hidden');
  return (hidden.length > 0 ? hidden : all).filter((o) => priors[o.item_id]);
}
const bitsItems = new Set(((payload.control_runs || [])[0] ? scoredOutcomes(payload.control_runs[0]) : []).map((o) => o.item_id));
const bitsMode = (measurementClass === 'binary_battery' || officialScorer === 'jeffreys_net_bits') && bitsItems.size > 0;
const bitsBounds = (() => {
  let fail = 0;
  let pass = 0;
  for (const id of bitsItems) {
    fail += priors[id].fail_bits;
    pass += priors[id].pass_bits;
  }
  return { xs: fail, xe: pass, flip: bitsItems.size > 0 ? (pass - fail) / bitsItems.size : 1 };
})();

function rawMetricAndMode(run) {
  const outcomes = run.outcomes || [];
  if (bitsMode) {
    let bits = 0;
    let n = 0;
    for (const o of scoredOutcomes(run)) {
      if (!bitsItems.has(o.item_id)) continue;
      bits += o.status === 'passed' ? priors[o.item_id].pass_bits : priors[o.item_id].fail_bits;
      n++;
    }
    return { val: bits, nItems: Math.max(n, 1), mode: 'bits' };
  }
  if (officialScorer === 'bpb_weighted_eval' || benchId === 'lossy-dna') {
    const evals = outcomes.filter((o) => o.split === 'eval' && o.numeric_value !== null && o.numeric_value !== undefined);
    const items = evals.length > 0 ? evals : outcomes.filter((o) => o.numeric_value !== null && o.numeric_value !== undefined);
    if (items.length === 0) return { val: 2.0, nItems: 1, mode: 'bpb' };
    let num = 0;
    let den = 0;
    for (const o of items) {
      const w = o.weight && o.weight > 0 ? Number(o.weight) : 1.0;
      num += Number(o.numeric_value) * w;
      den += w;
    }
    return { val: den > 0 ? num / den : 2.0, nItems: items.length, mode: 'bpb' };
  }

  if (officialScorer === 'lit_discovery_eval') {
    const evals = outcomes.filter((o) => typeof o.numeric_value === 'number' && !String(o.category || '').startsWith('component:'));
    if (evals.length === 0) return { val: 0.0, nItems: 1, mode: 'bounded_ratio' };
    let num = 0;
    let den = 0;
    for (const o of evals) {
      const w = (typeof o.weight === 'number' && o.weight > 0) ? o.weight : 1.0;
      num += Number(o.numeric_value) * w;
      den += w;
    }
    return { val: den > 0 ? num / den : 0.0, nItems: evals.length, mode: 'bounded_ratio' };
  }

  if (officialScorer === 'speedup_eval' || benchType === 'continuous_opt') {
    const items = outcomes.filter((o) => o.numeric_value !== null && o.numeric_value !== undefined && Number(o.numeric_value) > 0);
    if (items.length === 0) return { val: 0.0, nItems: 1, mode: 'log_speedup' };
    const meanSp = items.reduce((a, o) => a + Number(o.numeric_value), 0) / items.length;
    return { val: meanSp, nItems: items.length, mode: 'log_speedup' };
  }

  // Pass/fail suite. A suite with a hidden split is scored on that split only, whatever the official scorer
  // (hidden_s_test and jeffreys_net_bits both do); a suite with no hidden outcomes uses every outcome.
  const useHidden = outcomes.some((o) => o.split === 'hidden');
  const filtered = useHidden
    ? outcomes.filter((o) => o.split === 'hidden')
    : outcomes;
  const items = filtered.length > 0 ? filtered : outcomes;
  if (items.length === 0) return { val: 0.0, nItems: 1, mode: 'pass_rate' };
  const passed = items.filter((o) => o.status === 'passed').length;
  return { val: passed / items.length, nItems: items.length, mode: 'pass_rate' };
}

const ctrlRuns = payload.control_runs || [];
const ctrlExtracted = ctrlRuns.map(rawMetricAndMode);
const mode = bitsMode ? 'bits' : (ctrlExtracted[0] && ctrlExtracted[0].mode) || (
  officialScorer === 'bpb_weighted_eval' ? 'bpb'
    : officialScorer === 'lit_discovery_eval' ? 'bounded_ratio'
    : (officialScorer === 'speedup_eval' || benchType === 'continuous_opt') ? 'log_speedup'
    : 'pass_rate'
);

const DEFAULT_SPEEDUP_CEILING = 100000.0;
const speedupCeiling = Number(bench.speedup_ceiling) > 1.0 ? Number(bench.speedup_ceiling) : DEFAULT_SPEEDUP_CEILING;

let xs = 0.0;
let xe = 1.0;
if (mode === 'bits') {
  xs = bitsBounds.xs; // all-fail total
  xe = bitsBounds.xe; // all-pass total
} else if (mode === 'bpb') {
  xs = 2.0; // raw 2-bit/base DNA
  xe = 0.0; // physical entropy limit
} else if (mode === 'log_speedup') {
  xs = 1.0; // 1.0x reference cutoff (<= 1x or 0x timeout scores 0)
  xe = speedupCeiling; // ceiling speedup (default 100,000x = 1.0)
}

const g = (x) => Math.abs(xe - x);
const nItems = (ctrlExtracted[0] && ctrlExtracted[0].nItems)
  || ((payload.runs || [])[0] ? rawMetricAndMode(payload.runs[0]).nItems : 1)
  || 1;

// Distribution-free evaluator resolution floor f (never agent-run SD, so timeouts/sentinels never inflate scores).
let f = 0.005;
if (mode === 'bits') {
  f = Math.max(0.005, 0.5 * bitsBounds.flip); // half an average item flip
} else if (mode === 'pass_rate') {
  f = Math.max(0.005, 0.5 / Math.max(nItems, 1));
} else if (mode === 'bpb') {
  f = 0.005;
} else if (mode === 'log_speedup') {
  f = 0.0;
}
const gXs = g(xs);
const denom = mode === 'log_speedup' ? Math.log(xe) : Math.log((gXs + f) / f);

const scores = {};
for (const run of payload.runs || []) {
  const { val } = rawMetricAndMode(run);
  let gx = 0.0;
  let s = 0.0;
  if (mode === 'log_speedup') {
    const sp = Math.max(1.0, val);
    gx = Math.max(0.0, Math.log(xe) - Math.log(sp));
    s = denom > 0 ? Math.log(sp) / denom : 0.0;
  } else {
    gx = g(val);
    s = denom > 0 ? Math.log((gXs + f) / (gx + f)) / denom : 0.0;
  }
  if (!Number.isFinite(s) || s < 0) s = 0.0;
  if (s > 1) s = 1.0;
  scores[run.run_id] = {
    value: Number(s.toFixed(4)),
    details: {
      mode,
      raw_x: Number(val.toFixed(6)),
      zero_skill_xs: xs,
      limit_xe: xe,
      noise_floor_f: Number(f.toFixed(6)),
      gap_gx: Number(gx.toFixed(6)),
    },
  };
}

process.stdout.write(JSON.stringify({ scores }));
