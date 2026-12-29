// Plays one scene of emcp-results.sim.js against the real server and judges it by rehearsal's own rules. Used by
// test_sim_scenes.py, which starts the server on the scene's world.
//
//   node sim_scene.mjs list                                      every scene, as JSON
//   node sim_scene.mjs world <scene>                             the state its world starts in, and who signs in
//   node sim_scene.mjs play <scene> <dir> <server url> <helper>  plays it; commands come as JSON lines on stdin:
//        {"do":"fixtures","container":C}   puts the scene's files into the agent's folder (emcp-results.tests.mjs)
//        {"do":"turn"}                     starts the next message and answers with its prompt
//        {"do":"script"}                   makes every scripted call itself: no agent
//        {"do":"score"}                    judges what was done
//
// How it works. rehearsal scores a run by replaying the agent's calls through its engine, with what others do in
// between, and runs the scene's `expect` predicates on the sim's state. Here the sim's tools are swapped for ones that ask
// the server, and its state for what the ledger holds, read back in the sim's shape (examples/sim_world.rs snapshot).
// Each call reaches the server once: its answer and the state after it are kept, and every later replay reads those. So
// the pairing of calls, the checks and the words on script, wandered and diverged are rehearsal's own code.
//
// The agent speaks MCP to <dir>/share/mcp.sock. Everything but tools/call goes to the server unchanged.
import { execFile, spawn, spawnSync } from 'node:child_process';
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { promisify } from 'node:util';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const SIM = join(ROOT, 'emcp-results.sim.js');
const REHEARSAL = resolve(process.env.REHEARSAL_DIR || join(ROOT, '../rehearsal'));
const load = (name) => import(pathToFileURL(join(REHEARSAL, name)).href).catch((err) => {
  throw new Error(`rehearsal is not at ${REHEARSAL} (set REHEARSAL_DIR to a checkout of it): ${err.message}`);
});
const { loadSim } = await load('build.mjs');
const { callTool, distanceText, findScene, flowOf, pathReport, readJournal, reportText, scriptOf, startTurn } = await load('agent.mjs');
const { changesOf, loadSettings, resultOf } = await load('runner.mjs');

const sim = loadSim(SIM);
// rehearsal plays a REST call in a script only when the step itself says who makes it. The sim says so inside the request,
// or not at all: that is the runner reading back what it sent.
for (const node of sim.S.nodes(sim.def)) for (const step of node.own) if (step.kind === 'rest') step.actor ??= step.req.actor || 'runner';
// Rehearsal gives an agent what follows a message. A scene that is only calls and checks has none, and its calls would be
// taken for the starting state and never made: it gets an empty message before its first call.
for (const node of sim.S.nodes(sim.def)) {
  if (!node.chain.some((n) => n.own.some((s) => s.kind === 'user'))) node.own.splice(node.own.findIndex((s) => s.kind === 'call'), 0, { kind: 'user', text: '' });
}
const copyOf = (x) => (x === undefined ? undefined : JSON.parse(JSON.stringify(x)));
// JSON says nothing about the order of an object's keys, but some checks read it. The server's keys are put in the order of
// the sim's own answer to the same call; a key either side lacks still shows.
function keysAs(like, v) {
  if (Array.isArray(v)) return v.map((x, i) => keysAs(Array.isArray(like) ? like[i] ?? like[0] : undefined, x));
  if (!v || typeof v !== 'object') return v;
  const model = like && typeof like === 'object' && !Array.isArray(like) ? like : {};
  const keys = [...Object.keys(model).filter((k) => Object.hasOwn(v, k)), ...Object.keys(v).filter((k) => !Object.hasOwn(model, k))];
  return Object.fromEntries(keys.map((k) => [k, keysAs(model[k], v[k])]));
}
const callsOf = (turn) => turn.items.filter((x) => x.kind === 'call');

function list() {
  return sim.S.nodes(sim.def).map((n) => ({
    scene: n.pathKey, title: n.title, world: n.world, kind: n.src.kind === 'negative' ? 'negative' : 'agent',
    needs: sim.S.needsOf(sim.def, n).list.map((x) => x.name),
    messages: scriptOf(sim, n).turns.length,
    tools: [...new Set(scriptOf(sim, n).turns.flatMap(callsOf).map((c) => c.tool))],
  }));
}

