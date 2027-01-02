//! Error mapping: the two kinds of failure are separated on purpose:
//!
//! - a **semantic refusal** (the hygiene, status-rule and validation checks in `service.rs`: `LedgerError::BadRequest`)
//!   is a normal answer: REST 200 / MCP `isError: false` with
//!   `{"ok": false, "applied": false, "code": "UPPER_SNAKE", "reason": "<message>", "details": {..}}`;
//! - a **protocol fault** uses the framework's `AppError` envelope: unknown ids are 404 `NOT_FOUND`, id clashes are
//!   409 `CONFLICT`, input that does not match the schema (malformed JSON, missing field) is 400 `INVALID_INPUT`,
//!   storage failures are 500 `INTERNAL`.
//!
//! The refusal code is derived from the service's message (the messages are stable strings the wire suite
//! pins), so `service.rs` raises plain errors. `CODES` is the code table; `docs/errors.md` lists it.
use serde_json::{Value, json};

use crate::models::{LedgerError, LedgerResult};
use emcp::{AppError, AppResult};

/// (code, what the refusal means). Order is the order `classify` tries them in.
pub const CODES: &[(&str, &str)] = &[
    ("DELTA_MIN_INVALID", "delta_min must be a finite number >= 0 (or null to clear)"),
    ("DELTA_MIN_MODE_INVALID", "delta_min mode must be 'absolute' or 'relative'"),
    ("DELTA_MIN_RELATIVE_RANGE", "a relative delta_min is a fraction of the CONTROL median (0 < x < 10)"),
    ("plugin_path_not_allowed", "a signed-in caller's plugin_path names no file in the server's scorers folder; details.plugin_path"),
    ("SCORER_PLUGIN_UNKNOWN", "no scorer plugin of that id exists in the scorers directory"),
    ("STATUS_CITED_RUN_FOREIGN", "a run cited for a theory status is neither a run of that theory nor a control"),
    ("STATUS_CITED_RUN_NOT_OK", "a run cited for a theory status does not have status ok"),
    ("STATUS_NEEDS_SCORED_CELL", "a status needs a scored treatment run and a scored control in one benchmark/model cell"),
    ("STATUS_NO_WINNING_CELL", "accepting a theory needs at least one cell where it beats its control"),
    ("owner_required", "owner_question_id is required"),
    ("INVALID_QUESTION_UPDATE", "update_research_question: an empty title or baseline, or a status that is not one of open, answered, closed, archived"),
    ("THEORY_STATUS_INITIAL", "a new theory starts at status 'testing'"),
    ("THEORY_STATUS_INVALID", "theory status is not one of testing, accepted, rejected, inconclusive, retired"),
    ("engine_invalid", "inference_engine must be welch_t, hodges_lehmann, cluster_bootstrap, hodges_lehmann_1sample or cluster_bootstrap_1sample"),
    ("control_type_invalid", "control_type must be stochastic or deterministic"),
    ("class_required", "measurement_class is required on a new benchmark"),
    ("class_invalid", "measurement_class must be binary_battery, continuous or judge_rubric"),
    ("class_scorer_mismatch", "the official scorer does not fit the benchmark's measurement_class"),
    ("question_required", "tags.question is required"),
    ("unknown_question", "tags.question must name a registered question"),
    ("invalid_stage", "tags.stage must be screener, pilot, smoke or scored"),
    ("RUN_STATUS_INVALID", "run status is not one of running, ok, invalid, timeout"),
    ("STATUS_LOG_REQUIRED", "changing a theory status requires status_log {author, run_ids, body}"),
    ("STATUS_LOG_RUN_IDS_REQUIRED", "status_log.run_ids must cite the runs the status rests on"),
    ("STATUS_LOG_RUN_UNKNOWN", "status_log cites a run_id that does not exist"),
    ("EVIDENCE_PATH_EMPTY", "evidence_path must not be empty"),
    ("STATUS_UNGATED", "status cites an ungated run or relies on an ungated cell"),
    ("GATE_SCOPE_INVALID", "gate scope is incomplete or mismatches a cited run"),
    ("GATE_KIND_INVALID", "gate kind must be smoke or canary"),
    ("INVALID_CAUSE", "invalidations require a supported cause"),
    ("ANALYSIS_REF_REQUIRED", "instrument_defect requires analysis_ref"),
    ("INVALIDATE_SCOPE_REQUIRED", "invalidate needs run_ids or a wave (it refuses to invalidate every run)"),
    ("ID_INVALID", "an id does not satisfy the id grammar"),
    ("FIELD_REQUIRED", "a required text field is missing or blank; details.field names it"),
    ("already_owned", "the question or benchmark id already exists; details.owner names its owner (never overwritten)"),
    ("not_owner", "only the owner of the question or benchmark may change it; details.owner and details.caller"),
    ("not_step_owner", "only the contributor who owns an experiment plan step may modify or cancel it; details.node_id, details.contributor and details.caller"),
    ("unknown_benchmark", "a benchmark id names no benchmark, or is not linked to the question; details names them"),
    ("scorer_not_registered", "the metric is not registered on the benchmark; details.owner (who registers it) and details.registered"),
    ("already_exists", "submit_theory: the theory or run id exists; never overwritten (details.theory_id or details.run_id). The plan tools: the plan, step (details.node_id), wave (details.wave) or decision exists"),
    ("already_certified", "certify_run: a run is certified once; details.certified_by"),
    ("code_not_found", "the repo or commit a benchmark, scorer or run names is not on its code host (GitHub, or a configured GitLab: details.host); details.repo, details.commit and details.how_to"),
    ("code_host_unsupported", "a signed-in caller's repo is on a host that is neither GitHub nor a configured code host; details.host, details.supported and details.how_to"),
    ("code_host_not_allowed", "a run's code_ref names a host app.run_code_hosts leaves out (e.g. GitLab on a GitHub-only ledger); details.host, details.allowed and details.how_to"),
    ("model_required", "a read that answers for one model (POST /benchmarks/{id}/score) was given none; details.models lists the models with data on details.benchmark_id"),
    ("RUNS_QUERY_INVALID", "list_runs: an unknown field name in fields, or an order other than asc or desc"),
    ("TREATMENT_MISSING_THEORY_ID", "record_run: a non-CONTROL (treatment) run requires a non-empty theory_id"),
    ("wrong_pilot_model", "record_run / submit_run: a CONTROL run of stage pilot on another model than the benchmark's owner chose for the pilot; details.pilot_model is theirs, details.model the one sent"),
    ("run_not_running", "report_run_progress: the run has ended; details.status"),
    ("unknown_standard", "create_benchmark_build: no build standard of that name; the reason lists the known ones"),
    ("unknown_theory", "create_benchmark_build: theory_id names no theory; amend_experiment_plan: add_wave names no theory of the question; details.theory_id"),
    ("unknown_criterion", "read_benchmark_build: criterion_id names no check of the build standard. submit_review: a finding names no criterion of a fair item; the reason lists them; details.entry_id"),
    ("missing_markdown", "submit_writeup: markdown is empty"),
    ("missing_commit", "submit_writeup: the benchmark has a repo, so the commit that holds the file is required"),
    ("unknown_commit", "submit_writeup: the benchmark's repo has no such commit; details.repo and details.commit"),
    ("lint_failed", "submit_writeup: the write-up breaks its format; details.problems lists each as {line, rule, message}"),
    ("not_applicable", "record_build_evidence / submit_review: the check does not apply to the benchmark's measurement class"),
    ("writeup_criterion", "record_build_evidence: the write-up is filed with submit_writeup"),
    ("review_criterion", "record_build_evidence: the check is met by verdicts in a review queue; details.queue"),
    ("observed_criterion", "record_build_evidence: the ledger works the check out itself; the reason says what it still lacks"),
    ("no_code", "record_build_evidence: the benchmark has no repo yet for evidence to point into; details.benchmark_id"),
    ("missing_evidence_fields", "record_build_evidence: the evidence lacks fields the check needs; details.missing"),
    ("evidence_fails_criterion", "record_build_evidence: the evidence does not meet the check's bar; details.criterion_id"),
    ("no_draft", "accept_writeup / request_writeup_change: there is no draft write-up yet"),
    ("missing_text", "request_writeup_change / ask_build_question / answer_build_question: the text is empty"),
    ("option_sets_invalid", "ask_build_question: sets does not fit the options or the check in hand, or an option does not name what it sets; the reason says which"),
    ("build_done", "ask_build_question: all seven steps are done, so nothing is left to decide"),
    ("no_question", "answer_build_question: no question is waiting for an answer"),
    ("change_pending", "accept_writeup: a change was asked for and is not applied yet; details.pending"),
    ("missing_reason", "waive_build_criterion: reason is empty"),
    ("unknown_queue", "read_review_queue / submit_review / hand_review_to_agent: no review queue of that name; the reason lists them"),
    ("person_only", "submit_review / hand_review_to_agent: the judge check is labelled by a person, never by an agent; details.queue"),
    ("no_reviews", "submit_review: reviews is empty"),
    ("unknown_entry", "submit_review: the queue has no such entry on the current version (a large one holds a sample: see read_review_queue); details.entry_id"),
    ("unknown_verdict", "submit_review: the queue does not take that verdict; the reason lists those it takes; details.entry_id"),
    ("note_required", "submit_review: a verdict that blocks, or that keeps a doubtful item, needs a note, and so does a finding; details.entry_id"),
    ("finding_required", "submit_review: an unfair item needs a finding that names the criterion it fails and the severity; the reason lists both; details.entry_id"),
    ("unknown_severity", "submit_review: a finding has a severity there is not; the reason lists them; details.entry_id"),
    ("not_challenger", "withdraw_challenge: only the person who raised a challenge may withdraw it; details.raised_by and details.caller"),
    ("challenge_closed", "answer_challenge / withdraw_challenge: the challenge is answered or withdrawn already (details.status); create_benchmark_version: an earlier version fixed it (details.fixed_in_rev)"),
    ("unknown_challenge", "answer_challenge / withdraw_challenge: no challenge of that id; create_benchmark_version: fixes_challenges names one that is not on the benchmark; details.challenge_id"),
    ("item_unknown", "challenge_benchmark: that version of the benchmark has no such item; details.benchmark_rev and details.item_id"),
    ("REFUSED", "any other validation refusal (fallback)"),
];

