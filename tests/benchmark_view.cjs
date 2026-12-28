// The benchmark detail helpers render the class, tier and key/value rows (no DOM or ledger needed).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const browser = { document: { addEventListener() {} } };
vm.runInNewContext(fs.readFileSync('ui/app.js', 'utf8'), browser);

assert.match(browser.classPillHtml('binary_battery'), /class-binary_battery[^>]*title="Deterministic pass\/fail/);
assert.match(browser.classPillHtml('binary_battery'), />binary battery</);
assert.match(browser.classPillHtml(null), /class-unset[^>]*>unclassified</);
assert.match(browser.tierPillHtml({ tier: 'quick_screening', n_treatment_required: 4, note: 'n' }), /tier-quick_screening[^>]*>4 runs · quick screening</);
assert.match(browser.tierPillHtml({ tier: 'exhaustive_proof', n_treatment_required: null, note: 'more' }), />more controls · exhaustive proof</);
assert.equal(browser.tierPillHtml(null), '<span class="muted">—</span>');
assert.match(browser.kvRow('Class', '<b>x</b>'), /kv-key">Class<.*kv-val"><b>x<\/b>/);
assert.match(browser.kvRow('<script>', 'v'), /&lt;script&gt;/);

// status: an unfinished build takes the place of "active", sits beside any other status, and a finished one reads as before
const building = { status: 'active', still_being_built: 'Still being built: "step 1"' };
assert.match(browser.benchStatusHtml(building), /title="Still being built: &quot;step 1&quot;">still being built</);
assert.doesNotMatch(browser.benchStatusHtml(building), />active</);
assert.match(browser.benchStatusHtml({ ...building, status: 'quarantined' }), />quarantined<.*>still being built</);
assert.equal(browser.benchStatusHtml({ status: 'active' }), '<span class="status-pill status-active">active</span>');

// progress bar: control spread, control tick, method dot with its interval, all on the 0..1 floor-to-ceiling scale
const bar = browser.progressBarHtml({ floor: -40, ceiling: 60, control: 0.4, treatment: 0.5, gain: 0.1, gain_ci90: [0.05, 0.15], delta_min: 0.02 });
assert.match(bar, /pb-tick" style="left:40%/);
assert.match(bar, /pb-dot" style="left:50%/);
assert.match(bar, /pb-ci" style="left:45%;width:10%/);
assert.match(bar, /control 40% · method 50% \(\+10\.0 pts, 90% CI \+5\.0 to \+15\.0\)/);
assert.match(bar, /<span[^>]*>-40\.0<\/span>/);
assert.equal(browser.progressBarHtml(null), '');
assert.equal(browser.progressBarHtml({ floor: null }), '');
const ctl = browser.progressBarHtml({ floor: -40, ceiling: 60, control_median: 0.62, control_q1: 0.55, control_q3: 0.7 });
assert.match(ctl, /pb-band" style="left:55%;width:15%/);
assert.doesNotMatch(ctl, /pb-dot/);

// Benchmarks & Controls filters: search terms (AND), status, class, scorer, variance band, controls presence
const row = { bmStatus: 'active', bmClass: 'binary_battery', bmScorer: 'jeffreys_net_bits', bmBands: 'low high', bmNctrl: '2', bmSelmodel: '0', bmText: 'frontier-spec-ab hidden tests jeffreys_net_bits' };
const none = { q: '', status: '', class: '', scorer: '', band: '', ctrl: '' };
assert.equal(browser.benchmarkMatchesFilter(row, none), true);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, q: 'SPEC hidden' }), true);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, q: 'spec nothere' }), false);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, status: 'quarantined' }), false);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, class: 'binary_battery', scorer: 'jeffreys_net_bits' }), true);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, band: 'high' }), true);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, band: 'moderate' }), false);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, ctrl: 'none' }), false);
assert.equal(browser.benchmarkMatchesFilter({ ...row, bmNctrl: '0', bmBands: '' }, { ...none, ctrl: 'none' }), true);
assert.equal(browser.benchmarkMatchesFilter(row, { ...none, ctrl: 'model' }), false);
