# Runner tokens

A research runner submits runs to the ledger without a person signing in each time. It uses a personal API token
(the framework's `auth.api_tokens`, [`guides/auth.md`](https://github.com/DuaneNielsen/efficient-mcp/blob/main/guides/auth.md),
"Personal API tokens for unattended runners"). The signed-in user mints the token once, the agent stores it in the
runner's token file, and every runner on that host reads the file.

## One token per person, not per agent session

The token belongs to a person, not to an agent session. **One** signed-in session mints it once
(`POST /v1/create_api_token`) and writes it to the token file (`~/.config/theorycraft/token`, mode 600, never echoed; the
recipe is below). After that:

- every runner on that machine uses the file through the research `LedgerClient`, which reads it by itself;
- a new agent session on that machine needs **no browser sign-in of its own** to run, record or read runs;
- an agent that wants the ledger's MCP tools for run-only work can send the token as a bearer header instead of signing
  in (see [MCP with the token](#mcp-with-the-token)).

A signed-in MCP session is needed only for the writes a token cannot make: certifying, invalidating, a gate on a
benchmark its minter does not own (see [the smoke gate](#the-smoke-gate)) and every question, benchmark, scorer and
theory write.

## What a runner token may do

A token acts as the user who minted it, and `whoami` names that user. It can **submit runs** and **gate its
minter's work**:

- every read (lists, leaderboards, controls, runs, theories, `whoami`, `POST /v1/list_api_tokens`);
- these writes: `record_run`, `append_run_outcomes`, `complete_run`, `report_run_progress`, and the REST
  routes `PATCH /api/v1/runs/{run_id}/evidence` and `PATCH /api/v1/runs/{run_id}/status`;
- `record_gate` on a benchmark the minter owns, or one linked by a question the minter owns
  (allow-owned). On any other benchmark, an unknown one included, it is refused
  with the same 403 `RUNNER_TOKEN_FORBIDDEN` (`details`: `{"tool": "record_gate", "benchmark_id", "minter"}`);
- `rescore_run` (`POST /api/v1/runs/{run_id}/rescore`) on runs owned by the minter or on benchmarks/questions the minter owns;
- `attach_theory_log` (`POST /api/v1/theories/{theory_id}/logs`) on theories owned by the minter or linked to a question the minter owns;
- `submit_theory` (`POST /api/v1/theories/submit`) to register a **new** `testing`-only theory (`overwrite=false`) on a question the minter owns.

Every other write is refused with HTTP 403 and the app error code `RUNNER_TOKEN_FORBIDDEN`. The message names the
refused tool and `details` is `{"tool": "<tool>"}`; on MCP the tool result has `isError` and carries the same code,
message and details. This includes `certify_run`, `invalidate_runs`, `update_research_question` (linking benchmarks to a question is evaluation scope and stays owner-JWT-only; note `PUT /api/v1/theories/{id}/benchmarks` is a deprecated no-op), `update_benchmark`, and every
benchmark, scorer, question, or theory-status edit. Minting and revoking tokens are also refused: they need the user's own sign-in.
The minter may own benchmarks, but the token still cannot certify. Certification and invalidation stay with
the signed-in user. The ledger's authorizer (`src/v2/handlers.rs`, `runner_token_policy`) enforces this before the
handler runs, on the REST route and on the MCP tool alike; the `record_gate` handler checks the minter's ownership. A JWT caller is unaffected.

A revoked token gets 401 on its next request.

## The runner path: `record_run`, then outcomes, then `complete_run`

A runner uses **one** path: `record_run` (`POST /api/v1/runs`, status `running`), `append_run_outcomes` in chunks,
then `complete_run` (`PATCH /api/v1/runs/{run_id}/complete`). The research `LedgerClient` does exactly this with
`start_run`, `append_outcomes` and `complete_run`. It is the path that streams outcomes as they come, records a run's
own status (`ok`, `failed`, `timeout`) and sets `wave`, so a wave gate can cover the run.

What happens to the run (read from `src/service.rs`: `write_run`, `rank_benchmark_filtered`, `certify_run`):

- **It ranks** as soon as it completes `ok`: every run and control counts on the leaderboards by default. It does
  not wait for certification or for a gate.
- **It starts uncertified.** Certification is a badge on the run and a `certified_only: true` filter on the
  leaderboards, the questions' standings and the controls summary; it is never a gate.
- **Only the benchmark's owner certifies it**, signed in, with `certify_run` (MCP, or
  `POST /api/v1/runs/{run_id}/certify` with their sign-in), once (`already_certified` after that), with an optional
  note on how they checked it. Anyone else gets `not_owner`, the question owner included. A token cannot certify,
  not even the benchmark owner's own token.
- **It cites its code.** Signed in (a token included), `record_run` requires `code_ref {repo, commit, path?}`: push the
  experiment code first, then cite the commit, plus its folder in the repo when that is not the root. It is checked to exist, and a run without it, or
  citing a commit that is not there or a host the ledger does not take, is refused with `details.how_to` saying
  what to send. The standard (code in any repo: a monorepo with a path per theory, or a repo of its own; full sha) and each refusal:
  [submitting-runs.md](submitting-runs.md), or the `submitting-runs` skill. The run records the token's minter as
  `submitted_by` and the code; a run of someone else's theory is labelled `reproduced_by` the minter. Also put the runner
  commit in `tags.instrument` (e.g. `a1b2c3d+tm:9f1e`).
- **Name the question** it is for in `tags.question`: pass `question=` to `start_run`, or set `EMCP_QUESTION`. The ledger
  refuses a run without one unless its benchmark has a build or `app.require_run_question` is off.
- **It can say where it is.** While it runs, `report_run_progress` (`POST /api/v1/runs/{run_id}/progress`: `phase`,
  `items_done`, the outcomes graded so far) shows on the pages and counts towards nothing.

`POST /api/v1/runs/submit` is the older route for a **finished** run, kept for runners that use it; it has no MCP tool,
and `record_run` with status `ok` does the same. It takes `code_ref {repo, commit, path?}` (required when signed in and checked like
`record_run`'s, [submitting-runs.md](submitting-runs.md)), records `submitted_by` (the token's minter), labels a run of another person's theory
`reproduced_by` you, and refuses an existing `run_id` (`already_exists`). It stores the run complete with status
`ok` and **no wave**, so only a gate that cites the run's `run_ids` covers it. It also ranks at once, uncertified,
and is certified the same way. The research `LedgerClient` has no method for it.

### The smoke gate

A v2 theory's status (rule advice) counts only gated cells: a passed smoke gate (plus a canary for a `tool_mediated`
theory) that covers the runs. Gates do not affect ranking. A cell without one has verdict `ungated` and counts 0/0; it
names what is missing in `ungated_reason` and the gate scopes to record in `needed_gates`, with its pre-gate counts in
`n_control_ungated`/`n_treatment_ungated` ([reading an ungated cell](rule-enforcement.md#reading-an-ungated-cell-11309)).

**Who records the gate:** the runner's token records it when the gate's benchmark is the minter's own or is linked by a question the minter owns (allow-owned); on any other benchmark the token gets 403 `RUNNER_TOKEN_FORBIDDEN` and a signed-in session of an owner records it.

### Gating before the runs exist

In the research-wave flow the gate follows the smoke run. When the smoke or canary run reaches the ledger only after batch
scoring (pooled scoring), you cannot cite it in `run_ids` yet: `record_gate` answers 404 "unknown run". Post a wave-scoped
gate at smoke time instead, with **no `run_ids`** and an explicit scope (`wave`, `benchmark_id`, `benchmark_rev`,
`model_family`, `instrument`, `task_subset`, `theory_id`, `kind`, `evidence_path` naming the passing run, `reason`). It
covers each run of that wave and cell as it arrives (`needed_gates` prints exactly this scope). Trade-off: a wave gate
covers the whole wave cell and does not pin which run passed. Details:
[gating before the runs exist](rule-enforcement.md#gating-before-the-runs-exist-pre-run-gate).

### Worked example

The token file is set up once ([recipe](#agent-recipe-mint-and-store-a-runner-token)). The runner names no token: the
client reads `$XDG_CONFIG_HOME/theorycraft/token` (else `~/.config/theorycraft/token`) on its first request.

```python
from emcp_ledger_client import LedgerClient   # emcp_ledger_client.py from this repo

ledger = LedgerClient("https://<ledger host>", raise_on_refusal=True)  # or EMCP_LEDGER_URL
assert ledger.whoami()["authenticated"]                                 # the token file names you

run = ledger.start_run(
    benchmark_id="theory-yield-q4", arm="TH-104", theory_id="TH-104",
    model="gemini-4-hydrogen-medium", wave="wave11", stage="scored",
    question="Q4", instrument="a1b2c3d+tm:9f1e",
    code_ref=code_ref("<owner>/theorycraft-experiments", sha, path="theories/TH-104"),  # pushed first; required when signed in
)                                                  # record_run, status running; omit run_id to allocate one
run_id = run["run_id"]
ledger.append_outcomes(run_id, outcomes)           # append_run_outcomes, 200 items a chunk
ledger.complete_run(run_id, status="ok", tokens=95400, agent_time_s=142.3,
                    evidence_path=f"/srv/research-evidence/theory-yield-q4/{run_id}/")
# The run now ranks, uncertified. The smoke gate for wave11 can go with the same token on the minter's own
# benchmark (see "Who records the gate" above); certify_run is the benchmark's owner's, signed in, if they choose to.
```

A crash mid-run: `ledger.complete_run(run_id, status="failed", failure_reason="...")`, which stores the run invalid
with cause `infra_failure`. The runner may also void one of its runs with `PATCH /api/v1/runs/{run_id}/status` (status `invalid`, a
reason and a cause); voiding many at once (`invalidate_runs`, by run ids or wave) needs the signed-in user.

## Agent recipe: mint and store a runner token

Use this when a user asks to set up research runners on a host, or when a runner reports 401 or has no token. Do
all of it yourself, once per person and host, from one signed-in session. The user only needs to be signed in to the
ledger's MCP server (WorkOS, the `/mcp` sign-in).

1. **Check the sign-in.** Call the ledger's MCP tool `whoami`. It must answer `authenticated: true` with the
   user's `identity`. If `identity` is null, the session is not signed in. Ask the user to sign in through `/mcp`.
   A write would also start the sign-in.
2. **Mint.** Call `/v1/create_api_token` (POST; a signed-in MCP session has the same call as a tool, which the framework
   adds when `auth.api_tokens` is on) with `{"label": "research runners <host>"}`, where `<host>` is the output of
   `hostname`. The result is `{id, label, expires_at, scopes, token}`. The `token` (`emcp_pat_<id>_<secret>`) is
   shown once. Do not repeat it in chat, a commit, an issue, a log or a command line. Keep the `id`: it is how you
   revoke the token.
3. **Store.** The token file is:
   - `$XDG_CONFIG_HOME/theorycraft/token`, else `~/.config/theorycraft/token` (Linux, macOS);
   - `%APPDATA%\theorycraft\token` (Windows).

   On POSIX, create the file empty with mode 600 before writing the secret, so the secret is never readable by
   anyone else:

   ```bash
   dir="${XDG_CONFIG_HOME:-$HOME/.config}/theorycraft"
   umask 077 && mkdir -p "$dir" && chmod 700 "$dir" && : > "$dir/token" && chmod 600 "$dir/token"
   ```

   Write the token into that file with your file-writing tool (Claude Code: `Write`). Write the token alone; a
   trailing newline is fine. Do not use `echo` or `printf` with the token in the command. Then check
   `stat -c %a "$dir/token"` prints `600` (macOS: `stat -f %Lp`). On Windows, write the file, then restrict it to the
   user: `icacls "%APPDATA%\theorycraft\token" /inheritance:r /grant:r "%USERNAME%:F"`.
4. **Verify** with the token from the file, without printing it. Call the ledger's REST `whoami`. The `identity`
   must be the user from step 1, and `authenticated` must be `true`:

   ```bash
   curl -fsS -H "Authorization: Bearer $(cat "$dir/token")" "<ledger base URL>/api/v1/whoami"
   ```

   A 401 means the file does not hold the token that was minted. Mint a new token and revoke the bad one.
5. **Report** to the user: the token's `id` and label, the file path and its mode. Never report the token.

The runner client (`emcp_ledger_client.py` in this repo) reads
the token from `EMCP_LEDGER_TOKEN` first, then from `EMCP_LEDGER_TOKEN_FILE`, then from the default token file
above. It sends `Authorization: Bearer <token>` on every request.

## MCP with the token

An agent session can reach the ledger's MCP tools with the token as a bearer header, with no sign-in of its own. It
then has the token's rights: reads and the runner writes above. In Claude Code (`-H`/`--header`, checked against
`claude mcp add --help`):

```bash
claude mcp add --transport http --header "Authorization: Bearer $(cat ~/.config/theorycraft/token)" \
  theorycraft https://<ledger host>/mcp
```

The shell reads the file, so the token never appears in what you type or in chat. Claude Code keeps the header in its
MCP config (`~/.claude.json` for the default `local` scope), so that file then holds the token too; revoke and re-add
if it leaks. For a write the token cannot make, sign in to the ledger's MCP server instead.

## Managing tokens

- `POST /v1/list_api_tokens` lists your tokens: `id`, `label`, `created_at`,
  `last_used_at` and `revoked_at`. It never shows the secret.
- `POST /v1/revoke_api_token` with `{"id": "<id>"}` (signed in) revokes a token. Revoke it when
  a host is retired, when the file may have leaked, or when you replace the token. After revoking, mint a new token
  and store it again.
- The ledger sets no token lifetime (`config/emcp-ledger-v2.yaml`, `auth.api_tokens`): a token works until it is
  revoked.

## Configuration

`auth.api_tokens.enabled: true` in `config/emcp-ledger-v2.yaml` (env `EMCP_LEDGER__AUTH__API_TOKENS__ENABLED`).
While `auth.enabled` is false, the three token tools are listed but refuse every call: with no user JWT there is
nobody to mint for. Tests: `tests/v2_runner_tokens.rs` (`cargo nextest run --test v2_runner_tokens`).
