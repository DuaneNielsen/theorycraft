#!/usr/bin/env node
// Theorycraft experiment plan and benchmark build monitor (Node 20 or later, no dependencies).
//
// Commands:
//   watch   Read GET /api/v1/events, reconnecting with Last-Event-ID, and print one line for each event. Every event by
//           default; --question, --benchmark, --experiment and --event narrow it, and --max-events 1 ends at the first.
//           With --mine it reads GET /api/v1/me/events instead: only that something waits for the person's own agent.
//   status  Read GET /api/v1/questions/<Q>/plan/next and /plan once and print where the plan stands.
//   wait    Wait until a benchmark build needs its agent: the owner asked for a change, accepted a step, or handed a review
//           over. Prints one line and stops. It reads the build without the token, so waiting does not count as working on it.
//
// Exit codes: 0 done (or watch stopped with Ctrl-C), 1 the server refused or could not be reached, 2 wrong arguments.
// watch and wait retry for ever while the server is down. They stop when the server refuses the token (401 or 403).

import { spawnSync } from 'node:child_process';
import { accessSync, constants, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

const USAGE = `usage: theorycraft-monitor watch [filters] [options]
       theorycraft-monitor wait --benchmark BENCHMARK [options]
       theorycraft-monitor status --question QUESTION [options]`;
const HELP = `${USAGE}

Wait for events on Theorycraft, or for your turn on a benchmark build, or see where an experiment plan stands.

  -q, --question ID      Question ID (e.g. Q5); required for status, a filter for watch
  -b, --benchmark ID     Benchmark ID; required for wait, a filter for watch
  --url URL              Theorycraft server base URL (defaults to THEORYCRAFT_URL or https://theorycraft.gigamind.io)
  --token TOKEN          Bearer token (defaults to THEORYCRAFT_TOKEN or ~/.config/theorycraft/token)
  --json                 Emit JSON / JSONL output
  -h, --help             Show this help and exit

watch only (with no filter it prints every event; repeat a filter to name more than one):
  -x, --experiment ID    Events of this wave or step of an experiment plan
  -e, --event TYPE       Only events of this type (run.completed, or 'plan.*' for all of a kind)
  --mine                 Only what waits for the agent of one person, on any topic: read_my_inbox says what
  --key KEY              With --mine: whose, the listen_key that read_my_inbox gives (without it the token says whose)
  --last-event-id ID     Resume the event stream after this event
  --max-events N         Exit after N events (0 = stream forever)

watch and wait:
  --timeout SECONDS      Reconnect after this long with nothing from the server (default 90)
  --wake-codex           In an open Codex session: when this ends, send the session a message, which starts its next turn`;

const STATUS_TIMEOUT_MS = 15_000;
const MAX_BACKOFF_S = 30;
const MAX_TIMER_MS = 2 ** 31 - 1;
const WAKE_ATTEMPTS = 5;
const WAKE_AGAIN_S = 10;
const OPEN = Symbol('open');

class UsageError extends Error {}

class HttpError extends Error {
  constructor(status, body) {
    super(`HTTP ${status}`);
    this.status = status;
    this.body = body;
  }
}

const sleep = (seconds) => new Promise((resolve) => setTimeout(resolve, seconds * 1000));

// fetch says only "fetch failed"; what went wrong is in its cause.
const reason = (err) => err.cause?.message || err.cause?.code || err.message;

// JSON with everything outside ASCII escaped, so a line reads the same in any locale.
const toJson = (value, indent) =>
  JSON.stringify(value, null, indent).replace(/[^\n -~]/g, (c) => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0'));

function resolveToken(explicit) {
  const given = explicit?.trim() || process.env.THEORYCRAFT_TOKEN?.trim();
  if (given) return given;
  const base = process.env.XDG_CONFIG_HOME || join(homedir(), '.config');
  try {
    return readFileSync(join(base, 'theorycraft', 'token'), 'utf8').trim() || null;
  } catch {
    return null;
  }
}

function makeHeaders(token, accept, lastEventId, key) {
  const headers = { Accept: accept, 'User-Agent': 'theorycraft-monitor/0.3.0' };
  if (key) headers['X-Listen-Key'] = key;
  else if (token) headers.Authorization = `Bearer ${token}`;
  if (lastEventId) headers['Last-Event-ID'] = lastEventId;
  return headers;
}

async function getJson(url, token) {
  const res = await fetch(url, { headers: makeHeaders(token, 'application/json'), signal: AbortSignal.timeout(STATUS_TIMEOUT_MS) });
  if (!res.ok) throw new HttpError(res.status, await res.text());
  return res.json();
}

function formatEvent(type, data) {
  const node = data.node_id ?? '?';
  if (type === 'plan.target_reached') {
    const count = `${data.arm ?? '?'} ${data.benchmark_id ?? '?'} ${data.ok ?? 0}/${data.target_n ?? 0} ok`;
    return data.all_targets_complete ? `READY_TO_COMPLETE: ${node} — ${count} (all targets complete)` : `[${node}] ${count}`;
  }
  if (type === 'plan.alert') {
    const extra = [data.run_id && `run=${data.run_id}`, data.arm, data.benchmark_id].filter(Boolean).join(' ');
    return `ALERT: ${node} ${data.alert_kind ?? 'alert'}${extra && ` (${extra})`}`;
  }
  if (type === 'plan.decision_answered') {
    const note = data.answer_note ? ` — ${data.answer_note}` : '';
    return `DECISION_ANSWERED: ${data.decision_id ?? '?'} (${node}) -> ${data.answer_key ?? '?'}${note}`;
  }
  if (type === 'build.owner_acted') {
    const next = data.next_task ? ` Next: ${data.next_task}.` : '';
    return `OWNER_ACTED: ${data.benchmark_id ?? '?'} — ${data.now_at ?? '?'}, ${data.turn ?? '?'}'s turn.${next} Call read_benchmark_build for what they said.`;
  }
  if (type === 'agent.needed') return `AGENT_NEEDED: something waits on ${data.topic ?? '?'} (${data.kind ?? '?'}). Call read_my_inbox and act on what it says.`;
  if (type === 'plan.updated') {
    const parts = [`PLAN_UPDATED: ${data.question_id ?? '?'} ${data.action ?? 'updated'}`];
    if (data.node_id) parts.push(`node=${data.node_id}`);
    if (data.ready_nodes) parts.push(`ready=${data.ready_nodes.join(',') || 'none'}`);
    return parts.join(' ');
  }
  return `${type}: ${toJson(data)}`;
}

async function status(args) {
  let next;
  let plan;
  try {
    const url = `${args.url}/api/v1/questions/${encodeURIComponent(args.question)}/plan`;
    next = await getJson(`${url}/next`, args.token);
    plan = await getJson(url, args.token);
  } catch (err) {
    if (err instanceof HttpError) console.error(`error: HTTP ${err.status} fetching plan for ${args.question}: ${err.body}`);
    else console.error(`error: could not reach ${args.url}: ${reason(err)}`);
    return 1;
  }

  if (args.json) {
    console.log(toJson({ plan, next }, 2));
    return 0;
  }

  const done = plan.summary?.by_status?.done ?? 0;
  const total = plan.summary?.total_nodes ?? 0;
  console.log(
    `Question ${plan.question_id ?? args.question} (playbook=${plan.playbook ?? '?'}, rev=${plan.revision ?? '?'}, done=${done}/${total})`,
  );
  const section = (heading, rows, line) => {
    if (rows.length) console.log([heading, ...rows.map((row) => `  - ${line(row)}`)].join('\n'));
  };
  const titled = (n) => `${n.node_id} (${n.kind}): ${n.title}`;
  const inProgress = next.in_progress ?? [];
  section('Ready to complete:', inProgress.filter((n) => n.ready_to_complete), titled);
  section('Ready to start:', next.ready ?? [], titled);
  section('In progress:', inProgress, (n) => {
    const targets = (n.run_targets ?? []).map((t) => `${t.arm}@${t.benchmark_id} ${t.observed.ok}/${t.target_n}`);
    return `${n.node_id} (${n.kind}): ${targets.join(', ') || n.title}`;
  });
  section('Open decisions (blocking):', next.open_decisions ?? [], (d) => `${d.decision_id} on ${d.node_id}: ${d.question_text}`);
  return 0;
}

// The events of one connection, after one of type OPEN once the server has answered. An event cut off by a drop is not yielded; the server sends it again after a resume.
async function* readEvents(url, headers, timeoutMs) {
  const abort = new AbortController();
  const idle = setTimeout(() => abort.abort(new Error('timed out')), timeoutMs);
  try {
    const res = await fetch(url, { headers, signal: abort.signal });
    if (!res.ok) throw new HttpError(res.status, await res.text());
    yield { type: OPEN };
    const decoder = new TextDecoder();
    let buffer = '';
    let event = { type: 'message', id: null, data: [] };
    for await (const chunk of res.body) {
      idle.refresh();
      const lines = (buffer + decoder.decode(chunk, { stream: true })).split('\n');
      buffer = lines.pop();
      for (const raw of lines) {
        const line = raw.replace(/\r+$/, '');
        if (line === '') {
          if (event.data.length) yield { ...event, data: event.data.join('\n') };
          event = { type: 'message', id: null, data: [] };
        } else if (line.startsWith('event:')) event.type = line.slice(6).trim();
        else if (line.startsWith('id:')) event.id = line.slice(3).trim();
        else if (line.startsWith('data:')) event.data.push(line.slice(5).replace(/^ +/, ''));
      }
    }
  } finally {
    clearTimeout(idle);
    abort.abort();
  }
}

function parsePayload(raw) {
  try {
    return JSON.parse(raw);
  } catch {
    return { raw };
  }
}

// Hands each event of the stream to `take`, reconnecting for ever, until it answers with an exit code. The first event of
// each connection is OPEN.
async function follow(args, filter, what, token, take) {
  process.on('SIGINT', () => process.exit(0));
  const url = `${args.url}/api/v1/${args.mine ? 'me/' : ''}events${filter && `?${filter}`}`;
  let lastEventId = args.lastEventId;
  let backoff = 1;

  for (;;) {
    let ended = 'closed by the server';
    try {
      const headers = makeHeaders(token, 'text/event-stream', lastEventId, args.key);
      for await (const event of readEvents(url, headers, args.timeoutMs)) {
        if (event.type === OPEN) backoff = 1;
        const code = await take(event);
        if (code !== undefined) return code;
        if (event.id) lastEventId = event.id;
      }
    } catch (err) {
      if (err.status === 401 || err.status === 403) {
        console.error(`error: HTTP ${err.status} watching ${what}: ${err.body}`);
        return 1;
      }
      ended = reason(err);
    }
    // A clean close waits too: a server that accepts and closes at once must not be asked in a tight loop.
    console.error(`warn: SSE stream disconnected (${ended}); reconnecting in ${backoff}s`);
    await sleep(backoff);
    backoff = Math.min(backoff * 2, MAX_BACKOFF_S);
  }
}

function watch(args) {
  let emitted = 0;
  const filters = Object.entries(FILTERS).filter(([option]) => args[option]?.length);
  const query = filters.map(([option, name]) => `${name}=${args[option].map(encodeURIComponent).join(',')}`).join('&');
  const what = args.mine ? 'your inbox' : filters.flatMap(([option]) => args[option]).join(', ') || 'all events';
  return follow(args, query, what, args.token, (event) => {
    if (event.type === OPEN) return undefined;
    const data = parsePayload(event.data);
    console.log(args.json ? toJson({ id: event.id, event: event.type, data }) : formatEvent(event.type, data ?? {}));
    // the server's own notices are not what the caller waits for
    if (event.type.startsWith('emcp.')) return undefined;
    emitted += 1;
    if (!args.maxEvents || emitted < args.maxEvents) return undefined;
    if (event.id) console.error(`to go on from here: --last-event-id ${event.id}`);
    return 0;
  });
}

// The build is read on every connection, not only on its events: what changed while nobody listened is found too.
function wait(args) {
  const id = args.benchmark;
  const build = `${args.url}/api/v1/benchmarks/${encodeURIComponent(id)}/build`;
  let asked = false;
  return follow(args, `benchmark_id=${encodeURIComponent(id)}`, id, null, async (event) => {
    if (event.type !== OPEN && parsePayload(event.data)?.entity !== 'benchmark_build') return undefined;
    let turn;
    let question;
    try {
      ({ turn, question } = await getJson(build, null));
    } catch (err) {
      if (err.status !== 404) throw err;
      console.error(`error: ${id} has no build: ${err.body}`);
      return 1;
    }
    // an answered question is the owner's answer, also when the step itself is the owner's
    const answered = asked && Boolean(question?.answer);
    asked = Boolean(question && !question.answer);
    if (turn === 'owner' && !answered) return undefined;
    if (args.json) console.log(toJson({ benchmark_id: id, turn }));
    else if (turn === 'nobody') console.log(`BUILD_DONE: ${id} — nothing is left to do on the build.`);
    else console.log(`YOUR_TURN: ${id} — the owner has answered. Call read_benchmark_build for ${id} and do its task.`);
    return 0;
  });
}

// Inside Codex's sandbox the wait would hear its event and never deliver the message, while the web app shows the agent as
// listening. The sandbox cannot write to Codex's own folder, so that tells.
function canReachCodex() {
  try {
    accessSync(process.env.CODEX_HOME || join(homedir(), '.codex'), constants.W_OK);
    return true;
  } catch {
    return false;
  }
}

// Codex does not wake when a background command ends, but a message queued for an idle session starts a turn. The message
// reads as the person's own words, so it is a fixed text and never what the event said.
async function wakeCodex(args) {
  const next = args.benchmark && !Array.isArray(args.benchmark)
    ? `Read the benchmark build ${args.benchmark} and carry on from there.`
    : args.mine ? 'Call read_my_inbox and act on what it says.' : 'Read what your waiting command printed and carry on from there.';
  const message = ['--thread', process.env.CODEX_THREAD_ID, '--message', `What you were waiting for on Theorycraft has happened. ${next}`];
  let failed;
  for (let attempt = 0; attempt < WAKE_ATTEMPTS; attempt += 1) {
    if (attempt) await sleep(WAKE_AGAIN_S);
    // a session on Codex's background server is reached there, any other through its own queue
    for (const where of [['--remote', 'unix://'], []]) {
      failed = spawnSync('codex', ['queue', ...where, ...message], { encoding: 'utf8', timeout: STATUS_TIMEOUT_MS });
      if (failed.status === 0) return 0;
    }
  }
  console.error(`error: could not wake the Codex session: ${failed.error?.message || failed.stderr.trim()}`);
  return 1;
}

const COMMON_OPTIONS = {
  url: { type: 'string' },
  token: { type: 'string' },
  json: { type: 'boolean' },
  help: { type: 'boolean', short: 'h' },
};
// watch's filters, and what the server calls them.
const FILTERS = { question: 'question_id', benchmark: 'benchmark_id', experiment: 'experiment', event: 'event' };
const TIMEOUT = { timeout: { type: 'string' }, 'wake-codex': { type: 'boolean' } };
const COMMANDS = {
  watch: {
    run: watch,
    options: {
      ...COMMON_OPTIONS,
      ...TIMEOUT,
      question: { type: 'string', short: 'q', multiple: true },
      benchmark: { type: 'string', short: 'b', multiple: true },
      experiment: { type: 'string', short: 'x', multiple: true },
      event: { type: 'string', short: 'e', multiple: true },
      mine: { type: 'boolean' }, key: { type: 'string' },
      'last-event-id': { type: 'string' }, 'max-events': { type: 'string' },
    },
  },
  status: { run: status, about: 'question', options: { ...COMMON_OPTIONS, question: { type: 'string', short: 'q' } } },
  wait: { run: wait, about: 'benchmark', options: { ...COMMON_OPTIONS, ...TIMEOUT, benchmark: { type: 'string', short: 'b' } } },
};

function readArgs({ options, about }, argv) {
  let values;
  try {
    ({ values } = parseArgs({ args: argv, options }));
  } catch (err) {
    throw new UsageError(err.message);
  }
  if (values.help) return null;
  if (about && values[about] === undefined) throw new UsageError(`the following arguments are required: --${about}/-${about[0]}`);
  const url = (values.url || process.env.THEORYCRAFT_URL || 'https://theorycraft.gigamind.io').replace(/\/+$/, '');
  if (!/^https?:/.test(url) || !URL.canParse(url)) throw new UsageError(`argument --url: not an http(s) address: ${url}`);
  const maxEvents = values['max-events'] ?? '0';
  if (!/^\d+$/.test(maxEvents)) throw new UsageError(`argument --max-events: not a whole number: ${maxEvents}`);
  if (values.key !== undefined && !values.mine) throw new UsageError('argument --key: works only with --mine');
  if (values.mine && Object.keys(FILTERS).some((f) => values[f])) throw new UsageError('argument --mine: takes no filters; your inbox has every topic of yours');
  const timeout = Number(values.timeout ?? 90);
  if (!(timeout > 0)) throw new UsageError(`argument --timeout: not a number of seconds above 0: ${values.timeout}`);
  if (values['wake-codex']) {
    if (!process.env.CODEX_THREAD_ID) throw new UsageError('argument --wake-codex: works only inside Codex');
    if (options['max-events'] && maxEvents === '0') throw new UsageError('argument --wake-codex: needs --max-events, so that the watch ends');
    if (!canReachCodex()) {
      throw new UsageError('argument --wake-codex: not started, because this command is inside the sandbox and could not wake you. '
        + 'Start it again outside the sandbox (sandbox_permissions "require_escalated"). If that is refused, run it in the '
        + 'foreground without --wake-codex and keep waiting for it.');
    }
  }
  return {
    question: values.question,
    benchmark: values.benchmark,
    experiment: values.experiment,
    event: values.event,
    mine: values.mine,
    key: values.key?.trim(),
    url,
    token: resolveToken(values.token),
    json: values.json,
    wakeCodex: values['wake-codex'],
    lastEventId: values['last-event-id'],
    maxEvents: Number(maxEvents),
    timeoutMs: Math.min(timeout * 1000, MAX_TIMER_MS),
  };
}

async function main([name, ...rest]) {
  const help = name === '-h' || name === '--help';
  if (!help && !Object.hasOwn(COMMANDS, name ?? '')) {
    throw new UsageError(name ? `unknown command: ${name}` : 'a command is required: watch, status or wait');
  }
  const args = help ? null : readArgs(COMMANDS[name], rest);
  if (args) {
    const code = await COMMANDS[name].run(args);
    return code === 0 && args.wakeCodex ? wakeCodex(args) : code;
  }
  console.log(HELP);
  return 0;
}

// Whoever read the output has gone (watch | head -1): stop instead of watching for nobody.
process.stdout.on('error', (err) => {
  if (err.code === 'EPIPE') process.exit(0);
  throw err;
});

try {
  process.exitCode = await main(process.argv.slice(2));
} catch (err) {
  if (!(err instanceof UsageError)) throw err;
  console.error(`${USAGE}\ntheorycraft-monitor: error: ${err.message}`);
  process.exitCode = 2;
}
