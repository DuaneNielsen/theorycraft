#!/usr/bin/env node
// Batch JSON stdio scorer plugin: lit_discovery_eval (higher is better, [0, 1] composite score)
if (process.argv.includes('--describe')) {
  console.log(JSON.stringify({
    id: 'lit_discovery_eval',
    direction: 'higher',
    unit: 'ratio',
    applies_to: ['literature_discovery'],
    description: 'Weighted mean of per-task literature discovery composite scores (Recall, Lineage Coverage, Verified Precision) in [0, 1] (higher is better)',
    explanation: "The weighted mean of the per-task composite scores. Each task's outcome carries its composite (recall, lineage coverage and verified precision, computed by the benchmark's own offline evaluator) as numeric_value, between 0 and 1. Outcomes are weighted by their weight (1 when missing) and outcomes in a 'component:*' category are left out, since they belong to the alternate scorers. A run with no scored tasks scores 0.",
    doc: {"tagline":"The weighted average of the per-task discovery composite scores.","inputs":[{"field":"outcomes[].numeric_value","type":"number, 0 to 1","meaning":"One task's composite score (recall, lineage coverage and verified precision), computed by the benchmark's own offline evaluator."},{"field":"outcomes[].weight","type":"number","meaning":"How much the task counts. 1 when missing."},{"field":"outcomes[].category","type":"text","meaning":"Outcomes in a \"component:*\" category are left out; they belong to the alternate scorers such as recall_gold."}],"steps":[{"title":"Keep the task composites","text":"Keep outcomes with a number, and drop every \"component:*\" outcome."},{"title":"Weight and average","text":"The weighted mean of the composites.","formula":"value = Σ numeric_value × weight / Σ weight"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"0: nothing found. 1: a perfect composite on every task."},{"field":"details.n_tasks","type":"integer","meaning":"How many tasks were averaged."}],"edge_cases":["A run with no scored tasks scores 0.","The composite itself is computed outside the ledger; this scorer only averages it.","The extra \"recall (t1)\" row in the example is a component outcome, so it is ignored."],"example":{"cell":"numeric","attrs":["weight","category"],"items":[{"id":"t1","weight":1,"category":""},{"id":"t2","weight":1,"category":""},{"id":"t3","weight":2,"category":""},{"id":"t4","weight":1,"category":""},{"id":"t5","weight":1,"category":""},{"id":"recall (t1)","weight":1,"category":"component:recall_gold"}],"control":[],"runs":[[0.35,0.1,0.2,0,0.4,0.9],[0.6,0.5,0.45,0.3,0.7,0.9]]}},
    floor_kind: 'fixed', floor: 0, ceiling: 1,
  }));
  process.exit(0);
}

const r4 = (x) => Math.round(x * 10000) / 10000;

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (c) => { raw += c; });
process.stdin.on('end', () => {
  const payload = JSON.parse(raw || '{}');
  const scores = {};
  for (const run of payload.runs || []) {
    // Component outcomes (category 'component:<name>', e.g. component:recall_gold) carry one part of the composite for
    // alternate scorers and must not be averaged into it.
    const evals = (run.outcomes || []).filter((o) => typeof o.numeric_value === 'number' && !String(o.category || '').startsWith('component:'));
    let num = 0;
    let den = 0;
    for (const o of evals) {
      const w = (typeof o.weight === 'number' && o.weight > 0) ? o.weight : 1;
      num += o.numeric_value * w;
      den += w;
    }
    const val = den > 0 ? r4(num / den) : 0;
    scores[run.run_id] = {
      value: val,
      details: { n_tasks: evals.length },
    };
  }
  console.log(JSON.stringify({ scores }));
});
