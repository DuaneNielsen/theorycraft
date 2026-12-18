# Error contract

The server (`emcp-ledger-v2`) separates two kinds of failure on purpose: a semantic refusal is a normal result, a protocol
fault is the Efficient MCP error envelope.

## Semantic refusal: a normal result

A check the ledger makes on purpose (hygiene, status rule, validation) is an answer, not a transport failure.

- REST **200** (on a create route too), MCP `isError: false`, same body as `structuredContent`:

```json
{"ok": false, "applied": false, "code": "STATUS_LOG_REQUIRED",
 "reason": "changing status to 'accepted' requires status_log {author, run_ids, body}", "details": {}}
```

- `code` is a stable string; `reason` is the unchanged message; `details` is an object (`{"field": "<name>"}` for `FIELD_REQUIRED` and `owner_required`, otherwise `{}`).
- Callers must check `ok`. `emcp_ledger_client.LedgerClient` raises on `ok: false`.
- Success responses are unchanged: same status codes (201 on creates), same bodies. An applied result has no `ok` key,
  except the multi-user ownership calls: `configure_question` always, and `create_question`, `create_benchmark` and
  `set_question_links` for an authenticated caller, answer `ok: true, applied: true` (plus `owner` on the creates), and
  so do the submission calls `submit_theory`, `submit_run` and `certify_run` always.

### Code table

Source of truth: `CODES` in `src/v2/refusal.rs` (a unit test keeps it and the classifier in step).

