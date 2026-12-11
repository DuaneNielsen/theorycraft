# Submitting runs: cite the exact code

Every run a signed-in caller writes cites the commit of the code it ran, and the ledger checks that the commit exists
before it records anything. The benchmark's owner reads or reruns that commit before certifying the run, so a run with
no code, or with code nobody can fetch, is refused. With auth off (single-user ledger) nothing here applies: nothing is
required and a given `code_ref` is recorded unchecked.

This page is the standard. The same text, shorter, is the `submitting-runs` skill (`get_skill("submitting-runs")`,
`skill://submitting-runs/SKILL.md`), and every code refusal points at both.

## Which writes

| write | route | code it cites |
|---|---|---|
| `record_run` (the runner path) | `POST /api/v1/runs` | `code_ref {repo, commit}` |
| `submit_run` | `POST /api/v1/runs/submit` | `code_ref {repo, commit}` |
| `create_benchmark` | `POST /api/v1/benchmarks` | `github_repo` |
| `register_scorer` | `POST /api/v1/benchmarks/{benchmark_id}/scorers` | `code_ref {repo, commit, path}` |

- `record_run` and `submit_run` check `code_ref` the same way (one helper in `src/service.rs`, `run_code`).
- A runner token acts as its minter, so a runner's `record_run` needs `code_ref` like a signed-in session's.
- `append_run_outcomes` and `complete_run` take no code: the run already has it from `record_run`.
- The run records the code; a read of the run (`GET /api/v1/runs/{run_id}`, `list_runs` with `fields=code_ref`) shows
  `code_ref {repo, commit, url}`, the url linking the commit's page.

## The standard

1. **Push first, then cite.** Commit and push the code, then send the commit. An unpushed commit is `code_not_found`.
2. **Send the full 40-character sha.** A short sha or a tag also resolves on the host, but only a full sha cannot move or
   collide later. A commit may hold only letters, digits, `-`, `_` and `.`; anything else is `code_not_found`.
3. **Where code lives:**

   | code | repo | e.g. |
   |---|---|---|
   | a theory's experiment code | `<owner>/th-<theory id>` | TH-201: `kim/th-201` |
   | a benchmark (harness, control runs) | `<owner>/bench-<benchmark id>` | `acme/bench-frontier-spec-ab` |
   | scorer plugins | `<owner>/scorers`, plus the file as `path` | `acme/scorers`, `jeffreys_net_bits.py` |

   - A run of a theory cites a commit in the theory's repo; a control run cites a commit in the benchmark's repo.
   - The benchmark's repo is given once, as `create_benchmark`'s `github_repo`.
4. **Hosts.** `owner/name` is GitHub. A configured code host (a self-hosted GitLab, [code-hosts.md](code-hosts.md)) is
   named by URL (`git@forge:group/name`, `http://forge:8929/group/name`) or by `code_ref.host` (`"forge"`) with a bare
   `group/name`. Any other host is refused.

## Examples

The runner path (`record_run`, then outcomes, then `complete_run`; [runner-tokens.md](runner-tokens.md)):

```json
{"benchmark_id": "frontier-spec-ab", "arm": "TH-201", "theory_id": "TH-201", "model": "gemini-4-hydrogen-medium",
 "status": "running", "tags": {"question": "Q4"},
 "code_ref": {"repo": "kim/th-201", "commit": "<full 40-character sha>"}, "outcomes": []}
```

The research `LedgerClient` (`emcp_ledger_client.py`):

```python
ledger.start_run(benchmark_id="frontier-spec-ab", arm="TH-201", theory_id="TH-201", model="gemini-4-hydrogen-medium",
                 question="Q4", code_ref={"repo": "kim/th-201", "commit": sha})
```

With a token (a signed-in ledger) the client refuses to start a run without `code_ref` before it sends anything.

## Refusals

Each answers `{"ok": false, "applied": false, "code", "reason", "details"}` (HTTP 200; on MCP a normal tool result),
and nothing is recorded. The reason ends with what to send, e.g.

> Push your experiment code and cite the commit: code_ref {"repo": "<owner>/th-201", "commit": "<sha>"} (GitHub).
> See get_skill("submitting-runs") or docs/submitting-runs.md.

`details.how_to` carries the same as data: `message`, `example` (a body to send), `hosts` (where this code may be),
`skill` (`submitting-runs`) and `docs` (`docs/submitting-runs.md`).

| code | meaning | fix |
|---|---|---|
| `FIELD_REQUIRED` | no code cited (`details.field`: `code_ref` or `github_repo`) | push, cite the commit |
| `code_not_found` | the repo or commit is not on its host | push it; check repo and host |
| `code_host_unsupported` | not GitHub and not a configured host | use GitHub or a listed host |
| `code_host_not_allowed` | the ledger takes run code from other hosts | cite `details.allowed` |

- `code_not_found` has `details.repo` and `details.commit`, plus `details.host` for a configured GitLab. A bare
  `owner/name` is a GitHub repo: code on a self-hosted GitLab must name its host (the reason says how).
- `code_host_unsupported` names the host (`details.host`) and the supported ones (`details.supported`).
- `code_host_not_allowed` applies to runs only (`record_run`, `submit_run`), when `app.run_code_hosts` leaves the
  host out (`details.allowed`).

## Configuration: `app.run_code_hosts`

```yaml
app:
  run_code_hosts: [github]   # runs must cite GitHub
```

- Unset (the default): GitHub plus every code host in `app.code_hosts`, so runs whose code is on a self-hosted GitLab keep
  working.
- `[github]`: a run citing the GitLab is refused with `code_host_not_allowed`. Benchmarks and scorers are not narrowed.
- Entries are `github` and configured hosts by any of their names (`forge`, `forge:8929`).
- A configured GitLab whose token variable is unset stays a supported host, its repos recorded unchecked
  ([code-hosts.md](code-hosts.md)).

Tests: `tests/run_code_required.rs` (the service, stub hosts) and `tests/v2_run_code.rs` (REST and MCP, a JWT and a
runner token, against a loopback mock of GitHub's API).
