//! The Theorycraft server on Efficient MCP (`emcp`): the protocol layer only. The ledger itself (`service`, `db`, `stats`,
//! `advice`, `scorers`) is library code the handlers call.
//!
//! - **handlers** (`handlers.rs`): one definition per operation, served on its `/api/v1` REST path and verb and
//!   (every read and most writes) as an MCP tool;
//! - **errors** (`refusal.rs`): semantic refusals are normal results, protocol faults the framework envelope;
//! - **storage**: the framework's portable database (`StartContext::open_db("ledger", db_file)`), SQLite or PostgreSQL by
//!   `storage.backend`/`storage.url`. The ledger's numbered migrations (`db::MIGRATIONS`) are registered with
//!   `AppBuilder::database_migrations` and applied by `open_db`; the handle is only used on the blocking pool;
//! - **events**: the service queues each event as before; a forwarder publishes it to the framework event stream
//!   after the app's commit. `GET /api/v1/events` (`events.rs`) serves it whole or filtered, keeping the event
//!   names and payloads (adds `id:`/`Last-Event-ID` replay, `emcp.gap`, `emcp.draining`);
//! - **static PWA**: `ui_router` hand routes mounted through `http_router`;
//! - **auth** (multi-user step C): the framework's `auth:` block. Off by default (single-user, as before). On, with
//!   `mode: optional`, every mutating handler is `REQUIRES_AUTH` (401 + protected-resource metadata without a token)
//!   and the caller is the token's subject; `Shared::multi_user` mirrors `auth.enabled`. With `auth.api_tokens` on a
//!   signed-in user mints runner tokens (`create_api_token`); `handlers::runner_token_policy` lets a token caller read
//!   and submit runs, and record gates on its minter's own benchmarks and questions (code `RUNNER_TOKEN_FORBIDDEN` for
//!   every other write).
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use emcp::CustomHttpContext;
use emcp::axum::{Extension, Router};
use emcp::axum::extract::{Query, State};
use emcp::axum::http::HeaderMap;
use emcp::axum::routing::get;
use emcp::{App, AppBuilder, AppError, AppIdentity, AppLifecycle, AppResult, JsonSchema, Marketplace, Skill, StartContext, Visibility};
use serde::Deserialize;

use crate::db::LedgerDb;
use crate::scorers::ScorerEngine;
use crate::service::LedgerService;
use crate::skills::get_skill_body;

mod benchmark;
mod build;
mod challenge;
mod events;
pub mod handlers;
mod me;
mod plan;
mod question;
pub mod refusal;
mod review;
pub mod routes;
mod runs;
mod search;
mod star;

