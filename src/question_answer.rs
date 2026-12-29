//! `question_answer`: what is the current answer to a research question, and what evidence backs it.
//! One read that composes the ledger's own functions, none of the statistics are recomputed here: `list_questions`
//! (the question), `question_pooled_lift` (the Questions view's pooled logit lift and lead order), `rule_advice` (each
//! theory's gated Hedges g verdict, cells, gating), `benchmark_controls` (the control baseline) and `list_scorers` (how
//! each benchmark is scored) and `compare_benchmarks` (how hard and how sensitive each of its benchmarks is, ranked among
//! the question's benchmarks). This module only orders, selects and annotates.
//!
//! The lead and its `lift` are the Questions view's: the same service function feeds both, so an answer and
//! the viewer agree on which theory leads and by how much. `pooled` beside it is the gated DerSimonian-Laird pooling
//! over Hedges g (`rule_advice.pooled`), the evidence the theory rule judges. Only when no theory has a pooled lift (no
//! active log_gap_score benchmark with runs) is the lead taken from the Hedges g ranking instead (`lead_basis`).
use serde_json::{json, Value};

use crate::models::{LedgerError, LedgerResult};
use crate::service::LedgerService;

/// A pooled confidence interval wider than this (Hedges g) is called wide.
const WIDE_CI_G: f64 = 1.0;
/// Validity flags quoted in the caveat (theory_rule_advice has them all).
const MAX_FLAGS: usize = 6;
/// Runner-up theories listed per question.
const RUNNERS_UP: usize = 3;

/// Sort key of a theory's pooled result: ACCEPT above INCONCLUSIVE above nothing pooled above REJECT, then the lower
/// bound of the pooled excess over delta_min, then pooled g.
fn rank_key(advice: &Value) -> (i32, f64, f64) {
    // A theory with cells but no pooled verdict (every cell ungated) still ranks, below any pooled one, by its best delta.
    let best_delta = advice["cells"].as_array().into_iter().flatten().filter_map(|c| c["delta_signed"].as_f64()).fold(f64::NEG_INFINITY, f64::max);
    let p = &advice["pooled"];
    // A retired theory is out of the rule: it never outranks a live one.
    let retired = advice["current_status"] == "retired";
    let tier = match p["verdict"].as_str() {
        _ if retired => -1,
        Some("ACCEPT") => 3,
        Some("INCONCLUSIVE") => 2,
        None => 1,
        _ => 0,
    };
    let lo = p["excess_ci90"][0].as_f64().unwrap_or(f64::NEG_INFINITY);
    (tier, lo, p["g"].as_f64().unwrap_or(best_delta))
}

/// The baseline of each model that has controls (get_controls_summary has the raw values, the full profile and the
/// models with none).
fn control_view(controls: &Value) -> Vec<Value> {
    controls["models"].as_array().into_iter().flatten().filter(|m| m["n_ok"].as_u64().unwrap_or(0) > 0).map(|m| json!({
        "model": m["model"], "n": m["n_ok"], "mean": m["mean"], "median": m["median"], "sd": m["sd"], "cv_pct": m["cv_pct"],
        "min": m["min"], "max": m["max"], "variance_band": m["variance_band"], "control_type": m["control_type"],
    })).collect()
}

fn cell_view(c: &Value) -> Value {
    let ungated = c["verdict"] == "ungated";
    json!({
        "benchmark_id": c["benchmark_id"],
        "model_family": c["model_family"],
        "models": c["models"],
        "gated": !ungated,
        "verdict": c["verdict"],
        "n_control": c["n_control"],
        "n_treatment": c["n_treatment"],
        "n_control_ungated": c["n_control_ungated"],
        "n_treatment_ungated": c["n_treatment_ungated"],
        "powered": c["powered"],
        "delta_signed": c["delta_signed"],
        "ci90": c["ci90"],
        "hedges_g": c["hedges_g"],
        "ungated_reason": c["ungated_reason"],
        "needed_gates": c["needed_gates"],
    })
}

