//! Per-user Forgejo push token provisioning (`get_repo_push_token` / `POST /api/v1/forgejo/push-token`).
//!
//! Security model (per-user fork / personal repo):
//! - Never grants write access to `{org}/{repo}` (e.g. `theorycraft/research`).
//! - Resolves the authenticated caller's existing Forgejo user strictly via:
//!   1. Authoritative OIDC link (`source_id == oidc_source_id && login_name == oidc_sub`), else
//!   2. Verified email fallback (`email_verified == true` and case-insensitive email match).
//!   Refuses with `FORGEJO_ACCOUNT_NOT_LINKED` if no matching Forgejo account exists — NEVER auto-creates
//!   a Forgejo user from a bare WorkOS ID (`user_*`) or synthetic `@users.theorycraft.local` email.
//! - Optionally adds `<username>` to a read-only team (`THEORYCRAFT_FORGEJO_READ_TEAM`, `permission: "read"`)
//!   on `{org}/{repo}` when configured so they can fork a private upstream repo.
//! - Makes the upstream repo first when it is a research question's and is missing (`ensure_question_repo`): public, in
//!   `{org}`, by the service itself. No other name is ever made there, and one that exists is never changed.
//! - Ensures personal repo `<username>/{repo}` exists by forking `{upstream_owner}/{upstream_repo}` into
//!   `<username>`'s namespace.
//! - Leaves the push tokens `<username>` already holds alone until they expire: several agents of one person push at the
//!   same time. Forgejo gives an access token no expiry of its own, so the time is in the token's name (`tc-push-exp<unix>-*`)
//!   and this server ends it: a mint deletes the caller's expired ones, and `sweep_expired_push_tokens` everybody's.
//! - Mints a short-lived token scoped strictly to `["write:repository"]` (default 4h, clamped 1..=12h)
//!   and emits exactly one `tracing::info!` audit line (`user`, `repo`, `upstream_repo`, `expires_at`,
//!   `token_id`) — never logging admin credentials or minted token values.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use chrono::{SecondsFormat, Utc};
use reqwest::RequestBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::github::encode_project_path;

pub const DEFAULT_FORGEJO_URL: &str = "https://git.theorycraft.gigamind.io";
pub const DEFAULT_FORGEJO_ORG: &str = "theorycraft";
pub const DEFAULT_FORGEJO_REPO: &str = "research";
pub const DEFAULT_FORGEJO_ISSUES_REPO: &str = "theorycraft/theorycraft";
pub const DEFAULT_ISSUES_LIMIT: u32 = 20;
pub const MAX_ISSUES_LIMIT: u32 = 50;
pub const DEFAULT_TTL_HOURS: u32 = 4;
pub const MIN_TTL_HOURS: u32 = 1;
pub const MAX_TTL_HOURS: u32 = 12;
pub const TOKEN_NAME_PREFIX: &str = "tc-push-";
const SWEEP_EVERY: Duration = Duration::from_secs(600);
pub const DEFAULT_FORGEJO_HTTP_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_REPORT_ISSUE_TIMEOUT_SECS: u64 = 15;

// Input for `get_repo_push_token` / `POST /api/v1/forgejo/push-token`.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct ForgejoPushTokenReq {
    /// Requested token lifetime in hours (default 4, clamped to 1..=12).
    #[serde(default)]
    pub ttl_hours: Option<u32>,
    /// Optional upstream Forgejo repository to fork into the caller's personal namespace
    /// (`"<owner>/<repo>"` or bare `"<repo>"`, which defaults owner to `THEORYCRAFT_FORGEJO_ORG`,
    /// default `"theorycraft"`). Defaults to `{org}/{default_repo}` (`theorycraft/research`).
    /// Never grants write access to the upstream repository.
    #[serde(default)]
    pub upstream_repo: Option<String>,
    /// Optional name of a new private repository to make in the caller's own account (a bare name such as `"my-bench"`,
    /// with no owner). A private repository of that name already there is used as it is; a public one is refused. Hidden
    /// benchmark items belong in a private repository. Do not send it with `upstream_repo`.
    #[serde(default)]
    pub new_private_repo: Option<String>,
}

/// Output of `get_repo_push_token` / `POST /api/v1/forgejo/push-token`.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct ForgejoPushTokenResp {
    /// Provisioned Forgejo username.
    pub username: String,
    /// Short-lived Forgejo personal access token (scoped to `write:repository` only).
    pub token: String,
    /// UTC RFC3339 expiry timestamp.
    pub expires_at: String,
    /// Token lifetime in seconds.
    pub expires_in_seconds: u64,
    /// Token lifetime in hours.
    pub expires_in_hours: u64,
    /// The caller's own repository (`{username}/{repo}`), where it pushes: its copy of the upstream one, or the private one.
    pub fork: String,
    /// Forgejo host (authority, e.g. `git.theorycraft.gigamind.io`).
    pub host: String,
    /// User's personal push repository URL (`{base}/{username}/{repo}.git`).
    pub repo_url: String,
    /// Read-only upstream repository URL (`{base}/{org}/{repo}.git`). Left out for a private repository, which has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream_url: String,
    /// Scopes granted to the minted token (`["write:repository"]`).
    pub scopes: Vec<String>,
}

impl fmt::Debug for ForgejoPushTokenResp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForgejoPushTokenResp")
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("expires_in_seconds", &self.expires_in_seconds)
            .field("host", &self.host)
            .field("repo_url", &self.repo_url)
            .field("upstream_url", &self.upstream_url)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Authenticated caller identity extracted from live OAuth JWT claims or the persisted `users` link.
#[derive(Debug, Clone)]
pub struct CallerIdentity {
    /// Authenticated Theorycraft user id (`principal.subject`, e.g. WorkOS `user_...`).
    pub subject: String,
    /// Authoritative OIDC subject (`claims["sub"]`, e.g. Keycloak UUID) when known.
    pub oidc_sub: Option<String>,
    /// Caller's email address when known.
    pub email: Option<String>,
    /// True ONLY when `email_verified` was explicitly `true` in OAuth JWT claims.
    pub email_verified: bool,
}

/// Server-side Forgejo admin provisioning configuration (loaded from environment variables).
#[derive(Clone)]
pub struct ForgejoPushConfig {
    pub base_url: String,
    pub admin_token: Option<String>,
    pub admin_basic: Option<(String, String)>,
    pub org: String,
    pub repo: String,
    /// Optional read-only team on `{org}/{repo}` (e.g. while upstream is private). Never write.
    pub read_team: Option<String>,
    /// Optional Forgejo OIDC auth source ID (> 0) for binding auto-created users to Keycloak.
    pub oidc_source_id: Option<i64>,
}

impl fmt::Debug for ForgejoPushConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForgejoPushConfig")
            .field("base_url", &self.base_url)
            .field("admin_token", &self.admin_token.as_ref().map(|_| "<redacted>"))
            .field("admin_basic", &self.admin_basic.as_ref().map(|(u, _)| (u, "<redacted>")))
            .field("org", &self.org)
            .field("repo", &self.repo)
            .field("read_team", &self.read_team)
            .field("oidc_source_id", &self.oidc_source_id)
            .finish()
    }
}

