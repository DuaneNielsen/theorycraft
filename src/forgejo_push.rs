//! Per-user Forgejo push token provisioning (`forgejo_push_token` / `POST /api/v1/forgejo/push-token`).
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
//! - Ensures personal repo `<username>/{repo}` exists by forking `{upstream_owner}/{upstream_repo}` into
//!   `<username>`'s namespace.
//! - Revokes all previous `tc-push-*` tokens for `<username>` so at most one push token is active per user.
//! - Mints a short-lived token scoped strictly to `["write:repository"]` (default 4h, clamped 1..=12h)
//!   and emits exactly one `tracing::info!` audit line (`user`, `repo`, `upstream_repo`, `expires_at`,
//!   `token_id`) — never logging admin credentials or minted token values.

use std::fmt;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use reqwest::RequestBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::github::encode_project_path;

pub const DEFAULT_FORGEJO_URL: &str = "https://git.theorycraft.gigamind.io";
pub const DEFAULT_FORGEJO_ORG: &str = "theorycraft";
pub const DEFAULT_FORGEJO_REPO: &str = "research";
pub const DEFAULT_TTL_HOURS: u32 = 4;
pub const MIN_TTL_HOURS: u32 = 1;
pub const MAX_TTL_HOURS: u32 = 12;
pub const TOKEN_NAME_PREFIX: &str = "tc-push-";

/// Input for `forgejo_push_token` / `POST /api/v1/forgejo/push-token`.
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
}

/// Output of `forgejo_push_token` / `POST /api/v1/forgejo/push-token`.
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
    /// Forgejo host (authority, e.g. `git.theorycraft.gigamind.io`).
    pub host: String,
    /// User's personal push repository URL (`{base}/{username}/{repo}.git`).
    pub repo_url: String,
    /// Read-only upstream repository URL (`{base}/{org}/{repo}.git`).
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
    NotFound(String),
    Upstream(String),
}

