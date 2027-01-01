//! Benchmarks and scorers: what benchmarks there are, one benchmark in full, and the owner's changes to one.
use std::collections::BTreeSet;

use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, Protocol, RequestContext, SessionUse, Value, json};
use serde::{Deserialize, Deserializer};
use serde_json::Map;

use super::Shared;
use super::build::{build_caller, build_handler};
use super::handlers::{Bench, CREATED, Empty, OK, Reg, async_handler, caller_of, check_prereg, remember_caller, signed_in_name};
use super::question::{Page, list_handler};
use super::refusal::{lift, refusal};
use super::star::{Sort, viewer};
use crate::build_standard::BuildCaller;
use crate::builds::{BenchmarkItem, OptionSets, item_count, read_items};
use crate::models::{
    BenchmarkRecord, CodeRef, CreateBenchmarkReq, CreateBenchmarkVersionReq, LedgerError, LedgerResult, QuestionRecord, RegisterScorerReq, SetBenchmarkStatusReq,
    SetDeltaMinReq, SetInferenceEngineReq, SetOfficialScorerReq, refused,
};
use crate::service::{LedgerService, MEASUREMENT_CLASSES, not_scored, scored};
use crate::stars::Kind;

/// The order of a benchmark's theories: a clear gain first. Within a verdict the ranking keeps the scorer's own order.
const VERDICT_ORDER: &[&str] = &["SIGNIFICANT_GAIN", "SIGNIFICANT_HARM", "NOISE", "NEEDS_RUNS"];

