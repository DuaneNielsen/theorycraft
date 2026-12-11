// GET /api/v1/runs pages by default ({runs, total, limit, offset, next}, compact fields). Every run list in
// the viewer goes through fetchAllRuns, which asks for its fields explicitly and follows next to the last page.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const src = fs.readFileSync('ui/app.js', 'utf8');
const calls = [];
let total = 1234;
let legacy = false;
const ctx = vm.createContext({
  document: { addEventListener() {} },
  URLSearchParams,
  fetch: async (path) => {
    calls.push(path);
    const u = new URL(path, 'http://ledger');
    const limit = Number(u.searchParams.get('limit') ?? 50);
    const offset = Number(u.searchParams.get('offset') ?? 0);
    const n = Math.max(0, Math.min(limit, total - offset));
    const runs = Array.from({ length: n }, (_, i) => ({ run_id: `r${offset + i}`, fields: u.searchParams.get('fields') }));
    const body = legacy ? { runs: Array.from({ length: total }, (_, i) => ({ run_id: `r${i}` })) }
      : { runs, total, limit, offset, next: offset + n < total ? offset + n : null };
    return { ok: true, status: 200, json: async () => body };
  },
});
vm.runInContext(src, ctx);

(async () => {
  // Walks every page at the 500 maximum, with the filters and the fields it was given.
  const all = await ctx.fetchAllRuns({ arm: 'CONTROL', benchmark_id: '', model: undefined }, 'benchmark_id,status');
  assert.equal(all.runs.length, 1234);
  assert.equal(all.total, 1234);
  assert.equal(new Set(all.runs.map((r) => r.run_id)).size, 1234, 'no run twice');
  assert.deepEqual(calls.map((p) => new URL(p, 'http://l').searchParams.get('offset')), ['0', '500', '1000']);
  for (const p of calls) {
    const q = new URL(p, 'http://l').searchParams;
    assert.equal(q.get('arm'), 'CONTROL');
    assert.equal(q.get('limit'), '500');
    assert.equal(q.get('fields'), 'benchmark_id,status');
    assert.ok(!q.has('benchmark_id') && !q.has('model'), `empty filters are not sent: ${p}`);
  }

  // fields defaults to all; an empty ledger is one call.
  calls.length = 0;
  total = 0;
  const none = await ctx.fetchAllRuns({ model: 'm' });
  assert.deepEqual([none.runs.length, calls.length], [0, 1]);
  assert.equal(new URL(calls[0], 'http://l').searchParams.get('fields'), 'all');

  // A ledger from before paging (no next) answers everything at once: one call, every run.
  calls.length = 0;
  total = 7;
  legacy = true;
  const old = await ctx.fetchAllRuns({});
  assert.deepEqual([old.runs.length, calls.length], [7, 1]);

  // Every run list in the viewer goes through fetchAllRuns: the only raw GET of /api/v1/runs? is inside it, and the
  // four callers name their fields (the CONTROL failure counts read benchmark_rev, which the compact set leaves out; the
  // Questions view's Code links read code_ref).
  const raw = src.match(/\/api\/v1\/runs\?/g) || [];
  assert.equal(raw.length, 1, 'one raw /api/v1/runs? in app.js (fetchAllRuns)');
  const callers = src.match(/fetchAllRuns\(\{[^)]*\)/g) || [];
  assert.equal(callers.length, 4, callers.join('\n'));
  assert.ok(callers.some((c) => c.includes("'run_id,theory_id,arm,created_at,code_ref'")), 'the Code links ask for code_ref');
  assert.ok(callers.some((c) => c.includes("'benchmark_id,benchmark_rev,model,status'")), 'controls matrix asks for benchmark_rev');

  console.log('runs_paging_view: ok');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
