# Theorycraft Experiment Planner & Tracker — Design

Status: **Proposed design** (`THEORYCRAFT-T-EXPPLAN-DESIGN`, awaiting approval on `THEORYCRAFT-T-EXPPLAN-BUILD`).

## 1. Motivation & Goals

Today, each research question (`Q1`–`Q5`) orchestrates its experiments by pulling a Frontier playbook (`research-wave:research-wave`) into the monorepo's engineering plan. That creates friction:

- **Wrong abstraction layer:** Frontier is a general software-delivery planner (PRs, builds, releases, review matrices). Research loops care about *waves, arms, scheduled run counts (`N` of `TH-153`, `M` of `CONTROL`), CONTROL band calibration, smoke/canary gates, and verdicts* — concepts Frontier cannot inspect natively.
- **Split brain between plan and ledger:** Frontier tasks do not know how many `runs` have returned in Theorycraft, whether a smoke `gate` was recorded, whether `CONTROL` drifted into ceiling saturation, or what `pooled-lift` / `rule-advice` says. Agents spend turns manually reconciling Frontier status against Theorycraft queries.
- **Portability:** External Theorycraft users (connecting via the EMCP marketplace plugin + MCP) do not have Frontier installed. Theorycraft should ship its own complete research workflow out of the box.

### Design Principles

1. **A simplified Frontier built purely for experiment design:** Per question, one small typed DAG of waves, steps, run targets, gates, and decisions.
2. **Agent-owned completion, ledger-observed progress:** Just like Frontier, the **agent** decides when a step is done and marks it done (never silent auto-closure). Unlike Frontier, Theorycraft **joins the plan live against `runs`, `gates`, `theories`, and `controls`** so every read shows real-time progress (`4/6 ok`, `1 failed`, `smoke gate: passed`, `CONTROL median: 54%`).
3. **One built-in research playbook:** Encodes our current best empirical method (learned across `Q1`–`Q5` and `research-wave`): literature discovery, theory generation, benchmark calibration (CONTROL operating band + judge calibration), pre-registration with hard gates and stop rules, smoke + tool-mediated canary gates, pilot/recalibration gate, interleaved scored waves, compute-matched baselines, and evidence-backed verdicts.
4. **Native notifications + plugin monitor:** Live SSE + MCP notifications, paired with a lightweight `theorycraft-monitor` tool shipped in the `theorycraft` EMCP marketplace plugin so an agent can watch running waves and wake on completion, gate failure, or human decisions.
5. **Portable SQLite + PostgreSQL:** Follows Theorycraft's existing numbered `db::MIGRATIONS` and `emcp` dual-transport (`REST + MCP`) conventions.

---

## 2. Data Model

Each question (`questions.question_id`, e.g. `Q4`, `Q5`, `Q6`) owns **one experiment plan** containing an ordered set of **waves** (or top-level phases) and **DAG nodes** with explicit dependency edges.

### 2.1 Core Tables (Portable SQLite + PostgreSQL)

#### `experiment_plans`
One row per question (created on demand or via the built-in playbook).

| Column | Type | Notes |
| --- | --- | --- |
| `question_id` | TEXT PK (FK `questions.question_id`) | One active plan per question |
| `playbook` | TEXT NOT NULL | e.g. `standard-research-loop-v1` or `custom` |
| `status` | TEXT NOT NULL | `active`, `paused`, `completed`, `archived` |
| `revision` | INTEGER NOT NULL DEFAULT 1 | Optimistic concurrency / change tracking |
| `created_by` | TEXT | Principal subject |
| `created_at` / `updated_at` | TEXT NOT NULL | RFC 3339 UTC |

#### `plan_nodes`
The vertices of the question's research DAG. Primary key (`question_id`, `node_id`): two questions may use the same step ids.