/// The codes the service returns as typed refusals (`models::refused`), not derived from a message by `classify`.
pub const TYPED_CODES: &[&str] = &[
    "already_owned", "not_owner", "not_step_owner", "unknown_benchmark", "scorer_not_registered", "unknown_question", "already_exists",
    "already_certified", "code_not_found", "model_required", "code_host_unsupported", "code_host_not_allowed",
    "TREATMENT_MISSING_THEORY_ID", "run_not_running", "plugin_path_not_allowed", "INVALID_QUESTION_UPDATE",
    // benchmark builds
    "wrong_pilot_model", "unknown_standard", "unknown_theory", "unknown_criterion", "missing_markdown", "missing_commit",
    "unknown_commit", "lint_failed", "not_applicable", "writeup_criterion", "review_criterion",
    "observed_criterion", "no_code", "missing_evidence_fields", "evidence_fails_criterion",
    "no_draft", "missing_text", "change_pending", "missing_reason", "build_done", "no_question", "option_sets_invalid",
    "unknown_queue", "person_only", "no_reviews", "unknown_entry", "unknown_verdict", "note_required",
    // challenges to a benchmark
    "not_challenger", "challenge_closed", "unknown_challenge", "item_unknown",
];

/// Classifies a `BadRequest` message into (code, details).
pub fn classify(msg: &str) -> (&'static str, Value) {
    if msg.starts_with("unknown tags.question:") {
        return ("unknown_question", json!({"field": "tags.question"}));
    }
    if msg.starts_with("list_runs: unknown field") {
        return ("RUNS_QUERY_INVALID", json!({"field": "fields"}));
    }
    if msg.starts_with("list_runs: order") {
        return ("RUNS_QUERY_INVALID", json!({"field": "order"}));
    }
    let has = |s: &str| msg.contains(s);
    let code = if has("delta_min must be") {
        "DELTA_MIN_INVALID"
    } else if has("mode must be") {
        "DELTA_MIN_MODE_INVALID"
    } else if has("relative delta_min is a fraction") {
        "DELTA_MIN_RELATIVE_RANGE"
    } else if let Some((_, id)) = msg.split_once("unknown scorer plugin: ") {
        return ("SCORER_PLUGIN_UNKNOWN", json!({"scorer_id": id}));
    } else if let Some((id, _)) = msg.strip_prefix("scorer ").and_then(|m| m.split_once(": floor_kind ")) {
        return ("REFUSED", json!({"scorer_id": id}));
    } else if has("neither a run of this theory nor a control") {
        "STATUS_CITED_RUN_FOREIGN"
    } else if has("not ok") && has("cited run") {
        "STATUS_CITED_RUN_NOT_OK"
    } else if has("needs a scored treatment run") {
        "STATUS_NEEDS_SCORED_CELL"
    } else if has("no benchmark cell beats its control") {
        "STATUS_NO_WINNING_CELL"
    } else if has("a new theory starts at status") {
        "THEORY_STATUS_INITIAL"
    } else if msg.starts_with("tags.stage must be") {
        "invalid_stage"
    } else if has("run status '") && has("is not one of") {
        "RUN_STATUS_INVALID"
    } else if has("is not one of") {
        "THEORY_STATUS_INVALID"
    } else if has("requires status_log") {
        "STATUS_LOG_REQUIRED"
    } else if has("status_log.run_ids must cite") {
        "STATUS_LOG_RUN_IDS_REQUIRED"
    } else if has("status_log cites unknown run_id") {
        "STATUS_LOG_RUN_UNKNOWN"
    } else if has("evidence_path must not be empty") {
        "EVIDENCE_PATH_EMPTY"
    } else if msg.starts_with("ungated evidence:") {
        "STATUS_UNGATED"
    } else if msg.starts_with("gate scope") {
        "GATE_SCOPE_INVALID"
    } else if msg.starts_with("gate kind") {
        "GATE_KIND_INVALID"
    } else if msg.starts_with("invalidation cause ") {
        "INVALID_CAUSE"
    } else if msg == "instrument_defect requires analysis_ref" {
        "ANALYSIS_REF_REQUIRED"
    } else if has("refusing to invalidate every run") {
        "INVALIDATE_SCOPE_REQUIRED"
    } else if msg == "tags.question is required" {
        return ("question_required", json!({"field": "tags.question"}));
    } else if msg.starts_with("control_type must be ") {
        return ("control_type_invalid", json!({"field": "control_type"}));
    } else if msg.starts_with("inference_engine must be one of") {
        return ("engine_invalid", json!({"field": "inference_engine"}));
    } else if msg.starts_with("measurement_class is required") {
        return ("class_required", json!({"field": "measurement_class", "classes": classes(), "allowed_classes": allowed_classes_map()}));
    } else if msg.starts_with("measurement_class must be one of") {
        return ("class_invalid", json!({"field": "measurement_class", "classes": classes(), "allowed_classes": allowed_classes_map()}));
    } else if msg.contains(" cannot be the official scorer of a ") {
        return ("class_scorer_mismatch", class_scorer_mismatch_details(msg));
    } else if msg == "owner_question_id is required" {
        return ("owner_required", json!({"field": "owner_question_id"}));
    } else if msg.starts_with("code_ref {") && has(" is required") {
        return ("FIELD_REQUIRED", json!({"field": "code_ref"}));
    } else if msg.starts_with("treatment run (arm ") && has("requires a non-empty theory_id") {
        return ("TREATMENT_MISSING_THEORY_ID", json!({
            "field": "theory_id",
            "how_to": "Supply theory_id matching a registered theory (look up via list_theories or register via submit_theory), or use arm: \"CONTROL\" for a baseline control run."
        }));
    } else if msg.ends_with(" is required") {
        let field = msg.trim_end_matches(" is required");
        return ("FIELD_REQUIRED", json!({"field": field}));
    } else if has("invalid id") || has("bad id") {
        "ID_INVALID"
    } else {
        "REFUSED"
    };
    (code, json!({}))
}

