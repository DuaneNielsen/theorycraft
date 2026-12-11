#!/usr/bin/env node
// Batch JSON stdio scorer plugin: recall_gold (higher is better, [0, 1]).
// The recall part of the literature-discovery composite on its own: the weighted mean of the numeric values of the
// outcomes whose category is 'component:recall_gold' (one per task, posted by the runner next to the composite outcome).
if (process.argv.includes('--describe')) {
  console.log(JSON.stringify({
    id: 'recall_gold',
    direction: 'higher',
    unit: 'ratio',
    applies_to: ['literature_discovery'],
    description: 'Recall against the gold papers alone (the recall_gold part of the lit_discovery_eval composite), mean over tasks, in [0, 1]',
    explanation: "The weighted mean over tasks of recall against the gold papers alone, read from outcomes in category 'component:recall_gold' (numeric_value between 0 and 1, weight 1 when missing). It is the recall part of the lit_discovery_eval composite, kept separate to see recall without the lineage and precision parts. A run with no such outcomes scores 0.",
    doc: {"tagline":"Recall against the gold papers alone: the recall part of the lit_discovery_eval composite, on its own.","inputs":[{"field":"outcomes[].category","type":"text","meaning":"Only outcomes in category \"component:recall_gold\" are read, one per task."},{"field":"outcomes[].numeric_value","type":"number, 0 to 1","meaning":"That task's recall against the gold papers."},{"field":"outcomes[].weight","type":"number","meaning":"How much the task counts. 1 when missing."}],"steps":[{"title":"Keep the recall components","text":"Keep only outcomes whose category is \"component:recall_gold\" and that carry a number."},{"title":"Weight and average","text":"The weighted mean of the per-task recalls.","formula":"value = Σ numeric_value × weight / Σ weight"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"0: no gold paper found. 1: every gold paper found."},{"field":"details.n_tasks","type":"integer","meaning":"How many tasks were averaged."}],"edge_cases":["A run with no recall components scores 0.","The plain composite outcomes (no category) are ignored; they belong to lit_discovery_eval."],"example":{"cell":"numeric","attrs":["category"],"items":[{"id":"t1","category":"component:recall_gold"},{"id":"t2","category":"component:recall_gold"},{"id":"t3","category":"component:recall_gold"},{"id":"t4","category":"component:recall_gold"},{"id":"t1 composite","category":""}],"control":[],"runs":[[0.5,0.25,0.75,0,0.4],[0.9,0.8,1,0.6,0.7]]}},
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
    const parts = (run.outcomes || []).filter((o) => o.category === 'component:recall_gold' && typeof o.numeric_value === 'number');
    let num = 0;
    let den = 0;
    for (const o of parts) {
      const w = (typeof o.weight === 'number' && o.weight > 0) ? o.weight : 1;
      num += o.numeric_value * w;
      den += w;
    }
    scores[run.run_id] = { value: den > 0 ? r4(num / den) : 0, details: { n_tasks: parts.length } };
  }
  console.log(JSON.stringify({ scores }));
});
