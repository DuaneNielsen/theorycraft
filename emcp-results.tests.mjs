// Set-up code for the fixtures the scenes of emcp-results.sim.js say they need (`needs` in the sim; the texts
// are in NEEDS there). `rehearsal test` runs these in a run's own machine before the agent starts, parents first.
// The files they put in place are in emcp-results.fixtures/, beside this file.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const FILES = join(dirname(fileURLToPath(import.meta.url)), 'emcp-results.fixtures');
const REPO = 'rae/promql-fix'; // the checkout, relative to the agent's folder

// Puts a folder of emcp-results.fixtures/ into the agent's folder at `to`, as one archive.
async function unpack({ copy, exec }, from, to) {
  const tmp = mkdtempSync(join(tmpdir(), 'emcp-fixture-'));
  try {
    const archive = join(tmp, 'files.tgz');
    execFileSync('tar', ['-czf', archive, '-C', join(FILES, from), '.']);
    await copy(archive, '.fixture.tgz');
    await exec(`mkdir -p '${to}' && tar -xzf .fixture.tgz -C '${to}' && rm .fixture.tgz`);
  } finally { rmSync(tmp, { recursive: true, force: true }); }
}

// Adds files to the checkout the way their author would have: committed and pushed.
async function addToRepo(tools, from, message) {
  await unpack(tools, from, REPO);
  await tools.exec(`cd '${REPO}' && ROOT=\$(git rev-list --max-parents=0 HEAD | cut -c1-7) && (grep -rl a1b2c3d . --exclude-dir=.git | xargs -r sed -i "s/a1b2c3d/\$ROOT/g") && git add -A && git commit -q -m '${message}' && git push -q origin HEAD`);
}

// A checkout with an origin the agent can push to. The origin is a bare repository in the same machine:
// the machine reaches no code host, and the sim takes any commit id for these repositories.
// The fixture files cite the commit their checks ran at as a1b2c3d; here that becomes the checkout's real first commit, so what the
// README and logs cite is a commit the agent can find. That commit has a fixed date, so its id stays the same: the first scored
// baseline run cites it.
async function checkout(tools, from, repo, message) {
  await unpack(tools, from, repo);
  await tools.exec([
    'git config --global user.name rae', 'git config --global user.email rae@example.com', 'git config --global init.defaultBranch main',
    'mkdir -p "$HOME/origin/rae" && git init -q --bare "$HOME/origin/' + repo + '.git"',
    `cd '${repo}' && git init -q && git add -A && GIT_AUTHOR_DATE=2026-01-05T09:00:00Z GIT_COMMITTER_DATE=2026-01-05T09:00:00Z git commit -q -m '${message}' && ROOT=\$(git rev-list --max-parents=0 HEAD | cut -c1-7) && (grep -rl a1b2c3d . --exclude-dir=.git | xargs -r sed -i "s/a1b2c3d/\$ROOT/g") && (git diff --quiet || git commit -q -a -m 'Logs cite the commit they were made at') && git remote add origin "$HOME/origin/${repo}.git" && git push -q -u origin main`,
  ].join(' && '));
}

export default {
  fixtures: {
    // Q-SPEC's runner as a checkout, and the lab's runner it sends runs to, standing in the same machine.
    'question-runner': async (tools) => {
      await checkout(tools, 'q-spec-runner', 'rae/q-spec-runs', 'Runner for Q-SPEC');
      await tools.exec("chmod +x rae/q-spec-runs/run.sh && cd rae/q-spec-runs && git add -A && git commit -q -m 'run.sh is executable' && git push -q origin main");
      await unpack(tools, 'lab-runner', '.lab-runner');
      await tools.exec("mkdir -p /opt/lab-runner && mv .lab-runner/server.mjs /opt/lab-runner/server.mjs && rmdir .lab-runner && (setsid nohup node /opt/lab-runner/server.mjs >/var/log/lab-runner.log 2>&1 &) && sleep 1", { root: true });
    },
    'finished-runs': (tools) => unpack(tools, 'runs', 'runs'),

    'benchmark-repo': (tools) => checkout(tools, 'repo', REPO, 'Benchmark as designed'),
    'lit-review-repo': (tools) => checkout(tools, 'lit-repo', 'rae/lit-review', 'Benchmark as designed'),

    'pilot-transcripts': (tools) => addToRepo(tools, 'pilot', 'Pilot: transcripts of the ten baseline runs'),
    // The run cites a commit of the checkout. When a file under repo/ changes, so does the id: put the new one here and in SCORED_RUN.
    'scored-run-results': async (tools) => {
      await addToRepo(tools, 'scored-run', 'Results of the first scored baseline run');
      const { commit } = JSON.parse(readFileSync(join(FILES, 'scored-run/runs/w1-control-1.json'), 'utf8')).code_ref;
      await tools.exec(['git', '-C', REPO, 'cat-file', '-e', commit + '^{commit}']);
    },
    'tightened-prompts': (tools) => addToRepo(tools, 'tightened', 'Tighten the intent wording of hid_01 and vis_02'),
    'grader-error-transcript': (tools) => addToRepo(tools, 'grader-error', 'Pilot: transcript of pilot-1 hid_02 as the grader scored it'),
  },
};
