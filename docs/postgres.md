# The ledger on PostgreSQL

The ledger's data layer (`src/db.rs`) is on [Efficient MCP](https://github.com/DuaneNielsen/efficient-mcp)'s portable database API (`emcp::db`), so one
`emcp-ledger-v2` binary runs on SQLite or PostgreSQL by configuration. This is the app half of blue-green with Postgres as
the backend; the framework half (its event, session and ticket store on the same database) is EMCP's.
Read `https://github.com/DuaneNielsen/efficient-mcp/blob/main/guides/database.md` for the API.

## Configuration

```yaml
storage:
  backend: postgres          # default sqlite
# storage.url comes from the environment, never the file: EMCP_LEDGER__STORAGE__URL=postgresql://user:pass@host:5432/db
```

- SQLite: the ledger is `app.db_file` under the data directory, as before.
- PostgreSQL: the ledger is the app schema of the logical database `ledger` (`StartContext::open_db("ledger", ...)`);
  `app.db_file` is unused. The role needs to create schemas and tables. Both colours point at the same URL.
- Create the database with the C collation (`CREATE DATABASE ... LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0`, or
  initdb `--locale=C`). Lists are ordered with ORDER BY on ids and ISO-8601 timestamps; SQLite compares bytes, and only C
  collation gives PostgreSQL the same order. The ledger logs a warning at start when the database collation is not C.

## Schema and migrations

`db::MIGRATIONS` is registered with `AppBuilder::database_migrations("ledger", ...)` and applied by `open_db` (a
ledger opened outside the framework, as in the tests, applies it in `LedgerDb::from_db`). The journal is `emcp_migrations`.

| version | name | what |
|---|---|---|
| 1 | ledger_schema | tables, added columns, indexes; no-op on a pre-journal ledger |
| 2 | legacy_run_stage | keyed backfill: screener/pilot waves get a stage |
| 3 | theory_owners | keyed backfill: single-question theories get an owner |
| 4 | benchmark_measurement_class | keyed backfill: the classes settled on 2026-12-08 |
| 5 | theory_benchmarks_retired | the unread retired per-theory list, so `db copy` finds it |
| 6 | users | the `users` table: a display name per user id, recorded from a signed-in caller's token claims |
| 23 | benchmark_builds | `benchmark_builds`, and on `benchmarks` the items and whether the engine was chosen |
| 24 | run_progress | `run_progress`: the last report of a running run |
| 25 | plan_runner_repo | `experiment_plans.runner_repo` |
| 29 | plan_positions | `position` on `plan_nodes` and `plan_run_targets`: the order of a plan's steps and a step's targets, filled in for existing plans |
| 39 | plan_ids_per_question | `plan_nodes`, `plan_run_targets` and `plan_decisions` keyed by question and id (`question_id` added to `plan_run_targets`) |
| 40 | outcome_output | `outcomes.output`: the text a judge graded, which a build's judge check samples |
| 45 | build_waiters | `build_waiters`: when a waiting agent was last heard on a build, and since when the step is the owner's |
| 46 | stars | `stars`: one row per person per starred benchmark or question |
| 48 | topics_left | `topics_left`: the topics an agent leaves as they are, and why; `agent_told`: what a person's agent was told and how often |
| 49 | pilot_model_choice | `benchmark_builds.pilot_model_choice_json`: the owner's choice of the pilot model, when the page said what the runs send |

