# The server: protocol layer

Error contract: [errors.md](errors.md). Storage and PostgreSQL: [postgres.md](postgres.md).

## Layout

- `src/bin/emcp-ledger-v2.rs` is the one binary; `src/v2/` is the protocol layer on
  [Efficient MCP](https://github.com/DuaneNielsen/efficient-mcp) (the `emcp` crate). The ledger
  itself (`service`, `db`, `stats`, `advice`, `scorers`) is plain library code the handlers call.
- **Handlers** (`handlers.rs`): one definition per operation, served on its `/api/v1` REST path and verb
  (`tool_with_rest(H, PATCH, "/api/v1/runs/{run_id}/complete")`, path parameters merged into the input) and as an MCP tool.
  The MCP tools are exactly the 77 of the rehearsal sim (`emcp-results.sim.js`), with its descriptions and parameters;
  `tests/sim_tool_list.rs` holds a running server's tools/list against it. Every other operation is REST only, for the web app
  and for scripts: the one-field benchmark routes (`PATCH /api/v1/benchmarks/{benchmark_id}/status`, `/official-scorer`,
  `/delta-min`, `/inference-engine`, `/class`, `/control-type`; the tool is `update_benchmark`), the leaderboards, the controls
  and scorer previews (the tools are `get_benchmark` and `get_research_question`), a run's status and evidence, and the SSE
  `events` stream. With `auth.api_tokens` on, the framework adds its three runner-token operations as tools of its own;
  it has no setting to keep them on REST only. `get_skill` and the skills are MCP only.
- **Lists**: a tool answers ten rows at a time (`offset`, `limit`); the same list over REST is whole unless the request has an
  `offset` or a `limit`. `GET /api/v1/search` (`search_research`) answers ten at a time over REST too.
- **Create routes**: the create handlers set `Handler::rest_status`: 201 for an applied create, 200 for a refusal.
- **Storage**: the framework's portable database, SQLite or PostgreSQL by `storage.backend` (see [postgres.md](postgres.md)).
  `AppLifecycle::start` opens it with `StartContext::open_db("ledger", db_file)`, which applies the ledger's numbered
  migrations (`db::MIGRATIONS`, registered with `AppBuilder::database_migrations`), and builds `LedgerDb::open_app` on it; every
  service call that touches it runs on the blocking pool. On SQLite, WAL, busy timeout and the checkpoint after drain are the
  framework's.
- **Events**: `LedgerService::emit` queues each event on an ordered channel; a forwarder publishes it with
  `events.publish(kind, key = benchmark_id, payload)` after the commit and flushes on shutdown. `GET /api/v1/events[?benchmark_id=]`
  serves `events.sse(headers, key)`: event names `run.started`, `run.outcomes`, `run.completed`, `run.updated`,
  `ledger.updated`, with `id:`, `Last-Event-ID` replay, `emcp.gap` and `emcp.draining`. No filter = every event;
  `?benchmark_id=X` = exactly the events keyed X (for `ledger.updated`, the entity id).
- **Who listens for the owner** (`src/waiters.rs`): an open event stream that names a benchmark (`benchmark_id`) and lets
  `build.owner_acted` through is the heartbeat of an agent that waits for the owner of that build. It is written to
  `build_waiters` when the stream opens, every 30 seconds while it lasts and when it ends, so every copy of the server on the
  database sees it. A stream that names no benchmark counts for no build. While the step is the owner's, `now` in
  `GET /api/v1/benchmarks/{benchmark_id}/build?detail=full` and `read_benchmark_build` (`detail: "full"`) has `agent_listening`:
  `true` when one was heard in the last 2 minutes; `null` when none was but the step became the owner's less than 2 minutes
  ago, so the agent may still be starting its waiter; else `false`, with `paste`, the line that makes an agent listen again.
  No event tells of the change: a page that shows it reads the build again.
- **Static PWA**: `ui::ui_router` (`src/ui.rs`) hand routes, mounted with `http_router` (`/`, `/app.js`, `/styles.css`,
  `/manifest.webmanifest`, `/sw.js`, icons; fixed content types, `Cache-Control: no-cache`).
- **Health**: `GET /api/v1/health` (`{ok, service, storage}`); the framework's `/_emcp/health` (ready, 503 draining) is what a
  proxy should use.

## Run it

```bash
cargo build --release
EMCP_LEDGER__SERVER__REST__BIND=127.0.0.1:4391 \
EMCP_LEDGER__APP__DB_FILE=/abs/path/ledger.sqlite \
target/release/emcp-ledger-v2 --config config/emcp-ledger-v2.yaml
```

Configuration (YAML, or `EMCP_LEDGER__<SECTION>__<KEY>`): see [config/emcp-ledger-v2.yaml](../config/emcp-ledger-v2.yaml).
`server.rest.bind` is the listen address, `app.db_file` the SQLite ledger, `app.scorers_dir` and `app.ui_dir` the scorer
plugins and the viewer. `shutdown.grace` must exceed the slowest scorer (scorers run `kill_on_drop`);
`server.mcp.session_mode: stateless` is the blue-green mode ([blue-green.md](https://github.com/DuaneNielsen/efficient-mcp/blob/main/guides/blue-green.md)). The
framework keeps its own store (events, tickets) in `<data_dir>/emcp-ledger.sqlite3`, separate from the ledger file.

## Tests

emcp-testkit needs one process per test, so every suite that starts the server is nextest-only
(`test = false` in Cargo.toml).

- `cargo test`: unit tests and the library-level suites (service, migrations, multi-user, paging, viewer fixtures).
- `cargo nextest run --test wire --test ledger_integration --test v2_protocol --test v2_auth --test v2_mcp_read_tools
  --test v2_pooled_lift --test v2_compare_benchmarks --test v2_runner_tokens --test v2_waiters`: the server in-process. `wire` is the black-box
  suite (REST, MCP, SSE over HTTP only); `ledger_integration` drives the ledger end to end over HTTP and through the started
  service; the `v2_*` suites cover the event stream (ids, replay, `emcp.gap`, `emcp.draining`), registered routes, refusal
  codes, the PWA, opening an existing ledger file, auth, the MCP read tools and runner tokens.
- `WIRE_BASE_URL=http://127.0.0.1:<port> cargo nextest run --test wire`: the wire suite against a running throwaway
  server (never a production ledger on the default port 4190).
- `--profile pg` on the nextest command: the same suites on PostgreSQL 16 in a throwaway container ([postgres.md](postgres.md)).