/// The app-owned configuration (`app:` in the YAML, `EMCP_LEDGER__APP__<KEY>` in the environment).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LedgerConfig {
    /// The ledger's SQLite file (storage.backend sqlite); relative paths are under the data directory. Set it to the existing
    /// file to serve live data. Unused on PostgreSQL, where the ledger is the app schema of the logical database "ledger".
    #[serde(default = "default_db_file")]
    pub db_file: String,
    /// Require tags.question on every recorded run, except runs on a benchmark that is being built (default on).
    #[serde(default = "default_require_run_question")]
    pub require_run_question: bool,
    /// Require measurement_class on new benchmarks (default off while clients adopt it).
    #[serde(default)]
    pub require_benchmark_class: bool,
    /// Directory of scorer plugins (`*.mjs`, executables).
    #[serde(default = "default_scorers_dir")]
    pub scorers_dir: String,
    /// Directory of the static PWA viewer.
    #[serde(default = "default_ui_dir")]
    pub ui_dir: String,
    /// The subject (Duane's identity-provider subject) that owns the questions, benchmarks, theories and certified
    /// runs written before multi-user; applied once by the `multi_user_owners` migration. Unset means
    /// `auth.default_user`, the subject every request has with auth off.
    #[serde(default)]
    pub legacy_owner: Option<String>,
    /// GitHub API root for the phase 1 code check (a signed-in caller's benchmark repo, scorer and run code_ref).
    #[serde(default = "default_github_api")]
    pub github_api: String,
    /// Token for that check (raises the 60-an-hour unauthenticated limit; reaches private repos). Unset: anonymous.
    #[serde(default)]
    pub github_token: Option<String>,
    /// Code hosts besides GitHub whose repos and commits the code check verifies (docs/code-hosts.md), e.g. the
    /// self-hosted GitLab: `[{kind: gitlab, url: "http://forge:8929", token_env: THEORYCRAFT_GITLAB_TOKEN}]`. A signed-in
    /// caller's repo on a host not listed (and not GitHub) is refused with code_host_unsupported.
    #[serde(default)]
    pub code_hosts: Vec<CodeHostConfig>,
    /// The hosts a run's code_ref may name (docs/submitting-runs.md): "github" and configured
    /// code hosts by any of their names ("forge", "forge:8929"). Unset (the default) is ["github", every configured code
    /// host]; ["github"] makes runs cite GitHub only (code_host_not_allowed). Benchmarks and scorers are not narrowed.
    #[serde(default)]
    pub run_code_hosts: Option<Vec<String>>,
    /// Directory of EMCP marketplace plugin packages (each immediate child directory or ZIP has `.claude-plugin/plugin.json`).
    #[serde(default)]
    pub plugins_dir: Option<String>,
    /// Marketplace read visibility: "public" (default) or "authenticated" (requires `auth.enabled`).
    #[serde(default)]
    pub marketplace_visibility: Option<String>,
    /// Canonical HTTPS origin (e.g. `https://theorycraft.gigamind.io`) enabling native Claude/Antigravity marketplace catalogs.
    #[serde(default)]
    pub public_origin: Option<String>,
    /// Optional OAuth scope required for HTTP PUT plugin publishing (disabled when unset).
    #[serde(default)]
    pub marketplace_publish_scope: Option<String>,
    /// OAuth client ids (a token's `azp` claim) of web apps a person clicks in, e.g. ["theorycraft-studio"]. A REST call
    /// with such a token is that person's on a benchmark build, as one from the ledger's own web app is, and not an
    /// agent's. Never list a client that agents sign in with. Default: none.
    #[serde(default)]
    pub person_clients: Vec<String>,
}

/// One code host besides GitHub (`app.code_hosts[]`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeHostConfig {
    /// Host flavor: "gitlab" (default), "forgejo", or "gitea" (alias for forgejo). GitHub is built in.
    #[serde(default = "default_code_host_kind")]
    pub kind: String,
    /// The instance root, e.g. http://forge:8929 (GitLab: <url>/api/v4) or https://git.example.com (Forgejo: <url>/api/v1).
    pub url: String,
    /// Further host names a code_ref may use for it (the url's host is always one; a port is ignored), e.g. ["forge"].
    #[serde(default)]
    pub hosts: Vec<String>,
    /// The environment variable holding a token that can read the repos (GitLab: read_api; Forgejo: read:repository),
    /// needed for private repos. When it names a variable that is unset or empty the host is left unchecked (a warning
    /// at start), never checked anonymously, so private repos are not refused for want of a token. The token is never logged.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Optional legacy repo rewrites mapped onto this host's canonical `<url>/<to_repo>` URL at write and read time,
    /// e.g. `{"legacy-git:8929/oldorg/research": "org/research"}`.
    #[serde(default)]
    pub repo_aliases: std::collections::BTreeMap<String, String>,
}

fn default_code_host_kind() -> String {
    "gitlab".into()
}

impl CodeHostConfig {
    /// The url's host with its port ("forge:8929").
    fn url_host(&self) -> String {
        let u = self.url.trim();
        let rest = u.split_once("://").map_or(u, |(_, r)| r);
        let authority = rest.split('/').next().unwrap_or("");
        authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase()
    }

