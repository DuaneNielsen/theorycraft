//! The static PWA viewer (`ui/`) plus canonical share routes with server-rendered OpenGraph
//! `<meta>` tags (`/questions/{id}`, `/theories/{id}`, `/questions/{qid}/theories/{tid}`) and
//! the static OpenGraph preview PNG (`/assets/og-theorycraft.png`).
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;

use crate::models::LedgerError;
use crate::share::{
    DEFAULT_PUBLIC_ORIGIN, ShareCache, ShareSummary, inject_html_meta, normalize_origin,
    render_fallback_og_head_tags, render_og_head_tags,
};
use crate::v2::Shared;

const FALLBACK_OG_PNG: &[u8] = include_bytes!("../ui/assets/og-theorycraft.png");

#[derive(Clone)]
struct UiState {
    ui_dir: Arc<PathBuf>,
    shared: Shared,
    share_cache: Arc<ShareCache>,
}

#[derive(Deserialize, Default)]
struct IndexQuery {
    question: Option<String>,
    theory: Option<String>,
}

pub fn ui_router(ui_dir: PathBuf, shared: Shared) -> Router {
    let state = UiState {
        ui_dir: Arc::new(ui_dir),
        shared,
        share_cache: Arc::new(ShareCache::default()),
    };
    Router::new()
        .route("/", get(serve_index))
        .route("/questions/{question_id}", get(serve_question_share))
        .route("/theories/{theory_id}", get(serve_theory_share))
        .route(
            "/questions/{question_id}/theories/{theory_id}",
            get(serve_question_theory_share),
        )
        .route("/assets/og-theorycraft.png", get(serve_og_image))
        .route("/app.js", get(serve_app_js))
        .route("/styles.css", get(serve_styles_css))
        .route("/manifest.webmanifest", get(serve_manifest))
        .route("/sw.js", get(serve_sw))
        .route("/icon.svg", get(serve_icon_svg))
        .route("/icon-192.png", get(serve_icon_192))
        .route("/icon-512.png", get(serve_icon_512))
        .with_state(state)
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

fn request_origin(shared: &Shared, headers: &HeaderMap) -> String {
    if let Some(po) = shared.public_origin() {
        return normalize_origin(Some(po));
    }
    if let (Some(proto), Some(host)) = (
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| *s == "http" || *s == "https"),
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        return format!("{proto}://{host}");
    }
    DEFAULT_PUBLIC_ORIGIN.to_string()
}

fn cache_control_for(headers: &HeaderMap, is_share_hit: bool) -> &'static str {
    if !is_share_hit || headers.contains_key(header::COOKIE) {
        "no-cache"
    } else {
        "public, max-age=60, stale-while-revalidate=300"
    }
}

fn read_index_html(ui_dir: &FsPath) -> Option<String> {
    std::fs::read_to_string(ui_dir.join("index.html")).ok()
}

fn html_response(status: StatusCode, cache_control: &'static str, body: String) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

async fn lookup_question_summary(
    state: &UiState,
    question_id: &str,
    origin: &str,
) -> Result<ShareSummary, LedgerError> {
    let norm = crate::db::normalize_id_case(question_id.trim(), "Q");
    let key = format!("q:{origin}:{norm}");
    if let Some(cached) = state.share_cache.get(&key) {
        return Ok(cached);
    }
    let svc = state
        .shared
        .svc()
        .map_err(|e| LedgerError::Internal(e.message))?;
    let summary = svc.share_question(&norm, Some(origin)).await?;
    state.share_cache.put(key, summary.clone());
    Ok(summary)
}

async fn lookup_theory_summary(
    state: &UiState,
    theory_id: &str,
    question_id: Option<&str>,
    origin: &str,
) -> Result<ShareSummary, LedgerError> {
    let tid = crate::db::normalize_id_case(theory_id.trim(), "TH");
    let qid = question_id
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| crate::db::normalize_id_case(q, "Q"));
    let key = match qid.as_deref() {
        Some(q) => format!("qt:{origin}:{q}:{tid}"),
        None => format!("t:{origin}:{tid}"),
    };
    if let Some(cached) = state.share_cache.get(&key) {
        return Ok(cached);
    }
    let svc = state
        .shared
        .svc()
        .map_err(|e| LedgerError::Internal(e.message))?;
    let summary = svc.share_theory(&tid, qid.as_deref(), Some(origin)).await?;
    state.share_cache.put(key, summary.clone());
    Ok(summary)
}