// The server runs on the real clock and says how long ago a step was touched, so the sim's times are moved to the present
// before the world is loaded, and what the server says is moved back (as tests/sim_unit_cases.rs does).
const SIM_NOW = Date.parse('2026-12-16T19:00:00Z');
const TIMED = ['questionRepos', 'plans', 'challenges', 'stars'];
function moveTimes(v, by) {
  if (Array.isArray(v)) return v.map((x) => moveTimes(x, by));
  if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, moveTimes(x, by)]));
  if (typeof v !== 'string' || !/^\d{4}-\d\d-\d\dT[\d:.]+Z$/.test(v)) return v;
  let t = Date.parse(v) + by;
  if (by < 0 && t > SIM_NOW && t < SIM_NOW + 3_600_000) t = SIM_NOW; // written while the scene was played: the sim's now
  return new Date(t).toISOString().replace('.000Z', 'Z');
}
const moveParts = (state, by) => ({ ...state, ...Object.fromEntries(TIMED.filter((k) => state[k]).map((k) => [k, moveTimes(state[k], by)])) });

const signIns = (node) => node.chain.flatMap((n) => n.own).filter((s) => s.kind === 'authorize').map((s) => s.opts);
function world(node) {
  const fixture = copyOf(sim.def.worlds[node.world]());
  const subjects = [...Object.keys(fixture.identities), ...signIns(node).map((o) => o.principal && o.principal.subject)];
  const moved = Math.floor((Date.now() - SIM_NOW) / 1000) * 1000;
  return { fixture: moveParts(fixture, moved), moved, subjects: [...new Set(subjects.filter(Boolean))] };
}

// One HTTP request, waited for: the engine that replays the scene is synchronous.
const REQUEST = `let s='';process.stdin.on('data',(d)=>s+=d).on('end',async()=>{const {url,...o}=JSON.parse(s);
const r=await fetch(url,o);process.stdout.write(JSON.stringify({status:r.status,text:await r.text()}))});`;
function request(input) {
  const r = spawnSync(process.execPath, ['-e', REQUEST], { input: JSON.stringify(input), encoding: 'utf8', timeout: 120_000, maxBuffer: 1 << 28 });
  if (r.status !== 0) throw new Error(`no answer from ${input.url}: ${r.stderr || r.error}`);
  return JSON.parse(r.stdout);
}
// Listens to the server's event feed for as long as the scene is played, and writes each event down as a line of JSON.
const LISTEN = `const {createWriteStream}=require('node:fs');const [url,file]=process.argv.slice(1);const out=createWriteStream(file);
(async()=>{const r=await fetch(url,{headers:{accept:'text/event-stream'}});if(!r.ok)throw new Error('the event feed answered '+r.status);
out.write(JSON.stringify({open:true})+'\\n');const d=new TextDecoder();let s='';
for await(const c of r.body){s+=d.decode(c,{stream:true}).replaceAll('\\r','');let i;while((i=s.indexOf('\\n\\n'))>=0){const b=s.slice(0,i).split('\\n');s=s.slice(i+2);
const f=(k)=>b.filter((l)=>l.startsWith(k+':')).map((l)=>l.slice(k.length+1).trim()).join('\\n');if(f('data'))out.write(JSON.stringify({event:f('event'),data:f('data')})+'\\n');}}})();`;
const pause = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);

// One JSON body, or a stream whose last data line is the answer.
const message = (text) => JSON.parse(text.split('\n').findLast((l) => l.startsWith('data:'))?.slice(5) ?? text);

class Server {
  constructor(url, dir, helper) {
    Object.assign(this, { url, dir, helper, version: '2025-11-25' });
    this.fixture = JSON.parse(readFileSync(join(dir, 'fixture.json'), 'utf8'));
    this.moved = JSON.parse(readFileSync(join(dir, 'world.json'), 'utf8')).moved;
    this.tokens = JSON.parse(readFileSync(join(dir, 'tokens.json'), 'utf8'));
  }

  listen() {
    this.feed = join(this.dir, 'events.jsonl');
    writeFileSync(this.feed, '');
    const child = spawn(process.execPath, ['-e', LISTEN, `${this.url}/api/v1/events`, this.feed], { stdio: ['ignore', 'ignore', 'inherit'] });
    process.on('exit', () => child.kill());
    for (let i = 0; !this.events(); i++) {
      if (i > 200) throw new Error('the server did not open its event feed');
      pause(50);
    }
  }