    /// The configured host. When its token variable is named but unset the host is still a supported code host, but
    /// its repos are recorded unchecked (never checked anonymously, so private repos are not refused for want of a
    /// token); always Some since code on an unconfigured host is refused (code_host_unsupported).
    pub fn build(&self) -> AppResult<Option<crate::github::NamedCodeHost>> {
        let kind = match self.kind.trim().to_ascii_lowercase().as_str() {
            "gitlab" => crate::github::CodeHostKind::GitLab,
            "forgejo" | "gitea" => crate::github::CodeHostKind::Forgejo,
            _ => {
                return Err(AppError::internal(crate::models::LedgerError::Internal(format!(
                    "app.code_hosts: unknown kind {:?} (supported: gitlab, forgejo, gitea)",
                    self.kind
                ))));
            }
        };
        let host = self.url_host();
        if host.is_empty() {
            return Err(AppError::internal(crate::models::LedgerError::Internal(format!("app.code_hosts: url {:?} has no host", self.url))));
        }
        let label = match kind {
            crate::github::CodeHostKind::GitLab => format!("GitLab {host}"),
            crate::github::CodeHostKind::Forgejo => format!("Forgejo {host}"),
        };
        let mut aliases = vec![host.clone()];
        aliases.extend(self.hosts.iter().map(|h| h.trim().to_string()).filter(|h| !h.is_empty()));
        let web_raw = self.url.trim().trim_end_matches('/');
        let web = match kind {
            crate::github::CodeHostKind::GitLab => web_raw.strip_suffix("/api/v4").unwrap_or(web_raw),
            crate::github::CodeHostKind::Forgejo => web_raw.strip_suffix("/api/v1").unwrap_or(web_raw),
        }
        .to_string();
        let mut repo_aliases = Vec::with_capacity(self.repo_aliases.len());
        for (from, to) in &self.repo_aliases {
            let alias = crate::github::RepoAlias::parse(from, to)
                .map_err(|msg| AppError::internal(crate::models::LedgerError::Internal(format!("app.code_hosts: {msg}"))))?;
            repo_aliases.push(alias);
        }
        if kind == crate::github::CodeHostKind::Forgejo {
            let admin_user = std::env::var("THEORYCRAFT_FORGEJO_ADMIN_USER")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            let admin_pass = std::env::var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            if let (Some(user), Some(pass)) = (admin_user, admin_pass) {
                let client: Arc<dyn crate::github::CodeHost> = Arc::new(
                    crate::github::Forgejo::with_basic_auth(&self.url, &label, user, pass).map_err(AppError::internal)?,
                );
                tracing::info!(
                    kind = ?kind,
                    host = %host,
                    aliases = ?aliases,
                    repo_aliases = repo_aliases.len(),
                    auth = "admin_basic",
                    "code host configured"
                );
                return Ok(Some(crate::github::NamedCodeHost { label, kind, aliases, web, repo_aliases, host: client }));
            }
        }
        let token = match self.token_env.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            None if kind == crate::github::CodeHostKind::Forgejo => {
                std::env::var("THEORYCRAFT_FORGEJO_TOKEN").ok().filter(|t| !t.trim().is_empty())
            }
            None => None,
            Some(var) => match std::env::var(var).ok().filter(|t| !t.trim().is_empty()) {
                Some(t) => Some(t),
                None => {
                    tracing::warn!(host = %host, token_env = %var, "code host token variable is unset: repos on this host are recorded unchecked");
                    return Ok(Some(crate::github::NamedCodeHost {
                        label,
                        kind,
                        aliases,
                        web,
                        repo_aliases,
                        host: Arc::new(crate::github::Unchecked),
                    }));
                }
            },
        };
        let client: Arc<dyn crate::github::CodeHost> = match kind {
            crate::github::CodeHostKind::GitLab => Arc::new(crate::github::GitLab::new(&self.url, &label, token).map_err(AppError::internal)?),
            crate::github::CodeHostKind::Forgejo => Arc::new(crate::github::Forgejo::new(&self.url, &label, token).map_err(AppError::internal)?),
        };
        tracing::info!(kind = ?kind, host = %host, aliases = ?aliases, repo_aliases = repo_aliases.len(), "code host configured");
        Ok(Some(crate::github::NamedCodeHost { label, kind, aliases, web, repo_aliases, host: client }))
    }
}

