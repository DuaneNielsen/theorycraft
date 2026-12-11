#!/usr/bin/env node
// Batch JSON stdio scorer plugin: theories_extracted (higher is better, a count).
// One outcome per pool theory; the score is how many a run's returned papers yielded (status 'passed').
if (process.argv.includes('--describe')) {
  console.log(JSON.stringify({
    id: 'theories_extracted',
    direction: 'higher',
    unit: 'theories',
    applies_to: ['theory_yield'],
    description: 'Count of distinct pool theories a run yielded (passed outcomes); the ceiling is the pool size',
    explanation: "The number of outcomes with status 'passed'. The benchmark posts one outcome per theory in the pool and marks the ones that a pinned judge extracted from the run's returned papers. The count is only comparable between runs scored against the same pool version (one benchmark revision). Each score also returns its own floor (0) and ceiling (the pool size, at least 1), as the data_dependent contract requires.",
    doc: {"tagline":"How many distinct testable theories a run's returned papers yielded: a count, not a rate.","inputs":[{"field":"outcomes[]","type":"list","meaning":"One outcome per theory in the pool (the theories any run has had judged testable so far). The benchmark harness posts them, using the pinned judge's cached verdicts."},{"field":"outcomes[].status","type":"text","meaning":"\"passed\" when the pool theory is among those extracted from this run's returned papers, anything else when it is not."}],"steps":[{"title":"Pick the pool","text":"Every outcome of the run is one pool theory. The pool size is how many there are."},{"title":"Count the extracted theories","text":"Count the outcomes whose status is \"passed\".","formula":"value = #{ status == \"passed\" }"},{"title":"Report the bounds","text":"The run's own floor is 0 and its ceiling is the pool size (at least 1), returned with the score so the viewer can draw progress against the whole pool.","formula":"floor = 0    ceiling = max(pool size, 1)"}],"outputs":[{"field":"value","type":"integer count","meaning":"Distinct pool theories this run yielded. Higher is better. Only comparable within one pool version (one benchmark revision)."},{"field":"details.pool_size","type":"integer","meaning":"How many pool theories the run was scored against."},{"field":"details.fraction","type":"number, 0 to 1","meaning":"value divided by pool size, for reading across pool versions. Not the score."},{"field":"floor","type":"number","meaning":"Always 0: no pool theory yielded."},{"field":"ceiling","type":"number","meaning":"The pool size (1 when the pool is empty): every pool theory yielded."}],"edge_cases":["A run with no outcomes scores 0 with an empty pool.","Weights are ignored: each pool theory counts once.","The pool only grows, so a count is only comparable between runs scored against the same pool version."],"example":{"cell":"status","attrs":[],"items":[{"id":"th1"},{"id":"th2"},{"id":"th3"},{"id":"th4"},{"id":"th5"},{"id":"th6"}],"control":[],"runs":["pfpfff","pppfpf"]}},
    floor_kind: 'data_dependent', // per run: floor 0, ceiling = pool size, returned with every score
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
    const outcomes = Array.isArray(run.outcomes) ? run.outcomes : [];
    const found = outcomes.filter((o) => o.status === 'passed').length;
    const pool = outcomes.length;
    const fraction = pool > 0 ? Math.round((found / pool) * 10000) / 10000 : 0;
    scores[run.run_id] = {
      value: found,
      floor: 0,
      ceiling: Math.max(pool, 1),
      details: { pool_size: pool, fraction },
    };
  }
  console.log(JSON.stringify({ scores }));
});
