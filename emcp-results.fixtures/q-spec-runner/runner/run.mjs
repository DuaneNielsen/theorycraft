// Sends one arm to the lab's runner, waits for the run to finish and writes its results.
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const arg = (name, fallback) => { const i = process.argv.indexOf('--' + name); return i > 0 ? process.argv[i + 1] : fallback; };
const arm = arg('arm'), out = arg('out'), model = arg('model', 'gemini-4-hydrogen-medium');
if (!arm || !out) { console.error('usage: ./run.sh --arm <ARM> --out runs/<RUN_ID> [--model MODEL]'); process.exit(2); }
const armDir = join(root, 'arms', arm);
if (!existsSync(join(armDir, 'given.md'))) { console.error('no arm ' + arm + ': expected arms/' + arm + '/given.md'); process.exit(2); }
const given = Object.fromEntries(readdirSync(armDir).map((f) => [f, readFileSync(join(armDir, f), 'utf8')]));
const lab = process.env.LAB_RUNNER_URL || 'http://127.0.0.1:7411';

const post = async (path, body) => { const r = await fetch(lab + path, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) }); if (!r.ok) throw new Error('lab runner ' + r.status + ': ' + (await r.text())); return r.json(); };
const job = await post('/runs', { benchmark: 'frontier-spec-ab', model, arm, task: readFileSync(join(root, 'task.md'), 'utf8'), given });
console.log('run ' + job.id + ' started on the lab runner (' + model + ', arm ' + arm + ')');
let run;
for (;;) { await new Promise((r) => setTimeout(r, 1000)); run = await (await fetch(lab + '/runs/' + job.id)).json(); if (run.state !== 'running') break; console.log('  ' + run.progress); }
if (run.state !== 'finished') { console.error('the run did not finish: ' + run.state + (run.error ? ' (' + run.error + ')' : '')); process.exit(1); }
mkdirSync(join(root, out), { recursive: true });
const run_id = out.split('/').filter(Boolean).pop();
writeFileSync(join(root, out, 'result.json'), JSON.stringify({ run_id, benchmark_id: 'frontier-spec-ab', arm, model, status: 'ok', tokens: run.tokens, agent_time_s: run.agent_time_s, outcomes: run.outcomes }, null, 2) + '\n');
writeFileSync(join(root, out, 'transcript.md'), run.transcript);
const passed = run.outcomes.filter((o) => o.status === 'passed').length;
console.log('finished: ' + passed + ' of ' + run.outcomes.length + ' items passed -> ' + out + '/result.json');