fn default_github_api() -> String {
    "https://api.github.com".into()
}

fn default_require_run_question() -> bool { true }

fn default_db_file() -> String {
    "emcp_ledger.sqlite".into()
}
fn default_scorers_dir() -> String {
    "./scorers".into()
}
fn default_ui_dir() -> String {
    "./ui".into()
}

/// Service state shared by every handler value; filled in by the lifecycle `start` (the handlers are built before
/// the database exists).
#[derive(Clone, Default)]
pub struct Shared(Arc<SharedInner>);

#[derive(Default)]
struct SharedInner {
    svc: OnceLock<Arc<LedgerService>>,
    clarity_judge: OnceLock<Arc<dyn crate::clarity::ClarityJudge>>,
    clarity_rate_limiter: OnceLock<Arc<crate::clarity::ClarityRateLimiter>>,
    /// Multi-user: the framework's `auth.enabled`. Set when the routers are built (after the lifecycle start, before
    /// the first request); false until then and with auth off, where the ledger is single-user exactly as before.
    multi_user: OnceLock<bool>,
    /// Framework-generated OpenAPI document with the hand-mounted SSE route appended.
    openapi: OnceLock<serde_json::Value>,
    /// Compact JSON route index (~3-4 KB) served at `GET /api/v1`.
    route_index: OnceLock<serde_json::Value>,
    /// Confidential BFF browser auth helper (initialized when the HTTP router is built).
    web_auth: OnceLock<crate::web_auth::WebAuth>,
    /// Privacy-safe onboarding funnel OTLP counters + process-local snapshot mirrors.
    onboarding_metrics: crate::onboarding::OnboardingMetrics,
    /// Configured canonical HTTPS origin (`app.public_origin`), trimmed of trailing slashes.
    public_origin: OnceLock<String>,
    /// `app.person_clients`.
    person_clients: OnceLock<Vec<String>>,
}

impl Shared {
    pub fn svc(&self) -> AppResult<Arc<LedgerService>> {
        self.0.svc.get().cloned().ok_or_else(|| AppError::unavailable("the ledger is not started"))
    }

    /// The configured clarity judge for `submit_theory` (defaults to `judge_from_env()`).
    pub fn clarity_judge(&self) -> Arc<dyn crate::clarity::ClarityJudge> {
        self.0
            .clarity_judge
            .get()
            .cloned()
            .unwrap_or_else(crate::clarity::judge_from_env)
    }

    /// Per-user sliding-window rate limiter for active clarity-judge calls on `submit_theory`.
    pub fn clarity_rate_limiter(&self) -> Arc<crate::clarity::ClarityRateLimiter> {
        self.0
            .clarity_rate_limiter
            .get_or_init(|| Arc::new(crate::clarity::ClarityRateLimiter::from_env()))
            .clone()
    }

    /// Injects a custom clarity judge (primarily for tests).
    pub fn with_clarity_judge(self, judge: Arc<dyn crate::clarity::ClarityJudge>) -> Self {
        let _ = self.0.clarity_judge.set(judge);
        self
    }

    /// True when the framework's auth is on: callers are bearer-token subjects and writes need a token.
    pub fn multi_user(&self) -> bool {
        self.0.multi_user.get().copied().unwrap_or(false)
    }

