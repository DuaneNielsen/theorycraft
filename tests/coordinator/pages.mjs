// The person's side of the coordinator pattern in the built-in pages, in a real browser on a real server.
//   node tests/coordinator/pages.mjs [--out DIR]
// Needs REHEARSAL_DIR, google-chrome (or CHROME) and: cargo build --bin emcp-ledger-v2 --example sim_world
// The test plays the agent itself: its tool calls with rae's token, its waiting command with the plugin's own script.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { ROOT, pause, startWorld } from './world.mjs';

const i = process.argv.indexOf('--out');
const out = resolve(i < 0 ? mkdtempSync(join(tmpdir(), 'coordinator-pages-')) : process.argv[i + 1]);
mkdirSync(out, { recursive: true });
const { origin, tokens, web } = await startWorld(join(out, 'server'), '16.');

async function agent(name, args = {}) {
  const r = await fetch(origin + '/mcp', {
    method: 'POST',
    headers: { 'content-type': 'application/json', accept: 'application/json, text/event-stream', 'mcp-protocol-version': '2025-11-25', authorization: 'Bearer ' + tokens.rae },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }),
  });
  const text = await r.text();
  const { result } = JSON.parse(text.split('\n').findLast((l) => l.startsWith('data:'))?.slice(5) ?? text);
  assert.ok(result && !result.isError && result.structuredContent.ok !== false, name + ': ' + text);
  return result.structuredContent;
}

