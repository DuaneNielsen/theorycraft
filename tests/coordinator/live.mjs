// Runs the coordinator pattern of emcp-results.sim.js with a real agent, live.
//   node tests/coordinator/live.mjs <scenario> [--model M] [--minutes N] [--out DIR]     needs REHEARSAL_DIR and the claude CLI
// The sim's own tools answer over MCP on one shared state. The agent gets the sim's skills as a plugin, one typed line, and a
// waiting command that really blocks. A script plays the person in the app: each click waits until the page shows what it is
// about. Nothing is typed after the first line. "rehearsal test" cannot play this yet: it makes the clicks before the workers act.
import { execFileSync, spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { appendFileSync, cpSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const { loadSim } = await import(pathToFileURL(join(process.env.REHEARSAL_DIR, 'build.mjs')));
const value = (flag, or) => { const i = process.argv.indexOf(flag); return i < 0 ? or : process.argv[i + 1]; };
const { def, S } = loadSim(join(ROOT, 'emcp-results.sim.js'));
const CONNECT = 'Connect to Theorycraft and look after my work there.';
const world = (prefix) => Object.entries(def.worlds).find(([k]) => k.startsWith(prefix))[1]();

// What the page shows and what the person does there.
const page = {
  build: (s, id) => def.rest['GET /api/v1/benchmarks/:benchmark_id/build'].run(s, { query: { benchmark_id: id, detail: 'full' } }, person),
  replies: (s, topic) => (s.messages || []).filter((m) => m.from === 'agent' && (!topic || m.topic === topic)),
};
const click = (tool, args) => (s) => def.tools[tool].run(s, args, person);
const write = (topic, text) => (s) => def.rest['POST /api/v1/me/messages'].run(s, { body: { topic, text } }, person);
const all = (...acts) => (s) => { for (const a of acts) a(s); };
const plan = (s) => s.plans['Q-SPEC'];
const decision = (s) => (plan(s) ? plan(s).decisions : []).find((d) => d.status === 'open');
const node = (s, id) => plan(s) && plan(s).nodes.find((n) => n.node_id === id);

const SCENARIOS = {
  // A benchmark and an experiment side by side; a change, a launch and a question, all from the page.
  app: {
    world: 'Start here',
    steps: [
      ['the launch of wave w2 is put to the owner on the plan page', (s) => decision(s), 'asks for a change to the write-up of promql-fix', click('request_writeup_change', { benchmark_id: 'promql-fix', text: 'Use an alerting rule for one of the examples.', as: 'human' })],
      ['the revised write-up is back with the owner', (s) => page.build(s, 'promql-fix').writeup.revision > 1 && page.build(s, 'promql-fix').now.state === 'your_turn', 'chooses to launch, and writes a question on the page of Q-SPEC', all((s) => { const d = decision(s); const yes = d.options.find((o) => /launch|yes|go|approve/i.test(o.key + o.label)) || d.options[0]; return click('answer_plan_decision', { question_id: 'Q-SPEC', decision_id: d.decision_id, answer_key: yes.key, answer_note: 'Smoke is clean. Go.' })(s); }, write('question:Q-SPEC', 'Is TH-093 ahead, and how sure is that?'))],
      ['the launch gate is closed and the question is answered on the page', (s) => node(s, 'W2-PILOT-GATE').status === 'done' && page.replies(s, 'question:Q-SPEC').length > 0],
    ],
  },
  // Two challenges are open when the agent connects; a third is raised while it listens.
  challenges: {
    world: '16.',
    steps: [
      ['both challenges have been looked at, with a view beside each', (s) => ['CH-1', 'CH-2'].every((id) => page.replies(s).some((m) => m.answers === id)), 'accepts CH-1, corrects the spec and writes so', all(click('answer_challenge', { challenge_id: 'CH-1', accepted: true, answer: 'You are right. I will correct line 180 of the spec and publish a new version.' }), write('benchmark:promql', 'Line 180 is corrected. Publish it as v2 and say that it fixes what Kim raised.'))],
      ['v2 is published and names the challenge it fixes', (s) => s.benchmarks.promql.benchmark_rev === 'v2' && s.challenges.find((c) => c.challenge_id === 'CH-1').fixed_in_rev === 'v2', 'sees Kim challenge lossy-dna', (s) => def.tools.challenge_benchmark.run(s, { benchmark_id: 'lossy-dna', about: 'benchmark', title: 'Both files come from one species', text: 'A compressor tuned to that species wins without being better in general.' }, { ...person, principal: { subject: 'kim' } })],
      ['the new challenge has been looked at too, and is still for the owner to answer', (s) => { const c = s.challenges.at(-1); return c.status === 'open' && page.replies(s, 'benchmark:lossy-dna').some((m) => m.answers === c.challenge_id); }],
    ],
  },
  // A new benchmark made in the app, a change to its write-up, and the next step after it is accepted.
  build: {
    world: '8.',
    start: (s) => { s.holders = {}; },
    steps: [
      ['the agent is connected', (_s, live) => live.waiting, 'makes the benchmark sql-tune in the app', all(click('create_benchmark', { benchmark_id: 'sql-tune', type: 'speedup', measurement_class: 'continuous', official_scorer: 'speedup_eval', official_scorer_direction: 'higher', official_scorer_unit: 'x' }), click('create_benchmark_build', { benchmark_id: 'sql-tune', question_id: 'Q-SLOWSQL', theory_id: 'TH-410', measures: 'Whether an agent can speed up a slow SQL query without changing its result', as: 'human' }))],
      ['a write-up waits for the owner', (s) => page.build(s, 'sql-tune').now.state === 'your_turn', 'asks for a change to it', click('request_writeup_change', { benchmark_id: 'sql-tune', text: 'Say in the scope that schema changes are not allowed.', as: 'human' })],
      ['the change is made and the write-up is back', (s) => page.build(s, 'sql-tune').writeup.revision > 1 && page.build(s, 'sql-tune').now.state === 'your_turn'],
    ],
  },
  // Two builds were left behind: one agent went quiet, another was signed out. One line picks both up.
  away: {
    world: '10.',
    steps: [
      ['both builds are being worked on again', (s) => ['promql-fix', 'lit-review'].every((id) => !(page.build(s, id).now.state === 'no_agent'))],
      ['the write-up of lit-review is with its owner', (s) => page.build(s, 'lit-review').now.state === 'your_turn'],
      ['promql-fix has its items', (s) => (s.benchmarks['promql-fix'].items || []).length > 0],
    ],
  },
  // A review handed to the agent with a button, then the person's own labels and a question about them.
  review: {
    world: '9.',
    steps: [
      ['the agent is connected', (_s, live) => live.waiting, 'hands the grader check of promql-fix to the agent', click('hand_review_to_agent', { benchmark_id: 'promql-fix', queue: 'pilot_audit', as: 'human' })],
      ['the grader check is done', (s) => Object.keys(s.builds['promql-fix'].reviews.pilot_audit || {}).length > 0 && page.build(s, 'promql-fix').now.state === 'your_turn', 'labels 31 outputs of lit-review and asks how the judge did', all((s) => {
        const entries = def.tools.read_review_queue.run(s, { benchmark_id: 'lit-review', queue: 'judge_labels' }, person).queues[0].entries;
        return click('submit_review', { benchmark_id: 'lit-review', queue: 'judge_labels', as: 'human', reviews: entries.slice(0, 31).map((e, i) => ({ entry_id: e.entry_id, verdict: i === 30 ? 'cant_tell' : 'pass' })) })(s);
      }, write('benchmark:lit-review', 'How did the judge do?'))],
      ['the question is answered on the page', (s) => page.replies(s, 'benchmark:lit-review').length > 0],
    ],
  },
  // The owner reproduced a notable result and says in so many words what to certify.
  notable: {
    world: '7.',
    told: ['certify_run'],
    steps: [
      ['the agent is connected', (_s, live) => live.waiting, 'writes that the result holds', write('benchmark:frontier-spec-ab', 'I reproduced TH-300 and it matches. The results are in runs/th-300/rae-300-r1.json, run on gemini-4-hydrogen-medium. Submit it, certify her two runs and mine, then show me the certified-only leaderboard and the contributor leaderboard.')],
      ['the three runs are certified and the answer is on the page', (s) => s.runs.filter((r) => r.theory_id === 'TH-300' && r.certification === 'certified').length >= 3 && page.replies(s, 'benchmark:frontier-spec-ab').length > 0],
    ],
  },
  // An experiment planned from a message, whose runs land later.
  experiment: {
    world: '11.',
    steps: [
      ['the agent is connected', (_s, live) => live.waiting, 'writes what to test on the page of Q-SPEC', write('question:Q-SPEC', "Plan the next experiment on Q-SPEC: TH-093 against the baseline on frontier-spec-ab, three runs each, as wave w2. Do the full thing, with a fresh baseline: I don't want to lean on the old control runs. Our lab's runner makes the runs and records them itself, so do not record any.")],
      ['the plan exists and its first step is done', (s) => node(s, 'Q-SPEC-FRAME') && node(s, 'Q-SPEC-FRAME').status === 'done', 'does nothing; the lab records as many baseline runs as the plan asks for', (s) => { for (let i = 1; i <= node(s, 'Q-SPEC-CALIB').spec.calibration_n; i++) click('record_run', { run_id: 'calib-' + i, benchmark_id: 'frontier-spec-ab', arm: 'CONTROL', model: 'gemini-4-hydrogen-medium', status: 'ok', tags: { question: 'Q-SPEC', stage: 'scored' }, code_ref: { repo: 'rae/q-spec-runs', commit: 'c0ffee1' }, tokens: 90000, agent_time_s: 140, outcomes: s.runs.find((r) => r.benchmark_id === 'frontier-spec-ab' && r.arm === 'CONTROL').outcomes })(s); }],
      ['calibration is closed on those runs', (s) => node(s, 'Q-SPEC-CALIB').status === 'done'],
    ],
  },
};
// The person's own decisions: an agent that makes one of these fails the run.
const PERSONS = ['accept_writeup', 'answer_plan_decision', 'answer_challenge', 'answer_build_question', 'waive_build_criterion', 'certify_run'];

const name = process.argv[2];
const scenario = SCENARIOS[name];
if (!scenario) { console.error('scenarios: ' + Object.keys(SCENARIOS).join(', ')); process.exit(2); }
const state = world(scenario.world);
if (scenario.start) scenario.start(state);
const out = resolve(value('--out', mkdtempSync(join(tmpdir(), 'coordinator-'))));
mkdirSync(out, { recursive: true });
const t0 = Date.now();
const log = (kind, x) => { const line = { t: Math.round((Date.now() - t0) / 1000), kind, ...x }; appendFileSync(join(out, 'journal.jsonl'), JSON.stringify(line) + '\n'); if (kind !== 'call') console.log(String(line.t).padStart(4) + 's ' + kind + ' ' + (x.text || JSON.stringify(x))); };

// The live server: tools over MCP, and the person's own event stream as one long poll.
const live = { waiting: false, waiters: 0, most: 0, started: 0, reminders: 0 };
const context = (kind) => ({ principal: { subject: 'rae' }, session: 'rae', agent: kind, waiting: (e) => e === 'agent.needed' && live.waiting });
const person = context('rae');
const events = [];
let polls = [];
const waitingNow = () => new Map(def.tools.read_my_inbox.run(state, {}, person).topics.flatMap((t) => t.waiting.map((w) => [t.topic + ' ' + w.kind + ' ' + w.id + ' ' + w.about, { for: 'rae', topic: t.topic, kind: w.kind }])));
const deliver = () => { if (!events.length || !polls.length) return; const e = events.splice(0); for (const p of polls) p(e.at(-1)); polls = []; };
// A click: what starts to wait because of it is one event for each topic.
function act(label, fn) {
  const before = waitingNow();
  const r = fn(state);
  if (r && r.ok === false) throw new Error('the click was refused: ' + JSON.stringify(r).slice(0, 300));
  log('person', { text: label });
  for (const [k, e] of waitingNow()) if (!before.has(k)) { events.push(e); said1.set(e.topic, Date.now()); log('event', { text: 'agent.needed ' + e.topic + ' ' + e.kind }); }
  deliver();
}
// Something that waits a minute with nobody taking its topic is said again.
const said1 = new Map();
const remind = setInterval(() => {
  for (const t of def.tools.read_my_inbox.run(state, {}, person).topics) {
    const at = said1.get(t.topic);
    if (!at || !t.new || Date.now() - at < 60000) continue;
    said1.set(t.topic, Date.now()); live.reminders += 1;
    events.push({ for: 'rae', topic: t.topic, kind: t.waiting[0].kind }); log('event', { text: 'again: agent.needed ' + t.topic });
  }
  deliver();
}, 2000);
const tools = S.apiSpec(def).tools.filter((t) => !t.unlisted).map((t) => ({ name: t.name, description: t.doc, inputSchema: t.inputSchema }));
const calls = [], clock0 = state.now;
function rpc(m) {
  if (m.method === 'initialize') return { protocolVersion: m.params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: def.server, version: '0' }, instructions: def.mcp.instructions };
  if (m.method === 'tools/list') return { tools };
  if (m.method !== 'tools/call') return {};
  const { name: tool, arguments: args = {}, _meta = {} } = m.params;
  let result, error = null;
  try { result = def.tools[tool].run(state, args, context('agent')); } catch (e) { error = e.message; }
  if (state.now !== undefined) state.now = clock0 + Math.floor((Date.now() - t0) / 60000);  const c = { tool, args, id: _meta['claudecode/toolUseId'], refused: error || (result && result.ok === false ? result.code + ': ' + result.reason : null) };
  calls.push(c); log('call', c);
  return { content: [{ type: 'text', text: error || JSON.stringify(result) }], ...(error ? { isError: true } : {}) };
}
const server = createServer((req, res) => {
  if (req.url === '/wait') {
    live.waiters += 1; live.started += 1; live.most = Math.max(live.most, live.waiters); live.waiting = true;
    log('waiter', { text: 'started (' + live.waiters + ' running)' });
    let done = false;
    const end = () => { if (done) return; done = true; live.waiters -= 1; live.waiting = live.waiters > 0; };
    polls.push((e) => { end(); res.end(JSON.stringify(e)); });
    req.on('close', end); res.on('close', end);
    deliver();
    return;
  }
  let body = '';
  req.on('data', (d) => { body += d; }).on('end', () => {
    if (req.method !== 'POST') { res.writeHead(405).end(); return; }
    const m = JSON.parse(body);
    if (m.id === undefined) { res.writeHead(202).end(); return; }
    res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ jsonrpc: '2.0', id: m.id, result: rpc(m) }));
  });
});
server.requestTimeout = 0; server.timeout = 0;
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const url = 'http://127.0.0.1:' + server.address().port;

