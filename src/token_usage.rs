//! Read-only Token Usage analytics computed from the run ledger's token fields.
//!
//! Exposed at `GET /api/v1/token-usage` and MCP tool `get_token_usage`.
//! Views:
//! 1. Totals per question (with decided vs inconclusive theory spend)
//! 2. Per theory, ranked by tokens, with runs and tokens per run
//! 3. Per benchmark, with tokens per run and control noise (SD, CV%, variance band)
//! 4. Per model / pool (Hydrogen, Neon, Sonnet, Opus, Codex, Other)
//! 5. Over time (per UTC day and per wave)
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::models::LedgerResult;
use crate::service::LedgerService;

#[derive(Debug, Default, Clone, Deserialize)]
pub struct TokenUsageQuery {
    pub question: Option<String>,
    pub benchmark: Option<String>,
    pub model: Option<String>,
    pub pool: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub include_invalid: Option<bool>,
}

/// Map a model identifier to its capacity pool.
pub fn model_pool(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m.contains("hydrogen") {
        "Hydrogen"
    } else if m.contains("neon") {
        "Neon"
    } else if m.contains("sonnet") {
        "Sonnet"
    } else if m.contains("opus") {
        "Opus"
    } else if m.contains("codex") || m.contains("gpt-") {
        "Codex"
    } else {
        "Other"
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn tokens_per_run(total_tokens: i64, runs_with_tokens: usize) -> Option<f64> {
    if runs_with_tokens == 0 {
        None
    } else {
        Some(round1(total_tokens as f64 / runs_with_tokens as f64))
    }
}

fn share_pct(part: i64, whole: i64) -> Option<f64> {
    if whole <= 0 {
        None
    } else {
        Some(round1(100.0 * part as f64 / whole as f64))
    }
}

fn day_of(ts: &str) -> String {
    if ts.len() >= 10 {
        ts[..10].to_string()
    } else {
        "unknown".to_string()
    }
}

#[derive(Default)]
struct BucketAcc {
    total_tokens: i64,
    total_runs: usize,
    runs_with_tokens: usize,
    agent_time_s: f64,
    decided_tokens: i64,
    inconclusive_tokens: i64,
    control_tokens: i64,
}

impl BucketAcc {
    fn add(&mut self, tokens: i64, agent_time_s: f64, kind: &str) {
        let t = tokens.max(0);
        self.total_tokens += t;
        self.total_runs += 1;
        if t > 0 {
            self.runs_with_tokens += 1;
        }
        if agent_time_s.is_finite() && agent_time_s > 0.0 {
            self.agent_time_s += agent_time_s;
        }
        match kind {
            "decided" => self.decided_tokens += t,
            "control" => self.control_tokens += t,
            _ => self.inconclusive_tokens += t,
        }
    }

    fn decided_share_pct(&self) -> Option<f64> {
        share_pct(self.decided_tokens, self.decided_tokens + self.inconclusive_tokens)
    }
}

impl LedgerService {
    pub async fn token_usage(&self, q: &TokenUsageQuery) -> LedgerResult<Value> {
        let include_invalid = q.include_invalid.unwrap_or(false);
        let q_filter = q.question.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let b_filter = q.benchmark.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let m_filter = q.model.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let p_filter = q.pool.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let since_filter = q.since.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let until_filter = q.until.as_deref().map(str::trim).filter(|s| !s.is_empty());

        let all_runs = self.db.list_runs(None, None, None, None, None, None, None)?;
        let theories = self.db.list_theories(None)?;
        let questions = self.db.list_questions(None)?;
        let benchmarks = self.db.list_benchmarks(None, None)?;

        let theory_map: HashMap<String, (&str, &str, Option<&str>)> = theories
            .iter()
            .map(|t| {
                (
                    t.theory_id.clone(),
                    (t.name.as_str(), t.status.as_str(), t.owner_question_id.as_deref()),
                )
            })
            .collect();

        let question_titles: HashMap<String, String> = questions
            .iter()
            .map(|q| (q.question_id.clone(), q.title.clone()))
            .collect();

        let bench_meta: HashMap<String, (&str, &str)> = benchmarks
            .iter()
            .map(|b| (b.benchmark_id.clone(), (b.status.as_str(), b.official_scorer.as_str())))
            .collect();

        // Collect available filter values across all non-invalid runs (or all runs if include_invalid).
        let mut avail_questions = BTreeSet::new();
        let mut avail_benchmarks = BTreeSet::new();
        let mut avail_models = BTreeSet::new();
        let mut avail_pools = BTreeSet::new();

        let mut summary = BucketAcc::default();
        let mut invalid_tokens: i64 = 0;
        let mut invalid_runs: usize = 0;
        let mut by_question: BTreeMap<String, BucketAcc> = BTreeMap::new();
        let mut by_theory: BTreeMap<String, (BucketAcc, BTreeSet<String>)> = BTreeMap::new();
        let mut by_benchmark: BTreeMap<String, BucketAcc> = BTreeMap::new();
        let mut by_pool: BTreeMap<String, (BucketAcc, BTreeSet<String>)> = BTreeMap::new();
        let mut by_model: BTreeMap<String, BucketAcc> = BTreeMap::new();
        let mut by_day: BTreeMap<String, BucketAcc> = BTreeMap::new();
        let mut by_wave: BTreeMap<String, (BucketAcc, String, String)> = BTreeMap::new();

        for r in &all_runs {
            let pool = model_pool(&r.model);
            let run_question = r
                .tags
                .get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    r.theory_id
                        .as_deref()
                        .and_then(|tid| theory_map.get(tid).and_then(|(_, _, oq)| *oq))
                })
                .unwrap_or("untagged");

            let day = day_of(&r.created_at);
            let matches_filters = q_filter.is_none_or(|qf| run_question.eq_ignore_ascii_case(qf))
                && b_filter.is_none_or(|bf| r.benchmark_id == bf)
                && m_filter.is_none_or(|mf| r.model == mf)
                && p_filter.is_none_or(|pf| pool.eq_ignore_ascii_case(pf))
                && since_filter.is_none_or(|sf| day.as_str() >= sf)
                && until_filter.is_none_or(|uf| day.as_str() <= uf);

            if r.status == "invalid" {
                if matches_filters {
                    invalid_tokens += r.tokens.max(0);
                    invalid_runs += 1;
                }
                if !include_invalid {
                    continue;
                }
            }

            avail_questions.insert(run_question.to_string());
            avail_benchmarks.insert(r.benchmark_id.clone());
            avail_models.insert(r.model.clone());
            avail_pools.insert(pool.to_string());

            if !matches_filters {
                continue;
            }

            let is_control = r.theory_id.is_none() || r.arm.eq_ignore_ascii_case("CONTROL");
            let kind = if is_control {
                "control"
            } else {
                let status = r
                    .theory_id
                    .as_deref()
                    .and_then(|tid| theory_map.get(tid).map(|(_, st, _)| *st))
                    .unwrap_or("testing");
                if matches!(status, "accepted" | "rejected") {
                    "decided"
                } else {
                    "inconclusive"
                }
            };

            summary.add(r.tokens, r.agent_time_s, kind);
            by_question.entry(run_question.to_string()).or_default().add(r.tokens, r.agent_time_s, kind);

            if let Some(tid) = r.theory_id.as_deref().filter(|s| !s.is_empty()) {
                let entry = by_theory.entry(tid.to_string()).or_default();
                entry.0.add(r.tokens, r.agent_time_s, kind);
                entry.1.insert(r.benchmark_id.clone());
            }

            by_benchmark.entry(r.benchmark_id.clone()).or_default().add(r.tokens, r.agent_time_s, kind);

            let p_entry = by_pool.entry(pool.to_string()).or_default();
            p_entry.0.add(r.tokens, r.agent_time_s, kind);
            p_entry.1.insert(r.model.clone());

            by_model.entry(r.model.clone()).or_default().add(r.tokens, r.agent_time_s, kind);
            by_day.entry(day.clone()).or_default().add(r.tokens, r.agent_time_s, kind);

            let wave_key = r
                .wave
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("(no wave)")
                .to_string();
            let w_entry = by_wave
                .entry(wave_key)
                .or_insert_with(|| (BucketAcc::default(), day.clone(), day.clone()));
            w_entry.0.add(r.tokens, r.agent_time_s, kind);
            if day < w_entry.1 {
                w_entry.1 = day.clone();
            }
            if day > w_entry.2 {
                w_entry.2 = day;
            }
        }

        // Control noise per benchmark (using benchmark_controls on each benchmark present in the filtered set).
        let mut bench_noise: HashMap<String, (Option<u64>, Option<f64>, Option<f64>, Option<String>)> = HashMap::new();
        for bid in by_benchmark.keys() {
            if let Ok(ctrl) = self.benchmark_controls(bid, m_filter, None, None, false).await {
                // Pick the model with the most control runs (or the filtered model) for summary noise.
                let best = ctrl["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .max_by_key(|m| m["n_ok"].as_u64().unwrap_or(0));
                if let Some(m) = best {
                    let n_ok = m["n_ok"].as_u64();
                    let sd = m["sd"].as_f64().map(round2);
                    let scorer = bench_meta.get(bid).map(|(_, sc)| *sc).unwrap_or("");
                    let cv = if scorer == "jeffreys_net_bits" {
                        None
                    } else {
                        m["cv_pct"].as_f64().filter(|v| v.is_finite() && *v <= 500.0).map(round1)
                    };
                    let band = m["variance_band"].as_str().map(str::to_string);
                    bench_noise.insert(bid.clone(), (n_ok, sd, cv, band));
                }
            }
        }

        let mut question_rows: Vec<Value> = by_question
            .into_iter()
            .map(|(qid, acc)| {
                json!({
                    "question_id": qid,
                    "title": question_titles.get(&qid).cloned().unwrap_or_else(|| qid.clone()),
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "agent_time_s": round1(acc.agent_time_s),
                    "decided_tokens": acc.decided_tokens,
                    "inconclusive_tokens": acc.inconclusive_tokens,
                    "control_tokens": acc.control_tokens,
                    "decided_share_pct": acc.decided_share_pct(),
                    "share_pct": share_pct(acc.total_tokens, summary.total_tokens),
                })
            })
            .collect();
        question_rows.sort_by(|a, b| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()));

        let mut theory_rows: Vec<Value> = by_theory
            .into_iter()
            .map(|(tid, (acc, bset))| {
                let (name, status, owner_q) = theory_map
                    .get(&tid)
                    .copied()
                    .unwrap_or((tid.as_str(), "unknown", None));
                json!({
                    "key": tid,
                    "runs": acc.total_runs,
                    "tokens": acc.total_tokens,
                    "theory_id": tid,
                    "name": name,
                    "status": status,
                    "question_id": owner_q,
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "agent_time_s": round1(acc.agent_time_s),
                    "benchmarks_count": bset.len(),
                    "share_pct": share_pct(acc.total_tokens, summary.total_tokens),
                })
            })
            .collect();
        theory_rows.sort_by(|a, b| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()));

        let mut benchmark_rows: Vec<Value> = by_benchmark
            .into_iter()
            .map(|(bid, acc)| {
                let (status, scorer) = bench_meta.get(&bid).copied().unwrap_or(("unknown", ""));
                let (ctrl_n, ctrl_sd, ctrl_cv, band) = bench_noise
                    .get(&bid)
                    .cloned()
                    .unwrap_or((None, None, None, None));
                json!({
                    "key": bid,
                    "runs": acc.total_runs,
                    "tokens": acc.total_tokens,
                    "benchmark_id": bid,
                    "status": status,
                    "official_scorer": scorer,
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "decided_tokens": acc.decided_tokens,
                    "inconclusive_tokens": acc.inconclusive_tokens,
                    "control_tokens": acc.control_tokens,
                    "decided_share_pct": acc.decided_share_pct(),
                    "control_n": ctrl_n,
                    "control_sd": ctrl_sd,
                    "control_cv_pct": ctrl_cv,
                    "variance_band": band,
                    "share_pct": share_pct(acc.total_tokens, summary.total_tokens),
                })
            })
            .collect();
        benchmark_rows.sort_by(|a, b| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()));

        let mut pool_rows: Vec<Value> = by_pool
            .into_iter()
            .map(|(pool, (acc, models))| {
                json!({
                    "pool": pool,
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "decided_tokens": acc.decided_tokens,
                    "inconclusive_tokens": acc.inconclusive_tokens,
                    "control_tokens": acc.control_tokens,
                    "decided_share_pct": acc.decided_share_pct(),
                    "share_pct": share_pct(acc.total_tokens, summary.total_tokens),
                    "models": models.into_iter().collect::<Vec<_>>(),
                })
            })
            .collect();
        pool_rows.sort_by(|a, b| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()));

        let mut model_rows: Vec<Value> = by_model
            .into_iter()
            .map(|(model, acc)| {
                json!({
                    "key": model,
                    "runs": acc.total_runs,
                    "tokens": acc.total_tokens,
                    "model": model,
                    "pool": model_pool(&model),
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "decided_share_pct": acc.decided_share_pct(),
                    "share_pct": share_pct(acc.total_tokens, summary.total_tokens),
                })
            })
            .collect();
        model_rows.sort_by(|a, b| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()));

        let day_rows: Vec<Value> = by_day
            .into_iter()
            .map(|(date, acc)| {
                json!({
                    "date": date,
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "decided_tokens": acc.decided_tokens,
                    "inconclusive_tokens": acc.inconclusive_tokens,
                    "control_tokens": acc.control_tokens,
                })
            })
            .collect();

        let mut wave_rows: Vec<Value> = by_wave
            .into_iter()
            .map(|(wave, (acc, first_date, last_date))| {
                json!({
                    "wave": wave,
                    "first_date": first_date,
                    "last_date": last_date,
                    "total_tokens": acc.total_tokens,
                    "total_runs": acc.total_runs,
                    "runs_with_tokens": acc.runs_with_tokens,
                    "tokens_per_run": tokens_per_run(acc.total_tokens, acc.runs_with_tokens),
                    "decided_tokens": acc.decided_tokens,
                    "inconclusive_tokens": acc.inconclusive_tokens,
                    "control_tokens": acc.control_tokens,
                    "decided_share_pct": acc.decided_share_pct(),
                })
            })
            .collect();
        wave_rows.sort_by(|a, b| {
            b["last_date"]
                .as_str()
                .cmp(&a["last_date"].as_str())
                .then_with(|| b["total_tokens"].as_i64().cmp(&a["total_tokens"].as_i64()))
        });

        Ok(json!({
            "filters": {
                "question": q_filter,
                "benchmark": b_filter,
                "model": m_filter,
                "pool": p_filter,
                "since": since_filter,
                "until": until_filter,
                "include_invalid": include_invalid,
            },
            "available": {
                "questions": avail_questions.into_iter().collect::<Vec<_>>(),
                "benchmarks": avail_benchmarks.into_iter().collect::<Vec<_>>(),
                "models": avail_models.into_iter().collect::<Vec<_>>(),
                "pools": avail_pools.into_iter().collect::<Vec<_>>(),
            },
            "total_tokens": summary.total_tokens,
            "runs": summary.total_runs,
            "summary": {
                "total_tokens": summary.total_tokens,
                "total_runs": summary.total_runs,
                "runs_with_tokens": summary.runs_with_tokens,
                "tokens_per_run": tokens_per_run(summary.total_tokens, summary.runs_with_tokens),
                "total_agent_time_s": round1(summary.agent_time_s),
                "decided_tokens": summary.decided_tokens,
                "inconclusive_tokens": summary.inconclusive_tokens,
                "control_tokens": summary.control_tokens,
                "decided_share_pct": summary.decided_share_pct(),
                "invalid_tokens": invalid_tokens,
                "invalid_runs": invalid_runs,
            },
            "by_question": question_rows,
            "by_theory": theory_rows,
            "by_benchmark": benchmark_rows,
            "by_pool": pool_rows,
            "by_model": model_rows,
            "over_time": {
                "by_day": day_rows,
                "by_wave": wave_rows,
            },
            "definitions": {
                "included_runs": "status != 'invalid' by default (pass include_invalid=true to include invalid runs)",
                "tokens_per_run": "total_tokens / runs_with_tokens (only runs reporting tokens > 0 in denominator)",
                "decided_tokens": "tokens on theories with status accepted or rejected",
                "inconclusive_tokens": "tokens on theories still testing / proposed / undecided",
                "control_tokens": "tokens on CONTROL runs (theory_id IS NULL)",
                "decided_share_pct": "100 * decided_tokens / (decided_tokens + inconclusive_tokens)",
                "pools": "Hydrogen, Neon, Sonnet, Opus, Codex (codex/gpt-*), Other",
            },
        }))
    }
}