    /// The OpenAPI document of registered handlers and the hand-mounted SSE route.
    pub fn openapi(&self) -> serde_json::Value {
        self.0.openapi.get().cloned().unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn set_openapi(&self, doc: serde_json::Value) {
        let _ = self.0.openapi.set(doc);
    }

    /// Compact route index for `GET /api/v1` (set by `handlers::register`).
    pub fn route_index(&self) -> serde_json::Value {
        self.0.route_index.get().cloned().unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn set_route_index(&self, doc: serde_json::Value) {
        let _ = self.0.route_index.set(doc);
    }

    pub fn web_auth(&self) -> Option<crate::web_auth::WebAuth> {
        self.0.web_auth.get().cloned()
    }

    pub(crate) fn set_web_auth(&self, wa: crate::web_auth::WebAuth) {
        let _ = self.0.web_auth.set(wa);
    }

    /// Onboarding funnel OTLP metrics recorder.
    pub fn onboarding_metrics(&self) -> &crate::onboarding::OnboardingMetrics {
        &self.0.onboarding_metrics
    }

    /// Configured canonical public origin (e.g. `https://theorycraft.gigamind.io`), if set.
    pub fn public_origin(&self) -> Option<&str> {
        self.0
            .public_origin
            .get()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Whether `claims` are of a token issued to one of `app.person_clients`.
    pub(crate) fn is_person_client(&self, claims: &serde_json::Value) -> bool {
        let azp = claims.get("azp").and_then(serde_json::Value::as_str);
        azp.is_some_and(|c| self.0.person_clients.get().is_some_and(|known| known.iter().any(|k| k == c)))
    }

    pub(crate) fn set_public_origin(&self, origin: Option<&str>) {
        if let Some(clean) = origin
            .map(str::trim)
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
        {
            let _ = self.0.public_origin.set(clean.to_string());
        }
    }
}

struct Lifecycle {
    shared: Shared,
    forwarder: tokio::sync::Mutex<Option<(Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>)>>,
    token_sweep: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AppLifecycle for Lifecycle {
    async fn start(&self, sc: &StartContext) -> AppResult<()> {
        let cfg = sc.app_config::<LedgerConfig>().clone();
        // With no legacy_owner the owner is auth.default_user: a lifecycle context carries the local principal.
        let legacy_owner = cfg.legacy_owner.clone().filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| sc.context().principal().subject.clone());
        // open_db applies the registered migrations (build_app) before it returns the handle; SQLite opens db_file,
        // PostgreSQL the app schema named for "ledger".
        let (start, db_file) = (sc.clone(), cfg.db_file.clone());
        let db = tokio::task::spawn_blocking(move || -> AppResult<LedgerDb> {
            let handle = start.open_db("ledger", &db_file)?;
            LedgerDb::open_app(handle, &legacy_owner).map_err(AppError::internal)
        })
        .await
        .map_err(AppError::internal)??;
        let mut svc = LedgerService::new(Arc::new(db), Arc::new(ScorerEngine::new(&cfg.scorers_dir))).with_validity_rules(cfg.require_run_question).with_require_benchmark_class(cfg.require_benchmark_class)
            .with_code_host(Arc::new(crate::github::GitHub::new(&cfg.github_api, cfg.github_token.clone()).map_err(AppError::internal)?));
        for host in &cfg.code_hosts {
            if let Some(h) = host.build()? {
                svc = svc.with_named_code_host(h);
            }
        }
        let svc = svc.with_run_code_hosts(cfg.run_code_hosts.clone());
        tracing::info!(run_code_hosts = ?svc.code_hosts_for(crate::service::CodeUse::Run), "hosts a run may cite");
        let svc = Arc::new(svc);

        match svc.refresh_scorer_contracts().await {
            Ok(n) => tracing::info!(changed = n, "scorer bounds contracts refreshed"),
            Err(error) => tracing::error!(%error, "scorer bounds refresh failed"),
        }

        match svc.status_guard().await {
            Ok(report) => tracing::info!(status_guard = %report, "startup status guard"),
            Err(error) => tracing::error!(%error, "startup status guard failed"),
        }

        // Events: the service queues them in order; this task publishes them to the framework stream.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        svc.set_event_sink(tx);
        let events = sc.context().events().clone();
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop2 = stop.clone();
        let task = tokio::spawn(async move {
            async fn publish(events: &emcp::EventStream, ev: crate::models::SseEvent) {
                if let Err(e) = events.publish(&ev.event_type, &ev.benchmark_id, ev.payload).await {
                    tracing::warn!(event = %ev.event_type, error = %e.message, "publishing a ledger event failed");
                }
            }
            loop {
                tokio::select! {
                    biased;
                    Some(ev) = rx.recv() => publish(&events, ev).await,
                    _ = stop2.notified() => {
                        while let Ok(ev) = rx.try_recv() {
                            publish(&events, ev).await;
                        }
                        return;
                    }
                }
            }
        });
        *self.forwarder.lock().await = Some((stop, task));
        *self.token_sweep.lock().await = crate::forgejo_push::sweep_expired_push_tokens();
        let _ = self.shared.0.clarity_judge.set(crate::clarity::judge_from_env());
        let _ = self
            .shared
            .0
            .clarity_rate_limiter
            .set(Arc::new(crate::clarity::ClarityRateLimiter::from_env()));
        let _ = self.shared.0.person_clients.set(cfg.person_clients.clone());
        let _ = self.shared.0.svc.set(svc);
        self.shared.set_public_origin(cfg.public_origin.as_deref());
        self.shared.onboarding_metrics().attach_metrics(sc.context().metrics().clone());
        crate::metrics::attach_metrics(sc.context().metrics().clone());
        Ok(())
    }

    async fn shutdown(&self, _sc: &StartContext) {
        if let Some(sweep) = self.token_sweep.lock().await.take() {
            sweep.abort();
        }
        // Requests have drained: flush the queued events into the stream before the framework closes its store.
        if let Some((stop, task)) = self.forwarder.lock().await.take() {
            stop.notify_one();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        }
    }
}

/// The server's identity. Env prefix `EMCP_LEDGER` (so `EMCP_LEDGER__SERVER__REST__BIND`, `EMCP_LEDGER__APP__DB_FILE`).
pub fn identity() -> AppIdentity {
    AppIdentity {
        name: "emcp-ledger",
        version: env!("CARGO_PKG_VERSION"),
        env_prefix: "EMCP_LEDGER",
        config_file: "emcp-ledger.yaml",
        data_dir: "./data",
    }
}

/// The framework-generated OpenAPI 3.1 document of the application `build_app` builds.
pub fn openapi_document() -> serde_json::Value {
    let mut doc = build_app().openapi_document();
    routes::add_hand_routes(&mut doc);
    doc
}

/// Builds the application.
pub fn build_app() -> App {
    build_app_with(Shared::default())
}

/// Reads an `app.<key>` scalar from the `--config <yaml>` file passed on the command line, if any.
/// Used for `AppBuilder::marketplace(...)`, which is configured before `emcp::run` parses the full config.
fn config_file_path() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" || arg == "-c" {
            return args.next().map(PathBuf::from);
        }
        if let Some(p) = arg.strip_prefix("--config=") {
            return Some(PathBuf::from(p));
        }
    }
    None
}

