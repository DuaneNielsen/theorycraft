# Submitting runs: cite the exact code

Every run a signed-in caller writes cites the commit of the code it ran, and the ledger checks that the commit exists
before it records anything. The benchmark's owner reads or reruns that commit before certifying the run, so a run with
no code, or with code nobody can fetch, is refused. With auth off (single-user ledger) nothing here applies: nothing is
required and a given `code_ref` is recorded unchecked.

This page is the standard. The same text, shorter, is the `submitting-runs` skill (`get_skill("submitting-runs")`,
`skill://submitting-runs/SKILL.md`), and every code refusal points at both.

## Which writes

Every code reference has one shape, `code_ref {repo, commit, path?, host?}`, on every write that cites code:

| write | route | code it cites |
|---|---|---|
| `record_run` (the runner path) | `POST /api/v1/runs` | `code_ref` |
| a finished run (older runners; no MCP tool) | `POST /api/v1/runs/submit` | `code_ref` |
| `create_benchmark` | `POST /api/v1/benchmarks` | `code_ref` (or `github_repo`) |
| `register_scorer` | `POST /api/v1/benchmarks/{benchmark_id}/scorers` | `code_ref` |

- Both run routes check `code_ref` the same way (one helper in `src/service.rs`, `run_code`).
- A runner token acts as its minter, so a runner's `record_run` needs `code_ref` like a signed-in session's.
- `append_run_outcomes` and `complete_run` take no code: the run already has it from `record_run`.
- `create_benchmark` needs only the repo: `code_ref` with no commit, or the older `github_repo` (the repo alone).
  `code_ref` wins when both are given.
- Every read returns the code as `code_ref {repo, commit, path, url}`: a run (`GET /api/v1/runs/{run_id}`, `list_runs`
  with `fields=code_ref`), a benchmark and each of its scorers (`GET /api/v1/benchmarks/{benchmark_id}`,
  `list_benchmarks`), on REST and MCP alike. `path` is null for the repo root; `url` opens that folder or file at that
  commit (`https://github.com/<owner>/<repo>/tree/<commit>/<path>`), and is what the viewer's Code link follows.

## The standard

1. **Push first, then cite.** Commit and push the code, then send the commit. An unpushed commit is `code_not_found`.
2. **Send the full 40-character sha.** A short sha or a tag also resolves on the host, but only a full sha cannot move or
   collide later. A commit may hold only letters, digits, `-`, `_` and `.`; anything else is `code_not_found`.
3. **Your code can be anywhere.** Any repo name is accepted; no naming convention is enforced. Two layouts, both fine,
   and they mix:

   | layout | repo | path |
   |---|---|---|
   | one monorepo | `<owner>/theorycraft-experiments` | `theories/<id>` |
   | (same repo) | `<owner>/theorycraft-experiments` | `benchmarks/<id>`, `scorers/<file>` |
   | a repo of its own | e.g. `kim/th-201`, `acme/bench-theory-yield-q4` | none (the root) |

   - Give **repo + commit, plus path if the code is not at the repo root.** The path is a folder or a file, relative to
     the repo root (`theories/TH-201`, `scorers/jeffreys_net_bits.py`); a leading `./` or slash is dropped.
   - The path is checked to exist at that commit, on the same host and with the same token as the repo and commit
     (GitHub's contents API; a GitLab's repository tree, then its files API for a file). A path with an empty, `.` or
     `..` segment is refused. A host left unchecked (no token, [code-hosts.md](code-hosts.md)) does not check paths
     either.
   - A reproducer running seven theories keeps them in one monorepo, a path each; a theory's designer may keep a repo
     of their own for it. The ledger treats both the same.
4. **Hosts.** `owner/name` is GitHub. A configured code host (such as Forgejo or a self-hosted GitLab, [code-hosts.md](code-hosts.md)) is
   named by URL (`https://git.theorycraft.gigamind.io/<owner>/<repo>`) or by `code_ref.host` (e.g. `"forgejo"`) with a bare
   `<owner>/<repo>`. Any other host is refused. A run may always cite its own question's repo (the URL `get_question_repo`
   gives, or `questions/<question id>`), at a commit the ledger recorded there or one that is on the Forgejo.

## Examples

The runner path (`record_run`, then outcomes, then `complete_run`; [runner-tokens.md](runner-tokens.md)), code in a
monorepo:

```json
{"benchmark_id": "theory-yield-q4", "arm": "TH-201", "theory_id": "TH-201", "model": "gemini-4-hydrogen-medium",
 "status": "running", "tags": {"question": "Q4"},
 "code_ref": {"repo": "<owner>/theorycraft-experiments", "commit": "<full 40-character sha>",
              "path": "theories/TH-201"},
 "outcomes": []}
```

The same run with the theory in a repo of its own: `"code_ref": {"repo": "kim/th-201", "commit": "<sha>"}`.

A benchmark (`create_benchmark`) and a scorer plugin (`register_scorer`) cite theirs the same way:

```json
{"benchmark_id": "theory-yield-q4", "...": "...",
 "code_ref": {"repo": "<owner>/theorycraft-experiments", "commit": "<sha>", "path": "benchmarks/theory-yield-q4"}}
{"scorer_id": "hidden_s_test", "unit": "bits",
 "code_ref": {"repo": "<owner>/theorycraft-experiments", "commit": "<sha>", "path": "scorers/hidden_s_test.mjs"}}
```

