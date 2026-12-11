use std::convert::Infallible;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::stream::{self, Stream};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::models::{
    AppendOutcomesReq, AttachTheoryLogReq, CompleteRunReq, CreateBenchmarkReq,
    CreateBenchmarkVersionReq, CreateTheoryReq, LedgerResult, RecordRunReq, RegisterScorerReq,
    ScoreRunsReq, SetBenchmarkStatusReq, SetOfficialScorerReq, SetRunEvidenceReq, UpdateRunStatusReq,
};
use crate::service::LedgerService;

pub fn rest_router() -> Router<Arc<LedgerService>> {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/events", get(events_sse))
        .route(
            "/api/v1/benchmarks",
            get(list_benchmarks).post(create_benchmark),
        )
        .route(
            "/api/v1/benchmarks/{id}/status",
            patch(set_benchmark_status),
        )
        .route(
            "/api/v1/benchmarks/{id}/versions",
            post(create_benchmark_version),
        )
        .route(
            "/api/v1/benchmarks/{id}/rerun-candidates",
            get(list_rerun_candidates),
        )
        .route("/api/v1/benchmarks/{id}/scorers", post(register_scorer))
        .route("/api/v1/benchmarks/{id}/score", post(score_runs))
        .route(
            "/api/v1/benchmarks/{id}/official-scorer",
            patch(set_official_scorer),
        )
        .route("/api/v1/benchmarks/compare", get(compare_benchmarks))
        .route("/api/v1/controls", get(get_controls))
        .route("/api/v1/runs", get(list_runs).post(record_run))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/invalidate", post(invalidate_runs))
        .route(
            "/api/v1/runs/{run_id}/outcomes",
            get(query_run_outcomes).post(append_run_outcomes),
        )
        .route("/api/v1/runs/{run_id}/complete", patch(complete_run))
        .route("/api/v1/runs/{run_id}/status", patch(update_run_status))
        .route("/api/v1/runs/{run_id}/evidence", patch(set_run_evidence))
        .route("/api/v1/leaderboard/top", get(top_theories))
        .route("/api/v1/questions", get(list_questions).post(create_question))
        .route("/api/v1/questions/{id}/pooled-lift", get(question_pooled_lift))
        .route(
            "/api/v1/questions/{id}/links",
            axum::routing::put(set_question_links),
        )
        .route("/api/v1/theories", get(list_theories).post(create_theory))
        .route(
            "/api/v1/theories/{id}/benchmarks",
            axum::routing::put(set_theory_benchmarks),
        )
        .route(
            "/api/v1/theories/{id}/confidence",
            get(check_theory_confidence),
        )
        .route("/api/v1/theories/{id}/logs", post(attach_theory_log))
        .route("/api/v1/theories/{id}/rule-advice", get(theory_rule_advice))
        .route("/api/v1/benchmarks/{id}/delta-min", patch(set_benchmark_delta_min))
        .route("/api/v1/theories/{id}/results", get(get_theory_results))
}

pub fn ui_router(ui_dir: PathBuf) -> Router {
    let dir = Arc::new(ui_dir);
    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_app_js))
        .route("/styles.css", get(serve_styles_css))
        .route("/manifest.webmanifest", get(serve_manifest))
        .route("/sw.js", get(serve_sw))
        .route("/icon.svg", get(serve_icon_svg))
        .route("/icon-192.png", get(serve_icon_192))
        .route("/icon-512.png", get(serve_icon_512))
        .with_state(dir)
}

fn serve_ui_file(ui_dir: &FsPath, filename: &str, content_type: &'static str) -> Response {
    let path = ui_dir.join(filename);
    match std::fs::read(&path) {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn serve_index(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "index.html", "text/html; charset=utf-8")
}

async fn serve_app_js(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "app.js", "application/javascript; charset=utf-8")
}

async fn serve_styles_css(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "styles.css", "text/css; charset=utf-8")
}