fn classes() -> Vec<&'static str> {
    crate::service::MEASUREMENT_CLASSES.iter().map(|(class, _)| *class).collect()
}

fn allowed_classes_map() -> Value {
    let mut map = serde_json::Map::new();
    for (class, scorers) in crate::service::MEASUREMENT_CLASSES {
        map.insert((*class).to_string(), json!(scorers));
    }
    Value::Object(map)
}

fn class_scorer_mismatch_details(msg: &str) -> Value {
    let mut details = serde_json::Map::new();
    if let Some((scorer, after)) = msg.split_once(" cannot be the official scorer of a ") {
        let class = after.split_whitespace().next().unwrap_or("");
        details.insert("official_scorer".into(), json!(scorer));
        details.insert("measurement_class".into(), json!(class));
        if let Some((_, allowed)) = crate::service::MEASUREMENT_CLASSES.iter().find(|(c, _)| *c == class) {
            details.insert("allowed".into(), json!(allowed));
            let matching_classes: Vec<&str> = crate::service::MEASUREMENT_CLASSES
                .iter()
                .filter(|(_, scorers)| scorers.contains(&scorer))
                .map(|(c, _)| *c)
                .collect();
            let hint = if matching_classes.is_empty() {
                format!(
                    "Pass one of [{}] as official_scorer for measurement_class '{class}' ('{scorer}' is not a valid official_scorer for any measurement_class).",
                    allowed.join(", ")
                )
            } else {
                format!(
                    "Pass one of [{}] as official_scorer for measurement_class '{class}', or use measurement_class {} for '{scorer}'.",
                    allowed.join(", "),
                    matching_classes.join(" or ")
                )
            };
            details.insert("hint".into(), json!(hint));
        }
    }
    Value::Object(details)
}

