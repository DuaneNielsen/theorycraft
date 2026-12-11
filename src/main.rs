use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::build_router_with_ui;
use emcp_ledger::db::LedgerDb;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;

struct CliArgs {
    listen: SocketAddr,
    db: PathBuf,
    scorers_dir: PathBuf,
    ui_dir: PathBuf,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut listen_str =
        std::env::var("EMCP_LEDGER_LISTEN").unwrap_or_else(|_| "127.0.0.1:4190".to_string());
    let mut db_str =
        std::env::var("EMCP_LEDGER_DB").unwrap_or_else(|_| "./emcp_ledger.sqlite".to_string());
    let mut scorers_str =
        std::env::var("EMCP_LEDGER_SCORERS_DIR").unwrap_or_else(|_| "./scorers".to_string());
    let mut ui_str =
        std::env::var("EMCP_LEDGER_UI_DIR").unwrap_or_else(|_| "./ui".to_string());

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                i += 1;
                listen_str = args
                    .get(i)
                    .ok_or_else(|| "--listen requires a value".to_string())?
                    .clone();
            }
            "--db" => {
                i += 1;
                db_str = args
                    .get(i)
                    .ok_or_else(|| "--db requires a value".to_string())?
                    .clone();
            }
            "--scorers-dir" => {
                i += 1;
                scorers_str = args
                    .get(i)
                    .ok_or_else(|| "--scorers-dir requires a value".to_string())?
                    .clone();
            }
            "--ui-dir" => {
                i += 1;
                ui_str = args
                    .get(i)
                    .ok_or_else(|| "--ui-dir requires a value".to_string())?
                    .clone();
            }
            "-h" | "--help" => {
                println!(
                    "emcp-ledger — EMCP High-Resolution Experiment Ledger (SQLite + REST/SSE + MCP)\n\
                     \n\
                     USAGE:\n\
                       emcp-ledger [--listen ADDR] [--db PATH] [--scorers-dir DIR] [--ui-dir DIR]\n\
                     \n\
                     OPTIONS:\n\
                       --listen <ADDR>         Bind address (default: 127.0.0.1:4190, env: EMCP_LEDGER_LISTEN)\n\
                       --db <PATH>             SQLite WAL database path (default: ./emcp_ledger.sqlite, env: EMCP_LEDGER_DB)\n\
                       --scorers-dir <DIR>     Scorer plugins directory (default: ./scorers, env: EMCP_LEDGER_SCORERS_DIR)\n\
                       --ui-dir <DIR>          Static SPA UI directory (default: ./ui, env: EMCP_LEDGER_UI_DIR)"
                );
                std::process::exit(0);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
        i += 1;
    }

    let listen: SocketAddr = listen_str
        .parse()
        .map_err(|e| format!("invalid --listen address '{listen_str}': {e}"))?;

    Ok(CliArgs {
        listen,
        db: PathBuf::from(db_str),
        scorers_dir: PathBuf::from(scorers_str),
        ui_dir: PathBuf::from(ui_str),
    })
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let db = match LedgerDb::open(&args.db) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("failed to open sqlite db {}: {e}", args.db.display());
            std::process::exit(3);
        }
    };

    let scorers = Arc::new(ScorerEngine::new(&args.scorers_dir));
    let service = Arc::new(LedgerService::new(db, scorers));
    let router = build_router_with_ui(service, args.ui_dir.clone());

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {}: {e}", args.listen);
            std::process::exit(4);
        }
    };

    tracing::info!(
        listen = %args.listen,
        db = %args.db.display(),
        scorers_dir = %args.scorers_dir.display(),
        ui_dir = %args.ui_dir.display(),
        "emcp-ledger server listening"
    );

    if let Err(e) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