impl fmt::Display for ForgejoPushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(m)
            | Self::InvalidIdentity(m)
            | Self::InvalidInput(m)
            | Self::AccountNotLinked(m)
            | Self::NotFound(m)
            | Self::Upstream(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ForgejoPushError {}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl ForgejoPushConfig {
    /// Loads provisioning config from environment variables.
    pub fn from_env() -> Result<Self, ForgejoPushError> {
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

        if admin_token.is_none() && admin_basic.is_none() {
            return Err(ForgejoPushError::NotConfigured(
                "Forgejo push token provisioning is not configured (set THEORYCRAFT_FORGEJO_ADMIN_TOKEN \
                 or THEORYCRAFT_FORGEJO_ADMIN_USER + THEORYCRAFT_FORGEJO_ADMIN_PASSWORD)"
                    .into(),
            ));
        }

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

    pub fn host(&self) -> String {
        let rest = self.base_url.split_once("://").map_or(self.base_url.as_str(), |(_, r)| r);
        let authority = rest.split('/').next().unwrap_or("");
        authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase()
    }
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

#[derive(Deserialize)]
struct ForgejoToken {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    sha1: String,
}

pub struct ForgejoPushProvisioner {
    client: reqwest::Client,
    cfg: ForgejoPushConfig,
}

impl ForgejoPushProvisioner {
    pub fn new(cfg: ForgejoPushConfig) -> Result<Self, ForgejoPushError> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("emcp-ledger/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo HTTP client init failed: {e}")))?;
        Ok(Self { client, cfg })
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
        if caller.subject.trim().is_empty() {
            return Err(ForgejoPushError::InvalidIdentity("authenticated caller has an empty subject".into()));
        }

        let (upstream_owner, upstream_repo, explicit_upstream) =
            parse_upstream_repo(req.upstream_repo.as_deref(), &self.cfg.org, &self.cfg.repo)?;

        // 1. Strictly resolve existing Forgejo user (OIDC link first, then verified email; never auto-create).
        let username = self.resolve_user(caller).await?;

        // 2. Optional read-only team membership on `{org}/{repo}` (NEVER write).
        if let Some(read_team) = self.cfg.read_team.as_deref()
            && upstream_owner.eq_ignore_ascii_case(&self.cfg.org)
        {
            self.ensure_read_team_member(read_team, &upstream_repo, &username).await?;
        }

        // 3. Ensure personal repo `{username}/{upstream_repo}` exists (fork from `{upstream_owner}/{upstream_repo}`).
        self.ensure_personal_repo(&username, &upstream_owner, &upstream_repo, explicit_upstream)
            .await?;

        // 4. Revoke all previous `tc-push-*` tokens for this user (at most 1 active push token per user).
        self.revoke_existing_push_tokens(&username).await?;

        // 5. Mint a fresh short-lived `write:repository`-only token.
        let ttl_hours = req.ttl_hours.unwrap_or(DEFAULT_TTL_HOURS).clamp(MIN_TTL_HOURS, MAX_TTL_HOURS);
        let expires_in_seconds = u64::from(ttl_hours) * 3600;
        let exp_dt = Utc::now() + chrono::Duration::hours(i64::from(ttl_hours));
        let exp_unix = exp_dt.timestamp();
        let expires_at = exp_dt.to_rfc3339_opts(SecondsFormat::Secs, true);
        let rand_suffix = &Uuid::new_v4().simple().to_string()[..8];
        let token_name = format!("{TOKEN_NAME_PREFIX}exp{exp_unix}-{rand_suffix}");

        let minted = self.create_user_token(&username, &token_name).await?;

        let personal_repo = format!("{username}/{upstream_repo}");
        let upstream_full = format!("{upstream_owner}/{upstream_repo}");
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
            host: self.cfg.host(),
            repo_url: format!("{}/{}/{}.git", self.cfg.base_url, username, upstream_repo),
            upstream_url: format!("{}/{}/{}.git", self.cfg.base_url, upstream_owner, upstream_repo),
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

    async fn list_admin_users(&self) -> Result<Vec<ForgejoUser>, ForgejoPushError> {
        let mut all = Vec::new();
        for page in 1..=20 {
            let url = format!("{}/api/v1/admin/users?limit=100&page={page}", self.cfg.base_url);
            let resp = self
                .apply_admin_auth(self.client.get(url))
                .send()
                .await
                .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list users failed: {}", e.without_url())))?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(ForgejoPushError::Upstream(format!("Forgejo list users answered HTTP {status}")));
            }
            let batch: Vec<ForgejoUser> = resp
                .json()
                .await
                .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list users decode failed: {e}")))?;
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
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list teams failed: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(ForgejoPushError::Upstream(format!("Forgejo list teams answered HTTP {status}")));
        }
        let teams: Vec<ForgejoTeam> = resp
            .json()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list teams decode failed: {e}")))?;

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
                .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo create read team failed: {}", e.without_url())))?;
            let cst = create_resp.status().as_u16();
            if cst != 200 && cst != 201 {
                return Err(ForgejoPushError::Upstream(format!("Forgejo create read team answered HTTP {cst}")));
            }
            let created: ForgejoTeam = create_resp
                .json()
                .await
                .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo create read team decode failed: {e}")))?;
            created.id
        };

        let repo_enc = encode_project_path(repo);
        let repo_url = format!("{}/api/v1/teams/{team_id}/repos/{org_enc}/{repo_enc}", self.cfg.base_url);
        let r_resp = self
            .apply_admin_auth(self.client.put(repo_url))
            .send()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo attach repo to read team failed: {}", e.without_url())))?;
        let rst = r_resp.status().as_u16();
        if !matches!(rst, 200 | 201 | 204) {
            return Err(ForgejoPushError::Upstream(format!("Forgejo attach repo to read team answered HTTP {rst}")));
        }

        let user_enc = encode_project_path(username);
        let member_url = format!("{}/api/v1/teams/{team_id}/members/{user_enc}", self.cfg.base_url);
        let m_resp = self
            .apply_admin_auth(self.client.put(member_url))
            .send()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo add read team member failed: {}", e.without_url())))?;
        let mst = m_resp.status().as_u16();
        if !matches!(mst, 200 | 201 | 204) {
            return Err(ForgejoPushError::Upstream(format!("Forgejo add read team member answered HTTP {mst}")));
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
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo check personal repo failed: {}", e.without_url())))?;
        match resp.status().as_u16() {
            200 => return Ok(()),
            404 => {}
            s => return Err(ForgejoPushError::Upstream(format!("Forgejo check personal repo answered HTTP {s}"))),
        }

        let owner_enc = encode_project_path(upstream_owner);
        let fork_url = format!("{}/api/v1/repos/{owner_enc}/{repo_enc}/forks", self.cfg.base_url);
        let fork_resp = self
            .apply_sudo_auth(self.client.post(fork_url).json(&serde_json::json!({ "name": upstream_repo })), username)
            .send()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo fork upstream repo failed: {}", e.without_url())))?;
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
                    .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo create personal repo failed: {}", e.without_url())))?;
                match create_resp.status().as_u16() {
                    200 | 201 | 409 => Ok(()),
                    s => Err(ForgejoPushError::Upstream(format!("Forgejo create personal repo answered HTTP {s}"))),
                }
            }
            s => Err(ForgejoPushError::Upstream(format!("Forgejo fork upstream repo answered HTTP {s}"))),
        }
    }

    async fn revoke_existing_push_tokens(&self, username: &str) -> Result<(), ForgejoPushError> {
        let user_enc = encode_project_path(username);
        let list_url = format!("{}/api/v1/users/{user_enc}/tokens", self.cfg.base_url);
        let resp = self
            .apply_sudo_auth(self.client.get(&list_url), username)
            .send()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list user tokens failed: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(ForgejoPushError::Upstream(format!("Forgejo list user tokens answered HTTP {status}")));
        }
        let tokens: Vec<ForgejoToken> = resp
            .json()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo list user tokens decode failed: {e}")))?;

        for tok in tokens.into_iter().filter(|t| t.name.starts_with(TOKEN_NAME_PREFIX)) {
            let del_url = format!("{}/api/v1/users/{user_enc}/tokens/{}", self.cfg.base_url, tok.id);
            let del_resp = self
                .apply_sudo_auth(self.client.delete(del_url), username)
                .send()
                .await
                .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo delete previous push token failed: {}", e.without_url())))?;
            let dst = del_resp.status().as_u16();
            if !matches!(dst, 200 | 204 | 404) {
                return Err(ForgejoPushError::Upstream(format!(
                    "Forgejo delete previous push token answered HTTP {dst}"
                )));
            }
        }
        Ok(())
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
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo mint user token failed: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        if status != 200 && status != 201 {
            return Err(ForgejoPushError::Upstream(format!("Forgejo mint user token answered HTTP {status}")));
        }
        let minted: ForgejoToken = resp
            .json()
            .await
            .map_err(|e| ForgejoPushError::Upstream(format!("Forgejo mint user token decode failed: {e}")))?;
        if minted.sha1.trim().is_empty() {
            return Err(ForgejoPushError::Upstream("Forgejo mint user token returned an empty token".into()));
        }
        Ok(minted)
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
}