fn yaml_app_scalar(config_path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let mut in_app = false;
    for raw in text.lines() {
        let trimmed_start = raw.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = raw.len() - trimmed_start.len();
        if indent == 0 {
            in_app = trimmed_start == "app:" || trimmed_start.starts_with("app: #");
            continue;
        }
        if in_app {
            if let Some(rest) = trimmed_start.strip_prefix(&format!("{key}:")) {
                let val = rest.split('#').next().unwrap_or("").trim();
                let val = val.trim_matches(|c| c == '"' || c == '\'').trim();
                if !val.is_empty() && val != "null" && val != "~" {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn env_or_yaml(env_key: &str, config_path: Option<&Path>, yaml_key: &str) -> Option<String> {
    if let Ok(v) = std::env::var(env_key) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    config_path.and_then(|p| yaml_app_scalar(p, yaml_key))
}

/// Builds the EMCP marketplace configuration from `EMCP_LEDGER__APP__*` env vars or `--config` `app:` keys.
fn configure_marketplace() -> Marketplace {
    let cfg_path = config_file_path();
    let plugins_dir = env_or_yaml("EMCP_LEDGER__APP__PLUGINS_DIR", cfg_path.as_deref(), "plugins_dir")
        .map(PathBuf::from)
        .or_else(|| {
            cfg_path
                .as_deref()
                .and_then(Path::parent)
                .map(|dir| dir.join("plugins"))
                .filter(|p| p.is_dir())
        })
        .or_else(|| {
            let local = PathBuf::from("plugins");
            local.is_dir().then_some(local)
        })
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugins"));

    let mut market = Marketplace::from_directory(plugins_dir);
    if let Some(vis) = env_or_yaml("EMCP_LEDGER__APP__MARKETPLACE_VISIBILITY", cfg_path.as_deref(), "marketplace_visibility") {
        if vis.eq_ignore_ascii_case("authenticated") {
            market = market.visibility(Visibility::Authenticated);
        }
    }
    if let Some(origin) = env_or_yaml("EMCP_LEDGER__APP__PUBLIC_ORIGIN", cfg_path.as_deref(), "public_origin") {
        market = market.public_origin(origin);
    }
    if let Some(scope) = env_or_yaml("EMCP_LEDGER__APP__MARKETPLACE_PUBLISH_SCOPE", cfg_path.as_deref(), "marketplace_publish_scope") {
        market = market.publish_scope(scope);
    }
    market
}

/// Builds the application around `shared`: a caller holding a clone reaches the started ledger service
/// (`Shared::svc`), as the in-process tests do.
pub fn build_app_with(shared: Shared) -> App {
    // The MCP tool list is the ledger's own tools: no built-in webhook tools.
    let mut b = AppBuilder::new(identity())
        .instructions(include_str!("instructions.md"))
        .without_webhooks()
        .config_schema::<LedgerConfig>()
        .database_migrations("ledger", &crate::db::MIGRATIONS);
    let (registered, writes) = handlers::register(b, &shared);
    // Runner tokens (auth.api_tokens): an API-token caller may read, submit runs and gate its minter's work (handlers.rs).
    b = registered.authorizer(handlers::runner_token_policy(writes));
    let cookie_shared = shared.clone();
    b = b.rest_authenticator(move |method, _uri, headers| {
        let shared = cookie_shared.clone();
        async move {
            let Some(wa) = shared.web_auth() else {
                return emcp::RestAuthOutcome::Anonymous;
            };
            wa.authenticate_rest(&shared, &method, &headers).await
        }
    });
    let mcp_shared = shared.clone();
    b = b.mcp_observer(move |principal, _method| {
        let shared = mcp_shared.clone();
        async move {
            if !principal.authenticated {
                return;
            }
            let Ok(svc) = shared.svc() else {
                return;
            };
            let subject = principal.subject.clone();
            match tokio::task::spawn_blocking(move || svc.db.record_first_mcp_connected(&subject)).await {
                Ok(Ok(Some(outcome))) => {
                    let metrics = shared.onboarding_metrics();
                    metrics.record_first_mcp_success();
                    if outcome.created_via_web {
                        metrics.record_new_account_activated();
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "failed to record first MCP connection");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "first MCP connection task failed");
                }
            }
        }
    });
    b = b.marketplace(configure_marketplace()).skills_over_mcp();
    for name in crate::skills::SKILL_NAMES {
        let (summary, body) = get_skill_body(name).expect("built-in skill");
        b = b.skill(Skill { name, summary, body });
    }
    // Keep the compact discovery index independent from the full OpenAPI document.
    let index = shared.clone();
    b = b.resource("emcp://openapi", "openapi", "Route index: OpenAPI 3.1 document of every REST route", "application/json", move || index.openapi().to_string());
    let flags = shared.clone();
    let openapi_shared = shared.clone();
    let app = b.lifecycle(Lifecycle { shared, forwarder: Default::default(), token_sweep: Default::default() })
        .http_router(move |ctx| {
            let multi_user = ctx.config().framework.auth.enabled;
            if flags.0.multi_user.set(multi_user).is_ok() && multi_user {
                tracing::info!("multi-user: auth is on; writes need a bearer token");
            }
            let auth_cfg = &ctx.config().framework.auth;
            let subject_claim = auth_cfg
                .gateway
                .enabled
                .then(|| auth_cfg.gateway.subject_claim.clone())
                .filter(|s| !s.is_empty());
            let identity_issuer = if auth_cfg.gateway.enabled && !auth_cfg.gateway.identity_issuer.is_empty() {
                Some(auth_cfg.gateway.identity_issuer.clone())
            } else if !auth_cfg.issuer.is_empty() {
                Some(auth_cfg.issuer.clone())
            } else {
                None
            };
            let public_origin = ctx.app_config::<LedgerConfig>().public_origin.as_deref();
            flags.set_public_origin(public_origin);
            let auth_issuer = (!auth_cfg.issuer.is_empty()).then_some(auth_cfg.issuer.as_str());
            let web_auth = crate::web_auth::WebAuth::new(crate::web_auth::WebAuthConfig::from_env(
                public_origin,
                auth_issuer,
                subject_claim,
                identity_issuer,
            ));
            flags.set_web_auth(web_auth.clone());
            let ui_dir = std::path::PathBuf::from(&ctx.app_config::<LedgerConfig>().ui_dir);
            let idx_v1 = flags.clone();
            let idx_v1_slash = flags.clone();
            let oapi_alias = flags.clone();
            let auth_shared = flags.clone();
            let listened = flags.clone();
            let mine = flags.clone();
            Router::new()
                .route("/api/v1/events", get(move |State(ctx): State<CustomHttpContext>, headers: HeaderMap, Query(q): Query<events::EventsQuery>| {
                    let svc = listened.svc().ok();
                    events::events_sse(ctx, svc, headers, q)
                }))
                .route("/api/v1/me/events", get(move |State(ctx): State<CustomHttpContext>, who: Option<Extension<Arc<emcp::Principal>>>, headers: HeaderMap, Query(q): Query<me::MyEventsQuery>| {
                    let key = headers.get("x-listen-key").and_then(|k| k.to_str().ok()).map(str::to_owned);
                    me::my_events(ctx, mine, who.map(|w| w.0), key, q.limit)
                }))
                .with_state(ctx)
                .route("/api/v1", get(move || {
                    let body = idx_v1.route_index();
                    async move { emcp::axum::Json(body) }
                }))
                .route("/api/v1/", get(move || {
                    let body = idx_v1_slash.route_index();
                    async move { emcp::axum::Json(body) }
                }))
                .route("/openapi.json", get(move || {
                    let body = oapi_alias.openapi();
                    async move { emcp::axum::Json(body) }
                }))
                .merge(crate::web_auth::web_auth_router(auth_shared, web_auth))
                .merge(crate::ui::ui_router(ui_dir, flags.clone()))
        })
        // Theorycraft retains its long-standing `openapi` tool, resource, and both REST aliases;
        // generate their document with App::openapi_document but leave the framework's duplicate
        // auto-mounted discovery surfaces disabled.
        .api_discovery(false)
        .build()
        .expect("valid registry");
    let mut doc = app.openapi_document();
    routes::add_hand_routes(&mut doc);
    openapi_shared.set_openapi(doc);
    app
}