#[derive(Debug)]
pub enum ForgejoPushError {
    NotConfigured(String),
    InvalidIdentity(String),
    InvalidInput(String),
    AccountNotLinked(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    UpstreamTimeout { step: &'static str, message: String },
    UpstreamStep { step: &'static str, message: String },
    Upstream(String),
}

impl fmt::Display for ForgejoPushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(m)
            | Self::InvalidIdentity(m)
            | Self::InvalidInput(m)
            | Self::AccountNotLinked(m)
            | Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::Conflict(m)
            | Self::UpstreamTimeout { message: m, .. }
            | Self::UpstreamStep { message: m, .. }
            | Self::Upstream(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ForgejoPushError {}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Per-request Forgejo HTTP timeout (default 10s, overridable via `THEORYCRAFT_FORGEJO_HTTP_TIMEOUT_MS`,
/// clamped to 100..=30_000 ms).
pub fn forgejo_http_timeout_from_env() -> Duration {
    non_empty_env("THEORYCRAFT_FORGEJO_HTTP_TIMEOUT_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(100, 30_000)))
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_FORGEJO_HTTP_TIMEOUT_SECS))
}

/// Total server-side timeout for `report_issue` across `user_lookup`, `label_lookup`, and `create_issue`
/// (default 15s, overridable via `THEORYCRAFT_REPORT_ISSUE_TIMEOUT_MS`, clamped to 100..=45_000 ms).
pub fn report_issue_timeout_from_env() -> Duration {
    non_empty_env("THEORYCRAFT_REPORT_ISSUE_TIMEOUT_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(100, 45_000)))
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_REPORT_ISSUE_TIMEOUT_SECS))
}

impl ForgejoPushConfig {
    /// Loads Forgejo config from environment variables without requiring admin credentials
    /// (used for public read-only endpoints such as `list_issues`).
    pub fn from_env_optional_admin() -> Result<Self, ForgejoPushError> {
        let raw_url = non_empty_env("THEORYCRAFT_FORGEJO_URL")
            .or_else(|| non_empty_env("FORGEJO_BASE_URL"))
            .unwrap_or_else(|| DEFAULT_FORGEJO_URL.to_string());
        let base_url = normalize_base_url(&raw_url);
        if base_url.is_empty() {
            return Err(ForgejoPushError::NotConfigured("THEORYCRAFT_FORGEJO_URL is empty".into()));
        }

        let admin_token = non_empty_env("THEORYCRAFT_FORGEJO_ADMIN_TOKEN");
        let admin_user = non_empty_env("THEORYCRAFT_FORGEJO_ADMIN_USER");
        let admin_pass = non_empty_env("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
        let admin_basic = match (admin_user, admin_pass) {
            (Some(u), Some(p)) => Some((u, p)),
            _ => None,
        };

        let org = non_empty_env("THEORYCRAFT_FORGEJO_ORG")
            .map(|s| s.trim_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_FORGEJO_ORG.to_string());
        let repo = non_empty_env("THEORYCRAFT_FORGEJO_REPO")
            .or_else(|| non_empty_env("THEORYCRAFT_FORGEJO_WRITE_REPO"))
            .map(|s| s.trim_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_FORGEJO_REPO.to_string());
        let read_team = non_empty_env("THEORYCRAFT_FORGEJO_READ_TEAM");
        let oidc_source_id = non_empty_env("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID")
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&id| id > 0);

        Ok(Self {
            base_url,
            admin_token,
            admin_basic,
            org,
            repo,
            read_team,
            oidc_source_id,
        })
    }

    /// Loads provisioning config from environment variables (requires admin credentials).
    pub fn from_env() -> Result<Self, ForgejoPushError> {
        let cfg = Self::from_env_optional_admin()?;
        if cfg.admin_token.is_none() && cfg.admin_basic.is_none() {
            return Err(ForgejoPushError::NotConfigured(
                "Forgejo push token provisioning is not configured (set THEORYCRAFT_FORGEJO_ADMIN_TOKEN \
                 or THEORYCRAFT_FORGEJO_ADMIN_USER + THEORYCRAFT_FORGEJO_ADMIN_PASSWORD)"
                    .into(),
            ));
        }
        Ok(cfg)
    }

    pub fn host(&self) -> String {
        let rest = self.base_url.split_once("://").map_or(self.base_url.as_str(), |(_, r)| r);
        let authority = rest.split('/').next().unwrap_or("");
        authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase()
    }
}

/// Resolves the Forgejo issues repository `(owner, repo)` from `THEORYCRAFT_FORGEJO_ISSUES_REPO`
/// (defaulting to `DEFAULT_FORGEJO_ISSUES_REPO`, `"theorycraft/theorycraft"`).
pub fn issues_repo_from_env(default_org: &str) -> Result<(String, String), ForgejoPushError> {
    let raw = non_empty_env("THEORYCRAFT_FORGEJO_ISSUES_REPO")
        .unwrap_or_else(|| DEFAULT_FORGEJO_ISSUES_REPO.to_string());
    let (owner, repo, _) = parse_upstream_repo(Some(&raw), default_org, "theorycraft")?;
    Ok((owner, repo))
}

fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    trimmed.strip_suffix("/api/v1").unwrap_or(trimmed).trim_end_matches('/').to_string()
}

fn valid_repo_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains("..")
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The name in `new_private_repo`: a repository name alone, so that it can only be one of the caller's own.
fn parse_private_repo_name(raw: &str) -> Result<String, ForgejoPushError> {
    let name = raw.trim();
    if !valid_repo_segment(name) {
        return Err(ForgejoPushError::InvalidInput(format!(
            "invalid new_private_repo {name:?}: a repository name alone (no owner), with alphanumeric, '-', '_', '.' only"
        )));
    }
    Ok(name.to_string())
}

/// Whether what Forgejo answered is `{username}/{name}` itself (not where a renamed or moved repository now leads) and
/// is private. Anything it does not say counts as no.
fn require_own_private(repo: &serde_json::Value, username: &str, name: &str) -> Result<(), ForgejoPushError> {
    let want = format!("{username}/{name}");
    if !repo["full_name"].as_str().is_some_and(|full| full.eq_ignore_ascii_case(&want)) {
        return Err(ForgejoPushError::Conflict(format!("{want} leads to another repository; choose another name")));
    }
    if repo["private"].as_bool() != Some(true) {
        return Err(ForgejoPushError::Conflict(format!("{want} already exists and is not private; choose another name")));
    }
    Ok(())
}

/// Parses and strictly validates optional `upstream_repo` (`"<owner>/<repo>"` or bare `"<repo>"`).
/// Returns `(owner, repo, is_explicit)`.
pub fn parse_upstream_repo(
    raw: Option<&str>,
    default_org: &str,
    default_repo: &str,
) -> Result<(String, String, bool), ForgejoPushError> {
    let Some(s) = raw else {
        return Ok((default_org.to_string(), default_repo.to_string(), false));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(ForgejoPushError::InvalidInput(
            "upstream_repo must not be empty (expected \"<owner>/<repo>\" or \"<repo>\")".into(),
        ));
    }
    if trimmed.contains('?') || trimmed.contains('#') || trimmed.contains('\\') || trimmed.chars().any(char::is_whitespace) {
        return Err(ForgejoPushError::InvalidInput(format!(
            "invalid upstream_repo {trimmed:?}: must be \"<owner>/<repo>\" or \"<repo>\" with alphanumeric, '-', '_', '.' only"
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    let (owner, repo) = match parts.as_slice() {
        [repo] => (default_org, *repo),
        [owner, repo] => (*owner, *repo),
        _ => {
            return Err(ForgejoPushError::InvalidInput(format!(
                "invalid upstream_repo {trimmed:?}: expected \"<owner>/<repo>\" or \"<repo>\""
            )));
        }
    };
    if !valid_repo_segment(owner) || !valid_repo_segment(repo) {
        return Err(ForgejoPushError::InvalidInput(format!(
            "invalid upstream_repo {trimmed:?}: owner and repo must be non-empty alphanumeric/'-'/'_'/' .' without '..'"
        )));
    }
    Ok((owner.to_string(), repo.to_string(), true))
}

/// Validates a pair of Forgejo path segments (`owner`, `repo`).
pub fn validate_repo_owner_name(owner: &str, repo: &str) -> Result<(String, String), ForgejoPushError> {
    let owner = owner.trim();
    let repo = repo.trim();
    if !valid_repo_segment(owner) || !valid_repo_segment(repo) {
        return Err(ForgejoPushError::InvalidInput(format!(
            "invalid repository {owner:?}/{repo:?}: owner and repo must be non-empty alphanumeric/'-'/'_'/'.' without '..'"
        )));
    }
    Ok((owner.to_string(), repo.to_string()))
}

/// Extracts `(owner, repo)` from a Forgejo repository URL when its host matches `forgejo_host`.
/// Supports `https://host/owner/repo[.git]`, `http://host/owner/repo[.git]`, `ssh://git@host/owner/repo[.git]`,
/// and SCP-style `git@host:owner/repo[.git]`. Returns `None` for other hosts (e.g. GitHub) or malformed URLs.
pub fn parse_forgejo_repo_url(raw: &str, forgejo_host: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let want_host = forgejo_host.trim().to_ascii_lowercase();
    if want_host.is_empty() {
        return None;
    }
    let want_host_no_port = want_host.split_once(':').map_or(want_host.as_str(), |(h, _)| h);

    let (host, path) = if let Some((_, rest)) = trimmed.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase();
        (host, path)
    } else if let Some((left, path)) = trimmed.split_once(':') {
        if left.contains('/') {
            return None;
        }
        let host = left.rsplit_once('@').map_or(left, |(_, h)| h).to_ascii_lowercase();
        (host, path)
    } else {
        return None;
    };

    let host_no_port = host.split_once(':').map_or(host.as_str(), |(h, _)| h);
    if host != want_host && !(host_no_port == want_host_no_port && (host == host_no_port || want_host == want_host_no_port)) {
        return None;
    }

    let clean_path = path.trim_matches('/');
    let clean_path = clean_path.strip_suffix(".git").unwrap_or(clean_path);
    let mut parts = clean_path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !valid_repo_segment(owner) || !valid_repo_segment(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

// Input for `list_repo_pull_requests` / `GET /api/v1/profile/pull-requests`.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct ListRepoPullRequestsReq {
    /// Optional repository filter (`"<owner>/<repo>"` or bare `"<repo>"`, which defaults owner to
    /// `THEORYCRAFT_FORGEJO_ORG`). Must be a repo owned by the authenticated caller.
    #[serde(default)]
    pub repo: Option<String>,
    /// Include draft pull requests (`draft == true`). Defaults to `false` (drafts excluded from both
    /// `pull_requests` and `count`).
    #[serde(default)]
    pub include_drafts: Option<bool>,
}

/// One open pull request awaiting review on a caller-owned Forgejo repository.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RepoPullRequestSummary {
    pub repo: String,
    pub repo_kind: String,
    pub entity_id: String,
    pub number: u64,
    pub title: String,
    pub author: String,
    pub state: String,
    pub draft: bool,
    pub head_repo: String,
    pub head_branch: String,
    pub base_branch: String,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Output of `list_repo_pull_requests` / `GET /api/v1/profile/pull-requests`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListRepoPullRequestsResp {
    pub username: String,
    pub count: usize,
    pub pull_requests: Vec<RepoPullRequestSummary>,
}

// Input for `get_pull_request` / `GET /api/v1/forgejo/pulls/{owner}/{repo}/{number}`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetPullRequestReq {
    /// Forgejo repository owner/org (e.g. `"theorycraft"` or `"duane"`).
    pub owner: String,
    /// Forgejo repository name (e.g. `"Q4"` or `"theory-yield-q4"`).
    pub repo: String,
    /// Pull request number (>= 1).
    pub number: u64,
}

/// One changed file in a Forgejo pull request.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestChangedFile {
    pub filename: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub changes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_filename: Option<String>,
}

/// Output of `get_pull_request` / `GET /api/v1/forgejo/pulls/{owner}/{repo}/{number}`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestDetailResp {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub author: String,
    pub state: String,
    pub draft: bool,
    pub mergeable: bool,
    pub head_repo: String,
    pub head_branch: String,
    pub base_branch: String,
    pub url: String,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub files: Vec<PullRequestChangedFile>,
    pub created_at: String,
    pub updated_at: String,
}

// Input for `merge_pull_request` / `POST /api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct MergePullRequestReq {
    /// Forgejo repository owner/org (e.g. `"theorycraft"` or `"duane"`).
    pub owner: String,
    /// Forgejo repository name (e.g. `"Q4"` or `"theory-yield-q4"`).
    pub repo: String,
    /// Pull request number (>= 1).
    pub number: u64,
    /// Merge strategy: `"merge"` (default), `"squash"`, or `"rebase"`.
    #[serde(default)]
    pub method: Option<String>,
    /// Delete the head branch after merge (default `false`).
    #[serde(default)]
    pub delete_branch_after_merge: Option<bool>,
}

/// Output of `merge_pull_request` / `POST /api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MergePullRequestResp {
    pub ok: bool,
    pub applied: bool,
    /// The pull request's state now: merged.
    pub state: String,
    pub merged: bool,
    pub repo: String,
    pub number: u64,
    pub method: String,
    pub merged_by: String,
    pub delete_branch_after_merge: bool,
    pub note: String,
}

/// A caller-owned Forgejo repository paired with its ledger entity metadata.
#[derive(Debug, Clone)]
pub struct OwnedRepoTarget {
    pub owner: String,
    pub repo: String,
    pub repo_kind: String,
    pub entity_id: String,
}

#[derive(Deserialize)]
struct ForgejoUser {
    login: String,
    #[serde(default)]
    login_name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    source_id: i64,
}

#[derive(Deserialize)]
struct ForgejoTeam {
    id: i64,
    name: String,
}

/// Whether a token is a push token whose time, which its name holds, is over. One that names no time counts as over.
fn push_token_expired(name: &str, now: i64) -> bool {
    let Some(rest) = name.strip_prefix(TOKEN_NAME_PREFIX) else { return false };
    let until = rest.strip_prefix("exp").and_then(|r| r.split('-').next()).and_then(|t| t.parse::<i64>().ok());
    until.is_none_or(|t| t <= now)
}

/// Ends push tokens when their time is over, for as long as the server runs: every ten minutes, the first time after one.
/// None when this server mints none.
pub fn sweep_expired_push_tokens() -> Option<tokio::task::JoinHandle<()>> {
    let provisioner = ForgejoPushProvisioner::new(ForgejoPushConfig::from_env().ok()?).ok()?;
    Some(tokio::spawn(async move {
        let mut wait = Duration::from_secs(60);
        loop {
            tokio::time::sleep(wait).await;
            wait = SWEEP_EVERY;
            match provisioner.remove_expired_push_tokens().await {
                Ok(0) => {}
                Ok(removed) => tracing::info!(removed, "expired push tokens removed"),
                Err(error) => tracing::warn!(%error, "expired push tokens were not removed"),
            }
        }
    }))
}

#[derive(Deserialize)]
struct ForgejoToken {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    sha1: String,
}

#[derive(Deserialize, Default)]
struct ForgejoPrUser {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize, Default)]
struct ForgejoPrRepoRef {
    #[serde(default)]
    full_name: String,
}