async fn serve_manifest(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(
        &ui_dir,
        "manifest.webmanifest",
        "application/manifest+json; charset=utf-8",
    )
}

async fn serve_sw(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "sw.js", "application/javascript; charset=utf-8")
}

async fn serve_icon_svg(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "icon.svg", "image/svg+xml")
}

async fn serve_icon_192(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "icon-192.png", "image/png")
}

async fn serve_icon_512(State(ui_dir): State<Arc<PathBuf>>) -> Response {
    serve_ui_file(&ui_dir, "icon-512.png", "image/png")
}

async fn health(State(svc): State<Arc<LedgerService>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "emcp-ledger",
        "storage": svc.db.backend(),
    }))
}

#[derive(Deserialize)]
struct EventsQuery {
    benchmark_id: Option<String>,
}

async fn events_sse(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = svc.subscribe_events();
    let filter_bench = q.benchmark_id;
    let stream = stream::unfold((rx, filter_bench), |(mut rx, filter_bench)| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if let Some(ref bid) = filter_bench
                        && ev.benchmark_id != *bid
                    {
                        continue;
                    }
                    let data = serde_json::to_string(&ev.payload).unwrap_or_else(|_| "{}".into());
                    let sse_ev = Event::default().event(ev.event_type).data(data);
                    return Some((Ok(sse_ev), (rx, filter_bench)));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

#[derive(Deserialize)]
struct BenchmarksQuery {
    status: Option<String>,
    #[serde(rename = "type")]
    bench_type: Option<String>,
}

async fn list_benchmarks(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<BenchmarksQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.list_benchmarks(q.status.as_deref(), q.bench_type.as_deref())?,
    ))
}

async fn create_benchmark(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<CreateBenchmarkReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.create_benchmark(req).await?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn set_benchmark_status(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<SetBenchmarkStatusReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_benchmark_status(&id, req)?))
}

async fn create_benchmark_version(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<CreateBenchmarkVersionReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.create_benchmark_version(&id, req)?;
    Ok((StatusCode::CREATED, Json(val)))
}

#[derive(Deserialize)]
struct RerunCandidatesQuery {
    from_version: Option<String>,
    model: Option<String>,
}

async fn list_rerun_candidates(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Query(q): Query<RerunCandidatesQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.list_rerun_candidates(&id, q.from_version.as_deref(), q.model.as_deref())
            .await?,
    ))
}

async fn register_scorer(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<RegisterScorerReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.register_scorer(&id, req).await?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn score_runs(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<ScoreRunsReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.score_runs(&id, &req).await?))
}

async fn set_official_scorer(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<SetOfficialScorerReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_official_scorer(&id, req).await?))
}

#[derive(Deserialize)]
struct ControlsQuery {
    model: Option<String>,
    benchmark_id: Option<String>,
    version: Option<String>,
    scorer_id: Option<String>,
}

async fn get_controls(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<ControlsQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.get_controls_summary(
            q.model.as_deref(),
            q.benchmark_id.as_deref(),
            q.version.as_deref(),
            q.scorer_id.as_deref(),
        )
        .await?,
    ))
}

async fn record_run(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<RecordRunReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.record_run(req)?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn get_run(State(svc): State<Arc<LedgerService>>, Path(run_id): Path<String>) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.get_run(&run_id)?))
}

async fn list_runs(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<crate::models::ListRunsReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.list_runs(&q)?))
}

async fn append_run_outcomes(
    State(svc): State<Arc<LedgerService>>,
    Path(run_id): Path<String>,
    Json(req): Json<AppendOutcomesReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.append_run_outcomes(&run_id, &req.outcomes)?))
}

#[derive(Deserialize)]
struct OutcomesQuery {
    status: Option<String>,
    split: Option<String>,
    category: Option<String>,
}