#[derive(Deserialize, JsonSchema)]
pub struct ListBenchmarksIn {
    status: Option<String>,
    #[serde(rename = "type")]
    bench_type: Option<String>,
    /// stars: the most starred first; those with as many stars keep the usual order. Default: the usual order.
    sort: Option<Sort>,
    /// Where the page starts. Default 0.
    offset: Option<i64>,
    /// How many benchmarks. Default 10.
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetBenchmarkIn {
    benchmark_id: String,
    /// Rank the theories on this model's runs. Default: the baseline model.
    model: Option<String>,
    /// Rank the theories as this scorer would, on the saved outcomes. Changes nothing. Default: the official scorer.
    scorer_id: Option<String>,
    /// Count only the runs and controls the owner certified.
    certified_only: Option<bool>,
    /// Where the page of theories starts. Default 0.
    offset: Option<i64>,
    /// How many theories. Default 10.
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateBenchmarkIn {
    benchmark_id: String,
    /// What the benchmark tests: the whole new text, in place of the old one. Needs reason.
    description: Option<String>,
    /// active, quarantined, invalidated or saturated. Needs reason.
    status: Option<String>,
    /// The scorer_id to rank the benchmark by.
    official_scorer: Option<String>,
    /// welch_t | hodges_lehmann | cluster_bootstrap | hodges_lehmann_1sample | cluster_bootstrap_1sample
    inference_engine: Option<String>,
    /// The smallest effect worth reporting. null clears it.
    #[serde(default, deserialize_with = "given")]
    delta_min: Option<Option<f64>>,
    /// absolute (default) or relative: delta_min is then a fraction (0.10 = 10%) of the control median.
    delta_min_mode: Option<String>,
    /// Every item of this version: the whole list, not only what changed.
    items: Option<Vec<BenchmarkItem>>,
    /// The benchmark's code {repo, commit, path?}.
    code_ref: Option<CodeRef>,
    /// Why. Required with status and description.
    reason: Option<String>,
    /// With official_scorer: re-rank this model's runs in the answer. Default: the baseline model.
    model: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CompareBenchmarksIn {
    /// One model's runs only. Omitted: every model, each benchmark taking its hardest model.
    model: Option<String>,
}

/// Tells a field given as null (Some(None)) from one left out (None).
fn given<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<f64>>, D::Error> {
    Option::<f64>::deserialize(d).map(Some)
}

fn known(s: &LedgerService, benchmark_id: &str) -> LedgerResult<BenchmarkRecord> {
    s.db.get_benchmark(benchmark_id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))
}

/// The questions a benchmark is in.
fn questions_with(s: &LedgerService, benchmark_id: &str) -> LedgerResult<Vec<QuestionRecord>> {
    let mut out = Vec::new();
    for q in s.db.list_questions(None)? {
        if s.db.list_question_benchmarks(&q.question_id)?.iter().any(|b| b == benchmark_id) {
            out.push(q);
        }
    }
    Ok(out)
}

/// The model a benchmark is read on when the call names none: the baseline model of a question it is in, else the one with
/// the most control runs on the current version. None when it has no runs either.
fn baseline_model(s: &LedgerService, b: &BenchmarkRecord) -> LedgerResult<Option<String>> {
    for q in questions_with(s, &b.benchmark_id)? {
        if let Some(baseline) = s.db.question_config(&q.question_id)?.0 {
            return Ok(Some(baseline.model));
        }
    }
    let mut most = (0, None);
    for m in s.models_with_data(std::slice::from_ref(&b.benchmark_id))? {
        let n = s.db.list_runs(Some(&b.benchmark_id), Some(&b.current_version), Some(&m), Some("CONTROL"), None, None, None)?.len();
        if most.1.is_none() || n > most.0 {
            most = (n, Some(m));
        }
    }
    Ok(most.1)
}

/// The theories that showed no effect, or harm, on the version before this one.
async fn rerun_candidates(s: &LedgerService, b: &BenchmarkRecord, model: Option<&str>) -> LedgerResult<Value> {
    let model = match model {
        Some(m) => Some(m.to_string()),
        None => baseline_model(s, b)?,
    };
    let Some(model) = model else { return Ok(json!([])) };
    let found = s.list_rerun_candidates(&b.benchmark_id, None, Some(&model)).await?;
    let rows = found["rerun_candidates"].as_array().into_iter().flatten();
    Ok(rows.map(|r| json!({"theory_id": r["theory_id"], "old_verdict": r["old_verdict"]})).collect())
}

/// `list_benchmarks`. The app reads whole benchmarks from this route, each with whether it has a build to read; an agent
/// opens the one it wants.
fn list(s: &LedgerService, who: Option<&str>, i: ListBenchmarksIn, page: Page, whole: bool) -> LedgerResult<Value> {
    let mut all = s.db.list_benchmarks(i.status.as_deref(), i.bench_type.as_deref())?;
    let stars = s.db.stars(Kind::Benchmark, who)?;
    if i.sort == Some(Sort::Stars) {
        stars.most_first(&mut all, |b| &b.benchmark_id);
    }
    let total = all.len();
    let mut rows = s.benchmark_views(page.cut(all))?;
    let (built, open) = (s.db.benchmarks_with_build()?, s.db.open_challenges()?);
    for row in &mut rows {
        let id = row["benchmark_id"].as_str().unwrap_or_default().to_owned();
        if whole {
            row["has_build"] = json!(built.contains(&id));
        } else {
            let keep = ["benchmark_id", "owner", "type", "benchmark_rev", "status", "official_scorer", "ok_runs"];
            row.as_object_mut().unwrap().retain(|k, _| keep.contains(&k.as_str()));
        }
        row["open_challenges"] = json!(open.get(&id).copied().unwrap_or(0));
        stars.show(&id, row);
        if built.contains(&id)
            && let Some(note) = s.still_being_built(&id)?
        {
            row["still_being_built"] = json!(note);
        }
        row["more"] = json!(format!(
            "Call get_benchmark {{ benchmark_id: \"{}\" }} for its baseline, the theories ranked on it and how it is scored.",
            row["benchmark_id"].as_str().unwrap_or_default()
        ));
    }
    let mut out = json!({"total": total, "offset": page.offset, "next": page.next(total), "benchmarks": rows});
    if let Some(more) = page.more(total, "", |next| format!(". Call list_benchmarks {{ {}offset: {next} }} for the next {}.", Sort::argument(i.sort), page.limit)) {
        out["more"] = json!(more);
    }
    Ok(out)
}

/// `get_benchmark`: the benchmark, its baseline model by model, and a page of the theories ranked on it.
async fn get(s: &LedgerService, who: Option<&str>, i: GetBenchmarkIn, page: Page) -> LedgerResult<Value> {
    let b = known(s, &i.benchmark_id)?;
    let id = &b.benchmark_id;
    let scorer_id = i.scorer_id.as_deref().unwrap_or(&b.official_scorer);
    let certified_only = i.certified_only == Some(true);
    let Some((scorer, _)) = s.known_scorer(id, scorer_id).await? else {
        return Ok(refused(
            "SCORER_PLUGIN_UNKNOWN",
            format!("unknown scorer: {scorer_id}. list_scorers lists the scorers the ledger has"),
            json!({"scorer_id": scorer_id}),
        ));
    };
    let model = match &i.model {
        Some(m) => Some(m.clone()),
        None => baseline_model(s, &b)?,
    };

    let mut out = s.get_benchmark(id)?;
    out["run_count"] = json!(s.db.list_runs(Some(id), None, None, None, None, None, None)?.len());
    out["has_build"] = json!(s.db.benchmarks_with_build()?.contains(id));
    let (challenges, names) = (s.db.list_challenges(Some(id), None)?, s.db.user_names()?);
    out["open_challenges"] = json!(challenges.iter().filter(|c| c.is_open()).count());
    out["challenges"] = challenges.iter().map(|c| c.view(&names)).collect();
    s.db.stars(Kind::Benchmark, who)?.show(id, &mut out);
    if let Some(note) = s.still_being_built(id)? {
        out["still_being_built"] = json!(note);
    }
    let corrections = s.db.list_description_changes(id)?;
    if !corrections.is_empty() {
        out["description_history"] = json!(corrections);
    }
    out["scorer_id"] = json!(scorer_id);
    out["is_official_scorer"] = json!(scorer_id == b.official_scorer);
    if scorer_id != b.official_scorer {
        out["preview"] = json!(format!(
            "This is how {scorer_id} would rank the theories on the saved outcomes. Nothing has changed: {official} is still the official scorer. \
             The owner makes it official with update_benchmark {{ benchmark_id: \"{id}\", official_scorer: \"{scorer_id}\", reason: \"<why>\" }}.",
            official = b.official_scorer
        ));
    }
    if !s.scorers.can_score(&scorer) {
        out["note"] = json!(s.not_installed(scorer_id));
    }

    let class = s.db.get_measurement_class(id)?;
    let allowed = MEASUREMENT_CLASSES.iter().find(|(c, _)| Some(*c) == class.as_deref().or(Some("binary_battery"))).map_or(&[][..], |(_, s)| *s);
    let mut others: Vec<String> = s.db.list_scorers(id)?.into_iter().map(|x| x.scorer_id).collect();
    for a in allowed {
        if !others.iter().any(|o| o == a) {
            others.push(a.to_string());
        }
    }
    let mut other_scorers = Vec::new();
    for other in others.iter().filter(|o| *o != scorer_id) {
        let mut row = json!({"scorer_id": other});
        if let Some((k, _)) = s.known_scorer(id, other).await?
            && !k.description.is_empty()
        {
            row["what_it_does"] = json!(k.description);
        }
        row["try"] = json!(format!(
            "Call get_benchmark {{ benchmark_id: \"{id}\", scorer_id: \"{other}\" }} for the ranking this scorer gives on the outcomes already saved. \
             The ledger does the scoring; there is no need to read the runs. Nothing changes."
        ));
        other_scorers.push(row);
    }
    out["other_scorers"] = json!(other_scorers);

    out["questions"] = questions_with(s, id)?
        .iter()
        .map(|q| {
            json!({
                "question_id": q.question_id,
                "title": q.title,
                "more": format!(
                    "Call get_research_question {{ question_id: \"{}\" }} for that question's leaderboard and whether it is answered. \
                     The ranking below is this one benchmark only.",
                    q.question_id
                ),
            })
        })
        .collect();

    // a plugin that fails on one run must not hide the benchmark the owner needs to read to put it right
    let controls = scored(s.benchmark_controls(id, None, None, Some(scorer_id), certified_only).await)?;
    let ranking = scored(s.rank_by(&b, &scorer, model.as_deref().unwrap_or_default(), None, certified_only).await)?;
    if controls.is_none() || ranking.is_none() {
        out["note"] = json!(not_scored(scorer_id));
    }
    let controls = controls.unwrap_or_default();
    out["baseline"] = controls["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let mut row = Map::new();
            for k in ["model", "n_ok", "mean", "sd", "cv_pct", "variance_band"] {
                if let Some(v) = m.get(k) {
                    row.insert(k.into(), v.clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    out["gates"] = json!(s.db.list_gates()?.into_iter().filter(|g| g.benchmark_id == *id).collect::<Vec<_>>());
    if b.prior_flawed_version.is_some() {
        out["rerun_candidates"] = scored(rerun_candidates(s, &b, i.model.as_deref()).await)?.unwrap_or_else(|| json!([]));
    }

    let (control_n, mut theories) = ranking.map_or((0, vec![]), |r| (r.control_n, r.rankings));
    theories.sort_by_key(|t| VERDICT_ORDER.iter().position(|v| *v == t.ci.verdict).unwrap_or(VERDICT_ORDER.len()));
    let total = theories.len();
    let mut rows = Vec::new();
    for (n, mut t) in page.cut(theories.into_iter().enumerate().collect()) {
        t.rank = n + 1;
        let mut row = serde_json::to_value(&t)?;
        row["more"] = json!(format!("Call get_theory {{ theory_id: \"{}\" }} for what it claims and its runs.", t.theory_id));
        rows.push(row);
    }
    out["model"] = json!(model);
    out["certified_only"] = json!(certified_only);
    out["control_n"] = json!(control_n);
    out["theories_sorted_by"] = json!("a clear gain first, then the size of the change against the control");
    out["theories_total"] = json!(total);
    out["theories_offset"] = json!(page.offset);
    out["theories_next"] = json!(page.next(total));
    out["theories"] = json!(rows);
    let call = |next| format!(". Call get_benchmark {{ benchmark_id: \"{id}\", offset: {next} }} for the next {}.", page.limit);
    if let Some(more) = page.more(total, "theories ", call) {
        out["more"] = json!(more);
    }
    Ok(out)
}

/// A step's answer with a validation error turned into the refusal it is, `details` added to it.
fn step(answer: LedgerResult<Value>, details: Value) -> LedgerResult<Value> {
    let mut r = match answer {
        Err(LedgerError::BadRequest(m)) => refusal(&m),
        other => return other,
    };
    if let (Some(have), Value::Object(more)) = (r["details"].as_object_mut(), details) {
        have.extend(more);
    }
    Ok(r)
}

/// `update_benchmark`: each field that was sent is one step, in a fixed order. A step that is refused stops the rest; the
/// refusal names the steps already done.
async fn update(s: &LedgerService, c: &BuildCaller, i: UpdateBenchmarkIn) -> LedgerResult<Value> {
    let b = known(s, &i.benchmark_id)?;
    let id = b.benchmark_id.as_str();
    let caller = (!c.single_user).then_some(c.who.as_str());
    if let Some(r) = s.benchmark_guard(id, caller)? {
        return Ok(r);
    }
    let (mut changed, mut same, mut out) = (Vec::new(), false, Map::new());
    for field in ["description", "code_ref", "items", "official_scorer", "inference_engine", "delta_min", "status"] {
        let answer = match field {
            "description" => match &i.description {
                Some(text) => match s.set_benchmark_description(id, text, i.reason.as_deref(), caller)? {
                    Some(set) => set,
                    None => {
                        same = true;
                        out.insert("description_note".into(), json!("The benchmark says this already. Nothing was stored."));
                        continue;
                    }
                },
                None => continue,
            },
            "code_ref" => match &i.code_ref {
                Some(code) => s.set_benchmark_code(id, code, caller).await?,
                None => continue,
            },
            "items" => match &i.items {
                Some(items) => {
                    let set = set_items(s, &b, items.clone())?;
                    if set["ok"] != false {
                        s.touch_build(id, c)?;
                    }
                    set
                }
                None => continue,
            },
            "official_scorer" => match &i.official_scorer {
                Some(scorer) => official_scorer(s, &b, scorer, i.model.clone(), i.reason.clone()).await?,
                None => continue,
            },
            "inference_engine" => match &i.inference_engine {
                Some(engine) => {
                    let set = s.set_inference_engine(id, SetInferenceEngineReq { inference_engine: engine.clone() });
                    let set = step(set, json!({"inference_engine": engine}))?;
                    s.touch_build(id, c)?;
                    set
                }
                None => continue,
            },
            "delta_min" => match i.delta_min {
                Some(delta_min) => {
                    let req = SetDeltaMinReq { delta_min, mode: i.delta_min_mode.clone(), note: i.reason.clone() };
                    let set = step(s.set_benchmark_delta_min(id, req), json!({"delta_min": delta_min, "mode": i.delta_min_mode}))?;
                    s.touch_build(id, c)?;
                    if set["ok"] == false { set } else { json!({"delta_min_note": set["note"]}) }
                }
                None => continue,
            },
            _ => match &i.status {
                Some(status) => {
                    let req = SetBenchmarkStatusReq { status: status.clone(), reason: i.reason.clone().unwrap_or_default() };
                    step(s.set_benchmark_status(id, req), json!({}))?
                }
                None => continue,
            },
        };
        if answer["ok"] == false {
            let mut answer = answer;
            if !changed.is_empty() {
                s.benchmark_changed(id);
                answer["details"]["changed_before_this"] = json!(changed);
            }
            return Ok(answer);
        }
        changed.push(field);
        if let Value::Object(answer) = answer {
            out.extend(answer);
        }
    }
    if changed.is_empty() && !same {
        return Ok(refused(
            "FIELD_REQUIRED",
            "say what to change: description, status, official_scorer, inference_engine, delta_min, items or code_ref",
            json!({"field": "status"}),
        ));
    }
    if !changed.is_empty() {
        s.benchmark_changed(id);
    }
    if let Some(build) = s.build_receipt(id)? {
        out.insert("build".into(), json!(build));
    }
    let b = known(s, id)?;
    let now = json!({
        "ok": true,
        "applied": !changed.is_empty(),
        "as": caller,
        "benchmark_id": id,
        "changed": changed,
        "status": b.status,
        "official_scorer": b.official_scorer,
        "inference_engine": s.db.get_inference_engine(id)?,
        "delta_min": s.db.get_delta_min(id)?,
        "delta_min_mode": s.db.get_delta_min_meta(id)?.0,
        "code_ref": s.benchmark_code_json(id)?,
    });
    if let Value::Object(now) = now {
        out.extend(now);
    }
    let out = Value::Object(out);
    s.owner_set(id, c, &out)?;
    Ok(out)
}

/// The settings of step 7 that the owner picked as the answer to a question.
pub(super) async fn set_sensitivity(s: &LedgerService, c: &BuildCaller, benchmark_id: &str, set: &OptionSets) -> LedgerResult<Value> {
    let change = UpdateBenchmarkIn {
        benchmark_id: benchmark_id.into(),
        description: None,
        status: None,
        official_scorer: None,
        inference_engine: set.inference_engine.clone(),
        delta_min: set.delta_min.map(Some),
        delta_min_mode: set.delta_min_mode.clone(),
        items: None,
        code_ref: None,
        reason: None,
        model: None,
    };
    update(s, c, change).await
}

/// Sets the items of the current version. Once something rests on the items it has, other items need a new version; the
/// same ones with a task or rubric added do not.
fn set_items(s: &LedgerService, b: &BenchmarkRecord, sent: Vec<BenchmarkItem>) -> LedgerResult<Value> {
    let (id, rev) = (b.benchmark_id.as_str(), b.current_version.as_str());
    let items = match read_items(sent) {
        Ok(items) => items,
        Err(refusal) => return Ok(refusal),
    };
    let list = |items: &[BenchmarkItem]| -> BTreeSet<(String, String)> { items.iter().map(|i| (i.item_id.clone(), i.split.clone())).collect() };
    let had = s.db.benchmark_items(id)?;
    if !had.is_empty() && list(&had) != list(&items) {
        let runs = !s.db.list_runs(Some(id), Some(rev), None, None, None, None, None)?.is_empty();
        if runs || s.build_state(s.build_bench(id, None)?)?.is_some_and(|build| build.rests_on_items()) {
            return Ok(refused(
                "items_in_use",
                format!("runs, evidence or reviews on {rev} were made with the items it has: publish a version with the new ones (create_benchmark_version with items)"),
                json!({"benchmark_id": id, "benchmark_rev": rev}),
            ));
        }
    }
    s.db.set_benchmark_items(id, &items)?;
    Ok(json!({"items": item_count(&items)}))
}

/// `create_benchmark`.
async fn create(s: &LedgerService, i: CreateBenchmarkReq, caller: Option<&str>) -> LedgerResult<Value> {
    let control_type = i.control_type.clone();
    let mut out = step(s.create_benchmark_as(i, caller).await, json!({}))?;
    if out["code"] == "control_type_invalid" {
        out["details"]["control_type"] = json!(control_type);
    }
    Ok(out)
}

/// Makes `scorer_id` official. A scorer the ledger already has needs no registering: it is put on the benchmark as the
/// ledger knows it.
async fn official_scorer(s: &LedgerService, b: &BenchmarkRecord, scorer_id: &str, model: Option<String>, reason: Option<String>) -> LedgerResult<Value> {
    let id = &b.benchmark_id;
    if s.db.get_scorer(id, scorer_id)?.is_none() {
        let Some((scorer, code)) = s.known_scorer(id, scorer_id).await? else {
            return Err(LedgerError::NotFound(format!("scorer {scorer_id} not registered")));
        };
        s.db.register_scorer(&scorer)?;
        if let Some(code) = code {
            s.db.set_scorer_code_ref(id, scorer_id, &code)?;
        }
    }
    let model = match model {
        Some(m) => Some(m),
        None => baseline_model(s, b)?,
    };
    let req = SetOfficialScorerReq { scorer_id: scorer_id.to_string(), model, reason: reason.unwrap_or_default() };
    s.make_scorer_official(id, req).await
}

/// `create_benchmark_version`, with what the new version leaves to do.
async fn new_version(s: &LedgerService, i: Bench<CreateBenchmarkVersionReq>, caller: Option<&str>) -> LedgerResult<Value> {
    let mut out = s.create_benchmark_version_as(&i.benchmark_id, i.req, caller)?;
    let Some(prior) = out["prior_version"].as_str().map(str::to_owned) else { return Ok(out) };
    let b = known(s, &i.benchmark_id)?;
    match scored(rerun_candidates(s, &b, None).await)? {
        Some(rows) => out["rerun_candidates"] = rows,
        // the version is published by now
        None => out["note"] = json!(not_scored(&b.official_scorer)),
    }
    if let Some(build) = s.build_on_new_version(&i.benchmark_id, &prior)? {
        out["build"] = build;
    }
    Ok(out)
}

pub struct ListBenchmarks(Shared);
impl Handler for ListBenchmarks {
    type Input = ListBenchmarksIn;
    type Output = Value;
    const NAME: &'static str = "list_benchmarks";
    const DESCRIPTION: &'static str = "Use this for \"what benchmarks are there?\". Benchmarks ten at a time: owner, version, status, official scorer, how many runs each has, how many challenges to it are open and how many people starred it. sort: stars puts the most starred first. Each row's more is the call that opens that benchmark: its baseline and how noisy it is, the theories ranked on it and how it is scored. Open the benchmark before reading its runs one by one: it has already added them up. (REST: GET /api/v1/benchmarks)";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, ctx: &RequestContext, i: ListBenchmarksIn) -> AppResult<Value> {
        let (s, page, whole) = (self.0.svc()?, Page::or_whole(ctx, i.offset, i.limit), ctx.protocol == Protocol::Rest);
        let who = viewer(&self.0, ctx);
        lift(tokio::task::spawn_blocking(move || list(&s, who.as_deref(), i, page, whole)).await.map_err(AppError::internal)?)
    }
}

list_handler!(GetBenchmark, "get_benchmark", "A benchmark is one test, not a research question: for a question's leaderboard, its answer or which theory leads it, use get_research_question (questions, in this answer, names the questions this benchmark is in). Use this for \"what is benchmark B?\", \"which theories help on B?\", \"how noisy is its baseline, and does it differ between models?\" and \"would another scorer change the ranking?\". One benchmark in full: its owner, code, version history, status, the corrections to its description, how it is scored (official scorer, measurement class, engine, control type, delta_min, the scorers registered on it), its baseline model by model (how many control runs, mean, spread, and whether the variance is low, moderate or high), how many runs it has, the challenges people raised against it with the owner's answers (open_challenges counts the unanswered ones; they change no score), how many people starred it, and the theories with runs on it, ten at a time, a clear gain first. Each theory's more is the call that opens it. scorer_id ranks the theories as another scorer would, on the outcomes already saved: nothing is rerun and nothing changes (other_scorers lists each one to try with its call, so there is no need to read the runs and score them yourself; update_benchmark makes one official). After a new version, rerun_candidates lists the theories to run again. model narrows the ranking to one model; certified_only counts only runs and controls the owner certified. An unknown id is 404 NOT_FOUND. (REST: GET /api/v1/benchmarks/{benchmark_id})", GetBenchmarkIn,
    |s, who, i, page| get(&s, who.as_deref(), i, page).await);
async_handler!(write CreateBenchmark, "create_benchmark", "Register a benchmark with its initial version, official scorer (direction, unit), measurement_class and optional control_type. Call list_scorers first: it answers which scorers each measurement_class allows. The caller owns it; an existing benchmark_id is refused with already_owned. Its code can come later: a benchmark that starts from an idea has no repo yet, and update_benchmark (code_ref) attaches it once there is one. When code is cited, as code_ref {repo, commit, path?} (any repo; path when not the root) or github_repo naming the repo alone, it is checked on its code host (code_not_found). items lists what is in the version, when it is known; update_benchmark (items) sends it later. (REST: POST /api/v1/benchmarks)", CREATED, CreateBenchmarkReq,
    |s, c, i| create(s, i, c));
build_handler!(true, UpdateBenchmark, "update_benchmark", "Benchmark owner only (not_owner): change a benchmark. Send only what changes. status takes it out of service or back (active, quarantined, invalidated, saturated) and needs a reason. description corrects the text that says what the benchmark tests: it needs a reason and changes nothing else, and get_benchmark keeps the old text (description_history). official_scorer makes a scorer the one the benchmark is ranked by, and every theory is re-ranked at once: a scorer the ledger has (list_scorers) or one you registered with register_scorer; get_benchmark with scorer_id shows the ranking it would give before you switch. inference_engine chooses how runs are turned into an interval (welch_t, hodges_lehmann, cluster_bootstrap, or the 1-sample twins hodges_lehmann_1sample and cluster_bootstrap_1sample for a deterministic control). delta_min pre-registers the smallest effect worth reporting (null clears it), with delta_min_mode absolute (in the scorer's unit, the default) or relative (a fraction of the control median). code_ref {repo, commit, path?} says where the benchmark's code is, for a benchmark created before it had any, or to point it at a new commit; it is checked on its code host (code_not_found). items is the list of the version's items, each {item_id, split}: a benchmark build counts against it. Once runs, evidence or the check of its items rest on the list it changes only with a new version (items_in_use). reason says why, and is kept with the change. The answer says what changed and who it was done as. (REST: PATCH /api/v1/benchmarks/{benchmark_id})", OK, UpdateBenchmarkIn,
    async |s, c, i| update(&s, &c, i));
async_handler!(write RegisterScorer, "register_scorer", "Register an alternate pluggable scorer plugin on a benchmark. Benchmark owner only (not_owner). For a scorer the ledger already has, list_scorers gives its direction, unit and code_ref: pass them as listed. Signed in, unit and code_ref {repo, commit, path?} are required and checked on their code host like a run's (GitHub, or a configured GitLab via URL or code_ref.host; the path, a folder or file in the repo, at that commit; code_not_found). (REST: POST /api/v1/benchmarks/{benchmark_id}/scorers)", CREATED, Bench<RegisterScorerReq>,
    |s, c, i| s.register_scorer_as(&i.benchmark_id, i.req, c));
async_handler!(ListScorers, "list_scorers", "List every scorer plugin in use with how its score is calculated (explanation), direction, unit, where its code is (code_ref {repo, commit, path}), meaningful zero and the benchmarks using it, and which scorers each measurement_class allows as official (measurement_classes). To see what a listed scorer would do to a benchmark's ranking, call get_benchmark with scorer_id; the owner makes it official with update_benchmark (official_scorer). register_scorer is for a scorer you wrote yourself. Read this before choosing a scorer: the lists change without the tool descriptions changing. (REST: GET /api/v1/scorers)", OK, Empty,
    |s, _i| s.list_scorers());
async_handler!(CompareBenchmarks, "compare_benchmarks", "Use this for \"which benchmark is hardest?\" and \"which benchmark is most sensitive?\": every benchmark compared in one call. hardest.bounded ranks by the lowest CONTROL median as a share of saturation (the official scorer's progress scale, 0 floor to 1 ceiling; a benchmark takes its hardest model); benchmarks whose scorer has no floor and ceiling are ranked separately in hardest.unbounded on the raw control median within each scorer, never mixed with the bounded ones. most_sensitive.ranked ranks by the median |pooled logit lift| across the benchmark's theories (the lift get_research_question reports, on log_gap_score) divided by the control run-to-run spread (logit SD, floored at 0.2). A benchmark that is not active, has fewer than 2 control runs on any one model or (sensitivity) fewer than 2 theories with a lift or no log_gap_score scorer is listed under not_rankable with its reasons. model narrows to one model's runs. (REST: GET /api/v1/benchmarks/compare)", OK, CompareBenchmarksIn,
    |s, i| s.compare_benchmarks(i.model.as_deref()));

/// A signed-in owner may always publish a version; a runner token only one an approved PREREG step declares.
pub struct CreateBenchmarkVersion(Shared);
impl Handler for CreateBenchmarkVersion {
    type Input = Bench<CreateBenchmarkVersionReq>;
    type Output = Value;
    const NAME: &'static str = "create_benchmark_version";
    const DESCRIPTION: &'static str = "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs. The answer lists what to run again on the new version (rerun_candidates: the theories that showed no effect or harm on the old one). If the result carries `build`, read the build again: its evidence and reviews were recorded on the old version. The new version keeps the items of the old one unless items lists new ones. fixes_challenges names the challenges it fixes: each then says so on the benchmark's page, and the answer credits the people who raised them. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"create_benchmark_version\", version} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN). (REST: POST /api/v1/benchmarks/{benchmark_id}/versions)";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = CREATED;
    const REQUIRES_AUTH: bool = true;
    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { OK } else { CREATED }
    }
    async fn call(&self, ctx: &RequestContext, i: Self::Input) -> AppResult<Value> {
        let s = self.0.svc()?;
        let requested = crate::planner::RequestedBenchmarkUpdate::CreateBenchmarkVersion { version: i.req.version.clone() };
        check_prereg(&s, ctx, Self::NAME, &i.benchmark_id, &requested)?;
        remember_caller(&s, signed_in_name(ctx));
        lift(new_version(&s, i, caller_of(ctx).as_deref()).await)
    }
}

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    const ONE: &str = "/api/v1/benchmarks/{benchmark_id}";
    reg.both(ListBenchmarks(sh.clone()), Method::GET, "/api/v1/benchmarks")
        .both(GetBenchmark(sh.clone()), Method::GET, ONE)
        .both(CreateBenchmark(sh.clone()), Method::POST, "/api/v1/benchmarks")
        .both(UpdateBenchmark(sh.clone()), Method::PATCH, ONE)
        .both(CreateBenchmarkVersion(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/versions")
        .both(RegisterScorer(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/scorers")
        .both(ListScorers(sh.clone()), Method::GET, "/api/v1/scorers")
        .both(CompareBenchmarks(sh.clone()), Method::GET, "/api/v1/benchmarks/compare")
}