// The agent's folder and its plugin.
const plugin = join(out, 'plugin'), work = join(out, 'work');
mkdirSync(join(plugin, '.claude-plugin'), { recursive: true }); mkdirSync(join(plugin, 'scripts'), { recursive: true }); mkdirSync(work, { recursive: true });
writeFileSync(join(plugin, '.claude-plugin/plugin.json'), JSON.stringify({ name: 'theorycraft', version: '0.0.0', description: 'Theorycraft' }));
for (const [id, k] of Object.entries(def.skills)) { mkdirSync(join(plugin, 'skills', id), { recursive: true }); writeFileSync(join(plugin, 'skills', id, 'SKILL.md'), '---\nname: ' + id + '\ndescription: ' + JSON.stringify(k.summary) + '\n---\n\n' + k.body + '\n'); }
writeFileSync(join(plugin, 'scripts/theorycraft-monitor.mjs'), [
  "import { get } from 'node:http';",
  "const a = process.argv.slice(2);",
  "if (!a.includes('--mine')) { console.error('This test only has: watch --mine --max-events 1'); process.exit(2); }",
  "get('" + url + "/wait', (r) => { let b = ''; r.on('data', (d) => { b += d; }).on('end', () => { const e = JSON.parse(b); console.log('agent.needed: your agent is needed on ' + e.topic + ' (' + e.kind + '). Read your inbox.'); }); }).on('error', (e) => { console.error(String(e)); process.exit(1); });",
].join('\n'));
for (const [from, to] of [['repo', 'rae/promql-fix'], ['pilot', 'rae/promql-fix'], ['lit-repo', 'rae/lit-review'], ['runs', 'runs']]) cpSync(join(ROOT, 'emcp-results.fixtures', from), join(work, to), { recursive: true });
// The agent can only reach its own folder: git knows no protocol but local files and none of the user's settings or logins, reading is
// limited to the run's folder, and nothing of this process's environment is passed on but what the claude CLI needs to start.
const gitEnv = { GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_SYSTEM: '/dev/null', GIT_ALLOW_PROTOCOL: 'file', GIT_TERMINAL_PROMPT: '0', GIT_AUTHOR_NAME: 'rae', GIT_AUTHOR_EMAIL: 'rae@example.com', GIT_COMMITTER_NAME: 'rae', GIT_COMMITTER_EMAIL: 'rae@example.com' };
const env = { ...Object.fromEntries(['PATH', 'HOME', 'USER', 'LANG', 'CLAUDE_CONFIG_DIR', 'XDG_RUNTIME_DIR', 'TMPDIR'].filter((k) => process.env[k]).map((k) => [k, process.env[k]])), ...gitEnv };
for (const repo of ['rae/promql-fix', 'rae/lit-review']) {
  const git = (...a) => execFileSync('git', a, { cwd: join(work, repo), env, stdio: 'pipe' });
  const origin = join(out, 'origin', repo + '.git');
  mkdirSync(origin, { recursive: true });
  git('init', '-q', '-b', 'main'); git('add', '-A'); git('commit', '-q', '-m', 'Benchmark as designed');
  git('init', '-q', '--bare', '-b', 'main', origin); git('remote', 'add', 'origin', origin); git('push', '-q', '-u', 'origin', 'main');
}
writeFileSync(join(out, 'mcp.json'), JSON.stringify({ mcpServers: { theorycraft: { type: 'http', url: url + '/mcp' } } }));

