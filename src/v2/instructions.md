# Theorycraft Experiment Ledger — Standard Operating Procedure

Use these MCP tools directly (every operation is mirrored under `/api/v1`; `GET /api/v1` returns a compact route index and `/openapi.json` returns the full OpenAPI 3.1 spec).

## Golden Path: Answer a Research Question

1. **Check existing research questions first:** call `list_questions` to verify no existing question is already answering what you're asking. If none fits, create one with `create_question(question_id, title, question)`.
2. **Propose and register theories:** after any needed research, register candidate theories with `submit_theory(theory_id, name, hypothesis, question_id)` (or `create_theory`).
3. **Select or create a benchmark and link it:** call `list_benchmarks` to see if an existing benchmark fits your theories. Otherwise create one with `create_benchmark(benchmark_id, type="eval", measurement_class="binary_battery", official_scorer="jeffreys_net_bits")` — valid `official_scorer` values per `measurement_class`: `binary_battery` -> `jeffreys_net_bits`; `continuous` -> `speedup_eval`, `bpb_weighted_eval`, `log_gap_score`, `lit_discovery_eval`, `theories_extracted`; `judge_rubric` -> `lit_discovery_eval`. Link the benchmark(s) and theories to the question with `set_question_links(question_id, benchmark_ids=[...], theory_ids=[...])`.
4. **Run the baseline control:** record baseline runs with `record_run` (`benchmark_id`, `arm="CONTROL"`, `model`, `wave="w1"`, `question="<question_id>"`, `status="ok"`, `outcomes=[{item_id, status: "passed"|"failed"}]`; at least 3 runs for CI90 inference). `CONTROL` must test the agent out of the box in its native harness — full default toolset and capabilities with only a simple, naive prompt stating the task and minimal steering. Do not artificially restrict default tools or build a custom "control tool" as `CONTROL`; run restricted-tool or custom-baseline comparisons as separate ablation / competing treatment arms instead.
5. **Test each theory:** record treatment runs on the same `wave` and `model` with `record_run` (`arm="<theory_id>"`, `theory_id="<theory_id>"`, `question="<question_id>"`, `outcomes=[...]`; at least 3 runs per theory). Non-`CONTROL` runs require a non-empty `theory_id`.
6. **Record a passing smoke gate so cells count:** call `record_gate(gate_id, benchmark_id, kind="smoke", passed=true, run_ids=[...], wave="w1", instrument="unversioned", task_subset="all", model_family="<first-dash-token-of-model>", benchmark_rev="v1", evidence_path="...", reason="...")`.
   - Example: if `model` is `"toy-model"`, `model_family` is `"toy"`. Without a passing smoke gate, cells remain `ungated` and are excluded from `top_theories` and `theory_rule_advice`.
7. **Read verdicts:** call `theory_rule_advice(theory_id)` for gated cell verdicts and `question_answer(question_id)` / `top_theories` for rankings.

## Other Common Workflows

- **Answer key grew / rescore in place:** call `rescore_run(run_id, scorer_revision, reason, outcomes)` — updates the same run row and appends the old score to `rescore_history` (never create duplicate runs).
- **Attribute unattributed treatment runs:** call `set_run_theory(run_id, theory_id)` (or bulk `set_run_theory(question_id, arm, theory_id, benchmark_id?, wave?)`, or `PATCH /api/v1/runs/{run_id}`) to set `theory_id` in place without rewriting outcomes or scores.
- **Broken benchmark:** inspect failing runs with `query_run_outcomes`, mark the broken version out of service with `set_benchmark_status(benchmark_id, status="quarantined", reason=...)`, then publish a clean next version with `create_benchmark_version`.
- **Retire or delete a question:** to hide a question without removing it, `update_question(question_id, status="archived")`. To permanently delete a question (owner only), call `delete_question(question_id, confirm="<question_id>")` (`confirm` is required when runs or reanalyses exist). Runs are preserved and detached in place (`tags.question` removed, `tags.former_question` set), reanalyses/theories/benchmarks/remote repos stay intact, and the deleted `question_id` is tombstoned against reuse.
- **Deep guides:** call `get_skill` (`configure-benchmark`, `submitting-runs`, `build-scorer`).
