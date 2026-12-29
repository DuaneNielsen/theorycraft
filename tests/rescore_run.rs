//! In-place run rescoring (`rescore_run`, DuaneNielsen/theorycraft#3):
//! - records a rescore on the SAME run row without duplicating it,
//! - preserves every prior score, status, benchmark_rev and outcome count in `rescore_history`,
//! - updates leaderboard / score_runs / check_theory_confidence to read the current score,
//! - supports rescoring invalid runs (keeping them invalid by default, or restoring with `restore_valid: true`)
//!   and aligning retired-version runs onto `current_version` with `align_benchmark_rev: true`,
//! - enforces ownership (`not_owner` for signed-in non-owners) and input validation.

use std::path::PathBuf;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::models::*;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde_json::json;

fn scorers_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers")
}

fn pool_outcomes(passed: usize, total: usize) -> Vec<OutcomeRecord> {
    (0..total)
        .map(|i| OutcomeRecord {
            item_id: format!("T-{i:04}"),
            split: "eval".into(),
            category: "yield".into(),
            status: if i < passed { "passed".into() } else { "failed".into() },
            numeric_value: None,
            weight: None,
            duration_ms: None,
            error: None,
            output: None,
        })
        .collect()
}

fn setup_service() -> (tempfile::TempDir, LedgerService) {
    let dir = tempfile::tempdir().unwrap();
    let db = LedgerDb::open(dir.path().join("ledger.sqlite")).unwrap();
    let svc = LedgerService::new(db.into(), ScorerEngine::new(scorers_dir()).into());
    (dir, svc)
}

async fn seed_yield_benchmark(svc: &LedgerService, owner: Option<&str>) {
    svc.create_benchmark_as(
        CreateBenchmarkReq {
            items: None,
            benchmark_id: "theory-yield-test".into(),
            bench_type: "literature_discovery".into(),
            version: "pool-v2".into(),
            status: "active".into(),
            reason: "initial pool".into(),
            description: "pooled theory yield".into(),
            official_scorer: "theories_extracted".into(),
            official_scorer_direction: "higher".into(),
            official_scorer_unit: "theories".into(),
            official_scorer_description: "distinct pool theories yielded".into(),
            delta_min: Some(0.2),
            delta_min_mode: Some("relative".into()),
            delta_min_note: None,
            measurement_class: Some("continuous".into()),
            control_type: Some("stochastic".into()),
            code_ref: None,
            github_repo: None,
        },
        None,
    )
    .await
    .unwrap();
    if let Some(who) = owner {
        svc.db
            .db()
            .execute(
                "UPDATE benchmarks SET owner = ? WHERE benchmark_id = 'theory-yield-test'",
                &[emcp::db::Value::from(who)],
            )
            .unwrap();
    }
    svc.register_scorer(
        "theory-yield-test",
        RegisterScorerReq {
            scorer_id: "theories_extracted".into(),
            direction: "higher".into(),
            unit: "theories".into(),
            description: "distinct pool theories yielded".into(),
            plugin_path: None,
            code_ref: None,
        },
    )
    .await
    .unwrap();
    svc.create_question_as(
        CreateQuestionReq {
            question_id: "Q4".into(),
            title: "Theory yield".into(),
            question: "Which method extracts more testable theories?".into(),
            status: "open".into(),
            benchmark_ids: vec!["theory-yield-test".into()],
            theory_ids: vec![],
            overwrite: false,
        },
        owner,
    )
    .unwrap();
    svc.create_theory_as(
        CreateTheoryReq {
            owner_question_id: Some("Q4".into()),
            tool_mediated: None,
            theory_id: "TH-111".into(),
            name: "Snowball".into(),
            hypothesis: "Snowballing yields more theories".into(),
            status: Some("testing".into()),
            reference_url: String::new(),
            reference_citation: String::new(),
            relevant_benchmarks: vec![],
            overwrite: false,
            status_log: None,
            scope: None,
        },
        owner,
    )
    .await
    .unwrap();
    svc.set_question_links_as(
        "Q4",
        SetQuestionLinksReq {
            benchmark_ids: Some(vec!["theory-yield-test".into()]),
            theory_ids: Some(vec!["TH-111".into()]),
        },
        owner,
    )
    .unwrap();
}