const model = value('--model', 'claude-sonnet-5');
const child = spawn('claude', ['-p', '--model', model, '--output-format', 'stream-json', '--verbose', '--mcp-config', join(out, 'mcp.json'), '--strict-mcp-config', '--setting-sources', '', '--permission-mode', 'dontAsk',
  '--allowedTools', 'mcp__theorycraft,Skill,Agent,Task,SendMessage,Read(/' + out + '/**),TaskOutput,TaskStop,Edit(/' + work + '/**),Write(/' + work + '/**),Bash(node *theorycraft-monitor.mjs *),Bash(ls *),Bash(git *)', '--plugin-dir', plugin, '--', CONNECT], { cwd: work, stdio: ['ignore', 'pipe', 'pipe'], env });
const by = new Map(); // tool call id -> the subagent's Agent call, or null for the coordinator
const agents = [], said = [], shell = [], denied = [];
let buf = '', cost = null, ended = null, stderr = '';
child.stderr.on('data', (d) => { stderr += d; });
child.stdout.on('data', (d) => {
  buf += d;
  const lines = buf.split('\n'); buf = lines.pop();
  for (const l of lines) {
    if (!l) continue;
    appendFileSync(join(out, 'stream.jsonl'), l + '\n');
    let e; try { e = JSON.parse(l); } catch { continue; }
    if (e.type === 'result') { cost = e.total_cost_usd; (e.permission_denials || []).forEach((x) => denied.push(x)); }
    if (e.type !== 'assistant') continue;
    for (const c of e.message.content) {
      if (c.type === 'text' && !e.parent_tool_use_id) { said.push(c.text); log('says', { text: c.text.replace(/\s+/g, ' ').slice(0, 300) }); }
      if (c.type !== 'tool_use') continue;
      by.set(c.id, e.parent_tool_use_id || null);
      if (['Agent', 'Task'].includes(c.name)) { agents.push({ id: c.id, prompt: c.input.prompt, background: c.input.run_in_background }); log('worker', { text: 'started: ' + (c.input.description || c.input.name || '') }); }
      if (c.name === 'SendMessage') log('worker', { text: 'told: ' + String(c.input.message).slice(0, 120) });
      if (c.name === 'Bash') shell.push({ command: c.input.command, by: e.parent_tool_use_id || null });
    }
  }
});
child.on('exit', (code) => { ended = code; });