  // The events the server has sent, or null while the feed is not open.
  events() {
    const sent = readFileSync(this.feed, 'utf8').split('\n').slice(0, -1).map((l) => JSON.parse(l));
    return sent.length ? sent.slice(1) : null;
  }

  // The payload of the event of this name that says at least what `payload` says; null when none comes.
  sent(name, payload) {
    const same = (e) => e.event === name && Object.entries(payload).every(([k, v]) => JSON.stringify(JSON.parse(e.data)[k]) === JSON.stringify(v));
    for (let i = 0; i < 50; i++) {
      const e = this.events().find(same);
      if (e) return JSON.parse(e.data);
      pause(100);
    }
    return null;
  }

  headers(subject) {
    if (subject && !this.tokens[subject]) throw new Error(`no token for ${subject}`);
    return { 'content-type': 'application/json', accept: 'application/json, text/event-stream', ...(subject ? { authorization: `Bearer ${this.tokens[subject]}` } : {}) };
  }

  // A tool call as { raw, result } or { raw, error }: raw is the MCP result as the server gave it.
  call(tool, args, subject) {
    const { status, text } = request({
      url: `${this.url}/mcp`, method: 'POST', headers: { ...this.headers(subject), 'mcp-protocol-version': this.version },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: tool, arguments: args } }),
    });
    const refused = (error) => ({ error, raw: { content: [{ type: 'text', text: error }], isError: true } });
    if (status === 401) return refused(`401 Unauthorized: ${text}`);
    if (status >= 400) return refused(`${status}: ${text}`);
    const m = message(text);
    if (m.error) return refused(`MCP error ${m.error.code}: ${m.error.message}`);
    const said = (m.result.content || []).filter((c) => c.type === 'text').map((c) => c.text).join('\n');
    if (m.result.isError) return { error: said, raw: m.result };
    let result = m.result.structuredContent;
    if (result === undefined) { try { result = JSON.parse(said); } catch { result = said; } }
    return { result: moveTimes(result, -this.moved), raw: m.result };
  }

  // What a person does in the web app: the tool's own REST route, called with their browser session.
  app(tool, args, subject) {
    const [, method, path] = /\(REST: (\w+) (\/\S+?)\)/.exec(sim.def.tools[tool].doc);
    return this.rest(method, path.replace(/\{(\w+)\}/g, ':$1'), { params: args, body: args }, subject, {
      'content-type': 'application/json', accept: 'application/json', cookie: `tc_session=session-of-${subject}`, 'sec-fetch-site': 'same-origin',
    });
  }

  rest(method, path, req, subject, headers = this.headers(subject)) {
    const values = { ...req.body, ...req.query, ...req.params };
    const query = new URLSearchParams(Object.entries(req.query || {}).filter(([k]) => !path.includes(`:${k}`)));
    const { status, text } = request({
      url: `${this.url}${path.replace(/:(\w+)/g, (_, k) => encodeURIComponent(values[k]))}${query.size ? `?${query}` : ''}`,
      method, headers, ...(req.body ? { body: JSON.stringify(req.body) } : {}),
    });
    return status >= 400 ? { error: `${status} ${text}`, status } : { status, result: text ? moveTimes(JSON.parse(text), -this.moved) : null };
  }

  // What the ledger holds now, in the sim's shape. A part nothing reads back yet is left out, so a check on it fails.
  state() {
    const r = spawnSync(this.helper, ['snapshot', join(this.dir, 'fixture.json'), this.dir], { encoding: 'utf8', maxBuffer: 1 << 28 });
    if (r.status !== 0) throw new Error(`reading the ledger back failed: ${r.stderr}`);
    const { state, not_read_back } = JSON.parse(r.stdout);
    this.notReadBack = not_read_back;
    return { ...moveParts(state, -this.moved), multiUser: this.fixture.multiUser, now: this.fixture.now };
  }
}