#[derive(Deserialize, Default)]
struct ForgejoPrBranch {
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    repo: Option<ForgejoPrRepoRef>,
}

#[derive(Deserialize)]
struct ForgejoPullRequest {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    mergeable: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    user: ForgejoPrUser,
    #[serde(default)]
    head: ForgejoPrBranch,
    #[serde(default)]
    base: ForgejoPrBranch,
    #[serde(default)]
    additions: Option<u64>,
    #[serde(default)]
    deletions: Option<u64>,
    #[serde(default)]
    changed_files: Option<u64>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

#[derive(Deserialize)]
struct ForgejoChangedFile {
    #[serde(default)]
    filename: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
    #[serde(default)]
    changes: u64,
    #[serde(default)]
    previous_filename: Option<String>,
}

#[derive(Deserialize)]
struct ForgejoApiErrorBody {
    #[serde(default)]
    message: String,
}

// Input for `list_issues` / `GET /api/v1/issues`.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct ListIssuesReq {
    /// Optional search query to filter issues (useful for duplicate checks before filing).
    #[serde(default)]
    pub q: Option<String>,
    /// Issue state filter: `"open"` (default), `"closed"`, or `"all"`.
    #[serde(default)]
    pub state: Option<String>,
    /// Maximum number of issues to return (default 20, clamped to 1..=50).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Summary of one Forgejo issue returned by `list_issues`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IssueSummary {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub author: String,
    pub labels: Vec<String>,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Output of `list_issues` / `GET /api/v1/issues`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListIssuesResp {
    pub repo: String,
    pub count: usize,
    pub issues: Vec<IssueSummary>,
}

// Input for `report_issue` / `POST /api/v1/issues`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReportIssueReq {
    /// Concise issue title (required, non-empty).
    pub title: String,
    /// Issue description and reproduction details (required, non-empty; never include tokens or secrets).
    pub body: String,
    /// Optional MCP tool name or REST route related to this issue (e.g. `"record_run"` or `"POST /api/v1/runs"`).
    #[serde(default)]
    pub tool_or_route: Option<String>,
    /// Optional server `request_id` associated with a failure.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Optional label names (e.g. `["bug"]` or `["enhancement"]`).
    #[serde(default)]
    pub labels: Option<Vec<String>>,
}

/// Output of `report_issue` / `POST /api/v1/issues`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReportIssueResp {
    pub ok: bool,
    pub applied: bool,
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub state: String,
    pub author: String,
    pub url: String,
    pub created_at: String,
}

#[derive(Deserialize)]
struct ForgejoLabel {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct ForgejoIssue {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    user: ForgejoPrUser,
    #[serde(default)]
    labels: Vec<ForgejoLabel>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '=' | '+' | '/')
}

fn looks_like_jwt(tok: &str) -> bool {
    let mut parts = tok.split('.');
    let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    h.starts_with("eyJ") && h.len() >= 10 && p.len() >= 10 && s.len() >= 10
}

/// Redacts accidentally pasted bearer tokens, API keys (`emcp_pat_*`, `ghp_*`, `gho_*`, `glpat-*`),
/// Forgejo `Authorization: token ...` headers, and JWTs from issue text before filing.
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let len = input.len();
    let mut i = 0;

    while i < len {
        let rest = &input[i..];
        let rest_bytes = rest.as_bytes();

        // Redact "Bearer <token>" (case-insensitive; compare raw bytes so multi-byte UTF-8 never panics)
        if rest_bytes.len() > 7 && rest_bytes[..7].eq_ignore_ascii_case(b"bearer ") {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let after = &rest[7..];
                let ws_len: usize = after.chars().take_while(|c| *c == ' ' || *c == '\t').map(char::len_utf8).sum();
                let tok_slice = &after[ws_len..];
                let tok_len: usize = tok_slice.chars().take_while(|c| is_token_char(*c)).map(char::len_utf8).sum();
                if tok_len >= 6 {
                    out.push_str(&rest[..7 + ws_len]);
                    out.push_str("<redacted>");
                    i += 7 + ws_len + tok_len;
                    continue;
                }
            }
        }

        // Redact "Authorization: token <token>" or "token <hex/pat>" (byte comparison is UTF-8 boundary safe)
        if rest_bytes.len() > 6 && rest_bytes[..6].eq_ignore_ascii_case(b"token ") {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let after = &rest[6..];
                let tok_len: usize = after.chars().take_while(|c| is_token_char(*c)).map(char::len_utf8).sum();
                let tok = &after[..tok_len];
                // Only redact when it looks like a real secret token (>= 16 chars, no spaces)
                if tok_len >= 16 && (tok.starts_with("emcp_pat_") || tok.chars().all(|c| c.is_ascii_hexdigit()) || tok.len() >= 24) {
                    out.push_str(&rest[..6]);
                    out.push_str("<redacted>");
                    i += 6 + tok_len;
                    continue;
                }
            }
        }

        // Redact known token prefixes (`emcp_pat_`, `ghp_`, `gho_`, `glpat-`) and JWTs (`eyJ...`)
        let prev_ok = i == 0 || !is_token_char(input[..i].chars().next_back().unwrap_or(' '));
        if prev_ok {
            let tok_len: usize = rest.chars().take_while(|c| is_token_char(*c)).map(char::len_utf8).sum();
            let tok = &rest[..tok_len];
            let is_known_prefix = (tok.starts_with("emcp_pat_") && tok.len() > "emcp_pat_".len())
                || (tok.starts_with("ghp_") && tok.len() >= 16)
                || (tok.starts_with("gho_") && tok.len() >= 16)
                || (tok.starts_with("glpat-") && tok.len() >= 16);
            if is_known_prefix || looks_like_jwt(tok) {
                out.push_str("<redacted>");
                i += tok_len;
                continue;
            }
        }

        // Advance one UTF-8 char
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Formats an issue body with a clean diagnostics footer, redacting any accidentally included secrets.
pub fn format_issue_body(
    body: &str,
    caller_username: &str,
    tool_or_route: Option<&str>,
    request_id: Option<&str>,
) -> String {
    let clean_body = redact_secrets(body.trim());
    let mut formatted = format!("{clean_body}\n\n---\n### Diagnostics\n- Reported via Theorycraft\n- Caller: `{caller_username}`\n");
    if let Some(tr) = tool_or_route.map(str::trim).filter(|s| !s.is_empty()) {
        let clean_tr = redact_secrets(tr);
        formatted.push_str(&format!("- Tool/Route: `{clean_tr}`\n"));
    }
    if let Some(rid) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
        let clean_rid = redact_secrets(rid);
        formatted.push_str(&format!("- Request ID: `{clean_rid}`\n"));
    }
    formatted
}

/// A research question's repo: where the ledger says it is, and the first README it gets if it has to be made.
#[derive(Debug, Clone)]
pub struct QuestionRepo {
    pub owner: String,
    pub repo: String,
    pub default_branch: String,
    pub title: String,
    pub readme: String,
}

impl QuestionRepo {
    /// What `upstream_repo` takes to name it.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// A repo that is on Forgejo, by who can read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundRepo {
    Public,
    Private,
}

/// How often to look again for a repo that Forgejo says is taken: while another caller's is being made, it is not shown.
const LOOKS_AFTER_CONFLICT: usize = 10;
const BETWEEN_LOOKS: Duration = Duration::from_millis(200);

pub struct ForgejoPushProvisioner {
    client: reqwest::Client,
    cfg: ForgejoPushConfig,
}

impl ForgejoPushProvisioner {
    pub fn new(cfg: ForgejoPushConfig) -> Result<Self, ForgejoPushError> {
        Self::with_timeout(cfg, forgejo_http_timeout_from_env())
    }