/// The refusal object that validation failures return as a successful tool result.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Refusal {
    #[schemars(extend("const" = false))]
    ok: bool,
    #[schemars(extend("const" = false))]
    applied: bool,
    code: &'static str,
    reason: String,
    details: Value,
}

impl Refusal {
    fn new(reason: String) -> Self {
        let (code, details) = classify(&reason);
        Self { ok: false, applied: false, code, reason, details }
    }
}

pub fn refusal(msg: &str) -> Value {
    json!(Refusal::new(msg.to_string()))
}

/// A handler's successful result or its semantic refusal, both objects on the wire.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(untagged)]
#[schemars(extend("type" = "object"))]
pub enum Answer<T> {
    Result(T),
    Refusal(Refusal),
}

/// Maps a service result to a successful answer, a semantic refusal, or a protocol fault.
pub fn lift_typed<T>(r: LedgerResult<T>) -> AppResult<Answer<T>> {
    match r {
        Ok(v) => Ok(Answer::Result(v)),
        Err(LedgerError::BadRequest(m)) if m.starts_with("json error") => Err(AppError::invalid_input(m)),
        Err(LedgerError::BadRequest(m)) => Ok(Answer::Refusal(Refusal::new(m))),
        Err(LedgerError::Unprocessable(m)) => Err(AppError::domain(emcp::ErrorCode::new("UNPROCESSABLE_ENTITY"), m)
            .with_http_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY)),
        Err(LedgerError::NotFound(m)) => Err(AppError::not_found(m)),
        Err(LedgerError::Conflict(m)) => Err(AppError::conflict(m)),
        Err(e @ LedgerError::Internal(_)) => Err(AppError::internal(e)),
    }
}