// The sim with the server behind its tools.
function onServer(server) {
  const { S, def } = sim;
  const start = server.state();
  const pushes = new Map(); // an event the script has the server push -> what the server sent, or null
  const tape = new Map(); // which call -> { n, result | error, raw, state }
  const ids = new WeakMap(); // a step of the script -> its number
  let agent = new Map(); // the arguments of a call the agent made -> which call it was
  let submits = new Set(); // the arguments of its submit_theory calls
  let from = null; // who makes the call about to run
  let seen; // in this replay: how often each call came by, and the latest one
  let last;
  let steps = 0;
  const idOf = (step) => { if (!ids.has(step)) ids.set(step, steps++); return ids.get(step); };

  const ask = (state, key, perform) => {
    if (!tape.has(key)) {
      const said = perform();
      appendFileSync(join(server.dir, 'answers.jsonl'), `${JSON.stringify({ call: key, result: said.result, error: said.error })}\n`);
      tape.set(key, copyOf({ ...said, n: tape.size, state: server.state() }));
    }
    const entry = tape.get(key);
    last = entry;
    // Scoring can put what others did at another place than it had while the agent worked: the state never goes back.
    if (entry.n > seen.latest) {
      seen.latest = entry.n;
      for (const k of Object.keys(state)) delete state[k];
      Object.assign(state, copyOf(entry.state));
    }
    if (entry.error !== undefined) throw Object.assign(new Error(entry.error), entry.status ? { status: entry.status } : {});
    return copyOf(entry.result);
  };
  const nth = (key) => { seen.count[key] = (seen.count[key] || 0) + 1; return `${key} #${seen.count[key]}`; };

  const tool = (name) => ({
    ...(Object.hasOwn(def.tools, name) ? def.tools[name] : { doc: '' }),
    auth: undefined, scopes: undefined, authorize: undefined, // the server decides who may call
    run(state, args, ctx) {
      // Someone acting in between has their own session, signed in, which the sim does not script.
      const other = from && from.startsWith('others') && server.fixture.identities[ctx.agent] ? ctx.agent : null;
      const subject = ctx.principal ? ctx.principal.subject : other;
      const key = from && from.startsWith('agent') ? from : nth(`${from} ${name} ${JSON.stringify(args)} ${subject}`);
      return ask(state, key, () => {
        let like;
        try { like = def.tools[name].run(copyOf(state), copyOf(args), ctx); } catch { /* the sim refuses it, or has no such tool */ }
        const said = other && args.as === 'human' ? server.app(name, args, subject) : server.call(name, args, subject);
        return said.error === undefined ? { ...said, result: keysAs(like, said.result) } : said;
      });
    },
  });
  const live = {
    ...def,
    worlds: { ...def.worlds },
    tools: new Proxy(def.tools, { get: (t, k) => (typeof k !== 'string' || k in Object.prototype ? Reflect.get(t, k) : tool(k)) }),
    rest: Object.fromEntries(Object.entries(def.rest).map(([k, ep]) => [k, {
      ...ep, auth: undefined, scopes: undefined, authorize: undefined,
      run(state, req, ctx) {
        const [method, path] = k.split(' ');
        const subject = ctx.principal ? ctx.principal.subject : null;
        // The sim's runner starts a run without citing its code, which the sim's own record_run refuses of a signed-in caller.
        // It cites the code of the arm's earlier runs here.
        if (k === 'POST /api/v1/runs' && subject && !req.body.code_ref) {
          req.body.code_ref = server.fixture.runs.find((r) => r.arm === req.body.arm && r.benchmark_id === req.body.benchmark_id && r.code_ref)?.code_ref;
        }
        return ask(state, nth(`rest ${k} ${JSON.stringify(req)} ${subject}`), () => {
          const said = server.rest(method, path, req, subject);
          if (said.error === undefined && ep.status && said.status !== ep.status) return { error: `answered ${said.status}, where the sim says ${ep.status}` };
          return said;
        });
      },
    }])),
  };
  for (const w of Object.keys(def.worlds)) live.worlds[w] = () => { seen = { count: {}, latest: -1 }; from = null; return copyOf(start); };

  // The script names a theory it submits itself. An agent picks its own id, so an event about a theory the ledger does not
  // hold is about the one the agent submitted.
  const theirs = (payload, state) => {
    if (!payload.theory_id || !state.theories || state.theories[payload.theory_id]) return payload;
    const own = [...agent].filter(([args]) => submits.has(args)).map(([, i]) => tape.get(`agent ${i}`)?.result?.theory_id).findLast(Boolean);
    return own ? { ...payload, theory_id: own } : payload;
  };

  // Says who makes each call. An agent's call is known by its arguments object, which comes from the journal.
  const marked = (st) => {
    if (st.kind === 'call') {
      const who = agent.has(st.args) ? `agent ${agent.get(st.args)}` : `script ${idOf(st)}`;
      return { ...st, args: (prev, state) => { from = who; return typeof st.args === 'function' ? st.args(prev, state) : st.args; } };
    }
    if (st.kind === 'push') {
      return { ...st, payload: (state, ctx) => {
        const payload = theirs(typeof st.payload === 'function' ? st.payload(state, ctx) : st.payload, state);
        const key = `${st.event} ${JSON.stringify(payload)}`;
        if (!pushes.get(key)) pushes.set(key, server.sent(st.event, payload));
        return pushes.get(key) || payload;
      } };
    }
    if (st.kind === 'meanwhile') return { ...st, fn: (w) => { from = `others ${idOf(st)}`; return st.fn(w); } };
    return st;
  };
  // Without steps of its own a run is the script itself, as the sim answers it.
  const run = (_def, id, upto, extra, opts) => (extra ? S.run(live, id, upto, extra.map(marked), opts) : S.run(def, id, upto, undefined, opts));
  return {
    loaded: { ...sim, def: live, S: Object.assign(Object.create(S), { run }) },
    with(entries) { submits = new Set(entries.filter((e) => e.tool === 'submit_theory').map((e) => e.args)); agent = new Map(entries.filter((e) => e.type === 'call').map((e, i) => [e.args, i])); return entries; },
    last: () => last,
    // The events the script has the server push that its feed never carried.
    neverSent: () => [...pushes].filter(([, sent]) => !sent).map(([key]) => key),
    // What happened beside the agent (a runner over REST, someone else's session) and did not go through.
    othersRefused: () => [...tape].filter(([k, x]) => x.error !== undefined && /^(rest|others) /.test(k)).map(([k, x]) => `${k.replace(/ \{.*/, '')}: ${x.error}`),
  };
}