| code | refused because |
|---|---|
| `FIELD_REQUIRED` | a required text field is blank (`details.field`) |
| `DELTA_MIN_INVALID` | delta_min is not a finite number >= 0 (or null) |
| `DELTA_MIN_MODE_INVALID` | mode is not absolute or relative |
| `DELTA_MIN_RELATIVE_RANGE` | a relative delta_min must be 0 < x < 10 |
| `SCORER_PLUGIN_UNKNOWN` | no scorer plugin of that id in scorers/ |
| `owner_required` | creating a theory requires a nonblank owner_question_id. Existing theories may omit it to preserve their owner, including NULL. |
| `THEORY_STATUS_INITIAL` | a new theory must start at testing |
| `THEORY_STATUS_INVALID` | status not in testing, accepted, rejected, inconclusive, retired |
| `control_type_invalid` | control_type is not stochastic or deterministic |
| `engine_invalid` | inference_engine is not welch_t, hodges_lehmann, cluster_bootstrap, hodges_lehmann_1sample or cluster_bootstrap_1sample |
| `class_required` | creating a benchmark requires measurement_class when app.require_benchmark_class is on (default off); `details.allowed_classes` lists each class and its allowed scorers |
| `class_invalid` | measurement_class is not binary_battery, continuous or judge_rubric; `details.allowed_classes` lists each class and its allowed scorers |
| `class_scorer_mismatch` | the official scorer is not one the class allows (binary_battery: jeffreys_net_bits; continuous: speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval, theories_extracted; judge_rubric: lit_discovery_eval); `details` includes `measurement_class`, `official_scorer`, `allowed_scorers`, and `hint` |
| `question_required` | tags.question is missing on v2 with app.require_run_question enabled (default) |
| `unknown_question` | supplied tags.question does not name a row in questions, including during rollout; also set_question_links (authenticated) and configure_question on a missing question (`details.question_id`) |
| `invalid_stage` | tags.stage is present and is not screener, pilot, smoke or scored |
| `RUN_STATUS_INVALID` | run status not in running, ok, invalid, timeout |
| `STATUS_LOG_REQUIRED` | a status change needs status_log {author, run_ids, body} |
| `STATUS_LOG_RUN_IDS_REQUIRED` | status_log.run_ids is empty |
| `STATUS_LOG_RUN_UNKNOWN` | status_log cites a run that does not exist |
| `STATUS_CITED_RUN_FOREIGN` | cited run is neither of this theory nor a control |
| `STATUS_CITED_RUN_NOT_OK` | cited run does not have status ok |
| `STATUS_NEEDS_SCORED_CELL` | no scored treatment and control in one eligible cell, or a cited post-cutoff treatment has no interleaved control |
| `STATUS_NO_WINNING_CELL` | accepting needs a cell where the theory beats its control |
| `EVIDENCE_PATH_EMPTY` | evidence_path is blank |
| `STATUS_UNGATED` | status cites an ungated run or relies on an ungated cell |
| `GATE_SCOPE_INVALID` | gate scope is incomplete or mismatches a cited run |
| `GATE_KIND_INVALID` | gate kind must be smoke or canary |
| `INVALID_CAUSE` | invalidation cause missing, unknown, or supplied for a non-invalid status |
| `ANALYSIS_REF_REQUIRED` | instrument_defect needs a nonblank analysis_ref |
| `INVALIDATE_SCOPE_REQUIRED` | invalidate needs run_ids or a wave |
| `RUNS_QUERY_INVALID` | list_runs / GET /api/v1/runs: an unknown name in fields, or an order other than asc or desc (`details.field`) |
| `ID_INVALID` | an id does not satisfy the id grammar |
| `already_owned` | create_question / create_benchmark (authenticated): the id exists; never overwritten (`details.owner`) |
| `not_owner` | (authenticated) only the question owner links or configures it; only the benchmark owner changes any benchmark setting (`details.owner`, `details.caller`) |
| `unknown_benchmark` | a linked benchmark does not exist (`details.unknown`), or configure_question names one the question does not link (`details.benchmarks`) |
| `scorer_not_registered` | configure_question: the metric is not registered on the benchmark; its owner registers it (`details.owner`, `details.registered`) |
| `already_exists` | submit_theory / submit_run: the theory or run id exists; never overwritten (`details.theory_id` or `details.run_id`) |
| `already_certified` | certify_run: a run is certified once (`details.run_id`, `details.certified_by`) |
| `code_not_found` | (authenticated) the repo, commit or path of a `code_ref` (create_benchmark's, or its older `github_repo`; register_scorer's; submit_run's) does not exist on its host: GitHub, or a GitLab in `app.code_hosts` (`details.repo`, `details.commit`; `details.host` for a GitLab; `details.path` when the path is what is missing); record_run's too; `details.how_to` says what to send ([submitting-runs.md](submitting-runs.md)) |
| `code_host_unsupported` | (authenticated) a repo on a host that is neither GitHub nor in `app.code_hosts` (`details.host`, `details.supported`, `details.how_to`) |
| `code_host_not_allowed` | (authenticated) a run's `code_ref` on a host `app.run_code_hosts` leaves out (`details.host`, `details.allowed`, `details.how_to`) |
| `model_required` | score_runs with no `model`: it answers for one model and never picks a default; `details.models` lists the models with data on `details.benchmark_id` |
| `REFUSED` | any other validation refusal (fallback) |

The STATUS_CITED_*, STATUS_NEEDS_SCORED_CELL, STATUS_NO_WINNING_CELL and DELTA_MIN_* refusals come from the hygiene and
relative-delta_min work that landed earlier; the wire suite (`tests/wire`) covers them.

## Protocol fault: the framework envelope

```json
{"error": {"code": "NOT_FOUND", "message": "unknown theory: TH-9", "kind": "NotFound",
           "details": {}, "request_id": "...", "trace_id": null}}
```

REST uses the HTTP status below; MCP answers `isError: true` with the envelope as the text (and `structuredContent`).

| fault | answer | code |
|---|---|---|
| unknown id | 404 | `NOT_FOUND` |
| id clash | 409 | `CONFLICT` |
| malformed JSON, missing or mistyped field | 422 (400 for unparseable JSON) | `INVALID_INPUT` |
| storage error | 500 | `INTERNAL` (cause logged, never sent) |
| MCP unknown tool | JSON-RPC error -32602 | n/a |
| MCP unknown resource | JSON-RPC error -32002 | n/a |

Unknown REST paths are the framework's JSON 404 and wrong verbs 405.