    pub fn with_timeout(cfg: ForgejoPushConfig, http_timeout: Duration) -> Result<Self, ForgejoPushError> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(http_timeout.min(Duration::from_secs(5)))
            .timeout(http_timeout)
            .build()
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo HTTP client init failed: {}", e.without_url())))?;
        Ok(Self { client, cfg })
    }

    pub fn config(&self) -> &ForgejoPushConfig {
        &self.cfg
    }

    fn apply_admin_auth(&self, req: RequestBuilder) -> RequestBuilder {
        if let Some(tok) = &self.cfg.admin_token {
            req.header("Authorization", format!("token {tok}"))
        } else if let Some((user, pass)) = &self.cfg.admin_basic {
            req.basic_auth(user, Some(pass))
        } else {
            req
        }
    }

    /// Auth for user-scoped endpoints (`/api/v1/users/{u}/tokens`, `/api/v1/repos/{org}/{repo}/forks`,
    /// `/api/v1/user/repos`) acting on behalf of `username` via Forgejo's `Sudo` header.
    /// Uses Basic auth + `Sudo` when `admin_basic` is configured (Forgejo `/users/{u}/tokens` compatibility),
    /// otherwise `Authorization: token <admin_token>` + `Sudo`.
    fn apply_sudo_auth(&self, req: RequestBuilder, username: &str) -> RequestBuilder {
        let req = req.header("Sudo", username);
        if let Some((user, pass)) = &self.cfg.admin_basic {
            req.basic_auth(user, Some(pass))
        } else if let Some(tok) = &self.cfg.admin_token {
            req.header("Authorization", format!("token {tok}"))
        } else {
            req
        }
    }

    /// Runs the full per-user provisioning and short-lived token mint flow.
    pub async fn mint_push_token(
        &self,
        caller: &CallerIdentity,
        req: &ForgejoPushTokenReq,
    ) -> Result<ForgejoPushTokenResp, ForgejoPushError> {
        self.mint_push_token_for(caller, req, None).await
    }

    /// [`Self::mint_push_token`], where `question` is the question's repo that `req.upstream_repo` names, if it names one.
    /// That repo is made first when it is missing.
    pub async fn mint_push_token_for(
        &self,
        caller: &CallerIdentity,
        req: &ForgejoPushTokenReq,
        question: Option<&QuestionRepo>,
    ) -> Result<ForgejoPushTokenResp, ForgejoPushError> {
        if caller.subject.trim().is_empty() {
            return Err(ForgejoPushError::InvalidIdentity("authenticated caller has an empty subject".into()));
        }

        let private_repo = req.new_private_repo.as_deref().map(parse_private_repo_name).transpose()?;
        if private_repo.is_some() && req.upstream_repo.is_some() {
            return Err(ForgejoPushError::InvalidInput("send upstream_repo or new_private_repo, not both".into()));
        }
        let (upstream_owner, upstream_repo, explicit_upstream) =
            parse_upstream_repo(req.upstream_repo.as_deref(), &self.cfg.org, &self.cfg.repo)?;
        // Forgejo names are the same in any case: go by the one the ledger records.
        let (upstream_owner, upstream_repo) = match question {
            Some(q) => (q.owner.clone(), q.repo.clone()),
            None => (upstream_owner, upstream_repo),
        };

        // 1. Strictly resolve existing Forgejo user (OIDC link first, then verified email; never auto-create).
        let username = self.resolve_user(caller).await?;

        // 1a. A question's repo that is not there yet is made now, for a caller who can fork it.
        let found = match question {
            Some(q) => Some(self.ensure_question_repo(q).await?),
            None => None,
        };

        // 2. Optional read-only team membership on `{org}/{repo}` (NEVER write).
        if let Some(read_team) = self.cfg.read_team.as_deref()
            && private_repo.is_none()
            && upstream_owner.eq_ignore_ascii_case(&self.cfg.org)
        {
            self.ensure_read_team_member(read_team, &upstream_repo, &username).await?;
        }

        // 3. Ensure the repository to push to: the private one asked for, else `{username}/{upstream_repo}` (forked from
        //    `{upstream_owner}/{upstream_repo}`).
        match private_repo.as_deref() {
            Some(name) => self.ensure_private_repo(&username, name).await?,
            None => match self.ensure_personal_repo(&username, &upstream_owner, &upstream_repo, explicit_upstream).await {
                Err(ForgejoPushError::NotFound(_)) if found == Some(FoundRepo::Private) => {
                    return Err(ForgejoPushError::Conflict(format!(
                        "{upstream_owner}/{upstream_repo} is a private repo that you cannot read, so it cannot be forked. It was left as it is; \
                         whoever runs this Forgejo can make it public"
                    )));
                }
                done => done?,
            },
        }

        // 4. Delete this user's expired push tokens. A live one may be another agent's: it stays.
        self.remove_expired_push_tokens_of(&username, Utc::now().timestamp()).await?;

        // 5. Mint a fresh short-lived `write:repository`-only token.
        let ttl_hours = req.ttl_hours.unwrap_or(DEFAULT_TTL_HOURS).clamp(MIN_TTL_HOURS, MAX_TTL_HOURS);
        let expires_in_seconds = u64::from(ttl_hours) * 3600;
        let exp_dt = Utc::now() + chrono::Duration::hours(i64::from(ttl_hours));
        let exp_unix = exp_dt.timestamp();
        let expires_at = exp_dt.to_rfc3339_opts(SecondsFormat::Secs, true);
        let rand_suffix = &Uuid::new_v4().simple().to_string()[..8];
        let token_name = format!("{TOKEN_NAME_PREFIX}exp{exp_unix}-{rand_suffix}");

        let minted = self.create_user_token(&username, &token_name).await?;

        let repo = private_repo.clone().unwrap_or_else(|| upstream_repo.clone());
        let personal_repo = format!("{username}/{repo}");
        let upstream_full = match private_repo {
            Some(_) => String::new(),
            None => format!("{upstream_owner}/{upstream_repo}"),
        };
        // Exactly one audit log line per mint — NEVER logs the token value.
        tracing::info!(
            user = %username,
            repo = %personal_repo,
            upstream_repo = %upstream_full,
            expires_at = %expires_at,
            token_id = minted.id,
            "minted forgejo push token"
        );

        Ok(ForgejoPushTokenResp {
            username: username.clone(),
            token: minted.sha1,
            expires_at,
            expires_in_seconds,
            expires_in_hours: expires_in_seconds / 3600,
            fork: personal_repo,
            host: self.cfg.host(),
            repo_url: format!("{}/{}/{}.git", self.cfg.base_url, username, repo),
            upstream_url: match private_repo {
                Some(_) => String::new(),
                None => format!("{}/{}/{}.git", self.cfg.base_url, upstream_owner, upstream_repo),
            },
            scopes: vec!["write:repository".to_string()],
        })
    }

    /// Strictly resolves an existing Forgejo user:
    /// 1. Authoritative OIDC link (`source_id == oidc_source_id && login_name == oidc_sub`, or
    ///    `source_id > 0 && login_name == oidc_sub` when `oidc_source_id` is unset).
    /// 2. Verified email fallback ONLY (`email_verified == true` and case-insensitive email match).
    /// Refuses with `ForgejoPushError::AccountNotLinked` if no match exists — NEVER auto-creates
    /// a Forgejo user or synthesizes a `@users.theorycraft.local` address.
    async fn resolve_user(&self, caller: &CallerIdentity) -> Result<String, ForgejoPushError> {
        let oidc_sub = caller.oidc_sub.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let verified_email = caller
            .email_verified
            .then(|| caller.email.as_deref().map(str::trim).filter(|e| !e.is_empty()))
            .flatten();

        if oidc_sub.is_none() && verified_email.is_none() {
            return Err(ForgejoPushError::AccountNotLinked(format!(
                "No Forgejo account linked to your identity; sign in once at {} via Keycloak and authenticate once via OAuth so your identity link is recorded",
                self.cfg.base_url
            )));
        }

        let users = self.list_admin_users().await?;

        // Priority 1: authoritative OIDC link (source_id + login_name == oidc_sub)
        if let Some(sub) = oidc_sub {
            if let Some(u) = users.iter().find(|u| {
                let source_ok = match self.cfg.oidc_source_id {
                    Some(sid) => u.source_id == sid,
                    None => u.source_id > 0,
                };
                source_ok && !u.login_name.is_empty() && u.login_name == sub
            }) {
                return Ok(u.login.clone());
            }
        }

        // Priority 2: verified email fallback ONLY
        if let Some(email) = verified_email {
            if let Some(u) = users.iter().find(|u| !u.email.is_empty() && u.email.eq_ignore_ascii_case(email)) {
                return Ok(u.login.clone());
            }
        }

        Err(ForgejoPushError::AccountNotLinked(format!(
            "No Forgejo account linked to your identity; sign in once at {} via Keycloak and authenticate once via OAuth so your identity link is recorded",
            self.cfg.base_url
        )))
    }

    fn forgejo_send_err(op: &str, e: reqwest::Error) -> ForgejoPushError {
        crate::metrics::record_upstream_error(
            crate::metrics::UpstreamService::Forgejo,
            crate::metrics::classify_reqwest_error(&e),
        );
        ForgejoPushError::Upstream(format!("{op} failed: {}", e.without_url()))
    }

    fn forgejo_status_err(op: &str, status: u16) -> ForgejoPushError {
        crate::metrics::record_upstream_error(
            crate::metrics::UpstreamService::Forgejo,
            crate::metrics::classify_http_status(status),
        );
        ForgejoPushError::Upstream(format!("{op} answered HTTP {status}"))
    }

    fn forgejo_decode_err(op: &str, e: reqwest::Error) -> ForgejoPushError {
        crate::metrics::record_upstream_error(
            crate::metrics::UpstreamService::Forgejo,
            crate::metrics::UpstreamErrorReason::InvalidResponse,
        );
        ForgejoPushError::Upstream(format!("{op} decode failed: {e}"))
    }

    fn forgejo_step_send_err(step: &'static str, op: &str, e: reqwest::Error) -> ForgejoPushError {
        crate::metrics::record_upstream_error(
            crate::metrics::UpstreamService::Forgejo,
            crate::metrics::classify_reqwest_error(&e),
        );
        let is_timeout = e.is_timeout();
        let detail = e.without_url();
        if is_timeout {
            ForgejoPushError::UpstreamTimeout {
                step,
                message: format!("{op} timed out at step '{step}': {detail}"),
            }
        } else {
            ForgejoPushError::UpstreamStep {
                step,
                message: format!("{op} failed at step '{step}': {detail}"),
            }
        }
    }

    fn forgejo_deadline_err(step: &'static str, total_timeout: Duration) -> ForgejoPushError {
        crate::metrics::record_upstream_error(
            crate::metrics::UpstreamService::Forgejo,
            crate::metrics::UpstreamErrorReason::Timeout,
        );
        ForgejoPushError::UpstreamTimeout {
            step,
            message: format!(
                "Forgejo report_issue timed out at step '{step}' after {}ms",
                total_timeout.as_millis()
            ),
        }
    }

    async fn list_admin_users(&self) -> Result<Vec<ForgejoUser>, ForgejoPushError> {
        let mut all = Vec::new();
        for page in 1..=20 {
            let url = format!("{}/api/v1/admin/users?limit=100&page={page}", self.cfg.base_url);
            let resp = self
                .apply_admin_auth(self.client.get(url))
                .send()
                .await
                .map_err(|e| Self::forgejo_step_send_err("user_lookup", "Forgejo list users", e))?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(Self::forgejo_status_err("Forgejo list users", status));
            }
            let batch: Vec<ForgejoUser> = resp
                .json()
                .await
                .map_err(|e| Self::forgejo_decode_err("Forgejo list users", e))?;
            let len = batch.len();
            all.extend(batch);
            if len < 100 {
                break;
            }
        }
        Ok(all)
    }

    /// Ensures the optional read-only team exists in `org`, has `{org}/{repo}` attached, and includes `username`.
    /// Never grants write or admin permission.
    async fn ensure_read_team_member(&self, team_name: &str, repo: &str, username: &str) -> Result<(), ForgejoPushError> {
        let org_enc = encode_project_path(&self.cfg.org);
        let teams_url = format!("{}/api/v1/orgs/{org_enc}/teams", self.cfg.base_url);
        let resp = self
            .apply_admin_auth(self.client.get(&teams_url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo list teams", e))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(Self::forgejo_status_err("Forgejo list teams", status));
        }
        let teams: Vec<ForgejoTeam> = resp
            .json()
            .await
            .map_err(|e| Self::forgejo_decode_err("Forgejo list teams", e))?;

        let team_id = if let Some(t) = teams.iter().find(|t| t.name.eq_ignore_ascii_case(team_name)) {
            t.id
        } else {
            let create_body = serde_json::json!({
                "name": team_name,
                "description": "Read-only access to upstream research repository for forking",
                "permission": "read",
                "includes_all_repositories": false,
                "units": ["repo.code"],
                "units_map": {"repo.code": "read"},
            });
            let create_resp = self
                .apply_admin_auth(self.client.post(&teams_url).json(&create_body))
                .send()
                .await
                .map_err(|e| Self::forgejo_send_err("Forgejo create read team", e))?;
            let cst = create_resp.status().as_u16();
            if cst != 200 && cst != 201 {
                return Err(Self::forgejo_status_err("Forgejo create read team", cst));
            }
            let created: ForgejoTeam = create_resp
                .json()
                .await
                .map_err(|e| Self::forgejo_decode_err("Forgejo create read team", e))?;
            created.id
        };

        let repo_enc = encode_project_path(repo);
        let repo_url = format!("{}/api/v1/teams/{team_id}/repos/{org_enc}/{repo_enc}", self.cfg.base_url);
        let r_resp = self
            .apply_admin_auth(self.client.put(repo_url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo attach repo to read team", e))?;
        let rst = r_resp.status().as_u16();
        if !matches!(rst, 200 | 201 | 204) {
            return Err(Self::forgejo_status_err("Forgejo attach repo to read team", rst));
        }

        let user_enc = encode_project_path(username);
        let member_url = format!("{}/api/v1/teams/{team_id}/members/{user_enc}", self.cfg.base_url);
        let m_resp = self
            .apply_admin_auth(self.client.put(member_url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo add read team member", e))?;
        let mst = m_resp.status().as_u16();
        if !matches!(mst, 200 | 201 | 204) {
            return Err(Self::forgejo_status_err("Forgejo add read team member", mst));
        }
        Ok(())
    }

    /// Ensures `{username}/{upstream_repo}` exists: checks `GET /api/v1/repos/{username}/{upstream_repo}`,
    /// forks `{upstream_owner}/{upstream_repo}` into `{username}`'s namespace if missing.
    /// If `explicit_upstream` is true and upstream does not exist (404), returns `ForgejoPushError::NotFound`
    /// instead of silently creating an unrelated empty repo.
    async fn ensure_personal_repo(
        &self,
        username: &str,
        upstream_owner: &str,
        upstream_repo: &str,
        explicit_upstream: bool,
    ) -> Result<(), ForgejoPushError> {
        let user_enc = encode_project_path(username);
        let repo_enc = encode_project_path(upstream_repo);
        let check_url = format!("{}/api/v1/repos/{user_enc}/{repo_enc}", self.cfg.base_url);
        let resp = self
            .apply_sudo_auth(self.client.get(check_url), username)
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo check personal repo", e))?;
        match resp.status().as_u16() {
            200 => return Ok(()),
            404 => {}
            s => return Err(Self::forgejo_status_err("Forgejo check personal repo", s)),
        }

        let owner_enc = encode_project_path(upstream_owner);
        let fork_url = format!("{}/api/v1/repos/{owner_enc}/{repo_enc}/forks", self.cfg.base_url);
        let fork_resp = self
            .apply_sudo_auth(self.client.post(fork_url).json(&serde_json::json!({ "name": upstream_repo })), username)
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo fork upstream repo", e))?;
        match fork_resp.status().as_u16() {
            200 | 201 | 202 | 409 => return Ok(()),
            404 if explicit_upstream => Err(ForgejoPushError::NotFound(format!(
                "upstream repository {upstream_owner}/{upstream_repo} was not found on Forgejo"
            ))),
            403 | 404 => {
                // Default upstream repo not present or not forkable: create a personal repo directly.
                let create_url = format!("{}/api/v1/user/repos", self.cfg.base_url);
                let create_resp = self
                    .apply_sudo_auth(
                        self.client.post(create_url).json(&serde_json::json!({
                            "name": upstream_repo,
                            "description": "Personal Theorycraft research repository",
                            "private": false,
                            "auto_init": true,
                        })),
                        username,
                    )
                    .send()
                    .await
                    .map_err(|e| Self::forgejo_send_err("Forgejo create personal repo", e))?;
                match create_resp.status().as_u16() {
                    200 | 201 | 409 => Ok(()),
                    s => Err(Self::forgejo_status_err("Forgejo create personal repo", s)),
                }
            }
            s => Err(Self::forgejo_status_err("Forgejo fork upstream repo", s)),
        }
    }

    /// Ensures `{username}/{name}` is a private repository of the caller's: makes it in their account when nothing of that
    /// name is there, uses a private one as it is, and refuses anything else.
    async fn ensure_private_repo(&self, username: &str, name: &str) -> Result<(), ForgejoPushError> {
        if let Some(found) = self.find_repo(username, name).await? {
            return require_own_private(&found, username, name);
        }
        let create_url = format!("{}/api/v1/user/repos", self.cfg.base_url);
        let resp = self
            .apply_sudo_auth(
                self.client.post(create_url).json(&serde_json::json!({
                    "name": name,
                    "description": "Private Theorycraft repository",
                    "private": true,
                    "auto_init": true,
                })),
                username,
            )
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo create private repo", e))?;
        match resp.status().as_u16() {
            200 | 201 => {
                let made = resp.json().await.map_err(|e| Self::forgejo_decode_err("Forgejo create private repo", e))?;
                require_own_private(&made, username, name)
            }
            // made by someone else's call since the check: look again, and trust only what is there
            409 => match self.find_repo(username, name).await? {
                Some(found) => require_own_private(&found, username, name),
                None => Err(Self::forgejo_status_err("Forgejo create private repo", 409)),
            },
            s => Err(Self::forgejo_status_err("Forgejo create private repo", s)),
        }
    }

    /// Whether `{owner}/{repo}` is on Forgejo, as the service sees it.
    pub async fn look_up_repo(&self, owner: &str, repo: &str) -> Result<Option<FoundRepo>, ForgejoPushError> {
        const STEP: &str = "question_repo_lookup";
        const OP: &str = "Forgejo look up question repo";
        let url = format!("{}/api/v1/repos/{}/{}", self.cfg.base_url, encode_project_path(owner), encode_project_path(repo));
        let resp = self.apply_admin_auth(self.client.get(url)).send().await.map_err(|e| Self::forgejo_step_send_err(STEP, OP, e))?;
        match resp.status().as_u16() {
            200 => {
                let found: serde_json::Value = resp.json().await.map_err(|e| Self::forgejo_step_send_err(STEP, OP, e))?;
                Ok(Some(if found["private"].as_bool() == Some(true) { FoundRepo::Private } else { FoundRepo::Public }))
            }
            404 => Ok(None),
            s => Err(Self::step_status_err(STEP, OP, s)),
        }
    }

    /// Makes a question's repo when nothing of that name is there: public, in the configured organization, with a first
    /// commit. One that is there, public or private, is left as it is. Nobody gets any access to it.
    pub async fn ensure_question_repo(&self, q: &QuestionRepo) -> Result<FoundRepo, ForgejoPushError> {
        const STEP: &str = "create_question_repo";
        const OP: &str = "Forgejo create question repo";
        let full_name = q.full_name();
        if !q.owner.eq_ignore_ascii_case(&self.cfg.org) {
            return Err(ForgejoPushError::NotFound(format!("{full_name} is not in the {} organization", self.cfg.org)));
        }
        if let Some(found) = self.look_up_repo(&q.owner, &q.repo).await? {
            return Ok(found);
        }
        let url = format!("{}/api/v1/orgs/{}/repos", self.cfg.base_url, encode_project_path(&self.cfg.org));
        let resp = self
            .apply_admin_auth(self.client.post(url).json(&serde_json::json!({
                "name": q.repo,
                "description": q.title.chars().take(250).collect::<String>(),
                "private": false,
                "auto_init": true,
                "readme": "Default",
                "default_branch": q.default_branch,
            })))
            .send()
            .await
            .map_err(|e| Self::forgejo_step_send_err(STEP, OP, e))?;
        match resp.status().as_u16() {
            200 | 201 => {
                tracing::info!(repo = %full_name, "made a question's forgejo repo");
                let made: serde_json::Value = resp.json().await.map_err(|e| Self::forgejo_step_send_err(STEP, OP, e))?;
                // The repo can be forked as it is: a README that could not be written is no reason to fail.
                if let Err(e) = self.write_first_readme(q).await {
                    tracing::warn!(repo = %full_name, error = %e, "the new question repo keeps Forgejo's own README");
                }
                Ok(if made["private"].as_bool() == Some(true) { FoundRepo::Private } else { FoundRepo::Public })
            }
            // made by someone else since the look above: use theirs
            409 => {
                for _ in 0..LOOKS_AFTER_CONFLICT {
                    if let Some(found) = self.look_up_repo(&q.owner, &q.repo).await? {
                        return Ok(found);
                    }
                    tokio::time::sleep(BETWEEN_LOOKS).await;
                }
                Err(ForgejoPushError::Conflict(format!("Forgejo says the name {full_name} is taken, but shows no repo there")))
            }
            s => Err(Self::step_status_err(STEP, OP, s)),
        }
    }

    /// Puts the question's README in place of the one Forgejo wrote into the repo this call has just made. It names the file
    /// it replaces, so a change someone else made since then stays.
    async fn write_first_readme(&self, q: &QuestionRepo) -> Result<(), ForgejoPushError> {
        const OP: &str = "Forgejo write question README";
        let url = format!(
            "{}/api/v1/repos/{}/{}/contents/README.md",
            self.cfg.base_url,
            encode_project_path(&q.owner),
            encode_project_path(&q.repo)
        );
        let resp = self.apply_admin_auth(self.client.get(&url)).send().await.map_err(|e| Self::forgejo_send_err(OP, e))?;
        if resp.status().as_u16() != 200 {
            return Err(Self::forgejo_status_err(OP, resp.status().as_u16()));
        }
        let first: serde_json::Value = resp.json().await.map_err(|e| Self::forgejo_decode_err(OP, e))?;
        let body = serde_json::json!({
            "content": base64::engine::general_purpose::STANDARD.encode(&q.readme),
            "sha": first["sha"],
            "message": "Add the question to the README",
            "branch": q.default_branch,
        });
        let resp = self.apply_admin_auth(self.client.put(&url).json(&body)).send().await.map_err(|e| Self::forgejo_send_err(OP, e))?;
        match resp.status().as_u16() {
            200 | 201 => Ok(()),
            s => Err(Self::forgejo_status_err(OP, s)),
        }
    }

    fn step_status_err(step: &'static str, op: &str, status: u16) -> ForgejoPushError {
        crate::metrics::record_upstream_error(crate::metrics::UpstreamService::Forgejo, crate::metrics::classify_http_status(status));
        ForgejoPushError::UpstreamStep { step, message: format!("{op} answered HTTP {status}") }
    }

    async fn find_repo(&self, username: &str, name: &str) -> Result<Option<serde_json::Value>, ForgejoPushError> {
        let url = format!("{}/api/v1/repos/{}/{}", self.cfg.base_url, encode_project_path(username), encode_project_path(name));
        let resp = self
            .apply_sudo_auth(self.client.get(url), username)
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo check private repo", e))?;
        match resp.status().as_u16() {
            200 => resp.json().await.map(Some).map_err(|e| Self::forgejo_decode_err("Forgejo check private repo", e)),
            404 => Ok(None),
            s => Err(Self::forgejo_status_err("Forgejo check private repo", s)),
        }
    }

    /// Deletes everybody's expired push tokens and says how many there were. A user whose tokens cannot be read or deleted
    /// is logged and left for the next time.
    pub async fn remove_expired_push_tokens(&self) -> Result<usize, ForgejoPushError> {
        let now = Utc::now().timestamp();
        let mut removed = 0;
        for user in self.list_admin_users().await? {
            match self.remove_expired_push_tokens_of(&user.login, now).await {
                Ok(n) => removed += n,
                Err(error) => tracing::warn!(user = %user.login, %error, "expired push tokens were not removed"),
            }
        }
        Ok(removed)
    }

    async fn remove_expired_push_tokens_of(&self, username: &str, now: i64) -> Result<usize, ForgejoPushError> {
        const PAGE: usize = 50;
        let user_enc = encode_project_path(username);
        let mut expired = Vec::new();
        for page in 1..=20 {
            let list_url = format!("{}/api/v1/users/{user_enc}/tokens?limit={PAGE}&page={page}", self.cfg.base_url);
            let resp = self
                .apply_sudo_auth(self.client.get(&list_url), username)
                .send()
                .await
                .map_err(|e| Self::forgejo_send_err("Forgejo list user tokens", e))?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(Self::forgejo_status_err("Forgejo list user tokens", status));
            }
            let tokens: Vec<ForgejoToken> = resp
                .json()
                .await
                .map_err(|e| Self::forgejo_decode_err("Forgejo list user tokens", e))?;
            let last = tokens.len() < PAGE;
            expired.extend(tokens.into_iter().filter(|t| push_token_expired(&t.name, now)));
            if last {
                break;
            }
        }
        for tok in &expired {
            let del_url = format!("{}/api/v1/users/{user_enc}/tokens/{}", self.cfg.base_url, tok.id);
            let del_resp = self
                .apply_sudo_auth(self.client.delete(del_url), username)
                .send()
                .await
                .map_err(|e| Self::forgejo_send_err("Forgejo delete expired push token", e))?;
            let dst = del_resp.status().as_u16();
            if !matches!(dst, 200 | 204 | 404) {
                return Err(Self::forgejo_status_err("Forgejo delete expired push token", dst));
            }
        }
        Ok(expired.len())
    }

    async fn create_user_token(&self, username: &str, token_name: &str) -> Result<ForgejoToken, ForgejoPushError> {
        let user_enc = encode_project_path(username);
        let url = format!("{}/api/v1/users/{user_enc}/tokens", self.cfg.base_url);
        let body = serde_json::json!({
            "name": token_name,
            "scopes": ["write:repository"],
        });
        let resp = self
            .apply_sudo_auth(self.client.post(url).json(&body), username)
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo mint user token", e))?;
        let status = resp.status().as_u16();
        if status != 200 && status != 201 {
            return Err(Self::forgejo_status_err("Forgejo mint user token", status));
        }
        let minted: ForgejoToken = resp
            .json()
            .await
            .map_err(|e| Self::forgejo_decode_err("Forgejo mint user token", e))?;
        if minted.sha1.trim().is_empty() {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Forgejo,
                crate::metrics::UpstreamErrorReason::InvalidResponse,
            );
            return Err(ForgejoPushError::Upstream("Forgejo mint user token returned an empty token".into()));
        }
        Ok(minted)
    }

    /// Resolves the caller's existing Forgejo username strictly via OIDC link or verified email,
    /// without ever creating a new Forgejo user.
    pub async fn resolve_existing_username(&self, caller: &CallerIdentity) -> Result<String, ForgejoPushError> {
        if caller.subject.trim().is_empty() {
            return Err(ForgejoPushError::InvalidIdentity("authenticated caller has an empty subject".into()));
        }
        self.resolve_user(caller).await
    }

    /// Resolves the caller's linked Forgejo user account and returns its login (for `Sudo` writes).
    pub async fn ensure_username(&self, caller: &CallerIdentity) -> Result<String, ForgejoPushError> {
        self.resolve_existing_username(caller).await
    }

    /// Lists open pull requests across `targets`, excluding drafts unless `include_drafts` is true.
    pub async fn list_open_pull_requests(
        &self,
        username: &str,
        targets: &[OwnedRepoTarget],
        include_drafts: bool,
    ) -> Result<ListRepoPullRequestsResp, ForgejoPushError> {
        let mut pull_requests = Vec::new();
        for target in targets {
            let owner_enc = encode_project_path(&target.owner);
            let repo_enc = encode_project_path(&target.repo);
            let url = format!(
                "{}/api/v1/repos/{owner_enc}/{repo_enc}/pulls?state=open&limit=50",
                self.cfg.base_url
            );
            let resp = self
                .apply_admin_auth(self.client.get(url))
                .send()
                .await
                .map_err(|e| Self::forgejo_send_err("Forgejo list PRs", e))?;
            let status = resp.status().as_u16();
            if status == 404 {
                // Repo not created on Forgejo yet — skip silently.
                continue;
            }
            if status != 200 {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Forgejo,
                    crate::metrics::classify_http_status(status),
                );
                return Err(ForgejoPushError::Upstream(format!(
                    "Forgejo list PRs for {}/{} answered HTTP {status}",
                    target.owner, target.repo
                )));
            }
            let prs: Vec<ForgejoPullRequest> = resp
                .json()
                .await
                .map_err(|e| Self::forgejo_decode_err("Forgejo list PRs", e))?;

            let repo_full = format!("{}/{}", target.owner, target.repo);
            for pr in prs {
                if !include_drafts && pr.draft {
                    continue;
                }
                let pr_url = if pr.html_url.trim().is_empty() {
                    format!("{}/{}/pulls/{}", self.cfg.base_url, repo_full, pr.number)
                } else {
                    pr.html_url
                };
                pull_requests.push(RepoPullRequestSummary {
                    repo: repo_full.clone(),
                    repo_kind: target.repo_kind.clone(),
                    entity_id: target.entity_id.clone(),
                    number: pr.number,
                    title: pr.title,
                    author: pr.user.login,
                    state: pr.state,
                    draft: pr.draft,
                    head_repo: pr.head.repo.map(|r| r.full_name).unwrap_or_default(),
                    head_branch: pr.head.ref_name,
                    base_branch: pr.base.ref_name,
                    url: pr_url,
                    created_at: pr.created_at,
                    updated_at: pr.updated_at,
                });
            }
        }

        pull_requests.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| b.number.cmp(&a.number))
        });

        Ok(ListRepoPullRequestsResp {
            username: username.to_string(),
            count: pull_requests.len(),
            pull_requests,
        })
    }

    /// Fetches PR metadata and changed files for `{owner}/{repo}#{number}`.
    pub async fn get_pull_request(&self, req: &GetPullRequestReq) -> Result<PullRequestDetailResp, ForgejoPushError> {
        let (owner, repo) = validate_repo_owner_name(&req.owner, &req.repo)?;
        if req.number == 0 {
            return Err(ForgejoPushError::InvalidInput("pull request number must be >= 1".into()));
        }

        let owner_enc = encode_project_path(&owner);
        let repo_enc = encode_project_path(&repo);
        let pr_url = format!("{}/api/v1/repos/{owner_enc}/{repo_enc}/pulls/{}", self.cfg.base_url, req.number);
        let resp = self
            .apply_admin_auth(self.client.get(pr_url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo get PR", e))?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(ForgejoPushError::NotFound(format!("pull request {owner}/{repo}#{} was not found", req.number)));
        }
        if status != 200 {
            return Err(Self::forgejo_status_err("Forgejo get PR", status));
        }
        let pr: ForgejoPullRequest = resp
            .json()
            .await
            .map_err(|e| Self::forgejo_decode_err("Forgejo get PR", e))?;

        let files_url = format!(
            "{}/api/v1/repos/{owner_enc}/{repo_enc}/pulls/{}/files",
            self.cfg.base_url, req.number
        );
        let files_resp = self
            .apply_admin_auth(self.client.get(files_url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo get PR files", e))?;
        let files_status = files_resp.status().as_u16();
        let raw_files: Vec<ForgejoChangedFile> = match files_status {
            200 => files_resp
                .json()
                .await
                .map_err(|e| Self::forgejo_decode_err("Forgejo get PR files", e))?,
            404 => Vec::new(),
            s => return Err(Self::forgejo_status_err("Forgejo get PR files", s)),
        };

        let files: Vec<PullRequestChangedFile> = raw_files
            .into_iter()
            .map(|f| PullRequestChangedFile {
                filename: f.filename,
                status: f.status,
                additions: f.additions,
                deletions: f.deletions,
                changes: f.changes,
                previous_filename: f.previous_filename.filter(|s| !s.is_empty()),
            })
            .collect();

        let additions = pr.additions.unwrap_or_else(|| files.iter().map(|f| f.additions).sum());
        let deletions = pr.deletions.unwrap_or_else(|| files.iter().map(|f| f.deletions).sum());
        let changed_files = pr.changed_files.unwrap_or(files.len() as u64);
        let repo_full = format!("{owner}/{repo}");
        let html_url = if pr.html_url.trim().is_empty() {
            format!("{}/{}/pulls/{}", self.cfg.base_url, repo_full, pr.number)
        } else {
            pr.html_url
        };

        Ok(PullRequestDetailResp {
            repo: repo_full,
            number: pr.number,
            title: pr.title,
            body: pr.body,
            author: pr.user.login,
            state: pr.state,
            draft: pr.draft,
            mergeable: pr.mergeable,
            head_repo: pr.head.repo.map(|r| r.full_name).unwrap_or_default(),
            head_branch: pr.head.ref_name,
            base_branch: pr.base.ref_name,
            url: html_url,
            additions,
            deletions,
            changed_files,
            files,
            created_at: pr.created_at,
            updated_at: pr.updated_at,
        })
    }

    /// Merges `{owner}/{repo}#{number}` via Forgejo `POST /api/v1/repos/{owner}/{repo}/pulls/{number}/merge`
    /// using `Sudo: <caller_username>` and emits a single `tracing::info!` audit line (never logging tokens).
    /// Caller ownership MUST already be verified before calling this method.
    pub async fn merge_pull_request(
        &self,
        caller_username: &str,
        req: &MergePullRequestReq,
    ) -> Result<MergePullRequestResp, ForgejoPushError> {
        let (owner, repo) = validate_repo_owner_name(&req.owner, &req.repo)?;
        if req.number == 0 {
            return Err(ForgejoPushError::InvalidInput("pull request number must be >= 1".into()));
        }
        let method = req.method.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("merge");
        if !matches!(method, "merge" | "squash" | "rebase") {
            return Err(ForgejoPushError::InvalidInput(format!(
                "invalid merge method {method:?}: expected one of \"merge\", \"squash\", \"rebase\""
            )));
        }
        let delete_branch_after_merge = req.delete_branch_after_merge.unwrap_or(false);

        let owner_enc = encode_project_path(&owner);
        let repo_enc = encode_project_path(&repo);
        let url = format!(
            "{}/api/v1/repos/{owner_enc}/{repo_enc}/pulls/{}/merge",
            self.cfg.base_url, req.number
        );
        let body = serde_json::json!({
            "Do": method,
            "delete_branch_after_merge": delete_branch_after_merge,
        });
        let resp = self
            .apply_sudo_auth(self.client.post(url).json(&body), caller_username)
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo merge PR", e))?;
        let status = resp.status().as_u16();
        let repo_full = format!("{owner}/{repo}");
        match status {
            200 | 201 | 204 => {
                // Single audit log line — NEVER logs credentials or tokens.
                tracing::info!(
                    user = %caller_username,
                    repo = %repo_full,
                    pr_number = req.number,
                    method = %method,
                    "merged forgejo pull request"
                );
                Ok(MergePullRequestResp {
                    ok: true,
                    applied: true,
                    state: "merged".into(),
                    merged: true,
                    repo: repo_full,
                    number: req.number,
                    method: method.to_string(),
                    merged_by: caller_username.to_string(),
                    delete_branch_after_merge,
                    note: "PR merged. Merging a pull request does NOT certify any runs; certify runs separately via certify_run.".into(),
                })
            }
            404 => Err(ForgejoPushError::NotFound(format!(
                "pull request {repo_full}#{} was not found",
                req.number
            ))),
            405 | 409 | 422 => {
                let msg = resp
                    .json::<ForgejoApiErrorBody>()
                    .await
                    .ok()
                    .map(|b| b.message)
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| format!("pull request {repo_full}#{} cannot be merged (HTTP {status})", req.number));
                Err(ForgejoPushError::Conflict(msg))
            }
            s => Err(Self::forgejo_status_err("Forgejo merge PR", s)),
        }
    }

    /// Lists issues on `{owner}/{repo}` via Forgejo `GET /api/v1/repos/{owner}/{repo}/issues`.
    /// Works as a public read when admin credentials are absent, or with admin auth when configured.
    pub async fn list_issues(
        &self,
        owner: &str,
        repo: &str,
        req: &ListIssuesReq,
    ) -> Result<ListIssuesResp, ForgejoPushError> {
        let (owner, repo) = validate_repo_owner_name(owner, repo)?;
        let state = req.state.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("open");
        if !matches!(state, "open" | "closed" | "all") {
            return Err(ForgejoPushError::InvalidInput(format!(
                "invalid issue state {state:?}: expected one of \"open\", \"closed\", \"all\""
            )));
        }
        let limit = req.limit.unwrap_or(DEFAULT_ISSUES_LIMIT).clamp(1, MAX_ISSUES_LIMIT);
        let q = req.q.as_deref().map(str::trim).filter(|s| !s.is_empty());

        let owner_enc = encode_project_path(&owner);
        let repo_enc = encode_project_path(&repo);
        let mut url = format!(
            "{}/api/v1/repos/{owner_enc}/{repo_enc}/issues?type=issues&state={state}&limit={limit}",
            self.cfg.base_url
        );
        if let Some(q_val) = q {
            url.push_str("&q=");
            url.push_str(&encode_project_path(q_val));
        }

        let resp = self
            .apply_admin_auth(self.client.get(url))
            .send()
            .await
            .map_err(|e| Self::forgejo_send_err("Forgejo list issues", e))?;
        let status = resp.status().as_u16();
        let repo_full = format!("{owner}/{repo}");
        if status == 404 {
            return Err(ForgejoPushError::NotFound(format!("issues repository {repo_full} was not found")));
        }
        if status != 200 {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Forgejo,
                crate::metrics::classify_http_status(status),
            );
            return Err(ForgejoPushError::Upstream(format!(
                "Forgejo list issues for {repo_full} answered HTTP {status}"
            )));
        }
        let raw_issues: Vec<ForgejoIssue> = resp
            .json()
            .await
            .map_err(|e| Self::forgejo_decode_err("Forgejo list issues", e))?;

        let issues: Vec<IssueSummary> = raw_issues
            .into_iter()
            .map(|iss| {
                let url = if iss.html_url.trim().is_empty() {
                    format!("{}/{}/issues/{}", self.cfg.base_url, repo_full, iss.number)
                } else {
                    iss.html_url
                };
                IssueSummary {
                    number: iss.number,
                    title: iss.title,
                    state: iss.state,
                    author: iss.user.login,
                    labels: iss.labels.into_iter().map(|l| l.name).filter(|n| !n.is_empty()).collect(),
                    url,
                    created_at: iss.created_at,
                    updated_at: iss.updated_at,
                }
            })
            .collect();

        Ok(ListIssuesResp {
            repo: repo_full,
            count: issues.len(),
            issues,
        })
    }

    async fn resolve_label_ids_checked(
        &self,
        owner_enc: &str,
        repo_enc: &str,
        wanted: &[String],
    ) -> Result<Vec<i64>, ForgejoPushError> {
        let wanted_clean: Vec<String> = wanted
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if wanted_clean.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/api/v1/repos/{owner_enc}/{repo_enc}/labels", self.cfg.base_url);
        let resp = self
            .apply_admin_auth(self.client.get(url))
            .send()
            .await
            .map_err(|e| Self::forgejo_step_send_err("label_lookup", "Forgejo report_issue", e))?;
        if resp.status().as_u16() != 200 {
            return Ok(Vec::new());
        }
        let repo_labels: Vec<ForgejoLabel> = match resp.json().await {
            Ok(labels) => labels,
            Err(e) if e.is_timeout() => {
                return Err(Self::forgejo_step_send_err("label_lookup", "Forgejo report_issue", e));
            }
            Err(_) => return Ok(Vec::new()),
        };
        Ok(repo_labels
            .into_iter()
            .filter(|l| l.id > 0 && wanted_clean.iter().any(|w| w == &l.name.to_ascii_lowercase()))
            .map(|l| l.id)
            .collect())
    }

    /// Resolves the authenticated caller's linked Forgejo username and files an issue on `{owner}/{repo}`
    /// under a single bounded server-side deadline covering `user_lookup`, `label_lookup`, and `create_issue`.
    pub async fn report_issue_for_caller(
        &self,
        caller: &CallerIdentity,
        owner: &str,
        repo: &str,
        req: &ReportIssueReq,
        total_timeout: Duration,
    ) -> Result<ReportIssueResp, ForgejoPushError> {
        let (owner, repo) = validate_repo_owner_name(owner, repo)?;
        let title = redact_secrets(req.title.trim());
        let raw_body = req.body.trim();
        if title.is_empty() {
            return Err(ForgejoPushError::InvalidInput("issue title must not be empty".into()));
        }
        if raw_body.is_empty() {
            return Err(ForgejoPushError::InvalidInput("issue body must not be empty".into()));
        }

        let deadline = tokio::time::Instant::now() + total_timeout;
        let caller_username = match tokio::time::timeout_at(deadline, self.resolve_existing_username(caller)).await {
            Ok(Ok(username)) => username,
            Ok(Err(ForgejoPushError::Upstream(msg))) => {
                return Err(ForgejoPushError::UpstreamStep {
                    step: "user_lookup",
                    message: format!("Forgejo report_issue failed at step 'user_lookup': {msg}"),
                });
            }
            Ok(Err(other)) => return Err(other),
            Err(_) => return Err(Self::forgejo_deadline_err("user_lookup", total_timeout)),
        };

        self.report_issue_with_deadline(&caller_username, &owner, &repo, title, raw_body, req, deadline, total_timeout)
            .await
    }

    /// Files an issue on `{owner}/{repo}` via Forgejo `POST /api/v1/repos/{owner}/{repo}/issues`
    /// using `Sudo: <caller_username>` so the issue is authored under the caller's own Forgejo identity.
    /// Emits a single `tracing::info!` audit line (`user`, `repo`, `issue_number`), never logging secrets.
    pub async fn report_issue(
        &self,
        caller_username: &str,
        owner: &str,
        repo: &str,
        req: &ReportIssueReq,
    ) -> Result<ReportIssueResp, ForgejoPushError> {
        let (owner, repo) = validate_repo_owner_name(owner, repo)?;
        let title = redact_secrets(req.title.trim());
        let raw_body = req.body.trim();
        if title.is_empty() {
            return Err(ForgejoPushError::InvalidInput("issue title must not be empty".into()));
        }
        if raw_body.is_empty() {
            return Err(ForgejoPushError::InvalidInput("issue body must not be empty".into()));
        }
        let total_timeout = report_issue_timeout_from_env();
        let deadline = tokio::time::Instant::now() + total_timeout;
        self.report_issue_with_deadline(caller_username, &owner, &repo, title, raw_body, req, deadline, total_timeout)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn report_issue_with_deadline(
        &self,
        caller_username: &str,
        owner: &str,
        repo: &str,
        title: String,
        raw_body: &str,
        req: &ReportIssueReq,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
    ) -> Result<ReportIssueResp, ForgejoPushError> {
        let formatted_body = format_issue_body(
            raw_body,
            caller_username,
            req.tool_or_route.as_deref(),
            req.request_id.as_deref(),
        );

        let owner_enc = encode_project_path(owner);
        let repo_enc = encode_project_path(repo);
        let label_ids = match req.labels.as_deref() {
            Some(labels) if !labels.is_empty() => {
                match tokio::time::timeout_at(deadline, self.resolve_label_ids_checked(&owner_enc, &repo_enc, labels)).await {
                    Ok(Ok(ids)) => ids,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => return Err(Self::forgejo_deadline_err("label_lookup", total_timeout)),
                }
            }
            _ => Vec::new(),
        };

        let mut payload = serde_json::json!({
            "title": title,
            "body": formatted_body,
        });
        if !label_ids.is_empty() {
            payload["labels"] = serde_json::json!(label_ids);
        }

        let url = format!("{}/api/v1/repos/{owner_enc}/{repo_enc}/issues", self.cfg.base_url);
        let resp = match tokio::time::timeout_at(
            deadline,
            self.apply_sudo_auth(self.client.post(url).json(&payload), caller_username).send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(Self::forgejo_step_send_err("create_issue", "Forgejo report_issue", e)),
            Err(_) => return Err(Self::forgejo_deadline_err("create_issue", total_timeout)),
        };

        let status = resp.status().as_u16();
        let repo_full = format!("{owner}/{repo}");
        if status == 404 {
            return Err(ForgejoPushError::NotFound(format!("issues repository {repo_full} was not found")));
        }
        if status != 200 && status != 201 {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Forgejo,
                crate::metrics::classify_http_status(status),
            );
            let msg = tokio::time::timeout_at(deadline, resp.json::<ForgejoApiErrorBody>())
                .await
                .ok()
                .and_then(Result::ok)
                .map(|b| b.message)
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| format!("Forgejo create issue answered HTTP {status}"));
            return Err(ForgejoPushError::UpstreamStep {
                step: "create_issue",
                message: format!("Forgejo report_issue failed at step 'create_issue': {msg}"),
            });
        }

        let created: ForgejoIssue = match tokio::time::timeout_at(deadline, resp.json::<ForgejoIssue>()).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) if e.is_timeout() => {
                return Err(Self::forgejo_step_send_err("create_issue", "Forgejo report_issue", e));
            }
            Ok(Err(e)) => {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Forgejo,
                    crate::metrics::UpstreamErrorReason::InvalidResponse,
                );
                return Err(ForgejoPushError::UpstreamStep {
                    step: "create_issue",
                    message: format!("Forgejo report_issue failed at step 'create_issue': decode failed: {e}"),
                });
            }
            Err(_) => return Err(Self::forgejo_deadline_err("create_issue", total_timeout)),
        };

        let issue_url = if created.html_url.trim().is_empty() {
            format!("{}/{}/issues/{}", self.cfg.base_url, repo_full, created.number)
        } else {
            created.html_url
        };
        let author = if created.user.login.trim().is_empty() {
            caller_username.to_string()
        } else {
            created.user.login
        };

        // Single audit log line — NEVER logs secrets or tokens.
        tracing::info!(
            user = %caller_username,
            repo = %repo_full,
            issue_number = created.number,
            "filed forgejo issue"
        );

        Ok(ReportIssueResp {
            ok: true,
            applied: true,
            repo: repo_full,
            number: created.number,
            title: created.title,
            state: created.state,
            author,
            url: issue_url,
            created_at: created.created_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_secrets() {
        let cfg = ForgejoPushConfig {
            base_url: "https://git.example.com".into(),
            admin_token: Some("super-secret-admin-tok".into()),
            admin_basic: Some(("admin".into(), "super-secret-pass".into())),
            org: "theorycraft".into(),
            repo: "research".into(),
            read_team: None,
            oidc_source_id: Some(2),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("super-secret-admin-tok"));
        assert!(!cfg_dbg.contains("super-secret-pass"));

        let resp = ForgejoPushTokenResp {
            username: "alice".into(),
            token: "super-secret-minted-pat".into(),
            expires_at: "2026-12-17T12:00:00Z".into(),
            expires_in_seconds: 14400,
            expires_in_hours: 4,
            fork: "alice/research".into(),
            host: "git.example.com".into(),
            repo_url: "https://git.example.com/alice/research.git".into(),
            upstream_url: "https://git.example.com/theorycraft/research.git".into(),
            scopes: vec!["write:repository".into()],
        };
        let resp_dbg = format!("{resp:?}");
        assert!(!resp_dbg.contains("super-secret-minted-pat"));
    }

    #[test]
    fn parses_and_validates_upstream_repo() {
        assert_eq!(
            parse_upstream_repo(None, "theorycraft", "research").unwrap(),
            ("theorycraft".into(), "research".into(), false)
        );
        assert_eq!(
            parse_upstream_repo(Some("Q4"), "theorycraft", "research").unwrap(),
            ("theorycraft".into(), "Q4".into(), true)
        );
        assert_eq!(
            parse_upstream_repo(Some("duane/theory-yield-q4"), "theorycraft", "research").unwrap(),
            ("duane".into(), "theory-yield-q4".into(), true)
        );
        for bad in ["", "   ", "../bad", "a/b/c", "/a/b", "a/b/", "a/b?x=1", "a/b#frag", "a/..", "./repo", "a/bad..repo"] {
            assert!(
                matches!(parse_upstream_repo(Some(bad), "theorycraft", "research"), Err(ForgejoPushError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}"
            );
        }
    }

    #[test]
    fn parses_forgejo_repo_urls_and_ignores_other_hosts() {
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/theorycraft/Q4", "git.theorycraft.gigamind.io"),
            Some(("theorycraft".into(), "Q4".into()))
        );
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/duane/theory-yield-q4.git", "git.theorycraft.gigamind.io"),
            Some(("duane".into(), "theory-yield-q4".into()))
        );
        assert_eq!(
            parse_forgejo_repo_url("git@git.theorycraft.gigamind.io:duane/theory-yield-q4.git", "git.theorycraft.gigamind.io"),
            Some(("duane".into(), "theory-yield-q4".into()))
        );
        assert_eq!(
            parse_forgejo_repo_url("http://127.0.0.1:12345/duane/bm1", "127.0.0.1:12345"),
            Some(("duane".into(), "bm1".into()))
        );
        // Non-Forgejo hosts or bare GitHub slugs must return None
        assert_eq!(
            parse_forgejo_repo_url("https://github.com/DuaneNielsen/theorycraft", "git.theorycraft.gigamind.io"),
            None
        );
        assert_eq!(
            parse_forgejo_repo_url("DuaneNielsen/theorycraft", "git.theorycraft.gigamind.io"),
            None
        );
        assert_eq!(
            parse_forgejo_repo_url("https://git.theorycraft.gigamind.io/a/b/c", "git.theorycraft.gigamind.io"),
            None
        );
    }

    #[test]
    fn redacts_tokens_and_formats_issue_diagnostics() {
        let fake_jwt = ["eyJ0ZXN0aGVhZGVy", "eyJ0ZXN0cGF5bG9hZA", "dGVzdHNpZ25hdHVyZQ"].join(".");
        let raw = format!(
            "Failed with Authorization: Bearer {fake_jwt} and key emcp_pat_secret_1234567890 and token deadbeef0123456789abcdef"
        );
        let redacted = redact_secrets(&raw);
        assert!(!redacted.contains("eyJ0ZXN0aGVhZGVy"), "jwt leaked: {redacted}");
        assert!(!redacted.contains("emcp_pat_secret_1234567890"), "pat leaked: {redacted}");
        assert!(!redacted.contains("deadbeef0123456789abcdef"), "hex token leaked: {redacted}");
        assert!(redacted.contains("Bearer <redacted>"), "expected Bearer redaction: {redacted}");
        assert!(redacted.contains("<redacted>"), "expected redaction markers: {redacted}");

        let body = format_issue_body(
            "Steps to reproduce with emcp_pat_abc123456",
            "alice",
            Some("POST /api/v1/runs"),
            Some("req-42"),
        );
        assert!(!body.contains("emcp_pat_abc123456"));
        assert!(body.contains("Reported via Theorycraft"));
        assert!(body.contains("Caller: `alice`"));
        assert!(body.contains("Tool/Route: `POST /api/v1/runs`"));
        assert!(body.contains("Request ID: `req-42`"));
    }

    #[test]
    fn redact_secrets_handles_multibyte_utf8_at_every_offset() {
        // Regression test for UTF-8 char-boundary panic when multi-byte characters straddle
        // byte index 6 or 7 of `rest` (e.g. '·' = 2 bytes, '—' / '→' = 3 bytes, '🎉' = 4 bytes).
        for pad in 0..=10 {
            let prefix = "a".repeat(pad);
            for ch in ["·", "—", "→", "“", "🎉", "中"] {
                let sample = format!(
                    "{prefix}{ch} Planner · details — Bearer super_secret_tok_999 and emcp_pat_leak_1234567890"
                );
                let out = redact_secrets(&sample);
                assert!(out.contains(ch), "expected {ch} preserved in {out:?}");
                assert!(out.contains("Bearer <redacted>"), "expected bearer redacted in {out:?}");
                assert!(!out.contains("super_secret_tok_999"), "bearer leaked in {out:?}");
                assert!(!out.contains("emcp_pat_leak_1234567890"), "pat leaked in {out:?}");
            }
        }
        // Exact production trigger pattern: 6 ASCII bytes followed by '·' (bytes 6..8)
        let prod_like = "status·ready — token deadbeef0123456789abcdef";
        let out = redact_secrets(prod_like);
        assert!(out.starts_with("status·ready — token <redacted>"), "got: {out:?}");
    }
}
