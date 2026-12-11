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
    description: 'FantasticML anchor-free Log-Gap Closure score [0, 1] normalized by empirical CONTROL noise floor f.',
    explanation: "Puts any benchmark on one anchor-free 0 to 1 progress scale (FantasticML, arXiv:2612.03329, Eq. 1): s = max(0, ln((g0 + f) / (g + f)) / ln((g0 + f) / f)), clamped to 1. g is the remaining gap to the physical limit (|limit - value|), g0 is that gap at zero skill, and f is a noise floor taken from the run-to-run standard deviation of the CONTROL runs (never below a minimum resolvable step). The raw value depends on the benchmark: a pass rate (zero skill 0, limit 1), net bits for a binary battery (all-fail total to all-pass total), bits per base for DNA (2.0 to 0.0), or inverse speedup 1/max(1, mean speedup) (1 to 0). Because f comes from the controls, a noisier baseline makes the same raw gain count for less.",
    doc: {"tagline":"Puts any benchmark on one 0 to 1 progress scale, measuring how much of the remaining gap to the limit a run closed, relative to baseline noise.","inputs":[{"field":"outcomes[]","type":"list","meaning":"Read as a pass rate, as net bits, as bits per base or as inverse speedup, depending on the benchmark (next row)."},{"field":"benchmark.type / official_scorer / measurement_class","type":"text","meaning":"Choose the raw measure: a binary battery is measured in bits, a DNA benchmark in bits per base, a speedup benchmark as inverse speedup, anything else as a pass rate."},{"field":"control_runs[]","type":"list of runs","meaning":"The baseline runs. Their run-to-run spread is the noise floor f."}],"steps":[{"title":"Take the raw value x","text":"Pass rate (hidden split only when present), or net bits, or weighted bits per base, or 1 / max(1, mean speedup)."},{"title":"Set zero skill and the limit","text":"Pass rate: 0 and 1. Bits: all-fail total and all-pass total. DNA: 2.0 and 0.0 bits per base. Inverse speedup: 1.0 and 0.0.","formula":"x_s = zero-skill value    x_e = physical limit"},{"title":"Measure the remaining gap","text":"The distance to the limit.","formula":"g(x) = |x_e - x|"},{"title":"Estimate the noise floor f","text":"The standard deviation of the control runs' raw values, but never below a minimum resolvable step (about half a test).","formula":"f = max( SD(controls), min_step )"},{"title":"Apply the log-gap formula","text":"The share of the log-gap closed, so a result inside the baseline noise scores near 0 and reaching the limit scores 1.","formula":"s = ln((g(x_s) + f) / (g(x) + f)) / ln((g(x_s) + f) / f)\nvalue = clamp(s, 0, 1)"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"Progress from zero skill (0) to the limit (1), noise-adjusted."},{"field":"details.mode","type":"text","meaning":"Which raw measure was used: pass_rate, bits, bpb or inv_speedup."},{"field":"details.raw_x","type":"number","meaning":"The run's raw value x."},{"field":"details.zero_skill_xs / limit_xe","type":"number","meaning":"The two ends of the scale for this mode."},{"field":"details.noise_floor_f","type":"number","meaning":"The noise floor taken from the control runs."},{"field":"details.gap_gx","type":"number","meaning":"The run's remaining gap to the limit."}],"edge_cases":["A result worse than zero skill scores 0; one past the limit scores 1.","With no control runs the SD is 0, so f is the minimum step.","A noisier baseline gives a larger f, so the same raw gain counts for less.","This example is a pass-rate benchmark; a binary battery would be measured in bits."],"example":{"cell":"status","attrs":[],"benchmark":{"type":"spec_fidelity","official_scorer":"overall_pass_rate","measurement_class":"continuous"},"items":[{"id":"t1"},{"id":"t2"},{"id":"t3"},{"id":"t4"},{"id":"t5"},{"id":"t6"},{"id":"t7"},{"id":"t8"},{"id":"t9"},{"id":"t10"}],"control":["ppfpfpffpp","pfpppfpfpp","ppfpfpfppf","pfppfpppfp"],"runs":["pppppfpppp","ppfpfpffpp"]}},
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

  if (officialScorer === 'speedup_eval' || benchType === 'continuous_opt') {
    const items = outcomes.filter((o) => o.numeric_value !== null && o.numeric_value !== undefined && Number(o.numeric_value) > 0);
    if (items.length === 0) return { val: 1.0, nItems: 1, mode: 'inv_speedup' };
    const meanSp = items.reduce((a, o) => a + Number(o.numeric_value), 0) / items.length;
    // Transform unbounded speedup -> finite-limit inverse runtime u = 1 / max(1, speedup) in (0, 1]
    const u = 1.0 / Math.max(1.0, meanSp);
    return { val: u, nItems: items.length, mode: 'inv_speedup' };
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

function sampleSd(xs) {
  if (xs.length < 2) return 0;
  const m = xs.reduce((a, b) => a + b, 0) / xs.length;
  const v = xs.reduce((a, b) => a + (b - m) ** 2, 0) / (xs.length - 1);
  return Math.sqrt(v);
}

const ctrlRuns = payload.control_runs || [];
const ctrlExtracted = ctrlRuns.map(rawMetricAndMode);
const mode = bitsMode ? 'bits' : (ctrlExtracted[0] && ctrlExtracted[0].mode) || (
  officialScorer === 'bpb_weighted_eval' ? 'bpb'
    : (officialScorer === 'speedup_eval' || benchType === 'continuous_opt') ? 'inv_speedup'
    : 'pass_rate'
);

let xs = 0.0;
let xe = 1.0;
if (mode === 'bits') {
  xs = bitsBounds.xs; // all-fail total
  xe = bitsBounds.xe; // all-pass total
} else if (mode === 'bpb') {
  xs = 2.0; // raw 2-bit/base DNA
  xe = 0.0; // physical entropy limit
} else if (mode === 'inv_speedup') {
  xs = 1.0; // 1.0x reference runtime
  xe = 0.0; // zero runtime limit
}

const g = (x) => Math.abs(xe - x);
const ctrlVals = ctrlExtracted.map((e) => e.val);
const ctrlSd = sampleSd(ctrlVals);
const nItems = (ctrlExtracted[0] && ctrlExtracted[0].nItems) || 1;

// Noise floor f: max(run-to-run SD of CONTROL, minimum resolvable step)
let minFloor = 0.005;
if (mode === 'bits') {
  minFloor = Math.max(0.005, 0.5 * bitsBounds.flip); // half an average item flip
} else if (mode === 'pass_rate') {
  minFloor = Math.max(0.005, 0.5 / Math.max(nItems, 1));
} else if (mode === 'inv_speedup') {
  minFloor = 1e-4;
}
const f = Math.max(ctrlSd, minFloor);
const gXs = g(xs);
const denom = Math.log((gXs + f) / f);

const scores = {};
for (const run of payload.runs || []) {
  const { val } = rawMetricAndMode(run);
  const gx = g(val);
  let s = denom > 0 ? Math.log((gXs + f) / (gx + f)) / denom : 0.0;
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