async fn query_run_outcomes(
    State(svc): State<Arc<LedgerService>>,
    Path(run_id): Path<String>,
    Query(q): Query<OutcomesQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.query_run_outcomes(
        &run_id,
        q.status.as_deref(),
        q.split.as_deref(),
        q.category.as_deref(),
    )?))
}

async fn invalidate_runs(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<crate::models::InvalidateRunsReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.invalidate_runs(req)?))
}

async fn complete_run(
    State(svc): State<Arc<LedgerService>>,
    Path(run_id): Path<String>,
    Json(req): Json<CompleteRunReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.complete_run(&run_id, req)?))
}

async fn set_run_evidence(
    State(svc): State<Arc<LedgerService>>,
    Path(run_id): Path<String>,
    Json(req): Json<SetRunEvidenceReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_run_evidence(&run_id, req)?))
}

async fn update_run_status(
    State(svc): State<Arc<LedgerService>>,
    Path(run_id): Path<String>,
    Json(req): Json<UpdateRunStatusReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.update_run_status(&run_id, req)?))
}

#[derive(Deserialize)]
struct TopQuery {
    model: Option<String>,
    question_id: Option<String>,
    limit: Option<usize>,
    only_significant: Option<bool>,
}

async fn top_theories(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<TopQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.top_theories(q.model.as_deref(), q.limit, q.only_significant, q.question_id.as_deref())
            .await?,
    ))
}

#[derive(Deserialize)]
struct TheoriesQuery {
    status: Option<String>,
}

#[derive(Deserialize)]
struct QuestionsQuery {
    status: Option<String>,
}

async fn list_questions(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<QuestionsQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.list_questions(q.status.as_deref())?))
}

#[derive(Deserialize)]
struct PooledLiftQuery {
    certified_only: Option<bool>,
}

/// The Questions view's pooled logit lift (crate::pooled_lift).
async fn question_pooled_lift(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Query(q): Query<PooledLiftQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.question_pooled_lift(&id, q.certified_only == Some(true)).await?))
}

#[derive(Deserialize)]
struct CompareQuery {
    model: Option<String>,
}

/// Which benchmark is hardest and which most sensitive (crate::compare_benchmarks).
async fn compare_benchmarks(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<CompareQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.compare_benchmarks(q.model.as_deref()).await?))
}

async fn create_question(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<crate::models::CreateQuestionReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.create_question(req)?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn set_question_links(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<crate::models::SetQuestionLinksReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_question_links(&id, req)?))
}

async fn list_theories(
    State(svc): State<Arc<LedgerService>>,
    Query(q): Query<TheoriesQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.list_theories(q.status.as_deref())?))
}

async fn create_theory(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<CreateTheoryReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.create_theory(req).await?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn set_theory_benchmarks(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<crate::models::SetTheoryBenchmarksReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_theory_benchmarks(&id, &req.benchmark_ids)?))
}

#[derive(Deserialize)]
struct ModelQuery {
    model: Option<String>,
    question_id: Option<String>,
}

async fn check_theory_confidence(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Query(q): Query<ModelQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.check_theory_confidence(&id, q.model.as_deref(), q.question_id.as_deref()).await?,
    ))
}

async fn theory_rule_advice(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.rule_advice(&id).await?))
}

async fn set_benchmark_delta_min(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<crate::models::SetDeltaMinReq>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(svc.set_benchmark_delta_min(&id, req)?))
}

async fn attach_theory_log(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Json(req): Json<AttachTheoryLogReq>,
) -> LedgerResult<(StatusCode, Json<Value>)> {
    let val = svc.attach_theory_log(&id, req)?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn get_theory_results(
    State(svc): State<Arc<LedgerService>>,
    Path(id): Path<String>,
    Query(q): Query<ModelQuery>,
) -> LedgerResult<Json<Value>> {
    Ok(Json(
        svc.get_theory_results(&id, q.model.as_deref(), q.question_id.as_deref()).await?,
    ))
}
