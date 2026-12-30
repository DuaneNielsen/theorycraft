// A new server on a world of emcp-results.sim.js, with stand-ins for sign-in and GitHub (examples/sim_world.rs), and what a
// person's browser does on it. Needs REHEARSAL_DIR and: cargo build --bin emcp-ledger-v2 --example sim_world
import { execFile, execFileSync, spawn } from 'node:child_process';
import { mkdirSync, openSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
export const pause = (ms) => new Promise((r) => setTimeout(r, ms));

// Starts it with its files in `home`. `prefix` begins the world's name; `change` may edit its starting state.
// sim_scene.mjs moves the world's times to the present.
export async function startWorld(home, prefix, change = () => {}) {
  const player = join(ROOT, 'tests/crucible/sim_scene.mjs');
  const ask = (...a) => JSON.parse(execFileSync(process.execPath, [player, ...a], { encoding: 'utf8', maxBuffer: 1 << 28 }));
  const start = ask('world', ask('list').find((s) => s.world.startsWith(prefix)).scene);
  change(start.fixture);
  const fixture = join(home, 'fixture.json'), target = process.env.CARGO_TARGET_DIR || join(ROOT, 'target');
  const helper = join(target, 'debug/examples/sim_world');
  mkdirSync(home, { recursive: true });
  writeFileSync(fixture, JSON.stringify(start.fixture));
  const started = [];
  process.on('exit', () => started.forEach((p) => p.kill()));
  async function up(label, command, args, ready, env = {}) {
    const file = join(home, label + '.log'), fd = openSync(file, 'w');
    const p = spawn(command, args, { cwd: ROOT, stdio: ['ignore', fd, fd], env: { PATH: process.env.PATH, HOME: home, ...env } });
    started.push(p);
    for (;;) {
      const found = ready.exec(readFileSync(file, 'utf8'));
      if (found) return found[1];
      if (p.exitCode !== null) throw new Error(label + ' did not start: ' + readFileSync(file, 'utf8').slice(-2000));
      await pause(50);
    }
  }
  const outside = await up('world', helper, ['scene', fixture, home, ROOT, ...start.subjects], /ready on (\S+)/);
  const origin = 'http://' + await up('server', join(target, 'debug/emcp-ledger-v2'), ['--config', join(home, 'server.yaml')], /"addr":"([^"]+)"/, { THEORYCRAFT_FORGEJO_URL: outside });
  return {
    origin,
    tokens: JSON.parse(readFileSync(join(home, 'tokens.json'), 'utf8')),
    // What the ledger holds, in the sim's shape.
    held: async () => JSON.parse((await promisify(execFile)(helper, ['snapshot', fixture, home], { maxBuffer: 1 << 28 })).stdout).state,
    // A request of the web app, with the person's session.
    async web(method, path, body, who = 'rae') {
      const r = await fetch(origin + path, { method, headers: { 'content-type': 'application/json', cookie: 'tc_session=session-of-' + who, 'sec-fetch-site': 'same-origin' }, body: body && JSON.stringify(body) });
      const out = JSON.parse(await r.text() || 'null');
      if (!r.ok || (out && out.ok === false)) throw new Error('refused: ' + method + ' ' + path + ' ' + r.status + ' ' + JSON.stringify(out).slice(0, 300));
      return out;
    },
  };
}