| Column | Type | Notes |
| --- | --- | --- |
| `node_id` | TEXT NOT NULL | Unique in the question's plan, e.g. `Q5-CALIB`, `Q5W2-PREREG`, `Q5W2-SMOKE`, `Q5W2-BATCH` |
| `question_id` | TEXT NOT NULL (FK) | Owning question |
| `wave` | TEXT | Nullable for question-level steps (lit discovery, calibration); wave ID (`q5w2`) for wave steps |
| `kind` | TEXT NOT NULL | Enum: `lit_discovery`, `theory_gen`, `calibration`, `prereg`, `prep`, `review`, `smoke`, `pilot_gate`, `scored_wave`, `analysis`, `verdict`, `decision`, `custom` |
| `title` | TEXT NOT NULL | Short human-readable title |
| `instructions` | TEXT | Markdown step contract / checklist (populated by playbook or author) |
| `status` | TEXT NOT NULL | `pending`, `in_progress`, `blocked`, `done`, `skipped`, `failed` |
| `spec_json` | TEXT NOT NULL DEFAULT `{}` | Structured parameters by `kind` (e.g. `delta_min`, `stop_rules`, `control_band: [0.20, 0.75]`, `allow_budget_timeout`, `judge_calibration_min`, `prereg_ref`) |
| `outcome_note` | TEXT | Agent's completion summary / evidence links (commit SHA, `PREREG.md`, `RESULTS.md`, theory log IDs) |
| `completed_by` | TEXT | Principal subject that marked it `done` |
| `completed_at` | TEXT | RFC 3339 UTC |
| `created_at` / `updated_at` | TEXT NOT NULL | RFC 3339 UTC |

#### `plan_edges`
Directed acyclic dependencies (`from_node_id` must be `done` or `skipped` before `to_node_id` is ready). Cycle detection runs on every insert/amendment.

| Column | Type | Notes |
| --- | --- | --- |
| `question_id` | TEXT NOT NULL | Owning question |
| `from_node_id` | TEXT NOT NULL | Prerequisite node |
| `to_node_id` | TEXT NOT NULL | Dependent node |
| `edge_kind` | TEXT NOT NULL DEFAULT `blocks` | `blocks` (hard dependency) or `recalibrates` (optional loop-back branch recorded as a new wave/revision, never a cycle) |

#### `plan_run_targets`
Scheduled run quotas attached to a `calibration`, `smoke`, `pilot_gate`, or `scored_wave` node — directly expressing *"N runs of TH-153, M runs of CONTROL on benchmark X with model Y"*. Primary key (`question_id`, `target_id`).

| Column | Type | Notes |
| --- | --- | --- |
| `target_id` | TEXT NOT NULL | Unique in the question's plan |
| `question_id` | TEXT NOT NULL | Owning question |
| `node_id` | TEXT NOT NULL (FK `plan_nodes`) | Owning plan node |
| `benchmark_id` | TEXT NOT NULL | Target benchmark |
| `benchmark_rev` | TEXT | Optional pinned revision |
| `model` | TEXT NOT NULL | Target model (for CONTROL, must match `question.baseline_model`) |
| `arm` | TEXT NOT NULL | `CONTROL` or `TH-xxx` |
| `theory_id` | TEXT | Nullable for `CONTROL` |
| `stage` | TEXT NOT NULL DEFAULT `scored` | `pilot`, `smoke`, `scored` |
| `instrument` | TEXT | Optional pinned `tags.instrument` |
| `task_subset` | TEXT DEFAULT `all` | Target `tags.task_subset` |
| `target_n` | INTEGER NOT NULL | Scheduled number of clean `ok` runs |
| `requires_smoke_gate` | INTEGER NOT NULL DEFAULT 1 | Whether a passed `smoke` gate in `gates` is required |
| `requires_canary_gate` | INTEGER NOT NULL DEFAULT 0 | Required when theory is `tool_mediated` |

#### `plan_decisions`
Human-or-agent decision checkpoints attached to a node (analogous to Frontier asks, scoped strictly to experiment choices like wave launch approval, recalibration ruling, or stop-rule override). Primary key (`question_id`, `decision_id`).

