#!/usr/bin/env node
// Scorer plugin: hidden_s_test
// Hidden split pass rate (s_test) over outcomes with split === 'hidden'

if (process.argv.includes('--describe')) {
  process.stdout.write(JSON.stringify({
    id: 'hidden_s_test',
    direction: 'higher',
    unit: 'ratio',
    applies_to: ['spec_fidelity'],
    description: 'Hidden split pass rate (s_test)',
    explanation: "Passed outcomes divided by total outcomes, counting only the hidden split (outcomes with split 'hidden'). Visible and public tests are ignored. 0 means no hidden test passes, 1 means all pass. A run with no hidden outcomes scores 0.",
    doc: {"tagline":"The pass rate on the hidden tests only. Visible tests are development aids and are ignored.","inputs":[{"field":"outcomes[].status","type":"text","meaning":"A test counts as passed only when this is exactly \"passed\". \"failed\", \"error\" and anything else count as not passed."},{"field":"outcomes[].split","type":"text","meaning":"Only \"hidden\" outcomes are counted."}],"steps":[{"title":"Pick the outcomes","text":"Keep only the outcomes with split \"hidden\". Drop every visible or public outcome."},{"title":"Count the passes","text":"Count the picked outcomes whose status is \"passed\".","formula":"passed = #{ status == \"passed\" }"},{"title":"Divide","text":"Divide the passes by the number of picked outcomes. A run with none scores 0.","formula":"value = passed / total   (rounded to 4 decimals)"}],"outputs":[{"field":"value","type":"number, 0 to 1","meaning":"The share of tests passed. 0: none pass. 1: all pass."},{"field":"details.passed","type":"integer","meaning":"How many picked outcomes passed."},{"field":"details.total","type":"integer","meaning":"How many outcomes were picked."}],"edge_cases":["A run with no hidden outcomes scores 0, even if every visible test passed.","Visible tests never move the score."],"example":{"cell":"status","attrs":["split"],"items":[{"id":"t1","split":"visible"},{"id":"t2","split":"visible"},{"id":"t3","split":"visible"},{"id":"t4","split":"hidden"},{"id":"t5","split":"hidden"},{"id":"t6","split":"hidden"}],"control":[],"runs":["ppppfp","ffpppp"]}},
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
    const hidden = outcomes.filter((o) => o.split === 'hidden');
    const total = hidden.length;
    const passed = hidden.filter((o) => o.status === 'passed').length;
    const value = total > 0 ? r4(passed / total) : 0;
    scores[run.run_id] = {
      value,
      details: { passed, total },
    };
  }
  process.stdout.write(JSON.stringify({ scores }) + '\n');
});
