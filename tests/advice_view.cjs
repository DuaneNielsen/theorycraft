// Exercise the browser renderer without starting the PWA or reaching a ledger.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const browser = { document: { addEventListener() {} } };
vm.runInNewContext(fs.readFileSync('ui/app.js', 'utf8'), browser);
const html = browser.renderAdviceCells({
  cells: [
    { benchmark_id: '<bench>', verdict: 'ungated', interleaved: true },
    { verdict: 'REJECT', 'harm-unexplained': true, validity: 'legacy-ungated', interleaved: 'legacy-reused' },
    { verdict: 'VOIDED', instrument: 'unversioned', excluded_invalid: {
      treatment: 2, control: 1, by_cause: { leak: 2, infra_failure: 1 },
    }, timed_out: { treatment: 1, control: 0 } },
  ],
  out_of_scope_cells: [{ saturated: true, headroom: 0.0013 }],
  no_interleaved_control: [{ treatment_run_ids: ['run-42'], interleaved: false }],
});
for (const label of ['&lt;bench&gt;', '>ungated<', 'interleaved: true', '>REJECT<', 'harm-unexplained',
  'legacy-ungated', 'reused-control', 'VOIDED', 'excluded_invalid: 2 treatment, 1 control',
  'leak: 2', 'infra_failure: 1', 'timed_out: 1 treatment, 0 control', 'out of scope',
  '>saturated<', 'headroom 0.0013', 'no_interleaved_control', 'run-42', 'interleaved: false']) {
  assert.ok(html.includes(label), label);
}

assert.ok(!html.includes('unversioned'), 'default instrument is not shown');
assert.ok(html.includes('<details class="adv-details">'), 'secondary chips sit behind details');

browser.fetch = async () => ({ ok: true, json: async () => ({
  ok: false, code: 'STATUS_UNGATED', reason: 'missing smoke gate',
}) });
assert.rejects(browser.apiPost('/api/v1/theories', {}), /STATUS_UNGATED: missing smoke gate/);