fn theory_view(rec: &crate::models::TheoryRecord, advice: &Value, lift: Option<&Value>) -> Value {
    json!({
        "theory_id": rec.theory_id,
        "title": rec.name,
        "hypothesis": rec.hypothesis,
        "status": rec.status,
        "reference_url": (!rec.reference_url.is_empty()).then(|| rec.reference_url.clone()),
        "reference_citation": (!rec.reference_citation.is_empty()).then(|| rec.reference_citation.clone()),
        "implied_status": advice["implied_status"],
        "lift": lift.map(|l| l["pooled"].clone()),
        "lift_rank": lift.map(|l| l["rank"].clone()),
        "pooled": advice["pooled"],
        "cell_count": advice["cells"].as_array().map_or(0, Vec::len),
    })
}

/// The honest limits of the lead's evidence.
fn caveats(lead: Option<&Value>, runners: usize, theories: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut add = |code: &str, detail: String| out.push(json!({"code": code, "detail": detail}));
    if theories == 0 {
        add("no_theories", "no theory is attached to this question".into());
    }
    let Some(adv) = lead else {
        if theories > 0 {
            add("needs_runs", "no theory has a scored treatment and control cell yet: there is no answer".into());
        }
        return out;
    };
    let pooled = &adv["pooled"];
    let cells = adv["cells"].as_array().cloned().unwrap_or_default();
    if pooled["verdict"].is_null() {
        add("needs_runs", "the lead has no pooled verdict: none of its cells is gated and powered enough to pool".into());
    } else {
        let k = pooled["studies"].as_u64().unwrap_or(0);
        if k <= 1 {
            add("single_study", format!("the pooled result rests on {k} study (benchmark x model cell)"));
        }
        if let (Some(lo), Some(hi)) = (pooled["g_ci90"][0].as_f64(), pooled["g_ci90"][1].as_f64()) {
            if lo <= 0.0 && hi >= 0.0 {
                add("ci_includes_zero", format!("pooled g CI90 [{lo}, {hi}] includes 0: the effect is not established"));
            }
            if hi - lo > WIDE_CI_G {
                add("wide_ci", format!("pooled g CI90 [{lo}, {hi}] is wider than {WIDE_CI_G}"));
            }
        }
        if pooled["verdict"] != "ACCEPT" {
            add("not_accepted", format!("pooled verdict is {}, not ACCEPT: do not report the lead as the answer", pooled["verdict"]));
        }
    }
    let ungated: Vec<String> = cells
        .iter()
        .filter(|c| c["verdict"] == "ungated")
        .map(|c| format!("{}/{}: {}", c["benchmark_id"].as_str().unwrap_or("?"), c["model_family"].as_str().unwrap_or("?"), c["ungated_reason"].as_str().unwrap_or("no gate")))
        .collect();
    if !ungated.is_empty() {
        add("ungated_cells", format!("{} cell(s) have no covering passed gate and are not counted: {}", ungated.len(), ungated.join("; ")));
    }
    let under = cells.iter().filter(|c| c["verdict"] != "ungated" && c["powered"] == false).count();
    if under > 0 {
        add("underpowered_cells", format!("{under} cell(s) are underpowered (fewer than 6 runs in the smaller arm)"));
    }
    if cells.iter().any(|c| c["n_control"].as_u64() == Some(0)) {
        add("missing_control", "a cell has no control runs".into());
    }
    if runners == 0 && theories > 0 {
        add("no_competitor", "the lead is the only theory with evidence: there is nothing to compare it with".into());
    }
    let mut flags: Vec<&str> = adv["flags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    flags.dedup();
    if !flags.is_empty() {
        let shown: Vec<&str> = flags.iter().take(MAX_FLAGS).copied().collect();
        let more = flags.len() - shown.len();
        add("validity_flags", format!("{} flag(s) from theory_rule_advice: {}{}", flags.len(), shown.join("; "), if more > 0 { format!(" (+{more} more)") } else { String::new() }));
    }
    out
}

impl LedgerService {
    /// The answer to one question, or to every open question, with its evidence and caveats. See the module doc.
    pub async fn question_answer(&self, question_id: Option<&str>) -> LedgerResult<Value> {
        let all = self.list_questions(None)?;
        let all = all["questions"].as_array().cloned().unwrap_or_default();
        let wanted: Vec<Value> = match question_id.map(str::trim).filter(|q| !q.is_empty()) {
            Some(q) => {
                let q = crate::db::normalize_id_case(q, "Q");
                let found: Vec<Value> = all.into_iter().filter(|r| r["question_id"] == q.as_str()).collect();
                if found.is_empty() {
                    return Err(LedgerError::NotFound(format!("unknown question: {q}")));
                }
                found
            }
            None => all.into_iter().filter(|r| r["status"] == "open").collect(),
        };
        let scorers = self.list_scorers().await?;
        let mut answers = Vec::with_capacity(wanted.len());
        for q in &wanted {
            answers.push(self.one_question_answer(q, &scorers).await?);
        }
        let mut out = json!({
            "scope": if question_id.is_some() { "one question" } else { "every open question" },
            "how_to_report": "State the lead only as far as pooled.verdict supports it. Quote the evidence (cells, n, CI) and list every caveat; never present a lead whose verdict is not ACCEPT, or that has caveats, as settled.",
            "answers": answers,
        });
        if question_id.is_some() {
            if let Some(first) = out["answers"].as_array().and_then(|a| a.first()).cloned() {
                for key in ["question_id", "title", "owner", "repo_url", "contributors", "supporting_evidence", "notable_results"] {
                    if let Some(val) = first.get(key) {
                        out[key] = val.clone();
                    }
                }
            }
        }
        Ok(out)
    }

    async fn one_question_answer(&self, q: &Value, scorers: &Value) -> LedgerResult<Value> {
        let qid = q["question_id"].as_str().unwrap_or_default().to_string();
        let theory_ids = self.db.ranked_theories(&qid)?;
        let lift = self.question_pooled_lift(&qid, false).await?;
        let lift_of = |tid: &str| lift["theories"].as_array().and_then(|a| a.iter().find(|t| t["theory_id"] == tid));
        let mut ranked: Vec<(Value, Value)> = Vec::new();
        for tid in &theory_ids {
            let Some(rec) = self.db.get_theory(tid)? else { continue };
            let advice = self.rule_advice(tid).await?;
            ranked.push((theory_view(&rec, &advice, lift_of(tid)), advice));
        }
        ranked.sort_by(|a, b| {
            let (x, y) = (rank_key(&a.1), rank_key(&b.1));
            y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0["theory_id"].as_str().cmp(&b.0["theory_id"].as_str()))
        });
        let lead_basis = if lift["lead"].is_string() {
            // The Questions view's order (stable: a theory the view does not list keeps its Hedges g place at the end).
            ranked.sort_by_key(|p| p.0["lift_rank"].as_u64().unwrap_or(u64::MAX));
            "pooled_logit_lift"
        } else {
            "gated_hedges_g"
        };
        // A theory with no scored treatment cell has no evidence: it is never the lead.
        let has_evidence = |p: &(Value, Value)| {
            !p.0["lift"].is_null()
                || p.1["cells"].as_array().is_some_and(|c| c.iter().any(|c| c["n_treatment"].as_u64().unwrap_or(0) + c["n_treatment_ungated"].as_u64().unwrap_or(0) > 0))
        };
        let lead = ranked.first().filter(|p| has_evidence(p));
        let runners: Vec<Value> = ranked.iter().skip(usize::from(lead.is_some())).take(RUNNERS_UP).map(|p| p.0.clone()).collect();

        let mut benchmarks = Vec::new();
        let mut baseline = Vec::new();
        // Difficulty and sensitivity of the question's benchmarks, ranked among themselves (compare_benchmarks).
        let bids: Vec<String> = q["benchmark_ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        let cmp = self.compare_benchmarks_of(Some(&bids), None).await?;
        let open = self.db.open_challenges()?;
        for bid in q["benchmark_ids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let b = self.get_benchmark(bid)?;
            let sid = b["official_scorer"].as_str().unwrap_or_default();
            let sc = scorers["scorers"].as_array().and_then(|a| a.iter().find(|s| s["scorer_id"] == sid));
            benchmarks.push(json!({
                "benchmark_id": bid,
                "status": b["status"],
                "open_challenges": open.get(bid).copied().unwrap_or(0),
                "scorer_id": sid,
                "scorer_description": sc.map(|s| s["description"].clone()),
                "direction": sc.map(|s| s["direction"].clone()),
                "unit": sc.map(|s| s["unit"].clone()),
                "how_scored": "list_scorers gives the full explanation of the scorer",
                "comparison": crate::compare_benchmarks::benchmark_view(&cmp, bid),
            }));
            baseline.push(json!({"benchmark_id": bid, "by_model": control_view(&self.benchmark_controls(bid, None, None, None, false).await?)}));
        }
        let evidence = lead.map(|(_, adv)| {
            let cells: Vec<Value> = adv["cells"].as_array().into_iter().flatten().map(cell_view).collect();
            let won: Vec<Value> = cells.iter().filter(|c| c["gated"] == true && c["verdict"] == "ACCEPT").cloned().collect();
            json!({
                "pooled": adv["pooled"],
                "reasons": adv["reasons"],
                "cells": cells,
                "cells_won": won,
                "gated_cells": cells.iter().filter(|c| c["gated"] == true).count(),
                "ungated_cells": cells.iter().filter(|c| c["gated"] == false).count(),
            })
        });
        let mut c = caveats(lead.map(|p| &p.1), runners.len(), theory_ids.len());
        match (lead_basis, lead) {
            ("pooled_logit_lift", Some((view, _))) => {
                let l = &view["lift"];
                if l["verdict"] != "SIGNIFICANT_GAIN" {
                    c.push(json!({"code": "lift_not_significant", "detail": format!(
                        "the lead's pooled logit lift is {} (CI90 [{}, {}], {} stud(ies)): not a significant gain over CONTROL",
                        l["verdict"].as_str().unwrap_or("?"), l["ci90"][0], l["ci90"][1], l["k"])}));
                }
            }
            ("gated_hedges_g", Some(_)) => c.push(json!({"code": "no_pooled_lift", "detail":
                "no theory has a pooled logit lift (no active log_gap_score benchmark with runs): the lead is ranked by the gated Hedges g instead, and the Questions view shows no lead"})),
            _ => {}
        }
        for (view, adv) in &ranked {
            let n = adv["no_interleaved_control"].as_array().map_or(0, Vec::len);
            if n > 0 {
                c.push(json!({"code": "no_interleaved_control", "detail": format!(
                    "{}: {n} cell(s) have treatment runs whose control is not interleaved (pair them with paired_control_run_id or put both in one wave); they are not counted",
                    view["theory_id"].as_str().unwrap_or("?"))}));
            }
        }
        let all_caveats = c;
        let q_owner = q["owner"].as_str();
        let repo_url = self.question_repo_url(&qid)?;
        let (supporting_evidence, contributors, notable_results) =
            self.question_collab_summary(&qid, q_owner, &bids).await?;
        Ok(json!({
            "question_id": qid,
            "title": q["title"],
            "question": q["question"],
            "owner": q["owner"],
            "status": q["status"],
            "repo_url": repo_url,
            "contributors": contributors,
            "supporting_evidence": supporting_evidence,
            "notable_results": notable_results,
            "lead": lead.map(|p| p.0.clone()),
            "lead_basis": lead_basis,
            "pooled_lift": lift,
            "runners_up": runners,
            "theories_considered": theory_ids.len(),
            "evidence_for_lead": evidence,
            "control_baseline": baseline,
            "benchmarks": benchmarks,
            "benchmark_comparison": {
                "scope": "this question's benchmarks, ranked among themselves (compare_benchmarks ranks every benchmark)",
                "hardest_benchmark": cmp["hardest_benchmark"],
                "most_sensitive_benchmark": cmp["most_sensitive_benchmark"],
                "definitions": cmp["definitions"],
            },
            "caveats": all_caveats,
        }))
    }
}
