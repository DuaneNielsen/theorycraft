pub mod advice;
pub mod compare_benchmarks;
pub mod db;
pub mod github;
pub mod inference;
pub mod mcp;
pub mod models;
pub mod parity;
pub mod pooled_lift;
mod question_answer;
pub mod rest;
mod saturation;
pub mod scorers;
pub mod service;
pub mod skills;
pub mod stats;
pub mod v2;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;

use crate::service::LedgerService;

pub fn build_router(service: Arc<LedgerService>) -> Router {
    build_router_with_ui(service, PathBuf::from("./ui"))
}

pub fn build_router_with_ui(service: Arc<LedgerService>, ui_dir: PathBuf) -> Router {
    rest::rest_router()
        .merge(mcp::mcp_router())
        .with_state(service)
        .merge(rest::ui_router(ui_dir))
}
