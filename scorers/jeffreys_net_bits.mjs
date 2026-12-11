#!/usr/bin/env node
// Scorer plugin: jeffreys_net_bits
// Jeffreys-smoothed signed Bernoulli surprisal bits over raw outcomes[]

if (process.argv.includes('--describe')) {
  process.stdout.write(JSON.stringify({
    id: 'jeffreys_net_bits',
    direction: 'higher',
    unit: 'bits',
    applies_to: ['spec_fidelity', 'oracle_conformance'],
    description: 'Jeffreys-smoothed signed Bernoulli surprisal bits (+Bits / -Bits / Net Bits / 0/N flips / N/N regressions)',
    explanation: "Each test is scored by how surprising its result is against the CONTROL runs. For a test that k of n control runs passed, the pass probability is p = (k + 0.5) / (n + 1) (Jeffreys smoothing). Passing earns log2(1/p) bits, so passing a test the controls usually fail is worth a lot. Failing costs log2(1/(1-p)) bits, so failing a test the controls usually pass costs a lot. The run's score is the sum over its scored tests (the hidden split only, when the run has one). The meaningful zero is the all-fail total (sum of the fail bits, negative) and the ceiling is the all-pass total (sum of the pass bits), fixed from the first control run's scored items so every run shares one scale. The details also count 0/N flips (passed where no control did) and N/N regressions (failed where every control passed).",
    doc: {"tagline":"Scores each test by how surprising its result is against the baseline runs, in bits, and adds them up.","inputs":[{"field":"outcomes[].item_id","type":"text","meaning":"Which test this outcome belongs to, so it can be matched with the baseline runs."},{"field":"outcomes[].status","type":"text","meaning":"A test counts as passed only when this is exactly \"passed\". \"failed\", \"error\" and anything else count as not passed."},{"field":"outcomes[].split","type":"text","meaning":"If the run has any \"hidden\" outcome, only the hidden ones are scored; otherwise all are."},{"field":"control_runs[]","type":"list of runs","meaning":"The baseline (CONTROL) runs. For each test, how many of them passed sets how surprising a pass or a fail is."}],"steps":[{"title":"Pick the scored tests","text":"Use the hidden outcomes if the run has any; otherwise every outcome. Tests with no baseline data are skipped."},{"title":"Estimate the baseline pass probability","text":"For a test that k of n control runs passed, smooth with Jeffreys' half-count so it is never exactly 0 or 1.","formula":"p = (k + 0.5) / (n + 1)"},{"title":"Price a pass and a fail in bits","text":"Passing a test the baseline usually fails is worth a lot. Failing one it usually passes costs a lot.","formula":"pass_bits = log2(1 / p)\nfail_bits = -log2(1 / (1 - p))   (negative)"},{"title":"Add up","text":"Sum pass_bits over the tests passed and fail_bits over the tests failed.","formula":"value = Σ pass_bits (passed) + Σ fail_bits (failed)"},{"title":"Fix the scale","text":"Zero is every test failing, the ceiling is every test passing, both over the first control run's scored tests, so all runs share one scale.","formula":"floor = Σ fail_bits    ceiling = Σ pass_bits"}],"outputs":[{"field":"value","type":"number, bits","meaning":"Net bits gained against the baseline. Negative means worse than baseline overall."},{"field":"floor","type":"number","meaning":"Value if every scored test failed (all fail_bits)."},{"field":"ceiling","type":"number","meaning":"Value if every scored test passed (all pass_bits)."},{"field":"details.pos_bits / neg_bits","type":"number","meaning":"The gained bits and the lost bits, before they are added."},{"field":"details.flips_0_of_n","type":"integer","meaning":"Tests passed that no baseline run ever passed."},{"field":"details.reg_n_of_n","type":"integer","meaning":"Tests failed that every baseline run passed."}],"edge_cases":["With no control runs there are no priors, so every test is skipped and the score is 0.","A test missing from the baseline is skipped, not counted as a fail.","The meaningful zero is data dependent: it moves with the tests and the baseline."],"example":{"cell":"status","attrs":[],"items":[{"id":"t1"},{"id":"t2"},{"id":"t3"},{"id":"t4"},{"id":"t5"},{"id":"t6"}],"control":["ppfpfp","pffpfp","ppfpff","pfffpp"],"runs":["pppfpp","fpfpff"]}},
    // The meaningful zero depends on the items scored: every test failing (sum of fail_bits) .. every test passing (sum of pass_bits).
    floor_kind: 'data_dependent',
  }) + '\n');
  process.exit(0);
}