- Step 1 is `CREATE TABLE/INDEX IF NOT EXISTS` plus `add_column_if_missing` for every column added since the tables were
  created (an older SQLite file gains what it lacks; today's file is unchanged). Booleans are BOOLEAN on new ledgers and
  stay INTEGER 0/1 on older SQLite files; both read back the same.
- Step 6 creates `users (user_id, display_name, updated_at)`. A signed-in (JWT) caller's write, and its `whoami`, records
  the name its token claims carry (`name`, else `email`); reads (`owner_name`, `submitted_by_name`, leaderboard
  `submitters`) join it and fall back to the user id. A runner token carries no claims and acts as its minter, so its
  runs show the minter's name. Nothing calls the identity provider; a user with no recorded name shows as their id.
- Steps 2-4 claim their `ledger_migrations` key first, so a ledger that recorded the key before the journal existed never
  reruns them. `multi_user_owners` is not a numbered step (its owner is `app.legacy_owner` from configuration): it runs
  after open, keyed the same way.
- Step 5 creates `theory_benchmarks_retired` (theory_id, benchmark_id; key both) IF NOT EXISTS. A SQLite ledger from
  before questions owned benchmarks has it already (step 1 renamed `theory_benchmarks` to it) and is unchanged; every other ledger,
  PostgreSQL included, gets it empty. Without it `db copy` refused a real ledger: "source table
  theory_benchmarks_retired is missing from the target schema".
- Step 39 makes its three tables again under the new key and copies the rows, because SQLite cannot change a key in place.
  Run targets whose step went with a deleted question are dropped, with a warning in the log. A server from before it cannot
  add run targets to the new table: retire the old colour before the first plan is made or amended on the new one.
- Expand-only (step 39 is the exception): add nullable or defaulted columns in a new numbered step; never edit a shipped step.

## Moving a ledger to PostgreSQL

Changing `storage.backend` selects a database; it does not move data. The move is two steps at upgrade time:

1. **Copy:** `emcp-ledger-v2 db copy ...`, the framework's built-in copy (pending). It copies every ledger table
   (including `ledger_migrations`, so keyed backfills never rerun, and `id_sequences`) into the app schema of the logical
   database `ledger` and verifies it by per-table row count and checksum. The copy migrates the target only as far as
   the source's journal, so the source must have been opened by the current `emcp-ledger-v2` (journal through step 5):
   `emcp-ledger-v2 db copy --from <backup> --to <url> --databases ledger --framework-store skip`. Timestamps stay ISO-8601 TEXT and JSON stays
   TEXT; the boolean columns `runs.timed_out` and `theories.tool_mediated` are 0/1 on SQLite and BOOLEAN on PostgreSQL.
2. **Read-back parity:** `emcp-ledger-v2 parity-check` (`src/parity.rs`) checks what the two ledgers *serve*.

Framework-store state (events, sessions, tickets) is not copied: the event stream restarts on PostgreSQL, and SSE clients
resuming with an old `Last-Event-ID` get a gap.

### parity-check

```bash
PARITY_A=/path/to/final.backup.sqlite PARITY_B="$EMCP_LEDGER__STORAGE__URL" \
  emcp-ledger-v2 parity-check --legacy-owner <app.legacy_owner> --report parity.json
# or --a <ledger> --b <ledger>; a ledger is a SQLite file or a postgresql:// URL (prefer the env vars for a URL with a password)
```

It starts `emcp-ledger-v2` once on each ledger (loopback ports, no config file, scorers from `--scorers-dir`, default
`./scorers`) and compares, as canonical JSON (object keys sorted), the REST answers of `/api/v1/benchmarks`,
`/api/v1/theories`, `/api/v1/questions`, `/api/v1/leaderboard/top`, and `/api/v1/questions/{question_id}/leaderboard` for every question
and each of its linked benchmarks. It prints a table of reads and, for each read that differs, up to 20 JSON pointers with both values; exit 0
when every read matches, 1 when one differs, 2 on a usage or start error. The canonical JSON of both answers to every read
is kept under `<work dir>/reads` when something differs (or always, with `--work-dir`).

- A SQLite ledger is never served in place: it is copied with `VACUUM INTO` through a read-only connection and the copy
  is served. A PostgreSQL ledger is served as is (a server applies pending migrations and the per-start normalisation at
  start, as any colour starting on it would).
- `--legacy-owner`: pass the colours' `app.legacy_owner` when the source predates multi-user (no `multi_user_owners` key
  in `ledger_migrations`). Both servers then backfill the same owner; otherwise each side would default to its own
  `auth.default_user`.
- It compares reads, not rows: a cached score (`run_scores`) is served as cached, so an outcome changed behind the
  ledger's back does not show until the cache is invalidated. Row content is the copy's own count/checksum verification.
- Tests: `tests/parity_check.rs` (a copy of a generated ledger matches; a copy with one theory renamed fails, naming the
  field). Checked on 2026-12-10 on two copies of the rehearsal snapshot `rehearsal-20261210-144616.sqlite`: 26/26 reads
  match (4 lists + 22 question leaderboards); against a copy with one theory renamed, 7 reads differ, each naming
  `/theories/0/name` or `/rankings/<n>/name`.

### Runbook

