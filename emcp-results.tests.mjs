// Set-up code for the fixtures the scenes of emcp-results.sim.js say they need (`needs` in the sim; the texts
// are in NEEDS there). `rehearsal test` runs these in a run's own machine before the agent starts, parents first.
// The files they put in place are in emcp-results.fixtures/, beside this file.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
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
  await tools.exec(`cd '${REPO}' && git add -A && git commit -q -m '${message}' && git push -q origin HEAD`);
}

export default {
  fixtures: {
    'finished-runs': (tools) => unpack(tools, 'runs', 'runs'),

    // A checkout with an origin the agent can push to. The origin is a bare repository in the same machine:
    // the machine reaches no code host, and the sim takes any commit id for this repository.
    'benchmark-repo': async (tools) => {
      await unpack(tools, 'repo', REPO);
      await tools.exec([
        'git config --global user.name rae', 'git config --global user.email rae@example.com', 'git config --global init.defaultBranch main',
        'mkdir -p "$HOME/origin/rae" && git init -q --bare "$HOME/origin/' + REPO + '.git"',
        `cd '${REPO}' && git init -q && git add -A && git commit -q -m 'Benchmark as designed' && git remote add origin "$HOME/origin/${REPO}.git" && git push -q -u origin main`,
      ].join(' && '));
    },

    'pilot-transcripts': (tools) => addToRepo(tools, 'pilot', 'Pilot: transcripts of the ten baseline runs'),
    'scored-run-results': (tools) => addToRepo(tools, 'scored-run', 'Results of the first scored baseline run'),
    'grader-error-transcript': (tools) => addToRepo(tools, 'grader-error', 'Pilot: transcript of pilot-1 hid_02 as the grader scored it'),
  },
};
