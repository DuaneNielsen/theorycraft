# Theorycraft on framework-v2: the protocol layer (P3)

Error contract: [port-errors.md](port-errors.md).

## What is in

- `src/v2/` and the second binary `emcp-ledger-v2` (`src/bin/emcp-ledger-v2.rs`). The standalone `emcp-ledger` is untouched and
  keeps working until cutover. A second binary in the same crate was the least invasive shape: it shares `service`, `db`,
  `stats`, `advice`, `scorers` and the Cargo.lock with no workspace move and no copied code.
- **Handlers** (`handlers.rs`): one definition per operation. 38 REST routes on their legacy paths and verbs
  (`tool_with_rest(H, PATCH, "/api/v1/runs/{run_id}/complete")`, path parameters merged into the input); the 19 MCP tools are
  the same handlers, REST-only operations stayed REST-only at the port so the tool list was unchanged (tools added since,
  e.g. `list_runs` for the paged `GET /api/v1/runs` and seven reads `health`, `list_questions`,
  `list_scorers`, `get_run`, `list_gates`, `theory_rule_advice`, `get_controls_by_model`, are in `handlers::register`; the
  writes `create_theory`, `update_run_status`, `set_run_evidence`, `try_scorer`, `set_measurement_class`, `set_control_type`,
  `set_benchmark_delta_min`, `set_inference_engine` and the SSE `events` stream stay REST-only, reasons in `register`). `get_skill` and the two skills
  (`skill://integrate-runner/SKILL.md`, `skill://build-scorer/SKILL.md`) are MCP-only.
- **Create routes**: the seven create handlers set `Handler::rest_status`: 201 for an applied create, 200 for a refusal.
- **Storage**: the framework's portable database, SQLite or PostgreSQL by `storage.backend` (see [postgres.md](postgres.md)).
  `AppLifecycle::start` opens it with `StartContext::open_db("ledger", db_file)`, which applies the ledger's numbered
  migrations (`db::MIGRATIONS`, registered with `AppBuilder::database_migrations`), and builds `LedgerDb::open_app` on it; every
  service call that touches it runs on the blocking pool. On SQLite, WAL, busy timeout and the checkpoint after drain are the
  framework's and the file is the same ledger file as before. No importer; ids and live ledgers are untouched.
- **Events**: `LedgerService::emit` also queues each event on an ordered channel; a forwarder publishes it with
  `events.publish(kind, key = benchmark_id, payload)` after the commit and flushes on shutdown. `GET /api/v1/events[?benchmark_id=]`
  is a route of ours serving `events.sse(headers, key)`: same event names (`run.started`, `run.outcomes`, `run.completed`,
  `run.updated`, `ledger.updated`) and payloads; additive `id:`, `Last-Event-ID` replay, `emcp.gap`, `emcp.draining`. No filter =
  every event; `?benchmark_id=X` = exactly the events keyed X (for `ledger.updated`, the entity id).
- **Static PWA**: the existing `rest::ui_router` hand routes, mounted with `http_router` (`/`, `/app.js`, `/styles.css`,
  `/manifest.webmanifest`, `/sw.js`, icons; same content types, `Cache-Control: no-cache`).
- **Health**: `GET /api/v1/health` unchanged; the framework's `/_emcp/health` (ready, 503 draining) is what a proxy should use.

## Run it

```bash
cargo build                    # builds both binaries
EMCP_LEDGER__SERVER__REST__BIND=127.0.0.1:4391 \
EMCP_LEDGER__APP__DB_FILE=/abs/path/ledger.sqlite \
target/debug/emcp-ledger-v2 --config config/emcp-ledger-v2.yaml
```

Configuration (YAML, or `EMCP_LEDGER__<SECTION>__<KEY>`): see [config/emcp-ledger-v2.yaml](../config/emcp-ledger-v2.yaml).
It replaces the old flags: `--listen` = `server.rest.bind`, `--db` = `app.db_file`, `--scorers-dir` = `app.scorers_dir`, `--ui-dir` =
`app.ui_dir`. `shutdown.grace` must exceed the slowest scorer (scorers run `kill_on_drop`); `server.mcp.session_mode: stateless` is the
blue-green mode ([blue-green.md](https://github.com/DuaneNielsen/efficient-mcp/blob/main/guides/blue-green.md)). The framework keeps its own store
(events, tickets) in `<data_dir>/emcp-ledger.sqlite3`, separate from the ledger file.

## Tests

- `cargo test`: unit tests (error table) and the parity suite against **today's** server, in-process.
- `PARITY_TARGET=v2 cargo nextest run --test parity --test v2_protocol`: the same parity suite against the port in-process
  (emcp-testkit needs nextest, one process per test) plus the port-only tests (event ids, replay, `emcp.gap`, `emcp.draining`,
  registered routes, refusal codes, the PWA, opening an existing ledger file).
- `PARITY_BASE_URL=http://127.0.0.1:<port> cargo test --test parity`: either server as a throwaway process (never the default port 4190, see `tests/parity/support.rs`).
- `--profile pg` on either nextest command: the same suites on PostgreSQL 16 in a throwaway container ([postgres.md](postgres.md)).
  The suite picks its error shape from `/_emcp/health`.
- The parity suite is unchanged except the error-shape swap in `support.rs` plus four test edits where the framework's transport is
  stricter than the legacy server (a spec-complete `initialize` whose version equals the kit's header, the Accept header on the
  notification POST, the openapi resource split into its own test).

## Known gaps

- None. `emcp://openapi` is served through `AppBuilder::resource` and the suite has no ignored or xfail tests. The suite has no ignored tests.