1. **Stop the writers:** stop both colours so nothing writes the SQLite ledger.
2. **Final backup:** `sqlite3 <live ledger> ".backup /path/to/final.backup.sqlite"`. Everything below reads the backup,
   never the live file.
3. **Prepare the target:** an empty PostgreSQL database created with the C collation (see Configuration); the role can
   create schemas and tables.
4. **Copy:** `emcp-ledger-v2 db copy ...` (framework) from the backup into `storage.url`; it must report every
   table's count and checksum equal.
5. **Verify reads:** `emcp-ledger-v2 parity-check --a /path/to/final.backup.sqlite --b <storage.url>` (with
   `--legacy-owner` for a pre-multi-user backup); it must exit 0. On a mismatch, read the diff and the kept JSON before
   going further; the SQLite ledger is untouched, so stopping here loses nothing.
6. **Start the colours on PostgreSQL:** set `storage.backend: postgres` and `EMCP_LEDGER__STORAGE__URL` on both colours,
   start one, check `/api/v1/health` reports `postgres`, switch traffic, start the other. Keep the backup until the
   PostgreSQL ledger has served for a while.

## Blue-green operations

Both colours (`blue` and `green`) run the same `emcp-ledger-v2` binary against the same PostgreSQL database on
adjacent loopback ports behind a reverse proxy (Caddy).

### Colour units and proxy drain

- **Systemd template unit:** `theorycraft-emcp@blue` and `theorycraft-emcp@green`, each reading its own colour config
  (loopback bind port) and a shared environment file supplying `EMCP_LEDGER__STORAGE__URL`.
- **App drain:** configure `shutdown.drain: 6000` (ms). On `SIGTERM`, the colour immediately answers `503` on
  `/api/v1/health`, stops accepting new work, emits `emcp.draining` on open SSE streams, and lets in-flight HTTP/MCP
  requests finish before exiting.
- **Reverse proxy (Caddy):** balance across both loopback backends with `lb_try_duration 10s` and
  `lb_try_interval 250ms` (plus active/passive health checks on `/api/v1/health`). Any request that hits a draining
  colour is transparently retried on the other colour. **Never reload Caddy during a routine binary roll** — Caddy
  config reloads briefly drop active connections, whereas the app-level `SIGTERM` drain drops zero requests.

### Deploying a new version (drain swap)

1. Build the new release binary and place it in a versioned path alongside the previous binary.
2. Update the active binary symlink to point at the new binary.
3. Restart **`green`** first (`systemctl --user restart theorycraft-emcp@green`) while **`blue`** continues serving
   all traffic.
4. Poll `green`'s `/api/v1/health` until it returns `200 {"ok":true,"service":"emcp-ledger","storage":"postgres"}`
   (typically 3–6 seconds).
5. Restart **`blue`** (`systemctl --user restart theorycraft-emcp@blue`) while **`green`** serves all traffic.
6. Poll `blue`'s `/api/v1/health` until it returns `200 OK`, then check recent journal logs for zero `5xx` and zero
   PostgreSQL serialization/checkout errors.

Verified under both concurrent read load (2,192 and 2,263 requests OK, 0 failed, 2/2 SSE streams reconnected) and
concurrent live multi-user write batches (1,300+ write operations across rolls with 0 HTTP `5xx` and 0 lost runs).

### Rollback

A release whose migrations only add tables and columns (see *Schema and migrations*) is rolled back without touching the
database. Step 39 is not one of those: the server from before it starts on the migrated ledger and answers every read, but
a plan it is asked to make with run targets fails (500) and leaves the plan's steps without targets. Going back across
step 39 means restoring the dump taken before the roll (*Backups and restore*), which loses what was written since; so
stop both colours, dump, then start the new build. For any other release:

1. Repoint the active binary symlink back to the previous known-good binary.
2. Run the same colour-by-colour drain restart: restart `green`, verify `green` `/api/v1/health` is `200 OK`, then
   restart `blue` and verify `blue` `/api/v1/health` is `200 OK`.
3. Confirm `/api/v1/health` and a read-only smoke query (`GET /api/v1/questions`, `GET /api/v1/runs?limit=1`) succeed.

### Backups and restore

