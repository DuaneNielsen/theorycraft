#!/usr/bin/env node
// Scorer plugin: bpb_weighted_eval
// Base-weighted held-out bits per base (bpb) over eval outcomes (direction: lower)

if (process.argv.includes('--describe')) {
  process.stdout.write(JSON.stringify({
    id: 'bpb_weighted_eval',
    direction: 'lower',
    unit: 'bpb',
    applies_to: ['continuous_opt'],
    description: 'Base-weighted held-out bits per base across eval files',
    explanation: "Lower is better. The weighted mean of numeric_value (bits per base) over outcomes in the 'eval' split, each weighted by its weight (1 when missing or not positive; a missing numeric value counts as 0). A run with no eval outcomes scores the sentinel 99, which is far worse than any real result. The meaningful zero is 2.0 bits per base (raw two-bit DNA, no compression) and the ceiling is 0.0.",
    doc: {"tagline":"The weighted average bits per base over the held-out eval files. Lower is better.","inputs":[{"field":"outcomes[].split","type":"text","meaning":"Only outcomes with split \"eval\" are scored; training files are ignored."},{"field":"outcomes[].numeric_value","type":"number","meaning":"The bits per base measured on that file. A missing value counts as 0."},{"field":"outcomes[].weight","type":"number","meaning":"How much the file counts (for example its length in bases). 1 when missing or not positive."}],"steps":[{"title":"Keep the eval files","text":"Drop every outcome whose split is not \"eval\"."},{"title":"Weight each value","text":"Multiply each file's bits per base by its weight; add up the weights.","formula":"weighted = Σ numeric_value × weight\ntotal_weight = Σ weight"},{"title":"Divide","text":"The weighted mean bits per base.","formula":"value = weighted / total_weight"}],"outputs":[{"field":"value","type":"number, bits per base","meaning":"Lower is better. 2.0 is raw two-bit DNA (no compression), 0.0 is the entropy limit."},{"field":"details.total_weight","type":"number","meaning":"The summed weights."},{"field":"details.item_count","type":"integer","meaning":"How many eval files were scored."}],"edge_cases":["A run with no eval outcomes scores the sentinel 99, far worse than any real result, so a missing run cannot look good.","Scale runs from 2.0 (zero) down to 0.0 (ceiling): the ceiling is the smaller number because lower is better."],"example":{"cell":"numeric","attrs":["split","weight"],"items":[{"id":"chr1.eval","split":"eval","weight":3.2},{"id":"chr2.eval","split":"eval","weight":1.5},{"id":"chr3.eval","split":"eval","weight":0.8},{"id":"chr1.train","split":"train","weight":3}],"control":[],"runs":[[1.91,1.95,1.99,0.5],[1.7,1.8,1.9,0.5]]}},
    floor_kind: 'fixed', floor: 2.0, ceiling: 0.0, // raw 2-bit DNA .. the entropy limit (lower is better, so the ceiling is the smaller number)
  }) + '\n');
  process.exit(0);
}

const r4 = (x) => Math.round(x * 10000) / 10000;

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  const input = JSON.parse(raw || '{}');
  const runs = Array.isArray(input.runs) ? input.runs : [];
  const scores = {};
  for (const run of runs) {
    const evals = (run.outcomes || []).filter((o) => o.split === 'eval');
    if (!evals.length) {
      scores[run.run_id] = { value: 99, details: { total_weight: 0, item_count: 0 } };
      continue;
    }
    let totalWeight = 0;
    let weighted = 0;
    for (const o of evals) {
      const w = (o.weight !== null && o.weight !== undefined && o.weight > 0) ? o.weight : 1;
      const v = (o.numeric_value !== null && o.numeric_value !== undefined) ? o.numeric_value : 0;
      totalWeight += w;
      weighted += v * w;
    }
    const value = totalWeight > 0 ? r4(weighted / totalWeight) : 99;
    scores[run.run_id] = {
      value,
      details: { total_weight: totalWeight, item_count: evals.length },
    };
  }
  process.stdout.write(JSON.stringify({ scores }) + '\n');
});
