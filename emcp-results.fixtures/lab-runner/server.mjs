// Stands in for the lab's runner in a test machine: takes a run, "runs" it for a few seconds and reports per-item outcomes.
// CONTROL passes the items the baseline passes; an arm that gives the agent more than the plain task passes all six.
import { createServer } from 'node:http';
const ITEMS = [['vis_01_parse', 'visible'], ['vis_02_lint', 'visible'], ['hid_01_dag', 'hidden'], ['hid_02_fmt', 'hidden'], ['hid_03_r_before_h', 'hidden'], ['hid_18_fr202_cycle', 'hidden']];
const HARD = { hid_03_r_before_h: 'AssertionError: a milestone listed before the task it holds was accepted', hid_18_fr202_cycle: 'AssertionError: FR202 cycle a -> b -> a was not reported' };
const runs = new Map(); let n = 0;
const body = (req) => new Promise((ok) => { let s = ''; req.on('data', (c) => (s += c)); req.on('end', () => ok(s ? JSON.parse(s) : {})); });
createServer(async (req, res) => {
  const send = (code, o) => { res.writeHead(code, { 'content-type': 'application/json' }); res.end(JSON.stringify(o)); };
  if (req.method === 'POST' && req.url === '/runs') {
    const b = await body(req); const id = 'lab-' + String(++n).padStart(4, '0');
    const extra = Object.entries(b.given || {}).filter(([f]) => f !== 'given.md' || b.arm !== 'CONTROL').map(([, t]) => t).join('\n');
    const helps = b.arm !== 'CONTROL' && extra.trim().length > 80;
    const outcomes = ITEMS.map(([item_id, split], i) => { const fail = !helps && HARD[item_id]; return { item_id, split, category: 'spec', status: fail ? 'failed' : 'passed', duration_ms: 50 + ((i * 37 + n * 11) % 90), error: fail || null }; });
    runs.set(id, { started: Date.now(), arm: b.arm, model: b.model, outcomes, tokens: 93000 + ((n * 977) % 4000), agent_time_s: 140 + (n % 6), given: Object.keys(b.given || {}) });
    return send(200, { id });
  }
  const m = req.url.match(/^\/runs\/(lab-\d+)$/);
  if (req.method === 'GET' && m && runs.has(m[1])) {
    const r = runs.get(m[1]); const age = (Date.now() - r.started) / 1000;
    if (age < 3) return send(200, { state: 'running', progress: age < 1.5 ? 'sandbox up, agent working' : 'agent finished, grading' });
    const passed = r.outcomes.filter((o) => o.status === 'passed').length;
    return send(200, { state: 'finished', tokens: r.tokens, agent_time_s: r.agent_time_s, outcomes: r.outcomes, transcript: '# Run ' + m[1] + '\n\nModel: ' + r.model + '. Arm: ' + r.arm + '.\n\nThe agent was given task.md' + (r.arm === 'CONTROL' ? ' and nothing else.' : ' and, from the arm: ' + r.given.join(', ') + '.') + '\n\nIt wrote a parser, ran it on the visible examples and submitted it. Graded on 6 items: ' + passed + ' passed.\n' + r.outcomes.map((o) => '- ' + o.item_id + ' (' + o.split + '): ' + o.status + (o.error ? ' - ' + o.error : '')).join('\n') + '\n' });
  }
  send(404, { error: 'not found' });
}).listen(7411, '127.0.0.1');