async fn record_yield_run(
    svc: &LedgerService,
    run_id: &str,
    arm: &str,
    theory_id: Option<&str>,
    passed: usize,
    total: usize,
) {
    svc.record_run(RecordRunReq {
        run_id: run_id.into(),
        benchmark_id: "theory-yield-test".into(),
        benchmark_rev: None,
        arm: arm.into(),
        theory_id: theory_id.map(str::to_string),
        model: "claude-sonnet-5-5".into(),
        wave: Some("w1".into()),
        status: "ok".into(),
        failure_reason: None,
        failure_category: None,
        cause: None,
        analysis_ref: None,
        timed_out: false,
        tokens: 1000,
        agent_time_s: 10.0,
        paired_control_run_id: None,
        evidence_path: None,
        tags: json!({"question": "Q4", "stage": "scored"}),
        question: None,
        outcomes: pool_outcomes(passed, total),
        overwrite: false,
        code_ref: None,
    })
    .unwrap();
}

#[tokio::test]
async fn rescore_updates_same_row_preserves_history_and_updates_leaderboard() {
    let (_dir, svc) = setup_service();
    seed_yield_benchmark(&svc, None).await;

    // Two controls and two treatments on pool-v2 (size 10).
    record_yield_run(&svc, "ctrl-1", "CONTROL", None, 2, 10).await;
    record_yield_run(&svc, "ctrl-2", "CONTROL", None, 3, 10).await;
    record_yield_run(&svc, "tr-1", "TH-111", Some("TH-111"), 3, 10).await;
    record_yield_run(&svc, "tr-2", "TH-111", Some("TH-111"), 4, 10).await;

    // First rescore on tr-1: pool grew to 20, tr-1 now yields 12.
    let r1 = svc
        .rescore_run_as(
            "tr-1",
            RescoreRunReq {
                outcomes: pool_outcomes(12, 20),
                scorer_revision: "pool-20".into(),
                reason: "pool grew to 20 theories".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["applied"], true, "{r1}");
    assert_eq!(r1["previous_score"], 3.0, "{r1}");
    assert_eq!(r1["new_score"], 12.0, "{r1}");
    assert_eq!(r1["previous_outcome_count"], 10, "{r1}");
    assert_eq!(r1["new_outcome_count"], 20, "{r1}");
    assert_eq!(r1["scorer_revision"], "pool-20", "{r1}");
    assert_eq!(r1["history_count"], 1, "{r1}");

    // Second rescore on tr-1: pool grew to 25, tr-1 now yields 15.
    let r2 = svc
        .rescore_run_as(
            "tr-1",
            RescoreRunReq {
                outcomes: pool_outcomes(15, 25),
                scorer_revision: "pool-25".into(),
                reason: "pool grew to 25 theories".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(r2["previous_scorer_revision"], "pool-20", "{r2}");
    assert_eq!(r2["previous_score"], 12.0, "{r2}");
    assert_eq!(r2["new_score"], 15.0, "{r2}");
    assert_eq!(r2["history_count"], 2, "{r2}");

    // Still exactly 4 runs total (one row per run, no copies).
    let list = svc.list_runs(&ListRunsReq { benchmark_id: Some("theory-yield-test".into()), fields: Some("all".into()), ..Default::default() }).unwrap();
    assert_eq!(list["total"], 4, "{list}");

    // get_run carries current scorer_revision, current score, and full append-only history.
    let detail = svc.get_run("tr-1").unwrap();
    assert_eq!(detail["scorer_revision"], "pool-25", "{detail}");
    assert_eq!(detail["score"], 15.0, "{detail}");
    let hist = detail["rescore_history"].as_array().unwrap();
    assert_eq!(hist.len(), 2, "{detail}");
    assert_eq!(hist[0]["previous_score"], 3.0);
    assert_eq!(hist[0]["scorer_revision"], "pool-20");
    assert_eq!(hist[1]["previous_scorer_revision"], "pool-20");
    assert_eq!(hist[1]["previous_score"], 12.0);
    assert_eq!(hist[1]["scorer_revision"], "pool-25");

    // score_runs and check_theory_confidence read the updated score (15.0 and 4.0 -> mean 9.5).
    let scored = svc
        .score_runs(
            "theory-yield-test",
            &ScoreRunsReq {
                scorer_id: "theories_extracted".into(),
                model: Some("claude-sonnet-5-5".into()),
                version: None,
                certified_only: Some(false),
            },
        )
        .await
        .unwrap();
    let tr_row = &scored["rankings"][0];
    assert_eq!(tr_row["theory_id"], "TH-111", "{scored}");
    assert_eq!(tr_row["treatment_mean"], 9.5, "{scored}");

    let conf = svc
        .check_theory_confidence("TH-111", Some("claude-sonnet-5-5"), Some("Q4"))
        .await
        .unwrap();
    assert_eq!(conf["details"][0]["treatment_mean"], 9.5, "{conf}");
}

#[tokio::test]
async fn rescore_handles_invalid_and_retired_version_runs_explicitly() {
    let (_dir, svc) = setup_service();
    seed_yield_benchmark(&svc, None).await;

    record_yield_run(&svc, "b1-bad", "TH-111", Some("TH-111"), 2, 10).await;
    record_yield_run(&svc, "old-valid", "TH-111", Some("TH-111"), 3, 10).await;

    // Mark both invalid with an instrument defect.
    svc.invalidate_runs(InvalidateRunsReq {
        run_ids: vec!["b1-bad".into(), "old-valid".into()],
        wave: None,
        benchmark_id: None,
        arm: None,
        theory_id: None,
        status: None,
        reason: "past defect".into(),
        failure_category: None,
        cause: Some("instrument_defect".into()),
        analysis_ref: Some("ref/defect-1".into()),
    })
    .unwrap();

    // Bump benchmark version once (simulating historical pool-v2 -> pool-v3).
    svc.create_benchmark_version(
        "theory-yield-test",
        CreateBenchmarkVersionReq {
            fixes_challenges: None,
            items: None,
            version: "pool-v3".into(),
            reason: "historical bump".into(),
        },
    )
    .unwrap();

    // 1. Default flags keep b1-bad invalid and on pool-v2, while still recording the rescore.
    let kept = svc
        .rescore_run_as(
            "b1-bad",
            RescoreRunReq {
                outcomes: pool_outcomes(6, 15),
                scorer_revision: "pool-v3".into(),
                reason: "rescore for history only".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(kept["status"], "invalid", "{kept}");
    assert_eq!(kept["benchmark_rev"], "pool-v2", "{kept}");
    assert_eq!(kept["new_score"], 6.0, "{kept}");

    // 2. Opt-in restore_valid + align_benchmark_rev restores old-valid onto pool-v3 and counts it again.
    let restored = svc
        .rescore_run_as(
            "old-valid",
            RescoreRunReq {
                outcomes: pool_outcomes(9, 15),
                scorer_revision: "pool-v3".into(),
                reason: "run itself was valid; rescored on current pool".into(),
                restore_valid: true,
                align_benchmark_rev: true,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(restored["previous_status"], "invalid", "{restored}");
    assert_eq!(restored["status"], "ok", "{restored}");
    assert_eq!(restored["previous_benchmark_rev"], "pool-v2", "{restored}");
    assert_eq!(restored["benchmark_rev"], "pool-v3", "{restored}");
    assert_eq!(restored["new_score"], 9.0, "{restored}");

    let detail = svc.get_run("old-valid").unwrap();
    assert_eq!(detail["status"], "ok");
    assert_eq!(detail["benchmark_rev"], "pool-v3");
    assert!(detail["failure_reason"].is_null(), "{detail}");
    assert!(detail["cause"].is_null(), "{detail}");
    assert_eq!(detail["rescore_history"][0]["previous_status"], "invalid");
    assert_eq!(detail["rescore_history"][0]["previous_cause"], "instrument_defect");
    assert_eq!(detail["rescore_history"][0]["previous_failure_reason"], "past defect");
    assert_eq!(detail["rescore_history"][0]["previous_benchmark_rev"], "pool-v2");
}

#[tokio::test]
async fn rescore_enforces_ownership_and_validation() {
    let (_dir, svc) = setup_service();
    seed_yield_benchmark(&svc, Some("alice")).await;
    record_yield_run(&svc, "r1", "CONTROL", None, 4, 10).await;

    // Signed-in non-owner gets not_owner refusal.
    let denied = svc
        .rescore_run_as(
            "r1",
            RescoreRunReq {
                outcomes: pool_outcomes(5, 10),
                scorer_revision: "pool-v4".into(),
                reason: "unauthorized".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            Some("bob"),
        )
        .await
        .unwrap();
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["code"], "not_owner", "{denied}");

    // Owner succeeds.
    let ok = svc
        .rescore_run_as(
            "r1",
            RescoreRunReq {
                outcomes: pool_outcomes(5, 10),
                scorer_revision: "pool-v4".into(),
                reason: "owner rescore".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            Some("alice"),
        )
        .await
        .unwrap();
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["rescored_by"], "alice", "{ok}");

    // Empty outcomes, blank scorer_revision, blank reason are rejected.
    let err = svc
        .rescore_run_as(
            "r1",
            RescoreRunReq {
                outcomes: vec![],
                scorer_revision: "pool-v4".into(),
                reason: "empty".into(),
                restore_valid: false,
                align_benchmark_rev: false,
            },
            Some("alice"),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("outcomes"), "{err}");
}
