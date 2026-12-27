//! Runs a rehearsal sim world on the ordinary server, for trying an agent on it. For tests: never a live ledger.
//!
//!     sim_world seed  <fixture.json> <dir>                     writes <dir>/ledger.sqlite, refusing an existing one
//!     sim_world serve <fixture.json> <dir> <subject> [root]    stands in for the sign-in issuer and GitHub until stopped
//!     sim_world scene <fixture.json> <dir> <root> <subject>... seeds and serves in one, on free ports (below)
//!     sim_world snapshot <fixture.json> <dir>                  prints what the ledger in <dir> holds, in the sim's shape
//!
//! `serve` listens on 127.0.0.1:4392, and first writes <dir>/server.yaml (the server on 127.0.0.1:4391) and <dir>/token
//! (a 30-day token for <subject>, one of the fixture's identities). [root] holds `scorers` and `ui`; the default is the
//! current directory. A restart makes a new signing key, so take the token again. Then start the server:
//!
//!     emcp-ledger-v2 --config <dir>/server.yaml
//!
//! `scene` and `snapshot` are for tests/crucible/test_sim_scenes.py, which runs many worlds side by side. `scene` leaves
//! the choice of ports to the system (the server logs its own address when it is ready) and writes <dir>/tokens.json, a
//! token for each <subject>, who need not be one of the fixture's identities. `snapshot` prints {"state", "not_read_back"}:
//! the second lists the parts of a sim world the adapter cannot read from the ledger yet.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emcp_ledger::db::{LedgerDb, WebSessionRecord};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde_json::{Value, json};
use sim_world::sim_builds;

#[path = "../tests/support/backend.rs"]
mod backend;
#[path = "../tests/support/issuer.rs"]
mod issuer;
#[path = "../tests/support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "../tests/support/sim_world.rs"]
mod sim_world;

const USAGE: &str = "usage: sim_world seed <fixture.json> <dir> | serve <fixture.json> <dir> <subject> [root] | scene <fixture.json> <dir> <root> <subject>... | snapshot <fixture.json> <dir>";

/// Parts of a sim world that are the sim's own bookkeeping: no server holds them.
const BOOKKEEPING: &[&str] = &["logSeq", "multiUser", "now"];
/// What the fixture says is on GitHub, given back as it is.
const ON_GITHUB: &[&str] = &["github", "pluginMeta"];

/// The minute the world says it is, counted from the sim's midnight.
fn sim_minute(fixture: &Value) -> i64 {
    fixture["now"].as_i64().expect("a world says what minute it is")
}

/// Signs `who` in to the web app: their session is `session-of-<who>`. What the app sends for a person comes with it.
fn sign_in_browser(ledger: &LedgerDb, who: &str) -> Result<(), String> {
    let at = "2026-01-01T00:00:00Z";
    let session = WebSessionRecord {
        session_id: format!("session-of-{who}"),
        user_id: who.into(),
        oidc_sub: None,
        email: None,
        email_verified: None,
        display_name: None,
        picture_url: None,
        access_token: None,
        refresh_token: None,
        expires_at: "2999-01-01T00:00:00Z".into(),
        created_at: at.into(),
        updated_at: at.into(),
        is_new_user: false,
    };
    ledger.replace_web_session(None, &session, at).map_err(|e| e.to_string())
}

async fn scene(fixture: &Value, dir: &Path, root: &Path, subjects: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let db_file = dir.join("ledger.sqlite");
    // The server runs on the real clock, so the build times are seeded as seen from now. `snapshot` turns them back.
    // It is a whole second, as the times the server keeps are.
    let now = chrono::DateTime::from_timestamp(emcp_ledger::clock::now().timestamp(), 0).unwrap();
    let midnight = now - chrono::Duration::minutes(sim_minute(fixture));
    std::fs::write(dir.join("midnight"), midnight.to_rfc3339())?;
    let mut seed = fixture.clone();
    sim_builds::to_instants(&mut seed, midnight);
    sim_server::seed_file(&seed, &db_file).await?;
    let issuer = sim_server::outside_world(fixture, tokio::net::TcpListener::bind("127.0.0.1:0").await?).await;
    std::fs::write(dir.join("server.yaml"), sim_server::server_config(&db_file, "127.0.0.1:0", &issuer.url, &root.canonicalize()?))?;
    let tokens: serde_json::Map<String, Value> =
        subjects.iter().map(|s| (s.to_string(), json!(sim_server::token(&issuer, s, 30 * 24 * 3600)))).collect();
    std::fs::write(dir.join("tokens.json"), Value::Object(tokens).to_string())?;
    let ledger = LedgerDb::open(&db_file).map_err(|e| e.to_string())?;
    for who in subjects {
        sign_in_browser(&ledger, who)?;
    }
    println!("ready on {}", issuer.url);
    std::future::pending().await
}

