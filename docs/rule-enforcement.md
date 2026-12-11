# Rule enforcement on the v2 server: agreed definitions

Rule text: research README item 5 (adopted 2026-12-08). Definitions below are Q1's, sent
to the THEORYCRAFT owner 2026-12-08; each task implements them as written and records any deviation in its MR.
Port only (framework-v2 server); the legacy server is not changed.

## invalidation causes (exact enum)

Invalidation takes a required `cause`:

- `instrument_defect` (tool, harness, scorer or sandbox bug; analysis cited): VOID.
- `infra_failure` (crash, OOM, quota or network outside the agent's control; rerun under the same sample id): VOID.
- `leak` (agent reached protected material): VOID and flagged.
- `protocol_violation` (run outside the prereg: wrong sample id, pilot, changed timeout): VOID.

Not invalidations, they stay status `ok` and count with the score the scorer gave: agent misuse of a working tool, an agent
timeout, an empty or broken build (no output scores 0, a timeout scores what it produced), unless the prereg declared
budget timeouts invalid, in which case the run is a `protocol_violation`. The excluded-run count groups by these causes.

## validity gate and harm mechanism

A gate record, not a per-run flag: `POST {gate_id, wave, benchmark_id, kind: "smoke"|"canary", passed, run_ids, evidence_path, reason}`.
A gate may instead be scoped per (theory, benchmark, instrument) rather than per wave, provided it cites the run ids it covers (Q1 agreed). A run counts toward a cell only if its wave (or its covering gate) has a passed smoke gate, and also a passed canary when the theory is tagged
`tool_mediated`. A cell without one shows its verdict marked `ungated` and is not counted for status. Waves before
2026-12-08 are `legacy-ungated`: counted, flagged.

### Reading an ungated cell

An ungated cell reports `n_control: 0, n_treatment: 0` because nothing in it is counted; its runs are not lost.
Next to the counted zeros it carries:

- `n_control_ungated`, `n_treatment_ungated`: the cell's scored ok, stage-eligible control and treatment runs before
  control selection and gating.
- `ungated_reason`: one sentence per missing scope, e.g. `no passed smoke gate for wave wave21-promql-v2 (benchmark
  promql, rev v2, family gemini, instrument unversioned, subset all)`. For a `tool_mediated` theory whose smoke gate
  passed it says the canary is missing; a gate in scope recorded with `passed: false` is named; treatments with no
  interleaved control are counted (a gate does not change those, see `no_interleaved_control`).
- `needed_gates`: the gate scopes that would cover the cell, exactly as `covers()` checks them:
  `{kind, wave, benchmark_id, benchmark_rev, model_family, instrument, task_subset}` for runs with a wave, or
  `{kind, run_ids, theory_id, ...}` for runs without one (the treatments and, when none of their paired controls is
  covered, those controls).

To count the cell, record each needed gate with `record_gate` (MCP) or `POST /api/v1/gates` as given, adding
`gate_id`, `passed`, `evidence_path` and `reason` (a wave gate may cite `run_ids` from that wave, or none). A
smoke run in a separate wave (e.g. `wave21-smoke`) is evidence for a gate, not a gate: it covers nothing until a gate
record names the scored wave. Whether a wave gets a retroactive gate is a research decision, not a server change.

#### Gating before the runs exist (pre-run gate)

A gate that cites `run_ids` needs those runs on the ledger: `record_gate` answers 404 "unknown run" for an id it has not
seen. A wave-scoped gate with **no `run_ids`** and an explicit scope (`wave`, `benchmark_id`, `benchmark_rev`,
`model_family`, `instrument`, `task_subset`, `theory_id`, `kind`, plus `evidence_path` naming the passing run and
`reason`) is accepted today, and `ValidityRules::covers` matches each run of that wave and cell as it arrives.
`needed_gates` prints exactly that scope, so copy it and add the gate fields.

Use this when the smoke or canary run reaches the ledger only after batch scoring (pooled scoring): post the wave-scoped
gate at smoke time, name the passing run in `evidence_path` or `reason`, and leave `run_ids` empty.

Trade-off: a wave gate covers the whole wave cell and does not pin which run passed. If you need the gate tied to a
specific run, cite `run_ids` once that run is on the ledger.

harm-unexplained: a cell with significant harm but no mechanism theory log citing its run ids does not count as significant harm (not toward rejected, not toward harm-in-2-cells, and does not block accepted). It still REJECTs on its own when its CI90 upper bound is below delta_min, like any other cell.

## run stages

On v2, set `tags.stage` on either arm to `screener`, `pilot`, `smoke` or `scored`. Omission means scored.
Screeners and pilots never contribute to advice. Clean smoke runs count by default. Set the preregistered
theory field `scope.smoke_counts` to false to exclude smoke runs too. Stage filtering precedes cell formation,
control pairing, scoring and saturation. A cell containing only excluded runs disappears.
Advice reports totals in `excluded_stage.{screener,pilot,smoke}` and the run IDs grouped by stage in
`excluded_stage.cells[].run_ids` beside the full cell key. On the first upgraded v2 open, untagged runs
whose wave contains screener or pilot receive the screener stage. Subsequent opens preserve newly recorded runs.

## interleaved control

Primary: control and treatment runs share the same `wave`. `paired_control_run_id`, when set, overrides: the named control
counts as interleaved even across waves only if both were created within one launch (`created_at` within 6 h). A control
from another wave without that pairing is `reused-control`.

Each treatment run created before 2026-12-08T00:00Z keeps every otherwise eligible control in its cell,
including controls from other waves even when same-wave controls exist. Later controls from ungated waves
remain part of that historical baseline. If any retained comparison uses
a non-interleaved control, advice reports `interleaved: "legacy-reused"` and flags `reused-control`.
This preserves historical control counts, including the frontier-spec-ab cells for TH-092, TH-104 and TH-103.

A treatment created at or after the cutoff uses only interleaved controls. If none match, its run ID appears
under `no_interleaved_control` and it contributes no treatment value. In a mixed cell, apply the cutoff per
treatment, then count the union of selected controls once per run ID in the existing cell.

## scope: instrument and task subset

Two run tags: `tags.instrument` = the runner/harness commit sha plus a short hash of the tool-model settings (for example
`a1b2c3d+tm:9f1e`); `tags.task_subset` = a named subset id (`all` for the full suite), defined in the benchmark README with
the rule that picked it. A cell is KEYED by (benchmark_id, benchmark_rev, model family, instrument, task_subset), not
filtered. Runs without the tags fall in one legacy key (`instrument="unversioned"`, `task_subset="all"`), flagged
`unversioned`, still counted (forward-only, like interleaving).

Model family is the vendor, the first dash-separated token of the model string (already implemented).

On v2 each missing tag defaults independently. Theory scope accepts optional exact-string selectors
`instrument` and `task_subset`. Rule-advice reports both tag values and the benchmark revision on scored,
voided, out-of-scope and unmatched-control entries. The pooled estimate includes eligible in-scope cells.

A gate with cited runs takes its revision, family, instrument and subset from those runs. For a tagged
wave gate recorded before the runs exist, supply the family and tags explicitly (revision defaults to the
current one). Untagged wave gates without citations retain their family-wide coverage for the legacy key.
The legacy server retains its original grouping. Both servers echo the stored tags on run creation.

## saturation

V2 rule-advice uses scored ok outcomes from every arm in the cell, including other model variants in the
same family. The control mean and relative delta_min use the controls retained for the comparison.
A cell with headroom strictly below its resolved delta_min remains visible with its local verdict and
`saturated: true`. REJECT and INCONCLUSIVE counts and the random-effects pool omit it. Significant
harm retains its usual validity and mechanism requirements. Legacy rule-advice keeps its previous response.

| Scorer | Attainable ceiling and headroom (scorer units) |
| --- | --- |
| overall_pass_rate, oracle_pass_rate | Fraction of distinct observed item IDs passed at least once. An empty case inventory leaves the maximum at one. |
| hidden_s_test | Same fraction restricted to the hidden split. |
| jeffreys_net_bits | Sum the scorer's pass bits for attainable items and its fail bits for always-failed items, using only items with control priors. |
| log_gap_score | Transform the attainable pass fraction with the scorer's control noise floor for pass-rate inputs. Numeric inputs have a maximum of one. |
| lit_discovery_eval | Maximum of one for the numeric composite. |
| bpb_weighted_eval | Best raw score of zero. Headroom is the control mean minus zero because lower is better. |
| speedup_eval, unknown plugins | Unbounded speedup or unspecified best score. Both measurements are null and saturation is false. |

For model-specific calibrations the ceiling is the best attainable score in the family.
Stat-free VOIDED cells have null measurements. A missing control mean leaves headroom null.

## Powered evidence for rejection (TH-094)

V2 implies `rejected` when at least two eligible powered cells have a REJECT verdict,
the pool has a REJECT verdict and at least two powered contributors, or at least two powered
cells show significant harm with a mechanism log citing a run in each cell. Saturated cells
can contribute explained harm but are excluded from the other two routes.

Use the existing per-cell `powered` flag. The smaller scored arm must have at least six runs,
or four to five with exact two-sided Mann–Whitney p < 0.05. Unpowered contributors still affect
the pooled estimate. A NEEDS_RUNS cell without an effect estimate contributes nothing to the pool.
Explained harm at any power still blocks acceptance. Legacy advice retains its counted-cell pool
threshold and counts harm regardless of power. The manual status-change gate continues to check
cited evidence independently of the implied status.

## run questions

V2 REST and MCP run creation accept a registered question ID in `tags.question`.
Set `EMCP_LEDGER__APP__REQUIRE_RUN_QUESTION=false` (YAML `app.require_run_question`)
to accept missing tags with a structured warning while runners are updated. Unknown
IDs are refused in either mode. Legacy creation accepts arbitrary tags.

Advice reports the theory's owner_question_id and, for each cell, the IDs and question
counts of its stage-eligible ok treatment and control runs before scoring and gate
selection. Historical runs without a question count as untagged. Question tags do
not participate in grouping, eligibility, verdicts or pooling.