const chrome = spawn(process.env.CHROME || 'google-chrome', ['--headless=new', '--remote-debugging-port=0', '--user-data-dir=' + join(out, 'chrome'), '--no-first-run', '--window-size=1400,1000', 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
process.on('exit', () => chrome.kill());
const debug = await new Promise((done, fail) => {
  let said = '';
  chrome.stderr.on('data', (d) => { said += d; const m = /ws:\/\/([^/]+)\//.exec(said); if (m) done('http://' + m[1]); });
  chrome.on('exit', () => fail(new Error('the browser did not start: ' + said)));
});
const socket = new WebSocket((await (await fetch(debug + '/json/list')).json()).find((t) => t.type === 'page').webSocketDebuggerUrl);
await new Promise((r) => socket.addEventListener('open', r, { once: true }));
const asked = new Map();
let ids = 0;
const personal = [];
socket.addEventListener('message', (e) => { const m = JSON.parse(e.data); if (m.method === 'Network.requestWillBeSent' && m.params.request.url.includes('/api/v1/me/')) personal.push(m.params.request.url); asked.get(m.id)?.(m); asked.delete(m.id); });
const cdp = (method, params = {}) => new Promise((done, fail) => {
  asked.set(++ids, (m) => (m.error ? fail(new Error(method + ': ' + m.error.message)) : done(m.result)));
  socket.send(JSON.stringify({ id: ids, method, params }));
});
async function see(expression) {
  const r = await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
  if (r.exceptionDetails) throw new Error(expression + ': ' + r.exceptionDetails.exception?.description);
  return r.result.value;
}
async function until(what, expression, seconds = 15) {
  for (const end = Date.now() + seconds * 1000; ;) {
    if (await see(expression)) { console.log('ok   ' + what); return; }
    if (Date.now() > end) { await shot('failed'); throw new Error('not seen in ' + seconds + ' s: ' + what + '\n' + await see('document.querySelector(".agent-box")?.outerHTML')); }
    await pause(100);
  }
}
const shot = async (name) => writeFileSync(join(out, name + '.png'), Buffer.from((await cdp('Page.captureScreenshot')).data, 'base64'));
const open = (path) => cdp('Page.navigate', { url: origin + path });
const type = (text) => cdp('Input.insertText', { text });
const enter = async () => { for (const kind of ['keyDown', 'keyUp']) await cdp('Input.dispatchKeyEvent', { type: kind, key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, text: kind === 'keyDown' ? '\r' : undefined }); };
const box = (s = '') => 'document.querySelector(".agent-box:not(.hidden)' + (s && ' ' + s) + '")';
const says = (s, text) => box(s) + '?.innerText.includes(' + JSON.stringify(text) + ')';

await cdp('Page.enable');
await cdp('Network.enable');
await open('/?tab=benchmarks&benchmark=promql');
await until('signed out, the page of a benchmark is there', '!!document.querySelector("#benchmark-detail-pane .agent-box")');
await pause(1500);
assert.equal(await see(box() + ' === null'), true, 'signed out, nothing about an agent is shown');
await open('/?question=Q-SPEC');
await until('signed out, the page of a question is there', '!!document.querySelector("#questions-list .agent-box")');
await pause(1500);
assert.deepEqual(personal, [], 'signed out, nothing personal is asked for');

await cdp('Network.setCookie', { url: origin, name: 'tc_session', value: 'session-of-rae', httpOnly: true, sameSite: 'Lax' });
await open('/?tab=benchmarks&benchmark=promql');
await until('signed in, with the line to paste', says('.agent-status', 'not connected') + ' && ' + says('.agent-status', "Connect to Theorycraft and look after my work there. You may commit and push to my benchmarks' own repositories."));
await shot('not-connected');

const { listen_key } = await agent('read_my_inbox');
const waiter = spawn(process.execPath, [join(ROOT, 'plugins/theorycraft/scripts/theorycraft-monitor.mjs'), 'watch', '--mine', '--key', listen_key, '--max-events', '1', '--url', origin], { stdio: ['ignore', 'pipe', 'inherit'] });
process.on('exit', () => waiter.kill());
let heard = '';
waiter.stdout.on('data', (d) => { heard += d; });
const ended = new Promise((r) => waiter.on('exit', r));
await until('the agent listens: the page says it is connected', says('.agent-status', 'Your agent is connected'));

await see(box('textarea') + '.focus()');
await type('Is <b>CH-1</b> right?');
await enter();
await until('the message is on the page as it was typed, and the box is empty', says('.from-you', 'Is <b>CH-1</b> right?') + ' && ' + box('textarea') + '.value === ""');
assert.equal(await ended, 0);
assert.match(heard, /AGENT_NEEDED: something waits on benchmark:promql/);
console.log('ok   the message woke the agent');

const { messages } = await agent('take_topic', { topic: 'benchmark:promql', worker: 'worker-promql' });
assert.deepEqual(messages.map((m) => m.text), ['Is <b>CH-1</b> right?']);
await type('A half-written se');
await see(box() + '.wasHere = true');
await agent('reply_in_app', { topic: 'benchmark:promql', text: 'Yes, line 180 is wrong.', answers: messages[0].message_id });
await until('the answer appears without a reload', says('.from-agent', 'Yes, line 180 is wrong.'));
// left as it is: the page says so and why, until something changes
await agent('leave_topic', { topic: 'benchmark:promql', reason: 'You want to look at <i>line 180</i> first.' });
await until('the page says that the topic was left, and why', says('.agent-left', 'You want to look at <i>line 180</i> first.'));
await shot('left');
// an event of the ledger draws the page again
await see('document.querySelector("#benchmark-detail-pane h3").old = true');
await web('POST', '/api/v1/benchmarks/promql/challenges', { about: 'benchmark', title: 'Another', text: 'How I know.' }, 'kim');
await until('the page was drawn again', '!document.querySelector("#benchmark-detail-pane h3").old');
await until('somebody challenged it, so it is not left any more', box('.agent-left') + '?.innerText === ""');
await type('ntence');
assert.equal(await see(box('textarea') + '.value'), 'A half-written sentence', 'what is being written stays, and so does the cursor');
console.log('ok   a half-written message outlives a redraw');
await shot('benchmark');

await open('/?question=Q-SPEC');
await until('the page of a question has a conversation of its own', says('.agent-messages', 'Nothing written here yet.') + ' && ' + box() + '.dataset.agentTopic === "question:Q-SPEC"');
await see(box('textarea') + '.focus()');
await type('Which theory is ahead?');
await see(box('button[type=submit]') + '.click()');
await until('a message on it is kept', says('.from-you', 'Which theory is ahead?'));
await shot('question');
const { identifier } = await cdp('Page.addScriptToEvaluateOnNewDocument', { source: 'new MutationObserver((_, o) => { if (document.documentElement) { document.documentElement.dataset.agentBox = "own"; o.disconnect(); } }).observe(document, { childList: true })' });
await open('/?question=Q-SPEC&own=1');
await until('a page with its own box gets no second one', 'document.documentElement?.dataset.agentBox === "own" && !!document.querySelector("[data-question-card] .question-body") && !document.querySelector(".agent-box, [data-agent-box]:not(html)")');
await cdp('Page.removeScriptToEvaluateOnNewDocument', { identifier });
console.log('all held; pictures in ' + out);
process.exit(0);
