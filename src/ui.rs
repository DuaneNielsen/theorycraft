//! The static PWA viewer (`ui/`): its files served at fixed paths with their content types, no caching.
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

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
