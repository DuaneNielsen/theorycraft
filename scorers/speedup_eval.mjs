#!/usr/bin/env node
// Batch JSON stdio scorer plugin: speedup_eval (higher is better, e.g. AlgoTune speedup x)
if (process.argv.includes('--describe')) {
  console.log(JSON.stringify({
    id: 'speedup_eval',
    direction: 'higher',
    unit: 'x',
    applies_to: ['continuous_opt'],
    description: 'Mean speedup multiplier (x vs reference) across eval instances (higher is better)',
    explanation: "The plain mean of numeric_value (speedup multiplier against the reference, in x) over the run's outcomes that carry a number. 1x is the reference program. There is no ceiling and no meaningful zero, so no progress bar is drawn. A run with no numeric outcomes scores 0.",
    doc: {"tagline":"The average speedup of the submitted program over the reference, across the test instances.","inputs":[{"field":"outcomes[].numeric_value","type":"number","meaning":"The speedup multiplier measured on one instance (2.0 means twice as fast as the reference). Outcomes without a number are ignored."}],"steps":[{"title":"Collect the speedups","text":"Keep every outcome that carries a numeric_value."},{"title":"Average","text":"A plain mean: every instance counts the same.","formula":"value = Σ numeric_value / n"}],"outputs":[{"field":"value","type":"number, x","meaning":"Mean speedup. 1x is the reference program. There is no ceiling."},{"field":"details.n_instances","type":"integer","meaning":"How many instances had a number."}],"edge_cases":["A run with no numeric outcomes scores 0.","Unbounded and with no meaningful zero, so no progress bar is drawn for it.","One huge instance can dominate the mean; the log-gap scorer is the alternative that tames this."],"example":{"cell":"numeric","attrs":[],"items":[{"id":"inst1"},{"id":"inst2"},{"id":"inst3"},{"id":"inst4"},{"id":"inst5"}],"control":[],"runs":[[1.2,3.5,0.9,2.1,1],[8,12,5.5,9,7]]}},
    floor_kind: 'none', // unbounded: 1x is the reference, there is no ceiling
  }));
  process.exit(0);
}

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (c) => { raw += c; });
process.stdin.on('end', () => {
  const payload = JSON.parse(raw || '{}');
  const scores = {};
  for (const run of payload.runs || []) {
    const evals = (run.outcomes || []).filter((o) => typeof o.numeric_value === 'number');
    const val = evals.length ? evals.reduce((a, o) => a + o.numeric_value, 0) / evals.length : 0;
    scores[run.run_id] = { value: Math.round(val * 10000) / 10000, details: { n_instances: evals.length } };
  }
  console.log(JSON.stringify({ scores }));
});