- **Logical backups:** run scheduled custom-format dumps with `pg_dump`:
  ```bash
  pg_dump -Fc --no-owner --no-privileges "$EMCP_LEDGER__STORAGE__URL" \
    -f "theorycraft-$(date -u +%Y%m%dT%H%M%SZ).dump"
  ```
- **Verify a backup:** inspect its table of contents without modifying any database:
  ```bash
  pg_restore --list theorycraft-YYYYMMDDTHHMMSSZ.dump | head -n 40
  ```
- **Restore to a fresh database (must use C collation):**
  1. Stop both colour units (`systemctl --user stop theorycraft-emcp@blue theorycraft-emcp@green`) if restoring in
     place, or restore into a new target database for rehearsal.
  2. Create the target database with C collation:
     ```sql
     CREATE DATABASE theorycraft_restore LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0;
     ```
  3. Restore the dump into the empty database:
     ```bash
     pg_restore --no-owner --no-privileges --exit-on-error \
       -d "$RESTORE_DATABASE_URL" theorycraft-YYYYMMDDTHHMMSSZ.dump
     ```
     Over a ledger in place, drop its schemas first, in the same transaction. `pg_restore --clean` does not do: it cannot
     drop a schema that holds a table the dump does not know, such as one a later migration made.
     ```bash
     SCHEMAS=$(psql "$URL" -Atc "SELECT string_agg(quote_ident(nspname), ', ') FROM pg_namespace WHERE nspname LIKE 'emcp\_%'")
     { echo "DROP SCHEMA $SCHEMAS CASCADE;"; pg_restore --no-owner --no-privileges -f - theorycraft-YYYYMMDDTHHMMSSZ.dump; } \
       | psql "$URL" -q -v ON_ERROR_STOP=1 --single-transaction
     ```
  4. Verify row counts and read-back parity (`emcp-ledger-v2 parity-check` against a reference snapshot or
     `/api/v1/runs?limit=1` after starting one colour), then start both colours.

## Concurrency

Every read-modify-write in `LedgerDb` is one `Db::transaction` (IMMEDIATE on SQLite, SERIALIZABLE on PostgreSQL, retried
whole on a serialization failure), with network calls, scorer subprocesses and event publication outside it.
`tests/concurrent_writers.rs` races two handles (two colours) on one ledger.

Known gap (pre-existing, not introduced by PostgreSQL): a score computed by a scorer subprocess is cached after the
subprocess returns, outside any transaction, so a run rewritten while its score is being computed can get a stale cache
entry until its next write invalidates it.

## Tests on PostgreSQL

The suites run on SQLite by default. The nextest `pg` profile runs them on PostgreSQL 16 in a throwaway podman container
(`ci/postgres-fixture.py`: random loopback port, removed when nextest exits; never a shared or live database):

```bash
cargo nextest run --profile pg --lib --bins --test ledger_integration --test concurrent_writers \
  --test multi_user_leaderboard --test multi_user_migration --test multi_user_names --test multi_user_ownership --test multi_user_submission --test model_scope --test code_hosts
cargo nextest run --profile pg --test wire --test v2_protocol --test v2_auth --test v2_runner_tokens \
  --test ledger_pg_copy
```

`tests/ledger_pg_copy.rs` is PostgreSQL-only (`test = false`, run under the `pg` profile): it builds a pre-journal,
pre-question-owned-benchmarks ledger file with retired rows, opens it with today's code, runs `emcp-ledger-v2 db copy` into a private
database in the container and checks every table's rows and checksum, `theory_benchmarks_retired` included.

In CI (`.github/workflows/ci.yml`) PostgreSQL runs as a `postgres:16` service container instead of podman: the job sets
`THEORYCRAFT_TEST_PG_URL` to its admin URL and the fixture hands that URL to the tests without starting a container. The
service is initialised with the C locale and `max_connections=500`, as the podman container is.

`tests/support/backend.rs` picks the backend. Tests that build or upgrade a pre-journal SQLite ledger file stay on SQLite on
both runs (`pre_cause_database_migrates_and_reads_invalid_as_unspecified`, `retired_theory_benchmarks_table_is_kept_unread`,
`the_retired_table_migration_leaves_an_existing_sqlite_table_alone`,
`an_old_schema_ledger_migrates_and_is_backfilled_per_the_ruling_once`, and the three v2_protocol tests that serve an existing
`db_file`): a PostgreSQL ledger starts at the journal, so there is no such file to upgrade.