| Column | Type | Notes |
| --- | --- | --- |
| `decision_id` | TEXT NOT NULL | Unique in the question's plan, e.g. `Q5W2-APPROVE` |
| `question_id` | TEXT NOT NULL | Owning question |
| `node_id` | TEXT NOT NULL | Node gated by this decision (`status = 'blocked'` while open) |
| `question_text` | TEXT NOT NULL | Plain-language choice + smoke/review/calibration summary |
| `options_json` | TEXT NOT NULL | `[{key, label, text}]` |
| `recommended` | TEXT | Recommended option key |
| `status` | TEXT NOT NULL | `open`, `answered`, `withdrawn` |
| `answer_key` | TEXT | Selected option key |
| `answer_note` | TEXT | Freeform rationale |
| `answered_by` / `answered_at` | TEXT | Principal subject & timestamp |

### 2.2 Live Ledger Reconciliation (Computed on Read)

Whenever the plan is read, Theorycraft joins every `plan_run_targets` row against the live `runs`, `gates`, and `controls` tables — **zero manual bookkeeping**:

```json
{
  "benchmark_id": "cr-planted-defects",
  "model": "gemini-4-hydrogen-medium",
  "arm": "TH-153",
  "stage": "scored",
  "wave": "q5w2",
  "target_n": 6,
  "observed": {
    "ok": 4,
    "running": 2,
    "failed": 0,
    "timed_out": 0,
    "invalidated": 0,
    "remaining": 2,
    "run_ids": ["RUN-...", "..."]
  },
  "gates": {
    "smoke": "passed",
    "canary": "not_required"
  },
  "ready_to_complete": false
}
```

For `calibration` nodes, Theorycraft also attaches the live `control_profile` snapshot (`median_progress`, `iqr`, `crash_tail_rate`, `multimodal_hint`, `n_req`, `in_band: true|false`) directly from the existing controls summary engine.

### 2.3 Ownership & Authorization

Reuses Theorycraft's existing multi-user ownership model:
- **Reads** (`read_experiment_plan`) are public (matching public ledger reads).
- **Plan mutations** (`create_experiment_plan`, `update_experiment_step`, `complete_experiment_step`, `amend_experiment_plan`, `raise_plan_decision`) require authentication; runner tokens (`emcp_pat_`) are allowed on questions owned by the token's minter (same `RUNNER_OWNED_WRITES` policy as `record_gate` and `submit_theory`). The question's owner makes the plan; any signed-in contributor adds steps; a step is updated by its contributor, and closed or put to the owner by its contributor or the question's owner. Only the owner declares `evidence.benchmark_updates`.
- **Answering human decisions** (`answer_plan_decision`) requires a signed-in user session (JWT, not a runner token) owning the question, matching `certify_run`.

---

## 3. MCP Tools & REST Routes

A compact, Frontier-inspired surface — 7 tools, each also a route under `/api/v1/questions/{question_id}/plan...`. `GET .../plan/next` (the ready frontier) is REST only.

Every write answers with where the plan is now, whose turn it is (`agent`, `owner` or `nobody`) and the next task: what to know, how to tell it is done, and the calls to make with their arguments filled in. The task texts are in `src/plan_tasks.json`.

| MCP Tool | REST Route | Purpose |
| --- | --- | --- |
| `create_experiment_plan` | `POST /api/v1/questions/{question_id}/plan` | Create a question's plan from a built-in playbook (`standard-research-loop-v1`, `calibration-only`, `wave-only`) or custom DAG nodes/edges/run targets. |
| `read_experiment_plan` | `GET /api/v1/questions/{question_id}/plan` | Return the caller's steps, whose turn it is and the one task in hand. With `detail: "full"`, and always over REST: the full DAG, live run-target progress (`ok`/`running`/`failed`/`remaining`), gate status, calibration health, open decisions, and overall loop position. Supports `?wave=` filter. |
| `update_experiment_step` | `PATCH /api/v1/questions/{question_id}/plan/nodes/{node_id}` | Transition a node (`in_progress`, `blocked`, `skipped`, `failed`), update `spec_json`, add/adjust `run_targets`, or attach a progress note. |
| `complete_experiment_step` | `POST /api/v1/questions/{question_id}/plan/nodes/{node_id}/complete` | Agent marks a step `done` with `outcome_note` and optional `evidence_refs` (`prereg_commit`, `run_ids`, `theory_log_ids`, `gate_ids`). Warns (or refuses unless `force: true` with rationale) if `run_targets` are short or required `smoke`/`canary` gates are missing. |
| `amend_experiment_plan` | `POST /api/v1/questions/{question_id}/plan/amend` | Add the caller's four steps for testing one theory (`add_wave` with `theory_id`), add other `nodes`, edges and run targets, or bind arms to theories. |
| `raise_plan_decision` | `POST /api/v1/questions/{question_id}/plan/decisions` | Open a decision checkpoint on a node (e.g. wave approval with smoke/review summary, or recalibration ruling). Blocks the node until answered. |
| `answer_plan_decision` | `POST /api/v1/questions/{question_id}/plan/decisions/{decision_id}/answer` | Record the human's ruling (`answer_key`, `answer_note`), unblocking the node and emitting a wake event. |

