#!/usr/bin/env node
// Scorer plugin: oracle_pass_rate
// Conformance oracle pass rate across all outcomes[]

if (process.argv.includes('--describe')) {
  process.stdout.write(JSON.stringify({
    id: 'oracle_pass_rate',
    direction: 'higher',
    unit: 'ratio',
    applies_to: ['oracle_conformance'],
    description: 'Conformance oracle pass rate across all outcomes[]',
    explanation: "Passed outcomes divided by all outcomes in the run, used for conformance-oracle suites where every outcome is one oracle check. 0 means no check passes, 1 means every check passes. A run with no outcomes scores 0. The score details carry the passed and total counts.",
    doc: {"tagline":"The share of conformance-oracle checks a run passed.","inputs":[{"field":"outcomes[].status","type":"text","meaning":"A test counts as passed only when this is exactly \"passed\". \"failed\", \"error\" and anything else count as not passed."},{"field":"outcomes[]","type":"list","meaning":"Every outcome of the run is one oracle check; all of them are counted."}],"steps":[{"title":"Pick the outcomes","text":"Take every outcome in the run: each one is a single oracle check."},{"title":"Count the passes","text":"Count the picked outcomes whose status is \"passed\".","formula":"passed = #{ status == \"passed\" }"},{"title":"Divide","text":"Divide the passes by the number of picked outcomes. A run with none scores 0.","formula":"value = passed / total   (rounded to 4 decimals)"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"The share of tests passed. 0: none pass. 1: all pass."},{"field":"details.passed","type":"integer","meaning":"How many picked outcomes passed."},{"field":"details.total","type":"integer","meaning":"How many outcomes were picked."}],"edge_cases":["A run with no outcomes scores 0.","Weights and splits are ignored: every check counts once."],"example":{"cell":"status","attrs":[],"items":[{"id":"c1"},{"id":"c2"},{"id":"c3"},{"id":"c4"},{"id":"c5"},{"id":"c6"}],"control":[],"runs":["pppfpp","pfffpp"]}},
    floor_kind: 'fixed', floor: 0, ceiling: 1,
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
    const outcomes = Array.isArray(run.outcomes) ? run.outcomes : [];
    const total = outcomes.length;
    const passed = outcomes.filter((o) => o.status === 'passed').length;
    const value = total > 0 ? r4(passed / total) : 0;
    scores[run.run_id] = {
      value,
      details: { passed, total },
    };
  }
  process.stdout.write(JSON.stringify({ scores }) + '\n');
});