// The checks that do not hold even in the sim once the steps only a harness can play are left out: they say nothing here.
function unjudged(node) {
  const script = scriptOf(sim, node);
  const entries = script.turns.flatMap((t) => [{ type: 'turn' }, ...callsOf(t).map((c) => ({ type: 'call', tool: c.tool, args: c.args }))]);
  const { checks } = pathReport(sim, node, script, entries);
  return new Set(checks.filter((c) => c.status !== 'pass').map((c) => `${c.req}: ${c.label}`));
}

function player(node, dir, url, helper) {
  const server = new Server(url, dir, helper);
  server.listen();
  const sut = onServer(server);
  const { loaded } = sut;
  const journal = join(dir, 'journal.jsonl');
  const script = scriptOf(loaded, node);

  const call = (tool, args = {}) => {
    const entry = { type: 'call', tool, args, at: new Date().toISOString() };
    const before = readJournal(journal);
    sut.with([...before, entry]);
    callTool(loaded, node, script, before, tool, args);
    appendFileSync(journal, `${JSON.stringify(entry)}\n`);
    return sut.last().raw;
  };

  // The one signed in when the scene opens; before a sign-in in mid-scene, nobody.
  const first = node.chain.flatMap((n) => n.own);
  const opening = first.slice(0, first.findIndex((s) => s.kind === 'user')).findLast((s) => s.kind === 'authorize' && !s.opts.actor && s.opts.consent !== 'deny');
  const forward = async (msg) => {
    const r = await fetch(`${url}/mcp`, {
      method: 'POST', body: JSON.stringify(msg),
      headers: { ...server.headers(opening && opening.opts.principal.subject), ...(msg.method === 'initialize' ? {} : { 'mcp-protocol-version': server.version }) },
    });
    const text = await r.text();
    if (msg.id === undefined) return null;
    if (!r.ok) return { jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: `${r.status}: ${text}` } };
    const answer = message(text);
    if (msg.method === 'initialize' && answer.result) server.version = answer.result.protocolVersion;
    return answer;
  };
  const answer = async (msg) => {
    if (msg.method !== 'tools/call') return forward(msg);
    return { jsonrpc: '2.0', id: msg.id, result: call(msg.params.name, msg.params.arguments) };
  };

  function score() {
    const entries = sut.with(readJournal(journal));
    const report = pathReport(loaded, node, script, entries);
    const flow = flowOf(loaded, node, entries);
    const skip = unjudged(node);
    const calls = report.turns.flatMap((t) => t.calls);
    const refused = calls.filter((c) => (c.scripted || c.scriptedInTurn) && c.error && !c.errorScripted);
    const failed = report.checks.filter((c) => c.status !== 'pass' && !skip.has(`${c.req}: ${c.label}`));
    for (const key of sut.neverSent()) failed.push({ status: 'fail', req: 'LIVE-EVENTS', label: `the server's event feed carries ${key}` });
    const missed = report.turns.flatMap((t, i) => t.missing.map((tool) => `message ${i + 1}: ${tool}`));
    return {
      pass: calls.length + report.checks.length > 0 && !missed.length && !refused.length && !failed.length && report.turns.every((t) => t.ran),
      result: resultOf(report, flow, changesOf(loaded, node)),
      missed, refused: refused.map((c) => `${c.tool}: ${c.error}`), failed,
      wandering: calls.filter((c) => !c.scripted && !c.scriptedInTurn).map((c) => c.tool),
      distance: distanceText(report.distance), othersRefused: sut.othersRefused(), notJudged: [...skip], notReadBack: server.notReadBack,
      report, flow, text: reportText(report),
    };
  }

  return {
    answer,
    turn: () => startTurn(loaded, node, journal),
    script() {
      for (const turn of script.turns) {
        startTurn(loaded, node, journal);
        for (const c of callsOf(turn)) call(c.tool, c.args);
      }
      return { done: true };
    },
    score,
  };
}

