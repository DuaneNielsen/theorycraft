# Theorycraft

Theorycraft is a research ledger. It records research **questions**, the **theories** that try to answer them, the
**benchmarks** a question is measured on, and every **run** of a theory or a control on a benchmark, down to per-test
outcomes. From those runs it computes **verdicts** with their **evidence**: per-cell confidence intervals against the
control, pooled effects, the status a theory's results imply under the research rule, and which runs back each claim.
Agents and people use it over **MCP** and **REST**; a **live viewer** in the browser shows leaderboards, controls,
theories and runs as they arrive.

It is one server, built on [Efficient MCP](https://github.com/DuaneNielsen/efficient-mcp) (the `emcp`
crate): every operation is defined once and served as a REST route and an MCP tool, with the
framework's errors, event stream, configuration, auth and storage.

> Theorycraft is the product name. The crate, binary (`emcp-ledger-v2`), env prefix (`EMCP_LEDGER`), SQLite file and
> Python client module (`emcp_ledger_client`) keep their historical `emcp-ledger` names until a coordinated rename and
> redeploy.

## Architecture

- **Storage (`src/db.rs`):** SQLite (WAL, `emcp_ledger.sqlite`) or PostgreSQL through Efficient MCP's portable database, storing raw per-test / per-corpus `outcomes[]`, benchmark versions (`v1`, `v2`, quarantine/saturation history), research questions with their linked benchmarks and theories (a theory's benchmarks are its questions' `benchmark_ids`, see below), `theory_logs`, and SHA-256–keyed `run_scores` cache.
- **Atomic ID Allocation:** Creating theories, questions, or runs without an explicit ID atomically allocates the next sequential identifier (`TH-NNN`, `Q<n>`, or run ID) inside one database transaction, preventing collisions across concurrent agents. Supplying an existing ID is rejected unless `overwrite=true` is explicitly passed.
- **Pluggable Scorers (`scorers/`):** Language-agnostic executable plugins (`--describe` + batch JSON `stdin -> stdout`). One subprocess spawn per benchmark; cached per `(run_id, scorer_id, plugin_sha256)`. A scorer declares its meaningful zero (`floor_kind` fixed / data_dependent / none, plus `floor` and `ceiling`, per run for data-dependent scorers); controls and rule-advice cells then report `progress` on that scale (0 = the floor, 1 = the ceiling), and the viewer draws control, method and its interval on one bar.
  - Included plugins: `bpb_weighted_eval.mjs`, `hidden_s_test.mjs`, `jeffreys_net_bits.mjs`, `lit_discovery_eval.mjs`, `log_gap_score.mjs`, `oracle_pass_rate.mjs`, `overall_pass_rate.mjs`, `speedup_eval.mjs`.
