//! What it takes to run the ordinary server on a rehearsal sim world (tests only): a database file that holds the
//! world, and a loopback stand-in for the sign-in issuer and GitHub. Used by tests/sim_world_server.rs and
//! examples/sim_world.rs. The including crate also declares `backend`, `issuer` and `sim_world`.
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, Uri};
use emcp_ledger::db::LedgerDb;
use serde_json::{Value, json};

use crate::issuer::{Issuer, RESOURCE};
use crate::sim_world::{FixtureCodeHost, load_into};

/// Writes the world `fixture` describes into a new SQLite ledger at `path`. Refuses a path that exists.
pub async fn seed_file(fixture: &Value, path: &Path) -> Result<(), String> {
    if path.exists() {
        return Err(format!("{} already exists; the seeder only writes a new file", path.display()));
    }
    let ledger = LedgerDb::open(path).map_err(|e| e.to_string())?;
    // The server's one-time multi-user backfill certifies every run it finds. Done now, on the empty ledger, it finds
    // none; left to the server's first start it would certify the runs the fixture holds as uncertified.
    ledger.backfill_multi_user("nobody").map_err(|e| e.to_string())?;
    load_into(fixture, ledger).await;
    Ok(())
}

/// The sign-in issuer, with GitHub's API on the same address: a repo or commit exists when the fixture's `github` map
/// has it. The map names no paths, so every path in a commit it has exists.
pub async fn outside_world(fixture: &Value, listener: tokio::net::TcpListener) -> Issuer {
    let code = FixtureCodeHost::with_plugins(fixture);
    Issuer::start_on(listener, github(code)).await
}

fn github(code: Arc<FixtureCodeHost>) -> Router {
    Router::new().fallback(move |uri: Uri| {
        let code = code.clone();
        async move { if github_has(&code, &uri) { (StatusCode::OK, plugin_at(&code, &uri)) } else { (StatusCode::NOT_FOUND, String::new()) } }
    })
}

/// `/repos/{owner}/{name}`, `.../commits/{sha}` or `.../contents/{path}?ref={sha}`.
fn github_has(code: &FixtureCodeHost, uri: &Uri) -> bool {
    let Some(rest) = uri.path().strip_prefix("/repos/") else { return false };
    let parts: Vec<&str> = rest.split('/').collect();
    let commit = match parts.get(2).copied() {
        None => None,
        Some("commits") => parts.get(3).copied(),
        Some("contents") => uri.query().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("ref="))),
        Some(_) => return false,
    };
    parts.len() >= 2 && (parts.len() == 2 || commit.is_some()) && code.has(&parts[..2].join("/"), commit)
}

/// The text of the scorer plugin a `.../contents/{path}?ref={sha}` request asks for; empty for any other file.
fn plugin_at(code: &FixtureCodeHost, uri: &Uri) -> String {
    let parts: Vec<&str> = uri.path().trim_start_matches("/repos/").splitn(4, '/').collect();
    let commit = uri.query().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("ref=")));
    match (parts.as_slice(), commit) {
        ([owner, name, "contents", path], Some(commit)) => code.plugin(&format!("{owner}/{name}"), commit, path).unwrap_or_default(),
        _ => String::new(),
    }
}

/// A token for `subject` that lasts `seconds`.
pub fn token(issuer: &Issuer, subject: &str, seconds: u64) -> String {
    issuer.token_with(subject, json!({"exp": jsonwebtoken::get_current_timestamp() + seconds}))
}

/// The server's configuration for this world. `outside` is the issuer's address; `root` has `scorers` and `ui`.
pub fn server_config(db_file: &Path, bind: &str, outside: &str, root: &Path) -> String {
    format!(
        "server: {{rest: {{bind: \"{bind}\"}}, mcp: {{session_mode: stateless}}}}\n\
         auth: {{enabled: true, mode: optional, issuer: \"{outside}\", audience: \"{RESOURCE}\", resource: \"{RESOURCE}\"}}\n\
         app: {{db_file: \"{}\", github_api: \"{outside}\", scorers_dir: \"{}\", ui_dir: \"{}\", require_run_question: false, person_clients: [\"theorycraft-studio\"]}}\n",
        db_file.display(),
        root.join("scorers").display(),
        root.join("ui").display(),
    )
}
