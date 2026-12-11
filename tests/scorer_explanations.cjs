// Every scorer plugin must say how its score is calculated, as a structured page the viewer's Scorers tab draws:
// tagline, inputs, steps, outputs, and an editable example that actually runs through the plugin.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const { execFileSync } = require('node:child_process');

const dir = 'scorers';
const plugins = fs.readdirSync(dir).filter((f) => f.endsWith('.mjs'));
assert.ok(plugins.length > 0, 'no scorer plugins found');

const browser = { document: { addEventListener() {} } };
vm.runInNewContext(fs.readFileSync('ui/app.js', 'utf8'), browser);

for (const f of plugins) {
  const meta = JSON.parse(execFileSync('node', [`${dir}/${f}`, '--describe'], { encoding: 'utf8' }));
  assert.ok(typeof meta.explanation === 'string' && meta.explanation.length >= 40, `${f}: --describe needs an explanation`);
  const d = meta.doc;
  assert.ok(d && d.tagline && d.inputs?.length && d.steps?.length && d.outputs?.length && d.example, `${f}: doc needs tagline, inputs, steps, outputs and example`);

  // The page renders, and says what goes in and what comes out.
  const page = browser.scorerPageHtml({ scorer_id: meta.id || meta.scorer_id, direction: meta.direction, unit: meta.unit, floor_kind: meta.floor_kind, floor: meta.floor, ceiling: meta.ceiling, doc: d, benchmarks: [] });
  for (const label of ['What goes in', 'How it is calculated', 'What comes out', 'Try it']) assert.ok(page.includes(label), `${f}: page lacks "${label}"`);

  // The example, built the way the widget builds it, runs through the real plugin and scores every scored run.
  const model = browser.scModelFromExample(d.example);
  const payload = browser.scBuildPayload(model);
  payload.benchmark = { benchmark_id: 'try-it', type: 'spec_fidelity', official_scorer: meta.id || meta.scorer_id, measurement_class: '', current_version: 'v1', ...(payload.benchmark || {}) };
  payload.priors = {};
  const out = JSON.parse(execFileSync('node', [`${dir}/${f}`], { input: JSON.stringify(payload), encoding: 'utf8' }));
  for (const r of payload.runs) assert.ok(out.scores[r.run_id] && Number.isFinite(out.scores[r.run_id].value), `${f}: example run ${r.run_id} was not scored`);
}