The research `LedgerClient` (`emcp_ledger_client.py`); `code_ref(repo, commit, path=None, host=None)` builds the dict:

```python
from emcp_ledger_client import code_ref
ledger.start_run(benchmark_id="theory-yield-q4", arm="TH-201", theory_id="TH-201", model="gemini-4-hydrogen-medium",
                 question="Q4",
                 code_ref=code_ref("<owner>/theorycraft-experiments", sha, path="theories/TH-201"))
```

With a token (a signed-in ledger) the client refuses to start a run without `code_ref` before it sends anything.

## Refusals

Each answers `{"ok": false, "applied": false, "code", "reason", "details"}` (HTTP 200; on MCP a normal tool result),
and nothing is recorded. The reason says what is wrong; `details.how_to.message` says what to send, e.g.

> Push your experiment code and cite the commit: code_ref {"repo": "<owner>/<repo>", "commit": "<sha>", "path":
> "theories/TH-201"} (GitHub). The code can be anywhere: one monorepo with a path per theory, benchmark or scorer, or a
> repo of its own; give repo and commit, plus path when it is not the repo root. See get_skill("submitting-runs") or
> docs/submitting-runs.md.

`details.how_to` is `message`, `example` (a body to send), `hosts` (where this code may be),
`skill` (`submitting-runs`) and `docs` (`docs/submitting-runs.md`).

| code | meaning | fix |
|---|---|---|
| `FIELD_REQUIRED` | no code cited (`details.field`: `code_ref`) | push, cite the commit |
| `code_not_found` | repo, commit or path not on its host | push it; check repo, host, path |
| `code_host_unsupported` | not GitHub and not a configured host | use GitHub or a listed host |
| `code_host_not_allowed` | the ledger takes run code from other hosts | cite `details.allowed` |

- `code_not_found` has `details.repo` and `details.commit`, plus `details.host` for a configured GitLab, and
  `details.path` when it is the path that is missing (the repo and commit were found). A bare
  `owner/name` is a GitHub repo: code on a self-hosted GitLab must name its host (`details.how_to` says how).
- `code_host_unsupported` names the host (`details.host`) and the supported ones (`details.supported`).
- `code_host_not_allowed` applies to runs only, when `app.run_code_hosts` leaves the
  host out (`details.allowed`).

## Configuration: `app.run_code_hosts`

```yaml
app:
  run_code_hosts: [github]   # runs must cite GitHub
```

- Unset (the default): GitHub plus every code host in `app.code_hosts`, so runs whose code is on a self-hosted GitLab keep
  working.
- `[github]`: a run citing the GitLab is refused with `code_host_not_allowed`. Benchmarks and scorers are not narrowed.
- Entries are `github` and configured hosts by any of their names (e.g. `forgejo`, `git.theorycraft.gigamind.io`).
- A configured GitLab whose token variable is unset stays a supported host, its repos recorded unchecked
  ([code-hosts.md](code-hosts.md)).

Tests: `tests/run_code_required.rs` (the service, stub hosts) and `tests/v2_run_code.rs` (REST and MCP, a JWT and a
runner token, against a loopback mock of GitHub's API).

## Backfilling code on existing runs (operator)

No API sets code on an existing run: a run's code is recorded only when the run is written. Runs written before
multi-user cite none. An operator backfills them from a mapping file on the ledger's host, like a migration:

```bash
emcp-ledger-v2 backfill-run-code --config <server yaml> --csv run-backfill.csv            # dry run: writes nothing
emcp-ledger-v2 backfill-run-code --config <server yaml> --csv run-backfill.csv --apply    # back up the ledger first
```

- The CSV has a header and the columns `run_id,repo,commit,path,status,reason` (others, such as `note`, are ignored).
  Only rows with status `clean` are backfilled; every other row is counted by its reason and never touched.
- The ledger is the one the configuration names: `app.db_file` on SQLite (it must exist), or `storage.backend:
  postgres` with `EMCP_LEDGER__STORAGE__URL` set. The tool opens it as it is, without migrating it; a ledger whose
  schema is behind the binary is refused (start the server on it once first).
- For each clean row: the run must exist (else it is listed under missing runs); a run that already has code is left
  alone (skipped-existing); the repo, commit and path are checked exactly as `record_run` checks a code_ref (the
  configured hosts and `app.run_code_hosts`; refusals as above), and a failed check is listed with its run id and the
  refusal, the run untouched. With `--apply` the checked code is set, `--batch-size` runs (default 100) per
  transaction, and only on runs that still have none, so code recorded meanwhile is never replaced.
- Checks are cached: each (repo, commit) and (repo, commit, path) is asked once, so 686 rows sharing 40 commits and 53
  paths make 93 GitHub calls. A public GitHub repo needs no token, but unauthenticated GitHub allows 60 calls an hour:
  when it answers with a rate limit the tool waits for the reset (it says so on stderr) and carries on.
  `app.github_token` raises the limit.
- The summary: would set / set, skipped-existing, failed-check (run ids and why), missing runs, unmapped by reason.
  Exit 0 when nothing failed, 1 when a check failed or a run is missing, 2 on a usage, configuration or database error.
  Running it again is safe: runs already set are skipped.

Tests: `tests/backfill_run_code.rs` (a stub host and the binary against a loopback mock of GitHub's API; SQLite and the
nextest pg profile).
