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
  except the multi-user ownership calls: `update_research_question` always, and `create_research_question` and
  `create_benchmark` for an authenticated caller, answer `ok: true, applied: true` (plus `owner` on the creates), and
  so do the submission calls `submit_theory`, `record_run` and `certify_run` always.

### Code table

Source of truth: `CODES` in `src/v2/refusal.rs` (a unit test keeps it and the classifier in step).

| code | refused because |
|---|---|
| `FIELD_REQUIRED` | a required text field is blank (`details.field`) |
| `DELTA_MIN_INVALID` | delta_min is not a finite number >= 0 (or null) |
| `DELTA_MIN_MODE_INVALID` | mode is not absolute or relative |
| `DELTA_MIN_RELATIVE_RANGE` | a relative delta_min must be 0 < x < 10 |
| `plugin_path_not_allowed` | (authenticated) register_scorer: `plugin_path` names no file in the server's scorers folder, symlinks and `..` followed; `details.plugin_path` |
| `SCORER_PLUGIN_UNKNOWN` | no scorer of that id is known: none in scorers/, and for register_scorer none at `code_ref` either; `details.scorer_id` |
| `owner_required` | creating a theory requires a nonblank owner_question_id. Existing theories may omit it to preserve their owner, including NULL. |
| `THEORY_STATUS_INITIAL` | a new theory must start at testing |
| `THEORY_STATUS_INVALID` | status not in testing, accepted, rejected, inconclusive, retired |
| `control_type_invalid` | control_type is not stochastic or deterministic |
| `engine_invalid` | inference_engine is not welch_t, hodges_lehmann, cluster_bootstrap, hodges_lehmann_1sample or cluster_bootstrap_1sample |
| `class_required` | creating a benchmark requires measurement_class when app.require_benchmark_class is on (default off); `details.classes` names the classes, `details.allowed_classes` lists each with its allowed scorers |
| `class_invalid` | measurement_class is not binary_battery, continuous or judge_rubric; `details.classes` names them, `details.allowed_classes` lists each class and its allowed scorers |
| `class_scorer_mismatch` | the official scorer is not one the class allows (binary_battery: jeffreys_net_bits; continuous: speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval, theories_extracted; judge_rubric: lit_discovery_eval); `details` includes `measurement_class`, `official_scorer`, `allowed`, and `hint` |
| `question_required` | tags.question is missing on v2 with app.require_run_question on (default); never for a benchmark that has a build |
| `unknown_question` | supplied tags.question does not name a row in questions, including during rollout; also update_research_question on a missing question (`details.question_id`) |
| `TREATMENT_MISSING_THEORY_ID` | record_run: an arm other than CONTROL with no theory_id (`details.arm`) |
| `wrong_pilot_model` | record_run: a CONTROL run of stage pilot on another model than the benchmark's owner chose for the pilot. Nothing is recorded: run `details.pilot_model`, not `details.model`. Runs already recorded keep counting |
| `run_not_running` | report_run_progress: the run has ended (`details.status`) |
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
| `INVALID_QUESTION_UPDATE` | update_research_question: an empty title or baseline, or a status that is not open, answered, closed or archived (`details.field`) |
| `already_owned` | create_research_question / create_benchmark (authenticated): the id exists; never overwritten (`details.owner`) |
| `not_owner` | (authenticated) only the question owner links or configures it; only the benchmark owner changes any benchmark setting (`details.owner`, `details.caller`) |
| `unknown_benchmark` | a linked benchmark does not exist (`details.unknown`), or update_research_question's scoring names one the question does not have (`details.benchmarks`) |
| `scorer_not_registered` | update_research_question: the metric is not registered on the benchmark; its owner registers it (`details.owner`, `details.registered`) |
| `already_exists` | submit_theory, `POST /api/v1/runs/submit`: the theory or run id exists; never overwritten (`details.theory_id` or `details.run_id`). The plan tools: the plan, step (`details.node_id`), wave (`details.wave`) or decision exists |
| `already_certified` | certify_run: a run is certified once (`details.run_id`, `details.certified_by`) |
| `code_not_found` | (authenticated) the repo, commit or path of a `code_ref` (create_benchmark's, or its older `github_repo`; register_scorer's; record_run's) does not exist on its host: GitHub, or a GitLab in `app.code_hosts` (`details.repo`, `details.commit`; `details.host` for a GitLab; `details.path` when the path is what is missing); `details.how_to` says what to send ([submitting-runs.md](submitting-runs.md)) |
| `code_host_unsupported` | (authenticated) a repo on a host that is neither GitHub nor in `app.code_hosts` (`details.host`, `details.supported`, `details.how_to`) |
| `code_host_not_allowed` | (authenticated) a run's `code_ref` on a host `app.run_code_hosts` leaves out (`details.host`, `details.allowed`, `details.how_to`) |
| `model_required` | POST /benchmarks/{id}/score with no `model`: it answers for one model and never picks a default; `details.models` lists the models with data on `details.benchmark_id` |
| `unknown_standard` | create_benchmark_build: no build standard of that name; the reason lists the known ones |
| `unknown_theory` | create_benchmark_build: theory_id names no theory; amend_experiment_plan: `add_wave` names no theory of the question; `details.theory_id` |
| `unknown_criterion` | read_benchmark_build: criterion_id names no check of the build standard. submit_review: a finding names no criterion of a fair item; the reason lists them; `details.entry_id` |
| `missing_markdown` | submit_writeup: markdown is empty |
| `missing_commit` | submit_writeup: the benchmark has a repo, so the commit that holds the file is required |
| `unknown_commit` | submit_writeup: the benchmark's repo has no such commit; `details.repo` and `details.commit` |
| `lint_failed` | submit_writeup: the write-up breaks its format; `details.problems` lists each as {line, rule, message} |
| `not_applicable` | record_build_evidence / submit_review: the check does not apply to the benchmark's measurement class |
| `writeup_criterion` | record_build_evidence: the write-up is filed with submit_writeup |
| `review_criterion` | record_build_evidence: the check is met by verdicts in a review queue; `details.queue` |
| `observed_criterion` | record_build_evidence: the ledger works the check out itself; the reason says what it still lacks |
| `no_code` | record_build_evidence: the benchmark has no repo yet for evidence to point into; `details.benchmark_id` |
| `missing_evidence_fields` | record_build_evidence: the evidence lacks fields the check needs; `details.missing` |
| `evidence_fails_criterion` | record_build_evidence: the evidence does not meet the check's bar; `details.criterion_id` |
| `no_draft` | accept_writeup / request_writeup_change: there is no draft write-up yet |
| `missing_text` | request_writeup_change / ask_build_question / answer_build_question: the text is empty |
| `option_sets_invalid` | ask_build_question: sets does not fit the options or the check in hand, or an option does not name what it sets; the reason says which |
| `build_done` | ask_build_question: all seven steps are done, so nothing is left to decide |
| `no_question` | answer_build_question: no question is waiting for an answer |
| `change_pending` | accept_writeup: a change was asked for and is not applied yet; `details.pending` |
| `missing_reason` | waive_build_criterion: reason is empty |
| `unknown_queue` | read_review_queue / submit_review / hand_review_to_agent: no review queue of that name; the reason lists them |
| `person_only` | submit_review / hand_review_to_agent: the judge check is labelled by a person, never by an agent; `details.queue` |
| `no_reviews` | submit_review: reviews is empty |
| `unknown_entry` | submit_review: the queue has no such entry on the current version (a large one holds a sample: see `read_review_queue`); `details.entry_id` |
| `unknown_verdict` | submit_review: the queue does not take that verdict; the reason lists those it takes; `details.entry_id` |
| `note_required` | submit_review: a verdict that blocks, or that keeps a doubtful item, needs a note, and so does a finding. On item_review an agent sends a note with every item, on what it tried or read to judge it; a person need not; `details.entry_id` |
| `finding_required` | submit_review: an unfair item needs a finding that names the criterion it fails and the severity; the reason lists both; `details.entry_id` |
| `unknown_severity` | submit_review: a finding has a severity there is not; the reason lists them; `details.entry_id` |
| `not_challenger` | withdraw_challenge: only the person who raised a challenge may withdraw it; details.raised_by and details.caller |
| `challenge_closed` | answer_challenge / withdraw_challenge: the challenge is answered or withdrawn already (details.status); create_benchmark_version: an earlier version fixed it (details.fixed_in_rev) |
| `unknown_challenge` | answer_challenge / withdraw_challenge: no challenge of that id; create_benchmark_version: fixes_challenges names one that is not on the benchmark; details.challenge_id |
| `item_unknown` | challenge_benchmark: that version of the benchmark has no such item; details.benchmark_rev and details.item_id |
| `topic_held` | take_topic: another worker holds the topic; `details.worker` |
| `message_waits` | leave_topic: the person wrote on the topic and nobody has answered; `details.message_ids` |
| `nothing_waits` | leave_topic: nothing waits for the agent on the topic |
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