- **REST + Live SSE (`src/v2/handlers.rs`; every operation is defined once and served as a REST route and, for reads and most
  writes, an MCP tool):**
  - `GET /api/v1/events` — live SSE stream (`run.started`, `run.outcomes`, `run.completed`, `run.updated`, `ledger.updated`)
    with `Last-Event-ID` replay
  - `GET /api/v1/runs` (MCP `list_runs`) — one page of runs, `{runs, total, limit, offset, next, fields}`
   . Filters `benchmark_id`, `benchmark_rev`, `model`, `arm`, `theory_id`, `status`, `wave`; `limit` (default 50, at
    most 500, 0 for the count only), `offset` (pass the previous page's `next`; null on the last page), `order` (`asc` default,
    `desc` newest first). The default fields are compact: `run_id`, `benchmark_id`, `theory_id`, `model`, `arm`, `status`,
    `score` (the official scorer's last cached value, null until scored), `wave`, `created_at`, `completed_at`,
    `submitted_by_name`. `fields=all` (or `fields=a,b,c`) returns the rest (`benchmark_rev`, `tokens`, `agent_time_s`, `tags`,
    `failure_reason`, `evidence_path`, `submitted_by`, ...); an unknown name is refused (`RUNS_QUERY_INVALID`). A reader of
    every run follows `next` (the viewer's `fetchAllRuns`, the Python client's `iter_runs`).
  - `POST /api/v1/benchmarks/:id/score` — evaluates raw `outcomes[]` through any registered scorer, returning `control_values[]`, `treatment_values[]`, `n_failed`, per-run `points[]`, and CI90 rankings
  - `GET /api/v1/controls` — per-model baseline distributions (`values[]`, `min`, `median`, `max`, `cv_pct`, `variance_band`)
  - `PUT /api/v1/questions/:id/links` — links benchmarks and theories to a question; the question's `benchmark_ids` are the only source of benchmark relevance
  - `GET /api/v1/questions/:id/pooled-lift` (REST only, `?certified_only=true`) — the Questions view's pooled logit lift (`src/pooled_lift.rs`): per linked theory, in lead order, the DerSimonian-Laird random-effects lift vs same-model CONTROL over (benchmark x model) studies on active `log_gap_score` benchmarks (delta, CI90, tau², I², verdict, study weights). The viewer renders it and computes none of it; `GET /api/v1/questions/answer` reports the same lead and `lift`
  - `GET /api/v1/benchmarks/compare` (MCP `compare_benchmarks`, `?model=`) — which benchmark is hardest and which most sensitive, in one call (`src/compare_benchmarks.rs`): hardest = lowest control median as a share of saturation (the scorer's progress scale; scorers without a floor and ceiling ranked separately on the raw median), most sensitive = median |pooled logit lift| across theories over the control logit SD; benchmarks that are not active, have fewer than 2 control runs or (sensitivity) fewer than 2 theories with a lift are listed under `not_rankable` with reasons. `GET /api/v1/questions/answer` ranks its own benchmarks with it (`benchmarks[].comparison`, `benchmark_comparison`)
  - `PUT /api/v1/theories/:id/benchmarks` — deprecated no-op (returns the derived relevance, `applied: false`)
- **MCP Streamable HTTP (`POST /mcp`):** Full MCP tool surface for querying benchmarks, theories, runs, controls, and scoring, plus built-in skill resources (`emcp://openapi`, an OpenAPI 3.1 document generated from Efficient MCP's registered handler schemas, also `GET /api/v1/openapi` and the `openapi` tool; `emcp://skills/integrate-runner`, `emcp://skills/build-scorer`, `emcp://skills/configure-benchmark`).
- **Read-Only PWA Viewer (`ui/`):** Zero-build static Progressive Web App (`index.html`, `app.js`, `styles.css`, `manifest.webmanifest`, `sw.js`, and app icons) served by the server itself (`src/ui.rs`):
  - **Leaderboard:** Multi-benchmark summary with `[CONTROL]` pinned at row 0, aligned 16-bin histograms, on-the-fly Mann-Whitney U `p` & Cliff's `δ`, and clickable Theory Flyover cards.
  - **Benchmark View:** Dedicated single-benchmark view with **Score vs. Tokens / Agent Time** scatter plot (Linear/Log toggle, `[CONTROL]` crosshairs, failed run `×` markers) + full benchmark leaderboard.
  - **Benchmarks & Controls:** Per-model baseline health, inline control histograms, and a fixed right-side flyover for **Controls by Model**, versions, scorers, and rerun candidates.
  - **Theories:** Accordion cards with the benchmarks of the theory's questions (`relevant_benchmarks[]`, derived) and top-right `Details ↗` flyover.
  - **Runs:** Raw Runs Ledger (every matching run, fetched page by page with `fields=all`).
  - **Owners and submitters:** each question and benchmark shows its owner and each run (runs ledger, run detail, leaderboard
    rows, score points) who submitted it, as a readable name with the user id on hover. Names come from the `users` table
    (migration 6), recorded from a signed-in caller's token claims (`name`, else `email`) when it writes; a user with no
    recorded name shows as their id. A folded question card still shows the question's full text under its title.

## Benchmark relevance (questions own benchmarks)

Benchmarks belong to a question; a theory competes on a question by posting results on that question's benchmarks.

- A question ranks, counts and is answered by its own theories only: those linked to it, those proposed for it and those with an
  ok run recorded for it (`tags.question`). All of such a theory's runs on the question's benchmarks count, whichever question
  they were recorded for; another question's theory on a shared benchmark does not appear.
- A theory's questions are its `owner_question_id` plus every question listing it in `theory_ids`. Its benchmarks on a question
  are exactly that question's current `benchmark_ids`; a theory on several questions is scored per question
  (`GET /theories/:id/confidence` reports `by_question`; it, `GET /leaderboard/top` and `GET /theories/:id/results` take
  `question_id`).
- Ranking (`GET /leaderboard/top`, `GET /benchmarks/:id`), confidence, theory results (`counted_run_ids`), rule advice, the status hygiene and
  status guard count only ok runs on linked benchmarks. Runs on an unlinked benchmark stay as history (`benchmarks_tested`,
  `runs`, rule advice `unlinked_benchmarks`); invalid runs never count.
- Unlinking a benchmark from a question (`PUT /api/v1/questions/:id/links`) drops it from every theory on that question at once.
- The per-theory list is retired: `relevant_benchmarks` on create is ignored with a warning, `PUT /api/v1/theories/:id/benchmarks` is a
  no-op, and the old `theory_benchmarks` table is kept unread as `theory_benchmarks_retired`.
- A theory that belongs to no question on record is unassigned (`/health/status-guard` lists it) and keeps the unscoped reading.

## Requirements

- Rust (edition 2024; a recent stable toolchain) and [cargo-nextest](https://nexte.st/) for the suites that need one process per test.
- Node.js 20+ for the scorer plugins in `scorers/` and the viewer tests (`tests/*.cjs`); Python 3.10+ for the runner client.
- Optional: podman, to run the test suites on PostgreSQL 16.
- The Efficient MCP crates (`emcp`, `emcp-ids`, `emcp-testkit`) come from
  [efficient-mcp](https://github.com/DuaneNielsen/efficient-mcp) as git dependencies; cargo fetches them.

## Build

```bash
cargo build --release          # target/release/emcp-ledger-v2
```

## Run

One server (`emcp-ledger-v2`): REST + MCP + SSE + the PWA viewer on one port.

```bash
EMCP_LEDGER__SERVER__REST__BIND=127.0.0.1:4190 \
EMCP_LEDGER__APP__DB_FILE=/abs/path/ledger.sqlite \
./target/release/emcp-ledger-v2 --config config/emcp-ledger-v2.yaml
```

Open `http://127.0.0.1:4190/` for the viewer; MCP clients connect to `http://127.0.0.1:4190/mcp`.
REST is under `/api/v1` and the live SSE stream at `/api/v1/events`.
`emcp-ledger-v2 parity-check --a <ledger> --b <ledger>` compares what two ledgers serve (used when moving a ledger to
PostgreSQL, see [docs/postgres.md](docs/postgres.md)); every other invocation is the framework's server CLI.

Refusals and faults: a semantic refusal (status rule, validation) is a normal 200 result
`{ok: false, applied: false, code, reason, details}`; a protocol fault is the framework's error envelope
([docs/errors.md](docs/errors.md)). The protocol layer (handlers, events, storage, viewer routes) is described in
[docs/protocol.md](docs/protocol.md).

## Configure

[`config/emcp-ledger-v2.yaml`](config/emcp-ledger-v2.yaml) is an example configuration. Every key can also be set from
the environment as `EMCP_LEDGER__<SECTION>__<KEY>` (e.g. `EMCP_LEDGER__APP__DB_FILE`). Keep secrets in the environment,
never in the file.

- **Database.** SQLite by default: the ledger is `app.db_file` under the data directory. For PostgreSQL set
  `storage.backend: postgres` and pass the URL through the environment only:
  `EMCP_LEDGER__STORAGE__URL=postgresql://user:pass@host:5432/db`. `emcp-ledger-v2 db copy` moves an existing SQLite
  ledger into PostgreSQL. Details: [docs/postgres.md](docs/postgres.md).
- **Auth (multi-user).** Off by default: every request acts as `auth.default_user` (single-user). To turn it on, set
  `auth.enabled: true` and `auth.resource` to your public MCP URL (e.g. `https://theorycraft.example.com/mcp`). Any
  OIDC issuer works through the framework's auth block; the shipped example uses the `workos` preset, where
  `auth.authkit_domain` is your WorkOS AuthKit domain (`<your-environment>.authkit.app`) and the same public MCP URL is
  registered in WorkOS as the resource indicator. `emcp-ledger-v2 auth-check` checks the setup. With auth on, reads,
  `whoami` and the viewer stay open (`mode: optional`) and every write needs a token. Runner tokens:
  [docs/runner-tokens.md](docs/runner-tokens.md).
- **Code hosts.** GitHub is built in; a self-hosted GitLab is added under `app.code_hosts` with its token in an
  environment variable. See [docs/code-hosts.md](docs/code-hosts.md).
- **Scorers and viewer.** `app.scorers_dir` (default `./scorers`) and `app.ui_dir` (default `./ui`).
- **Ledger rules.** `app.require_run_question` (default on), `app.require_benchmark_class`, `app.legacy_owner` (owner of
  rows written before multi-user), `app.run_code_hosts` (narrows the hosts a run's `code_ref` may name),
  `app.person_clients` (OAuth client ids of web apps a person clicks in: their REST calls on a build are a person's, not an
  agent's).
- **Citing code.** Signed in, every run (`record_run`, a runner token included) cites its pushed commit
  as `code_ref {repo, commit, path?}` (any repo: one monorepo with a path per theory, or a repo of its own; benchmarks and
  scorers cite theirs the same way); [docs/submitting-runs.md](docs/submitting-runs.md) is the standard and lists the
  code refusals.

## Test

```bash
cargo test                                                          # unit tests and the library-level suites
cargo nextest run --test wire --test ledger_integration --test v2_protocol --test v2_auth \
  --test v2_mcp_read_tools --test v2_pooled_lift --test v2_compare_benchmarks --test v2_runner_tokens \
  --test v2_run_code --test v2_run_tools
cargo nextest run --profile pg --lib --bins --tests                 # the suites on PostgreSQL 16 (needs podman)
node --test 'tests/*.cjs'                                           # viewer and scorer tests
python3 -m unittest tests/test_ledger_client.py                     # Python runner client
```

The `pg` nextest profile starts a throwaway PostgreSQL container per run (`ci/postgres-fixture.py`). More on the
suites: [docs/protocol.md](docs/protocol.md#tests) and [docs/postgres.md](docs/postgres.md). The suites that start the
server use emcp-testkit, which needs one process per test, so they run under nextest. `tests/wire` is the black-box suite
(REST, MCP and SSE over HTTP only); `WIRE_BASE_URL=http://127.0.0.1:<port>` points it at a running throwaway server
(never a production ledger on the default port 4190).

## Runner tokens (multi-user)

With auth on, a research runner authenticates with a personal API token. A signed-in session mints it
with `POST /v1/create_api_token` (`{label: "research runners <host>"}`) and writes it to `$XDG_CONFIG_HOME/theorycraft/token`
(else `~/.config/theorycraft/token`; `%APPDATA%\theorycraft\token` on Windows) with mode 600, without echoing it. Then
the session verifies the token with `whoami`. A token acts as its minter but can only read and submit runs
(`record_run`, `append_run_outcomes`, `complete_run`, `report_run_progress`, and the REST routes `PATCH /api/v1/runs/:id/evidence` and
`PATCH /api/v1/runs/:id/status`),
and record gates (`record_gate`) on a benchmark its minter owns or that a question its minter owns links.
Every other write answers 403 `RUNNER_TOKEN_FORBIDDEN`. The full agent recipe and policy are in
[`docs/runner-tokens.md`](docs/runner-tokens.md).

## Integrating a Benchmark Runner (Python)

Use [`emcp_ledger_client.py`](emcp_ledger_client.py):

```python
from emcp_ledger_client import LedgerClient

ledger = LedgerClient(fail_open=True)  # uses EMCP_LEDGER_URL or http://127.0.0.1:4190
ledger.start_run(
    run_id="dna-th097-s1",
    benchmark_id="lossy-dna",
    arm="TH-097",
    theory_id="TH-097",
    model="gemini-4-hydrogen-medium",
    wave="wave11",
)
ledger.append_outcomes("dna-th097-s1", outcomes)
ledger.complete_run("dna-th097-s1", status="ok", tokens=142000, agent_time_s=310.5)
```

## Rehearsal Contract

`emcp-results.sim.js` is the executable [Rehearsal](https://github.com/DuaneNielsen/rehearsal) specification for the API,
MCP tools, SSE events, and skills. With a rehearsal checkout beside this one:

```bash
node ../rehearsal/bin/rehearsal.mjs check emcp-results.sim.js
```

`tests/crucible/test_sim_scenes.py` plays every scene of that file against the real server, one test per scene. The tests are
read from the sim, so a new scene is a new test. A scene that must be refused is made directly; any other is given to a real
agent, message by message, which passes when it makes every scripted call and the scene's own checks hold on the ledger.

```bash
# the refusals: free
uv run --with pytest pytest tests/crucible/test_sim_scenes.py -k negative -rA
# one agent scene (costs money; without -k, all of them); CRUCIBLE is a checkout of the crucible harness
CRUCIBLE_MODEL=claude-sonnet-5 uv run --with-editable $CRUCIBLE --with pytest pytest tests/crucible/test_sim_scenes.py -k agent-1-see-what-you-own -rA
# what the server still lacks, scene by scene: the scripted calls with no agent (a word narrows it)
python3 tests/crucible/test_sim_scenes.py
```

What it needs, and where a run is kept, is at the top of the file.

## License

MIT. See [LICENSE](LICENSE).
