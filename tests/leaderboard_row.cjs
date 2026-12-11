// Leaderboard row cells at low n: no min/max at n=1, p and Cliff's delta only when computable, voided runs not counted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const browser = { document: { addEventListener() {} } };
vm.runInNewContext(fs.readFileSync('ui/app.js', 'utf8'), browser);

// n=1: n and median only; no min/max, no "[a - b]" pair, no fail count
const one = browser.leaderboardNCellHtml(1, 398, [398]);
assert.match(one, /n=1/);
assert.match(one, /median 398/);
assert.doesNotMatch(one, /min|max|\[|fail/);

// n>=2: two plain numbers, still no bracket pair
const three = browser.leaderboardNCellHtml(3, 400, [390, 400, 420]);
assert.match(three, /median 400/);
assert.match(three, /min 390 · max 420/);
assert.doesNotMatch(three, /\[|fail/);

// divergence: empty when not computable (n=1 per side), no "Needs n>=2", no p=?
const d11 = browser.compareDistributions([100], [398], 'higher');
const empty = browser.leaderboardDivergenceCellHtml(d11);
assert.equal(empty, '<td class="num"></td>');

// computable: p and Cliff's delta shown, delta named
const d = browser.compareDistributions([1, 2, 3, 4], [10, 11, 12, 13], 'higher');
const full = browser.leaderboardDivergenceCellHtml(d);
assert.match(full, /p=\d/);
assert.match(full, /Cliff's δ=\+1\.00/);
assert.doesNotMatch(full, /Needs|\?/);
console.log('leaderboard_row ok');
