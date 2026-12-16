//! The ledger's pooled logit lift (src/pooled_lift.rs) is the Questions view's, number for number.
//! tests/fixtures/pooled_lift_expected.json is the viewer's own JavaScript (ui/app.js at ab13513354ac, before the ledger
//! took the pooling over) run on tests/fixtures/pooled_lift_questions.json by tests/pooled_lift_expected.cjs; this test
//! runs the ledger's Rust pooling on the same fixture and compares every figure, the verdicts, the study order and the lead order.
use std::path::PathBuf;

use emcp_ledger::pooled_lift::{BenchInput, pool_question};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))).unwrap()
}

/// Equal to the last bits that libm may round differently (Math.log and f64::ln are not both guaranteed correctly
/// rounded); in practice the figures come out identical.
fn close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
}

fn num_eq(got: &Value, want: &Value, what: &str) {
    match (got.as_f64(), want.as_f64()) {
        (Some(g), Some(w)) => assert!(close(g, w), "{what}: ledger {g} vs viewer {w}"),
        _ => assert_eq!(got.is_null(), want.is_null(), "{what}: ledger {got} vs viewer {want}"),
    }
}

fn inputs(q: &Value) -> (Vec<BenchInput>, Vec<String>) {
    let models: Vec<String> = q["models"].as_array().unwrap().iter().map(|m| m.as_str().unwrap().to_string()).collect();
    let benches = q["benchmarks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| BenchInput {
            benchmark_id: b["benchmark_id"].as_str().unwrap().to_string(),
            is_log_gap: b["is_log_gap"].as_bool().unwrap(),
            active: b["active"].as_bool().unwrap(),
            rankings: models
                .iter()
                .filter_map(|m| b["rankings"].get(m).map(|r| (m.clone(), (!r.is_null()).then(|| r.clone()))))
                .collect(),
        })
        .collect();
    let theories = q["theory_ids"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect();
    (benches, theories)
}

#[test]
fn the_ledger_pools_the_fixture_questions_exactly_as_the_viewer_did() {
    let questions = fixture("pooled_lift_questions.json");
    let expected = fixture("pooled_lift_expected.json");
    let (mut identical, mut compared) = (0usize, 0usize);
    for (q, want) in questions["questions"].as_array().unwrap().iter().zip(expected["questions"].as_array().unwrap()) {
        let qid = q["question_id"].as_str().unwrap();
        assert_eq!(want["question_id"], qid, "the expected file follows the fixture");
        let (benches, theory_ids) = inputs(q);
        let got = pool_question(&benches, &theory_ids);

        let order: Vec<&Value> = got["benchmark_order"].as_array().unwrap().iter().map(|b| &b["benchmark_id"]).collect();
        let want_order: Vec<&Value> = want["benchmark_order"].as_array().unwrap().iter().collect();
        assert_eq!(order, want_order, "{qid}: benchmark order (hardest first)");
        assert_eq!(got["lead"], want["lead"], "{qid}: the lead");
        let ids = |v: &Value| v["theories"].as_array().unwrap().iter().map(|t| t["theory_id"].clone()).collect::<Vec<_>>();
        assert_eq!(ids(&got), ids(want), "{qid}: the lead order");

        for (g, w) in got["theories"].as_array().unwrap().iter().zip(want["theories"].as_array().unwrap()) {
            let tid = format!("{qid}/{}", w["theory_id"].as_str().unwrap());
            let mut cmp = |a: &Value, b: &Value, what: &str| {
                num_eq(a, b, &format!("{tid} {what}"));
                if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
                    compared += 1;
                    identical += usize::from(x.to_bits() == y.to_bits());                }
            };
            let partial_powered = g["has_powered_study"] == true && g["coverage"]["full"] == false;
            let want_sort = if partial_powered {
                serde_json::json!(w["sort_score"].as_f64().unwrap() - 250.0)
            } else {
                w["sort_score"].clone()
            };
            cmp(&g["sort_score"], &want_sort, "sort score");
            cmp(&g["treatment_min"], &w["treatment_min"], "treatment min");
            cmp(&g["treatment_max"], &w["treatment_max"], "treatment max");
            cmp(&g["treatment_mid"], &w["treatment_mid"], "treatment mid");
            assert_eq!(g["has_powered_study"], w["has_powered_study"], "{tid}");
            let (gp, wp) = (&g["pooled"], &w["pooled"]);
            assert_eq!(gp.is_null(), wp.is_null(), "{tid}: pooled {gp} vs {wp}");
            if !wp.is_null() {
                assert_eq!(gp["k"], wp["k"], "{tid}: k");
                let want_verdict = if partial_powered { serde_json::json!("NEEDS_RUNS") } else { wp["verdict"].clone() };
                assert_eq!(gp["verdict"], want_verdict, "{tid}: verdict");
                for f in ["delta", "se", "tau2", "i2_pct"] {
                    cmp(&gp[f], &wp[f], f);
                }
                cmp(&gp["ci90"][0], &wp["ci90"][0], "ci90 lo");
                cmp(&gp["ci90"][1], &wp["ci90"][1], "ci90 hi");
            }
            let (gs, ws) = (g["studies"].as_array().unwrap(), w["studies"].as_array().unwrap());
            assert_eq!(gs.len(), ws.len(), "{tid}: studies");
            for (j, (s, e)) in gs.iter().zip(ws).enumerate() {
                let key = format!("{}::{}", s["benchmark_id"].as_str().unwrap(), s["model"].as_str().unwrap());
                assert_eq!(key, e["study"].as_str().unwrap(), "{tid}: study {j} order");
                assert_eq!(s["n"], e["n"], "{tid} {key}: n");
                cmp(&s["delta"], &e["delta"], &format!("{key} delta"));
                cmp(&s["variance"], &e["variance"], &format!("{key} variance"));
                cmp(&s["weight_pct"], &wp["weights_pct"][j], &format!("{key} weight"));
            }
        }
    }
    assert!(compared > 60, "the fixture exercises the figures ({compared} compared)");
    eprintln!("{identical} of {compared} figures bit-identical to the viewer's");
}

/// The viewer renders the ledger's figures and order and pools nothing itself (tests/pooled_lift_view.cjs).
#[test]
fn the_questions_view_renders_the_ledgers_pooled_lift() {
    let output = std::process::Command::new("node")
        .arg("tests/pooled_lift_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run the viewer fixture");
    assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}

#[test]
fn a_question_with_no_study_has_no_lead() {
    let benches = vec![BenchInput { benchmark_id: "bm".into(), is_log_gap: false, active: true, rankings: vec![] }];
    let out = pool_question(&benches, &["TH-1".to_string(), "TH-2".to_string()]);
    assert!(out["lead"].is_null(), "{out}");
    assert!(out["theories"].as_array().unwrap().iter().all(|t| t["pooled"].is_null() && t["sort_score"] == -999.0), "{out}");
    let ids: Vec<&str> = out["theories"].as_array().unwrap().iter().map(|t| t["theory_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["TH-1", "TH-2"], "ties keep the question's theory order");
}