// The set-up code of emcp-results.tests.mjs, run in the agent's container as rehearsal runs it in its machine.
async function fixtures(node, container) {
  const { fixtures: made = {} } = await loadSettings(SIM);
  const WORK = '/home/claude/work';
  const podman = (...args) => promisify(execFile)('podman', args);
  const at = (path) => (path.startsWith('/') ? path : `${WORK}/${path}`);
  const exec = async (command, { root = false, cwd = WORK } = {}) => (await podman('exec', '--user', root ? 'root' : 'claude', '--workdir', cwd, container, ...(Array.isArray(command) ? command : ['sh', '-c', command]))).stdout;
  const copy = async (from, to) => {
    await exec(['mkdir', '-p', dirname(at(to))]);
    await podman('cp', from, `${container}:${at(to)}`);
    await exec(['chown', 'claude', at(to)], { root: true });
  };
  const tmp = mkdtempSync(join(tmpdir(), 'sim-scene-'));
  const write = async (path, text) => { writeFileSync(join(tmp, 'file'), text); await copy(join(tmp, 'file'), path); };
  const supplied = [];
  try {
    for (const { name } of sim.S.needsOf(sim.def, node).list) {
      if (!made[name]) throw new Error(`the scene needs "${name}", which emcp-results.tests.mjs does not set up`);
      await made[name]({ work: WORK, exec, copy, write, scene: node.pathKey });
      supplied.push(name);
    }
  } finally { rmSync(tmp, { recursive: true, force: true }); }
  return { supplied };
}

// JSON lines in, JSON lines out, one at a time.
function lines(input, output, handle) {
  let queue = Promise.resolve();
  createInterface({ input, crlfDelay: Infinity }).on('line', (line) => {
    if (!line.trim()) return;
    queue = queue.then(async () => {
      const out = await handle(JSON.parse(line));
      if (out && output.writable) output.write(`${JSON.stringify(out)}\n`);
    });
  });
}

const [command, key, dir, url, helper] = process.argv.slice(2);
if (command === 'list') console.log(JSON.stringify(list()));
else if (command === 'world') console.log(JSON.stringify(world(findScene(sim, key))));
else if (command === 'play') {
  const node = findScene(sim, key);
  const play = player(node, resolve(dir), url, helper);
  createServer((socket) => {
    socket.on('error', () => {});
    lines(socket, socket, (msg) => play.answer(msg).catch((err) => ({ jsonrpc: '2.0', id: msg.id ?? null, error: { code: -32603, message: err.message } })));
  }).listen(join(resolve(dir), 'share', 'mcp.sock'), () => console.log(JSON.stringify({ ready: true })));
  lines(process.stdin, process.stdout, async (m) => {
    try { return await (m.do === 'fixtures' ? fixtures(node, m.container) : play[m.do]()); } catch (err) { return { error: err.stack }; }
  });
  process.stdin.on('end', () => process.exit(0));
} else throw new Error('usage: sim_scene.mjs list | world <scene> | play <scene> <dir> <server url> <helper>');