### Completion Guardrails (Soft vs. Hard)

The agent owns `complete_experiment_step`, but Theorycraft protects experimental discipline with explicit, overridable-with-reason checks:
- Completing a `smoke` node checks that every target has `ok >= 1` and a `smoke` gate (plus `canary` gate for `tool_mediated` theories) is recorded in `gates`.
- Completing a `calibration` node checks that `CONTROL` has `>= 10` stochastic runs (or `1` deterministic), `in_band` is true (default `[0.20, 0.75]`), and `inference_engine` is not `welch_t` when `crash_tail_rate > 0` or `multimodal_hint` is true.
- Completing a `scored_wave` node checks that every target reached `ok >= target_n` (or requires an explicit `stop_rule_triggered` / `shortfall_reason` note).
- Completing a `verdict` node checks that a `theory_log` citing the wave's `run_ids` was attached for each tested theory.

---

## 4. Notifications & Plugin Monitor Tool

### 4.1 Server Events (SSE + MCP Notifications)

Theorycraft already emits `run.started`, `run.completed`, `run.updated`, and `ledger.updated` over `GET /api/v1/events` (with `Last-Event-ID` replay via `emcp`). The planner adds four event types on the same stream (keyed by `question_id` and `benchmark_id`):

| Event | Trigger | Payload Highlights |
| --- | --- | --- |
| `plan.updated` | Plan created, amended, or node status changed | `question_id`, `revision`, `node_id`, `status`, `ready_nodes[]` |
| `plan.target_reached` | A `run.completed` brings a `plan_run_targets` row to `ok >= target_n` (or finishes all targets on a node) | `question_id`, `node_id`, `wave`, `arm`, `ok`, `target_n`, `all_targets_complete` |
| `plan.alert` | Anomaly detected while a wave is active: run failed/invalidated, `CONTROL` drifted out of band, crash tail emerged, or stop-rule threshold hit | `question_id`, `node_id`, `alert_kind`, `details` |
| `plan.decision_answered` | Human answered a `plan_decisions` checkpoint | `question_id`, `decision_id`, `node_id`, `answer_key`, `answer_note` |

For connected MCP sessions that support server-initiated notifications (`notifications/resources/updated` on `theorycraft://questions/{question_id}/plan` and `notifications/message` log notifications), `emcp` pushes `plan.target_reached`, `plan.alert`, and `plan.decision_answered` directly over the MCP channel as well.

### 4.2 Plugin Monitor Tool (`theorycraft-monitor`)

Because stateless MCP clients and long-running background experiments (hours of `researchq` / `Inspect AI` runs) cannot rely solely on an active MCP request stream, the `theorycraft` EMCP marketplace plugin ships a lightweight monitor helper (`plugins/theorycraft/scripts/theorycraft-monitor.mjs`, one Node script, zero extra deps):

```sh
# Watch one question's active plan (runs as a background daemon / task)
node plugins/theorycraft/scripts/theorycraft-monitor.mjs watch --question Q5 --url https://theorycraft.gigamind.io

# One-shot status check (human or stop-hook friendly)
node plugins/theorycraft/scripts/theorycraft-monitor.mjs status --question Q5 --url https://theorycraft.gigamind.io
```