const r4 = (x) => Math.round(x * 10000) / 10000;
const log2 = (x) => Math.log(x) / Math.LN2;

function computePriorsFromControls(ctrlRuns) {
  const itemIds = [...new Set(ctrlRuns.flatMap((r) => (r.outcomes || []).map((o) => o.item_id)))];
  const n = ctrlRuns.length;
  const priors = {};
  for (const id of itemIds) {
    let k = 0;
    for (const r of ctrlRuns) {
      const o = (r.outcomes || []).find((x) => x.item_id === id);
      if (o && o.status === 'passed') k++;
    }
    const pHat = (k + 0.5) / (n + 1.0);
    priors[id] = {
      item_id: id,
      n_controls: n,
      k_passed: k,
      p_hat: r4(pHat),
      pass_bits: r4(log2(1 / pHat)),
      fail_bits: r4(-log2(1 / (1 - pHat))),
    };
  }
  return priors;
}

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  const input = JSON.parse(raw || '{}');
  const runs = Array.isArray(input.runs) ? input.runs : [];
  const controlRuns = Array.isArray(input.control_runs) ? input.control_runs : [];
  const priors = (input.priors && Object.keys(input.priors).length > 0)
    ? input.priors
    : computePriorsFromControls(controlRuns);

  // The meaningful zero: every test failing (sum of fail_bits) .. every test passing (sum of pass_bits), over the items a
  // run is scored on. Control runs fix that item set (the first control run's, as log_gap_score does) so every run in a
  // comparison is measured on one scale; with no control runs a run's own scored items stand in.
  const scoredOf = (run) => {
    const all = run.outcomes || [];
    return all.some((x) => x.split === 'hidden') ? all.filter((x) => x.split === 'hidden') : all;
  };
  const boundsOver = (outcomes) => {
    let floor = 0;
    let ceiling = 0;
    const seen = new Set();
    for (const o of outcomes) {
      const p = priors[o.item_id];
      if (!p || seen.has(o.item_id)) continue;
      seen.add(o.item_id);
      floor += p.fail_bits;
      ceiling += p.pass_bits;
    }
    return { floor: r4(floor), ceiling: r4(ceiling) };
  };
  const controlBounds = controlRuns[0] ? boundsOver(scoredOf(controlRuns[0])) : null;

  const scores = {};
  for (const run of runs) {
    let posBits = 0;
    let negBits = 0;
    let flips0OfN = 0;
    let regNOfN = 0;
    // A suite with a hidden split is scored on the hidden split only (as hidden_s_test did); visible/public
    // tests are development aids. A suite with no hidden outcomes scores every outcome.
    const all = run.outcomes || [];
    const scored = all.some((x) => x.split === 'hidden') ? all.filter((x) => x.split === 'hidden') : all;
    for (const o of scored) {
      const p = priors[o.item_id];
      if (!p) continue;
      if (o.status === 'passed') {
        posBits += p.pass_bits;
        if (p.k_passed === 0 && p.n_controls > 0) flips0OfN++;
      } else {
        negBits += p.fail_bits;
        if (p.k_passed === p.n_controls && p.n_controls > 0) regNOfN++;
      }
    }
    const netBits = r4(posBits + negBits);
    const bounds = controlBounds && controlBounds.floor !== controlBounds.ceiling ? controlBounds : boundsOver(scored);
    scores[run.run_id] = {
      value: netBits,
      floor: bounds.floor,
      ceiling: bounds.ceiling,
      details: {
        pos_bits: r4(posBits),
        neg_bits: r4(negBits),
        net_bits: netBits,
        flips_0_of_n: flips0OfN,
        reg_n_of_n: regNOfN,
      },
    };
  }
  process.stdout.write(JSON.stringify({ scores }) + '\n');
});