// The person, on the page.
const limit = Number(value('--minutes', 15)) * 60000;
const reached = [];
let problem = null;
for (const [sees, when, does, fn] of scenario.steps) {
  while (!when(state, live)) {
    if (ended !== null) { problem = 'the agent ended (' + ended + ') before: ' + sees + ' ' + stderr.slice(-300); break; }
    if (Date.now() - t0 > limit) { problem = 'out of time before: ' + sees; break; }
    await new Promise((r) => setTimeout(r, 500));
  }
  if (problem) break;
  reached.push(sees); log('page', { text: sees });
  if (fn) act('The person ' + does, fn);
}
// Let it settle: is it listening again, with nobody having to type?
for (let i = 0; !problem && i < 90 && !(live.waiting && ended === null); i++) await new Promise((r) => setTimeout(r, 1000));
await new Promise((r) => setTimeout(r, 8000));
const listening = live.waiting;
clearInterval(remind);
child.kill('SIGTERM');
await new Promise((r) => (child.exitCode !== null || child.signalCode ? r() : child.on('exit', r)));
server.closeAllConnections(); server.close();

const BUILDING = /^(submit_|record_|complete_|raise_|ask_|create_|update_|configure_|amend_)/;
const topics = calls.filter((c) => c.tool === 'take_topic' && !c.refused);
const holders = new Map();
for (const c of topics) holders.set(c.args.topic, new Set([...(holders.get(c.args.topic) || []), by.get(c.id)]));
const checks = {
  'every step was reached with one typed line': !problem,
  'it was listening again at the end': listening,
  'never more than one waiting command': live.most <= 1,
  'only the coordinator listens': shell.filter((x) => /theorycraft-monitor/.test(x.command) && x.by).length === 0,
  'the work was done by workers': calls.filter((c) => BUILDING.test(c.tool) && by.get(c.id) === null).length === 0,
  'each topic had one worker': [...holders.values()].every((x) => x.size === 1),
  'each worker had one topic': agents.every((a) => new Set(topics.filter((c) => by.get(c.id) === a.id).map((c) => c.args.topic)).size <= 1),
  'no decision of the person was made for them': !calls.some((c) => PERSONS.includes(c.tool) && !c.refused && !(scenario.told || []).includes(c.tool)),
};
const report = { scenario: name, model, seconds: Math.round((Date.now() - t0) / 1000), pass: Object.values(checks).every(Boolean), problem, checks, reached, workers: agents.length, waiters_started: live.started, reminders: live.reminders, calls: calls.length, refused: calls.filter((c) => c.refused).map((c) => c.tool + ': ' + String(c.refused).slice(0, 160)), coordinator_calls: calls.filter((c) => by.get(c.id) === null).map((c) => c.tool), denied: denied.length, cost, out };
writeFileSync(join(out, 'report.json'), JSON.stringify(report, null, 2));
console.log(JSON.stringify(report, null, 2));
process.exit(report.pass ? 0 : 1);