What `theorycraft-monitor` does:
1. **Subscribes to `GET /api/v1/events?question_id=Q5`** and reconnects with `Last-Event-ID`. It does not poll the plan; `status` reads the plan once.
2. **Reads auth automatically** from `$XDG_CONFIG_HOME/theorycraft/token` (`~/.config/theorycraft/token`) if needed (reads work anonymously on public ledgers).
3. **Emits structured wake lines** (JSONL or concise text) whenever:
   - a scheduled run finishes (`[Q5W2-BATCH] TH-153 cr-planted-defects 4/6 ok`),
   - all targets on an active node finish (`READY_TO_COMPLETE: Q5W2-BATCH — all 30/30 runs returned`),
   - an alert fires (`ALERT: Q5W2-SMOKE failed run RUN-991` or `CONTROL_OUT_OF_BAND`), or
   - a human answers a `plan_decisions` checkpoint (`DECISION_ANSWERED: Q5W2-APPROVE -> approve`).
4. **Optional relay integration:** When `HERDR-OBS` relay is deployed on `heimdall`/`thor`, `theorycraft-monitor` (or the server's event forwarder) can publish the exact same `plan.*` events to the relay so idle agent panes wake immediately — matching Frontier's `owner watch` model without needing Frontier installed.

---

## 5. Built-In Research Playbook (`standard-research-loop-v1`)

The built-in playbook encodes our current best research method from `research-wave` (`Q1`–`Q3`), `Q4` (lit discovery, tool canaries, paired/non-parametric verification), and `Q5` (hard prereg gates, cross-family judge calibration, CONTROL band enforcement, stop rules, and recalibration).

### 5.1 Question-Level Loop + Per-Wave DAG

```mermaid
flowchart TD
    QFRAME["1. Question Framing & Baseline Model<br/>(one baseline_model; links)"]
    CALIB["2. Benchmark Calibration<br/>(10-20 CONTROL runs, 20-75% band,<br/>judge calibration, engine, delta_min, n_req)"]
    RECAL{"CONTROL in band &<br/>crash tail handled?"}
    LIT["3. Literature Discovery<br/>(paper harvest, verified IDs, prior art)"]
    THEORY["4. Theory Generation<br/>(falsifiable hypotheses, scope, BoN-k baseline)"]
    PREREG["5. Pre-Registration<br/>(arms, N from n_req, delta_min,<br/>hard gates, stop rules, budget cap)"]
    PREP["6. Prep & Review<br/>(harness parity, sandbox, zero-leakage review)"]
    SMOKE["7. Smoke & Canary (N=1/arm)<br/>(record smoke + tool_mediated canary gates)"]
    PILOT{"8. Pilot / Launch Gate<br/>(clean harness, non-saturated,<br/>token check, human approve)"}
    WAVE["9. Scored Wave (interleaved N/arm)<br/>(tracked live against runs + gates)"]
    ANALYSE["10. Analysis & Verdicts<br/>(CI90, Hodges-Lehmann / bootstrap,<br/>cost multiple, pooled-lift, rule-advice)"]
    WRITEUP["11. Write-Up & Theory Logs<br/>(RESULTS.md, theory_logs citing run_ids)"]

    QFRAME --> CALIB
    CALIB --> RECAL
    RECAL -- "No: harden/adjust & bump benchmark_rev" --> CALIB
    RECAL -- "Yes" --> LIT
    LIT --> THEORY
    THEORY --> PREREG
    PREREG --> PREP
    PREP --> SMOKE
    SMOKE --> PILOT
    PILOT -- "Drift / saturation -> amend & recalibrate" --> CALIB
    PILOT -- "Pass + Approved" --> WAVE
    WAVE --> ANALYSE
    ANALYSE --> WRITEUP
    WRITEUP -. "Next wave (amend_experiment_plan)" .-> LIT
```

### 5.2 Playbook Standards Encoded in Node Contracts

| Stage | Node Kind | Required Inputs & Hard Gates |
| --- | --- | --- |
| **1. Question Framing** | `custom` / setup | Single `baseline_model` set on `questions`; cross-model comparisons declared as theories, never mixed into `CONTROL`. |
| **2. Benchmark Calibration** | `calibration` | 10–20 stochastic `CONTROL` runs (or 1 deterministic) tagged `stage=pilot` while tuning, `stage=scored` once locked; target operating band **20–75%** progress; cross-family judge calibration (`>= 90%` agreement on gold calibration set for rubric benchmarks, as in Q5); non-parametric engine (`hodges_lehmann` or `cluster_bootstrap`) whenever `crash_tail_rate > 0` or `multimodal_hint` is true; `log_gap_score` attached; `delta_min` pre-registered; `N` sized from `control_profile.n_req`. |
| **3. Literature Discovery** | `lit_discovery` | Retrieve & verify primary papers (no memory-fabricated IDs/citations); synthesize candidate mechanisms and failure modes. |
| **4. Theory Generation** | `theory_gen` | Register each competing theory via `submit_theory(question_id=...)` with explicit `scope` (`tool_mediated`, claimed cells, `smoke_counts`) and a compute-matched baseline (`BoN-k` whenever a treatment is expected to spend `>= 1.5x` `CONTROL` tokens). |
| **5. Pre-Registration** | `prereg` | Freeze `PREREG.md` commit before any scored run: question, arms, reused vs. interleaved controls, benchmarks & pinned `benchmark_rev`, model, `N`, `delta_min`, inference engine, `instrument` tag, `task_subset`, `allow_budget_timeout`, hard smoke/canary pass criteria, and explicit **stop rules** (e.g. futility stop, budget cap, canary fail -> retire arm before launch as in Q4 Amendment 3). |
| **6. Prep & Review** | `prep` + `review` | Runner, arms, `bwrap` sandbox, ground-truth isolation; parity + zero-leakage review with no open fatal/severe/major findings. |
| **7. Smoke & Canary** | `smoke` | `N=1` interleaved per arm per cell (`stage=smoke`) + dedicated canary for every `tool_mediated` theory. Fails on unclean harness, fatal timeout, floor/ceiling saturation, leak, or missing cell. Records `POST /api/v1/gates` (`kind: smoke` and `kind: canary`). |
| **8. Pilot / Launch Gate** | `pilot_gate` + `decision` | Summarizes review findings, smoke/canary results, measured per-run tokens/cost, and CONTROL band check. Raises `plan_decisions` approval (or triggers `amend_experiment_plan` to recalibrate/retire a broken arm before spending batch budget). |
| **9. Scored Wave** | `scored_wave` | Interleaved `CONTROL` + treatment runs to target `N` (`plan_run_targets`), every run carrying `code_ref`, `tags.question`, `tags.instrument`, `tags.task_subset`, `tags.stage=scored`. Clean smoke counts toward `N` only when the step's spec sets `credit_smoke_to_scored: true`. |
| **10. Analysis & Verdicts** | `analysis` | Inspect `pooled-lift`, `rule-advice`, `confidence`, and median cost multiple vs `CONTROL`. Verify any treatment spending `>= 1.5x` `CONTROL` also beats compute-matched `BoN-k`. |
| **11. Write-Up** | `verdict` | Write `RESULTS.md`, update question doc & theory cards, attach `POST /api/v1/theories/{theory_id}/logs` citing exact `run_ids` (including `kind: mechanism` for any significant harm). |

---

## 6. Tracker UI (Theorycraft PWA)

Add a compact **Experiment Plan** drawer/section inside each Question card on the Questions view (and a dedicated `/plan` sub-view):
- **Loop stepper:** Shows the current wave's phase (`Calibration → Lit → Theories → Prereg → Smoke → Pilot Gate → Scored Wave → Verdicts`) with color-coded status pills.
- **Run progress grid:** For the active `calibration` / `smoke` / `scored_wave` node, shows each `(benchmark, arm)` target as a live bar (`4 / 6 ok`, `2 running`, gate badge `smoke ✓` / `canary ✓`).
- **Pending decisions:** Highlights any open `plan_decisions` checkpoint with inline option buttons so the question owner can approve a wave or rule on recalibration right from Theorycraft (or via WebLight/Bluejay).

---

## 7. Migration: Plugin, Skills, and Frontier

### What Changes in the `theorycraft` Plugin (`plugins/theorycraft/` → `0.3.0`)
- **Adds `scripts/theorycraft-monitor.mjs`:** Portable SSE + plan watcher CLI bundled inside the plugin (travels in Claude Code, Codex, and Antigravity archives via EMCP's marketplace).
- **Updates `question` skill (`SKILL.md`):** Switches from prose-only instructions to driving the native planner tools (`create_experiment_plan`, `read_experiment_plan`, `complete_experiment_step`, `amend_experiment_plan`, `raise_plan_decision`) and running `theorycraft-monitor`.
- **Updates `benchmark-calibration` skill (`SKILL.md`):** Ties directly into `calibration` nodes, `control_profile` band checks, and `amend_experiment_plan` recalibration branches.
- **Keeps unchanged:** `integrate-runner`, `build-scorer`, `configure-benchmark`, and `submitting-runs` stay as focused reference skills (still served via both marketplace plugin and SEP-2640 / `get_skill`).

### What This Replaces vs. What Stays in Frontier
- **Replaced:** Questions (`Q4`, `Q5`, `Q6`, ...) **no longer pull `research-wave:research-wave` or `research-wave-update` into Frontier** to plan waves, track run counts, or gate smoke/batch steps. All experiment planning and wave tracking lives natively in Theorycraft.
- **Stays in Frontier:** Engineering and infrastructure work (building Theorycraft itself, Frontier features, EMCP/INFRA rollouts like `SECROLL`, and cross-repo engineering initiatives). A Frontier initiative may still hold a single coarse milestone pointing at a Theorycraft question if needed, without duplicating the wave DAG inside Frontier.
- **Phased cutover:** Existing in-flight `research-wave` milestones finish as-is; new waves on `Q4`/`Q5` and all of `Q6` start on Theorycraft's native planner once built.

---

## 8. Implementation Plan & Scope (Once Approved)

1. **Phase 1 — Core Planner & MCP/REST API (~1.5 days):**
   - Migration adding `experiment_plans`, `plan_nodes`, `plan_edges`, `plan_run_targets`, `plan_decisions` (portable SQLite + PostgreSQL).
   - Built-in `standard-research-loop-v1` (plus `calibration-only` and `wave-only`) playbook templates in Rust (`src/planner.rs`).
   - Live join against `runs`, `gates`, and `controls` + 8 MCP/REST handlers + `plan.*` SSE/MCP events + unit & integration tests (`tests/v2_planner.rs`).
2. **Phase 2 — Plugin Monitor & Skills `0.3.0` (~0.5 day):**
   - `plugins/theorycraft/scripts/theorycraft-monitor.mjs` + updated `question` and `benchmark-calibration` `SKILL.md` files, bumped to `theorycraft@0.3.0` in EMCP marketplace.
3. **Phase 3 — Tracker UI & E2E Proof (~0.5–1 day):**
   - Compact Question Plan tracker + inline decision approval in `ui/app.js` / `ui/styles.css`.
   - End-to-end validation by planning and tracking one live question (e.g. `Q6: Benchmark Calibration` or next `Q4` wave) and notifying `Q4-LIT-DISCOVERY` so its crucible tests cover it.

## 9. Decisions Included in the Build Checkpoint

1. **Default playbook & guardrails:** Confirm `standard-research-loop-v1` (soft warnings with explicit override rationale on `complete_experiment_step`, vs. hard refusal on missing smoke/canary gates).
2. **Decision approval surface:** Approve `plan_decisions` directly in Theorycraft UI + MCP (`answer_plan_decision`), and optionally mirror open decisions to `HERDR-OBS`/Bluejay once the relay lands.
