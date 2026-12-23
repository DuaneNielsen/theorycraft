//! Runs a rehearsal sim world on the ordinary server, for trying an agent on it. For tests: never a live ledger.
//!
//!     sim_world seed  <fixture.json> <dir>                     writes <dir>/ledger.sqlite, refusing an existing one
//!     sim_world serve <fixture.json> <dir> <subject> [root]    stands in for the sign-in issuer and GitHub until stopped
//!
//! `serve` listens on 127.0.0.1:4392, and first writes <dir>/server.yaml (the server on 127.0.0.1:4391) and <dir>/token
//! (a 30-day token for <subject>, one of the fixture's identities). [root] holds `scorers` and `ui`; the default is the
//! current directory. A restart makes a new signing key, so take the token again. Then start the server:
//!
//!     emcp-ledger-v2 --config <dir>/server.yaml
use std::path::{Path, PathBuf};

#[path = "../tests/support/backend.rs"]
mod backend;
#[path = "../tests/support/issuer.rs"]
mod issuer;
#[path = "../tests/support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "../tests/support/sim_world.rs"]
mod sim_world;

const USAGE: &str = "usage: sim_world seed <fixture.json> <dir> | sim_world serve <fixture.json> <dir> <subject> [root]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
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