fn render_summary_response(
    ui_dir: &FsPath,
    headers: &HeaderMap,
    origin: &str,
    fallback_path: &str,
    result: Result<ShareSummary, LedgerError>,
) -> Response {
    let Some(index_html) = read_index_html(ui_dir) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    match result {
        Ok(summary) => {
            let page_title = if summary.kind == "question" {
                format!("{}: {} — Theorycraft", summary.id, summary.title)
            } else {
                format!("{} ({}) — Theorycraft", summary.title, summary.id)
            };
            let meta = render_og_head_tags(&summary);
            let html = inject_html_meta(&index_html, &page_title, &meta);
            html_response(StatusCode::OK, cache_control_for(headers, true), html)
        }
        Err(LedgerError::NotFound(_)) => {
            let meta = render_fallback_og_head_tags(origin, fallback_path, true);
            let html = inject_html_meta(&index_html, "Not Found — Theorycraft", &meta);
            html_response(StatusCode::NOT_FOUND, "no-cache", html)
        }
        Err(_) => {
            let meta = render_fallback_og_head_tags(origin, fallback_path, false);
            let html = inject_html_meta(&index_html, "Theorycraft — Experiment Ledger", &meta);
            html_response(StatusCode::OK, "no-cache", html)
        }
    }
}

async fn serve_index(
    State(state): State<UiState>,
    headers: HeaderMap,
    Query(q): Query<IndexQuery>,
) -> Response {
    let origin = request_origin(&state.shared, &headers);
    let q_param = q.question.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let t_param = q.theory.as_deref().map(str::trim).filter(|s| !s.is_empty());

    if let Some(tid) = t_param {
        let res = lookup_theory_summary(&state, tid, q_param, &origin).await;
        return render_summary_response(&state.ui_dir, &headers, &origin, "/", res);
    }
    if let Some(qid) = q_param {
        let res = lookup_question_summary(&state, qid, &origin).await;
        return render_summary_response(&state.ui_dir, &headers, &origin, "/", res);
    }
    let Some(index_html) = read_index_html(&state.ui_dir) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let meta = render_fallback_og_head_tags(&origin, "/", false);
    let html = inject_html_meta(&index_html, "Theorycraft — Experiment Ledger", &meta);
    html_response(StatusCode::OK, "no-cache", html)
}

async fn serve_question_share(
    State(state): State<UiState>,
    headers: HeaderMap,
    Path(question_id): Path<String>,
) -> Response {
    let origin = request_origin(&state.shared, &headers);
    let fallback_path = format!("/questions/{question_id}");
    let res = lookup_question_summary(&state, &question_id, &origin).await;
    render_summary_response(&state.ui_dir, &headers, &origin, &fallback_path, res)
}

async fn serve_theory_share(
    State(state): State<UiState>,
    headers: HeaderMap,
    Path(theory_id): Path<String>,
) -> Response {
    let origin = request_origin(&state.shared, &headers);
    let fallback_path = format!("/theories/{theory_id}");
    let res = lookup_theory_summary(&state, &theory_id, None, &origin).await;
    render_summary_response(&state.ui_dir, &headers, &origin, &fallback_path, res)
}

async fn serve_question_theory_share(
    State(state): State<UiState>,
    headers: HeaderMap,
    Path((question_id, theory_id)): Path<(String, String)>,
) -> Response {
    let origin = request_origin(&state.shared, &headers);
    let fallback_path = format!("/questions/{question_id}/theories/{theory_id}");
    let res = lookup_theory_summary(&state, &theory_id, Some(&question_id), &origin).await;
    render_summary_response(&state.ui_dir, &headers, &origin, &fallback_path, res)
}

async fn serve_og_image(State(state): State<UiState>) -> Response {
    let path = state.ui_dir.join("assets").join("og-theorycraft.png");
    let bytes = std::fs::read(&path).unwrap_or_else(|_| FALLBACK_OG_PNG.to_vec());
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}

async fn serve_app_js(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "app.js", "application/javascript; charset=utf-8")
}

async fn serve_styles_css(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "styles.css", "text/css; charset=utf-8")
}

async fn serve_manifest(State(state): State<UiState>) -> Response {
    serve_ui_file(
        &state.ui_dir,
        "manifest.webmanifest",
        "application/manifest+json; charset=utf-8",
    )
}

async fn serve_sw(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "sw.js", "application/javascript; charset=utf-8")
}

async fn serve_icon_svg(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "icon.svg", "image/svg+xml")
}

async fn serve_icon_192(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "icon-192.png", "image/png")
}

async fn serve_icon_512(State(state): State<UiState>) -> Response {
    serve_ui_file(&state.ui_dir, "icon-512.png", "image/png")
}