pub fn lift(r: LedgerResult<Value>) -> AppResult<Value> {
    Ok(match lift_typed(r)? {
        Answer::Result(v) => v,
        Answer::Refusal(r) => json!(r),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_code_is_reachable_or_the_fallback() {
        let samples = [
            ("delta_min must be a finite number >= 0 (or null to clear)", "DELTA_MIN_INVALID"),
            ("mode must be 'absolute' or 'relative'", "DELTA_MIN_MODE_INVALID"),
            ("a relative delta_min is a fraction of the CONTROL median, e.g. 0.10 for 10%", "DELTA_MIN_RELATIVE_RANGE"),
            ("unknown scorer plugin: x", "SCORER_PLUGIN_UNKNOWN"),
            ("cannot mark T accepted: cited run r is neither a run of this theory nor a control (arm a, theory b)", "STATUS_CITED_RUN_FOREIGN"),
            ("cannot mark T accepted: cited run r has status 'invalid', not ok", "STATUS_CITED_RUN_NOT_OK"),
            ("cannot mark T accepted: needs a scored treatment run and a scored control in the same cell", "STATUS_NEEDS_SCORED_CELL"),
            ("cannot accept T: no benchmark cell beats its control baseline", "STATUS_NO_WINNING_CELL"),
            ("a new theory starts at status 'testing', not 'accepted'; create it", "THEORY_STATUS_INITIAL"),
            ("status 'x' is not one of testing, accepted", "THEORY_STATUS_INVALID"),
            ("run status 'x' is not one of running, ok (failed counts as invalid)", "RUN_STATUS_INVALID"),
            ("changing status to 'accepted' requires status_log {author, run_ids, body}", "STATUS_LOG_REQUIRED"),
            ("status_log.run_ids must cite the runs the status rests on", "STATUS_LOG_RUN_IDS_REQUIRED"),
            ("status_log cites unknown run_id: r", "STATUS_LOG_RUN_UNKNOWN"),
            ("evidence_path must not be empty", "EVIDENCE_PATH_EMPTY"),
            ("give run_ids or a wave (refusing to invalidate every run)", "INVALIDATE_SCOPE_REQUIRED"),
            ("invalidation cause must be instrument_defect, infra_failure, leak or protocol_violation", "INVALID_CAUSE"),
            ("instrument_defect requires analysis_ref", "ANALYSIS_REF_REQUIRED"),
            ("reason is required", "FIELD_REQUIRED"),
            ("ungated evidence:", "STATUS_UNGATED"),
            ("gate scope", "GATE_SCOPE_INVALID"),
            ("gate kind", "GATE_KIND_INVALID"),
            ("list_runs: unknown field(s) x; fields is all, compact, or a comma-separated list of: run_id", "RUNS_QUERY_INVALID"),
            ("list_runs: order must be asc or desc, not 'up'", "RUNS_QUERY_INVALID"),
            ("something unforeseen", "REFUSED"),
        ];
        for (msg, code) in samples {
            assert_eq!(classify(msg).0, code, "{msg}");
            assert!(CODES.iter().any(|(c, _)| *c == code), "{code} missing from CODES");
        }
        assert_eq!(classify("reason is required").1, json!({"field": "reason"}));
    }

    #[test]
    fn typed_refusals_are_listed_and_pass_through_lift_as_200_results() {
        for code in TYPED_CODES {
            assert!(CODES.iter().any(|(c, _)| c == code), "{code} missing from CODES");
            let v = crate::models::refused(code, "why", json!({"owner": "duane"}));
            assert_eq!(lift(Ok(v.clone())).unwrap(), v);
            assert_eq!(v, json!({"ok": false, "applied": false, "code": code, "reason": "why", "details": {"owner": "duane"}}));
        }
    }

    #[test]
    fn multi_user_required_fields_name_their_field() {
        for (msg, field) in [
            ("github_repo is required", "github_repo"),
            ("unit is required", "unit"),
            ("question_id is required", "question_id"),
            ("code_ref {repo, commit} is required: it is the scorer plugin that computes the score", "code_ref"),
            ("code_ref {repo, commit} is required: it is the code the benchmark's runs are measured with", "code_ref"),
            ("code_ref {repo, commit} is required: it is what the benchmark owner inspects or reruns before certifying", "code_ref"),
        ] {
            assert_eq!(classify(msg), ("FIELD_REQUIRED", json!({"field": field})), "{msg}");
        }
    }

    #[test]
    fn refusal_shape() {
        let v = refusal("arm is required");
        assert_eq!(v, json!({"ok": false, "applied": false, "code": "FIELD_REQUIRED", "reason": "arm is required", "details": {"field": "arm"}}));
    }

    #[test]
    fn lift_separates_refusals_from_faults() {
        assert!(lift(Err(LedgerError::BadRequest("reason is required".into()))).unwrap()["ok"] == false);
        assert!(lift(Err(LedgerError::NotFound("x".into()))).is_err());
        assert!(lift(Err(LedgerError::Conflict("x".into()))).is_err());
        assert!(lift(Err(LedgerError::BadRequest("json error: bad".into()))).is_err());
    }

    #[test]
    fn class_scorer_mismatch_includes_allowed_scorers_and_hint() {
        for (class, allowed) in crate::service::MEASUREMENT_CLASSES {
            let err = crate::service::check_class_fit(class, "overall_pass_rate").unwrap_err();
            let msg = err.to_string();
            let (code, details) = classify(&msg);
            assert_eq!(code, "class_scorer_mismatch");
            assert_eq!(details["measurement_class"], json!(class));
            assert_eq!(details["official_scorer"], json!("overall_pass_rate"));
            assert_eq!(details["allowed"], json!(allowed));
            let hint = details["hint"].as_str().expect("hint must be a string");
            for s in *allowed {
                assert!(hint.contains(s), "hint for {class} must list allowed scorer {s}: {hint}");
            }
            assert!(hint.contains("not a valid official_scorer for any measurement_class"), "{hint}");
        }
        // A scorer valid in another class mentions the valid class(es) in the hint.
        let err = crate::service::check_class_fit("binary_battery", "lit_discovery_eval").unwrap_err();
        let (code, details) = classify(&err.to_string());
        assert_eq!(code, "class_scorer_mismatch");
        assert_eq!(details["allowed"], json!(["jeffreys_net_bits"]));
        let hint = details["hint"].as_str().unwrap();
        assert!(hint.contains("jeffreys_net_bits") && hint.contains("continuous") && hint.contains("judge_rubric"), "{hint}");
    }
}