fn snapshot(fixture: &Value, dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let ledger = LedgerDb::open(&dir.join("ledger.sqlite")).map_err(|e| e.to_string())?;
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let mut state = sim_world::snapshot(&LedgerService::new(Arc::new(ledger), Arc::new(ScorerEngine::new(scorers))));
    // As SimWorld::snapshot: a run the fixture held as certified, with no entry in its log, was certified by the loader.
    let logged = |id: &Value| fixture["certifications"].as_array().is_some_and(|log| log.iter().any(|c| c["run_id"] == *id));
    let by_loader: Vec<&Value> = fixture["runs"].as_array().into_iter().flatten().filter(|r| r["certification"] == "certified").map(|r| &r["run_id"]).filter(|id| !logged(id)).collect();
    if let Some(log) = state["certifications"].as_array_mut() {
        log.retain(|c| !by_loader.contains(&&c["run_id"]));
    }
    // What is on GitHub is not the ledger's: the stand-in serves it as the fixture has it.
    for part in ON_GITHUB {
        state[*part] = fixture[*part].clone();
    }
    // Only `scene` moves the times; a world seeded any other way has them as the sim's own day.
    let (midnight, now) = match std::fs::read_to_string(dir.join("midnight")) {
        Ok(at) => (at.parse()?, Some(sim_minute(fixture))),
        Err(_) => (sim_builds::midnight(), None),
    };
    sim_builds::to_minutes(&mut state, midnight, now);
    let missing: Vec<&str> = sim_world::UNCOVERED.iter().map(|(k, _)| *k).filter(|k| !BOOKKEEPING.contains(k) && !ON_GITHUB.contains(k) && fixture.get(k).is_some()).collect();
    println!("{}", json!({"state": state, "not_read_back": missing}));
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let ["scene", fixture, dir, root, subjects @ ..] = &args[..] {
        let fixture: Value = serde_json::from_str(&std::fs::read_to_string(fixture)?)?;
        std::fs::create_dir_all(dir)?;
        return scene(&fixture, &Path::new(dir).canonicalize()?, Path::new(root), subjects).await;
    }
    if let ["snapshot", fixture, dir] = args[..] {
        return snapshot(&serde_json::from_str(&std::fs::read_to_string(fixture)?)?, Path::new(dir));
    }
    let (fixture, dir, serve) = match args[..] {
        ["seed", fixture, dir] => (fixture, dir, None),
        ["serve", fixture, dir, subject] => (fixture, dir, Some((subject, "."))),
        ["serve", fixture, dir, subject, root] => (fixture, dir, Some((subject, root))),
        _ => return Err(USAGE.into()),
    };
    let fixture: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fixture)?)?;
    std::fs::create_dir_all(dir)?;
    let dir: PathBuf = Path::new(dir).canonicalize()?;
    let db_file = dir.join("ledger.sqlite");
    let Some((subject, root)) = serve else {
        sim_server::seed_file(&fixture, &db_file).await?;
        println!("seeded {}", db_file.display());
        return Ok(());
    };
    if fixture["identities"].get(subject).is_none() {
        return Err(format!("the fixture has no identity {subject:?}").into());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:4392").await?;
    let issuer = sim_server::outside_world(&fixture, listener).await;
    let config = sim_server::server_config(&db_file, "127.0.0.1:4391", &issuer.url, &Path::new(root).canonicalize()?);
    std::fs::write(dir.join("server.yaml"), config)?;
    std::fs::write(dir.join("token"), sim_server::token(&issuer, subject, 30 * 24 * 3600))?;
    println!("ready on {}", issuer.url);
    std::future::pending().await
}
