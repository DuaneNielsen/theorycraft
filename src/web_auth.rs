//! Confidential BFF (Backend-for-Frontend) browser sign-in with `HttpOnly; Secure; SameSite=Lax` cookies.
//!
//! Tokens (`access_token`, `refresh_token`) stay strictly server-side in `web_sessions`; the browser
//! holds only an opaque 256-bit random `tc_session` cookie. State-changing `/api/v1/*` requests and
//! `POST /auth/logout` authenticated by cookie enforce CSRF checks (`Sec-Fetch-Site: same-origin` or
//! `Origin` matching the configured origin / `Host`). Bearer token auth for MCP and agents is untouched.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use emcp::axum::Router;
use emcp::axum::extract::{Query, State};
use emcp::axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST, LOCATION, ORIGIN, SET_COOKIE};
use emcp::axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use emcp::axum::response::{IntoResponse, Response};
use emcp::axum::routing::{get, post};
use emcp::{Principal, RestAuthOutcome, Url, Value, json};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::db::{WebAuthStateRecord, WebSessionRecord};
use crate::v2::Shared;

/// Cookie name holding the opaque 256-bit server-side session identifier.
pub const SESSION_COOKIE_NAME: &str = "tc_session";

/// Internal claim set on cookie-authenticated `Principal`s indicating whether the session was
/// created during a `signup_new` BFF callback.
pub const WEB_IS_NEW_USER_CLAIM: &str = "_tc_web_is_new_user";

/// Default Keycloak OIDC issuer when `THEORYCRAFT_WEB_ISSUER` is unset.
pub const DEFAULT_WEB_ISSUER: &str = "https://auth.theorycraft.gigamind.io/realms/theorycraft";

/// Default Keycloak `kc_idp_hint` alias when `THEORYCRAFT_WEB_IDP_HINT` is unset.
pub const DEFAULT_WEB_IDP_HINT: &str = "workos";

/// Default OIDC claim used to resolve `user_id` when `THEORYCRAFT_WEB_SUBJECT_CLAIM` and
/// `auth.gateway.subject_claim` are unset.
pub const DEFAULT_WEB_SUBJECT_CLAIM: &str = "workos_id";

/// Default WorkOS User Management API base URL when `WORKOS_API_BASE_URL` is unset.
pub const DEFAULT_WORKOS_API_BASE_URL: &str = "https://api.workos.com";

/// Timeout for the optional fail-open WorkOS profile photo lookup.
pub const WORKOS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Lifetime of a single-use PKCE `web_auth_states` row (10 minutes).
pub const STATE_TTL_SECS: i64 = 600;

/// Lifetime of a `web_sessions` row and `tc_session` cookie (24 hours).
pub const SESSION_TTL_SECS: i64 = 86_400;

/// Env-driven confidential OIDC client configuration for browser BFF sign-in.
#[derive(Clone)]
pub struct WebAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub issuer: String,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub userinfo_endpoint: Option<String>,
    pub cookie_secure: bool,
    pub subject_claim: Option<String>,
    pub identity_issuer: String,
    pub allowed_origins: Vec<String>,
    pub idp_hint: Option<String>,
    pub workos_api_key: Option<String>,
    pub workos_api_base_url: String,
}

impl fmt::Debug for WebAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_uri", &self.redirect_uri)
            .field("issuer", &self.issuer)
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("userinfo_endpoint", &self.userinfo_endpoint)
            .field("cookie_secure", &self.cookie_secure)
            .field("subject_claim", &self.subject_claim)
            .field("identity_issuer", &self.identity_issuer)
            .field("allowed_origins", &self.allowed_origins)
            .field("idp_hint", &self.idp_hint)
            .field("workos_api_key", &self.workos_api_key.as_ref().map(|_| "[REDACTED]"))
            .field("workos_api_base_url", &self.workos_api_base_url)
            .finish()
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn origin_of(url_str: &str) -> Option<String> {
    let u = Url::parse(url_str).ok()?;
    if !matches!(u.scheme(), "http" | "https") || !u.has_host() {
        return None;
    }
    Some(u.origin().ascii_serialization().to_ascii_lowercase())
}

impl WebAuthConfig {
    /// Reads `THEORYCRAFT_WEB_*` environment variables.
    ///
    /// Returns `None` when `THEORYCRAFT_WEB_CLIENT_ID`, `THEORYCRAFT_WEB_CLIENT_SECRET`, or
    /// `THEORYCRAFT_WEB_REDIRECT_URI` is unset/empty, in which case `/auth/*` returns `503`.
    pub fn from_env(
        public_origin: Option<&str>,
        auth_issuer: Option<&str>,
        subject_claim: Option<String>,
        identity_issuer: Option<String>,
    ) -> Option<Self> {
        let client_id = env_nonempty("THEORYCRAFT_WEB_CLIENT_ID")?;
        let client_secret = env_nonempty("THEORYCRAFT_WEB_CLIENT_SECRET")?;
        let redirect_uri = env_nonempty("THEORYCRAFT_WEB_REDIRECT_URI")?;
        let issuer = env_nonempty("THEORYCRAFT_WEB_ISSUER")
            .or_else(|| auth_issuer.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| DEFAULT_WEB_ISSUER.to_string());
        let authorization_endpoint = env_nonempty("THEORYCRAFT_WEB_AUTHORIZATION_ENDPOINT");
        let token_endpoint = env_nonempty("THEORYCRAFT_WEB_TOKEN_ENDPOINT");
        let userinfo_endpoint = env_nonempty("THEORYCRAFT_WEB_USERINFO_ENDPOINT");
        let idp_hint = match std::env::var("THEORYCRAFT_WEB_IDP_HINT") {
            Ok(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Err(_) => Some(DEFAULT_WEB_IDP_HINT.to_string()),
        };
        let cookie_secure = match env_nonempty("THEORYCRAFT_WEB_COOKIE_SECURE") {
            Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
            None => true,
        };
        let mut origins = BTreeSet::new();
        if let Some(o) = origin_of(&redirect_uri) {
            origins.insert(o);
        }
        if let Some(po) = public_origin.and_then(origin_of) {
            origins.insert(po);
        }
        let subject_claim = env_nonempty("THEORYCRAFT_WEB_SUBJECT_CLAIM")
            .or_else(|| subject_claim.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
            .or_else(|| Some(DEFAULT_WEB_SUBJECT_CLAIM.to_string()));
        let identity_issuer = identity_issuer
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| issuer.clone());

        let workos_api_key = env_nonempty("WORKOS_API_KEY");
        let workos_api_base_url = env_nonempty("WORKOS_API_BASE_URL")
            .unwrap_or_else(|| DEFAULT_WORKOS_API_BASE_URL.to_string());

        Some(Self {
            client_id,
            client_secret,
            redirect_uri,
            issuer,
            authorization_endpoint,
            token_endpoint,
            userinfo_endpoint,
            cookie_secure,
            subject_claim,
            identity_issuer,
            allowed_origins: origins.into_iter().collect(),
            idp_hint,
            workos_api_key,
            workos_api_base_url,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
struct OidcDiscoveryDoc {
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    userinfo_endpoint: Option<String>,
}

#[derive(Debug, Clone)]
struct OidcEndpoints {
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct WorkosUserResponse {
    #[serde(default)]
    profile_picture_url: Option<String>,
}

/// Runtime BFF browser auth helper shared by `/auth/*` routes and the REST cookie authenticator.
#[derive(Clone)]
pub struct WebAuth {
    config: Option<WebAuthConfig>,
    http: reqwest::Client,
    endpoints: Arc<RwLock<Option<OidcEndpoints>>>,
}

impl WebAuth {
    pub fn new(config: Option<WebAuthConfig>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            http,
            endpoints: Arc::new(RwLock::new(None)),
        }
    }

    pub fn config(&self) -> Option<&WebAuthConfig> {
        self.config.as_ref()
    }

    async fn resolve_endpoints(&self) -> Result<OidcEndpoints, String> {
        let cfg = self.config.as_ref().ok_or_else(|| "browser sign-in not configured".to_string())?;
        if let Some(auth_ep) = &cfg.authorization_endpoint
            && let Some(tok_ep) = &cfg.token_endpoint
        {
            return Ok(OidcEndpoints {
                authorization_endpoint: auth_ep.clone(),
                token_endpoint: tok_ep.clone(),
                userinfo_endpoint: cfg.userinfo_endpoint.clone(),
            });
        }
        if let Some(cached) = self.endpoints.read().await.clone() {
            return Ok(cached);
        }
        let discovery_url = format!("{}/.well-known/openid-configuration", cfg.issuer.trim_end_matches('/'));
        let resp = self.http.get(&discovery_url).send().await.map_err(|e| {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::classify_reqwest_error(&e),
            );
            format!("OIDC discovery request failed: {e}")
        })?;
        if !resp.status().is_success() {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::classify_http_status(resp.status().as_u16()),
            );
            return Err(format!("OIDC discovery returned HTTP {}", resp.status()));
        }
        let doc: OidcDiscoveryDoc = resp.json().await.map_err(|e| {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::UpstreamErrorReason::InvalidResponse,
            );
            format!("OIDC discovery JSON parse failed: {e}")
        })?;
        let authorization_endpoint = cfg
            .authorization_endpoint
            .clone()
            .or(doc.authorization_endpoint)
            .ok_or_else(|| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Keycloak,
                    crate::metrics::UpstreamErrorReason::InvalidResponse,
                );
                "OIDC discovery missing authorization_endpoint".to_string()
            })?;
        let token_endpoint = cfg
            .token_endpoint
            .clone()
            .or(doc.token_endpoint)
            .ok_or_else(|| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Keycloak,
                    crate::metrics::UpstreamErrorReason::InvalidResponse,
                );
                "OIDC discovery missing token_endpoint".to_string()
            })?;
        let userinfo_endpoint = cfg.userinfo_endpoint.clone().or(doc.userinfo_endpoint);
        let resolved = OidcEndpoints {
            authorization_endpoint,
            token_endpoint,
            userinfo_endpoint,
        };
        *self.endpoints.write().await = Some(resolved.clone());
        Ok(resolved)
    }

    async fn exchange_code(&self, code: &str, code_verifier: &str) -> Result<TokenResponse, String> {
        let cfg = self.config.as_ref().ok_or_else(|| "browser sign-in not configured".to_string())?;
        let eps = self.resolve_endpoints().await?;
        let body = emcp::url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("code_verifier", code_verifier)
            .append_pair("client_id", &cfg.client_id)
            .append_pair("client_secret", &cfg.client_secret)
            .append_pair("redirect_uri", &cfg.redirect_uri)
            .finish();
        let resp = self
            .http
            .post(&eps.token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Keycloak,
                    crate::metrics::classify_reqwest_error(&e),
                );
                format!("OIDC token exchange request failed: {e}")
            })?;
        if !resp.status().is_success() {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::classify_http_status(resp.status().as_u16()),
            );
            return Err(format!("OIDC token exchange returned HTTP {}", resp.status()));
        }
        resp.json::<TokenResponse>().await.map_err(|e| {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::UpstreamErrorReason::InvalidResponse,
            );
            format!("OIDC token response parse failed: {e}")
        })
    }

    async fn refresh_tokens(&self, refresh_token: &str) -> Result<TokenResponse, String> {
        let cfg = self.config.as_ref().ok_or_else(|| "browser sign-in not configured".to_string())?;
        let eps = self.resolve_endpoints().await?;
        let body = emcp::url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", refresh_token)
            .append_pair("client_id", &cfg.client_id)
            .append_pair("client_secret", &cfg.client_secret)
            .finish();
        let resp = self
            .http
            .post(&eps.token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                crate::metrics::record_upstream_error(
                    crate::metrics::UpstreamService::Keycloak,
                    crate::metrics::classify_reqwest_error(&e),
                );
                format!("OIDC token refresh request failed: {e}")
            })?;
        if !resp.status().is_success() {
            let reason = if resp.status().is_server_error() {
                crate::metrics::UpstreamErrorReason::Http5xx
            } else {
                crate::metrics::UpstreamErrorReason::RefreshFailed
            };
            crate::metrics::record_upstream_error(crate::metrics::UpstreamService::Keycloak, reason);
            return Err(format!("OIDC token refresh returned HTTP {}", resp.status()));
        }
        resp.json::<TokenResponse>().await.map_err(|e| {
            crate::metrics::record_upstream_error(
                crate::metrics::UpstreamService::Keycloak,
                crate::metrics::UpstreamErrorReason::InvalidResponse,
            );
            format!("OIDC refresh response parse failed: {e}")
        })
    }

    async fn fetch_userinfo(&self, access_token: &str) -> Option<Value> {
        let eps = self.resolve_endpoints().await.ok()?;
        let url = eps.userinfo_endpoint?;
        let resp = self.http.get(&url).bearer_auth(access_token).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    }

    async fn fetch_workos_picture_url(&self, user_id: &str) -> Option<String> {
        let cfg = self.config.as_ref()?;
        let api_key = cfg.workos_api_key.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        if !is_valid_workos_user_id(user_id) {
            return None;
        }
        let base = cfg.workos_api_base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        let url = format!("{base}/user_management/users/{user_id}");
        let lookup = async {
            let resp = match self
                .http
                .get(&url)
                .bearer_auth(api_key)
                .timeout(WORKOS_LOOKUP_TIMEOUT)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) if e.is_timeout() => {
                    tracing::warn!("WorkOS profile photo lookup timed out");
                    return None;
                }
                Err(_) => {
                    tracing::warn!("WorkOS profile photo lookup request failed");
                    return None;
                }
            };
            if !resp.status().is_success() {
                tracing::warn!(
                    status = resp.status().as_u16(),
                    "WorkOS profile photo lookup returned non-success status"
                );
                return None;
            }
            let body = match resp.json::<WorkosUserResponse>().await {
                Ok(b) => b,
                Err(_) => {
                    tracing::warn!("WorkOS profile photo lookup response JSON parse failed");
                    return None;
                }
            };
            sanitize_https_picture_url(body.profile_picture_url.as_deref())
        };
        match tokio::time::timeout(WORKOS_LOOKUP_TIMEOUT, lookup).await {
            Ok(picture_url) => picture_url,
            Err(_) => {
                tracing::warn!("WorkOS profile photo lookup timed out");
                None
            }
        }
    }

    /// Authenticates a REST request via `tc_session` cookie (called by `emcp` ONLY when
    /// `Authorization` is absent on REST routes).
    pub async fn authenticate_rest(
        &self,
        shared: &Shared,
        method: &Method,
        headers: &HeaderMap,
    ) -> RestAuthOutcome {
        let Some(session_id) = extract_session_cookie(headers) else {
            return RestAuthOutcome::Anonymous;
        };
        let Ok(svc) = shared.svc() else {
            return RestAuthOutcome::Anonymous;
        };
        let sid_lookup = session_id.clone();
        let svc_lookup = svc.clone();
        let record = match tokio::task::spawn_blocking(move || svc_lookup.db.get_web_session(&sid_lookup)).await {
            Ok(Ok(Some(rec))) => rec,
            _ => return RestAuthOutcome::Anonymous,
        };

        let now = Utc::now();
        let now_iso = format_rfc3339(now);
        let expired = is_expired(&record.expires_at, now);
        if expired {
            let mut refreshed = false;
            if let Some(rt) = record.refresh_token.as_deref()
                && self.config.is_some()
                && let Ok(tok) = self.refresh_tokens(rt).await
            {
                let new_exp = format_rfc3339(now + ChronoDuration::seconds(SESSION_TTL_SECS));
                let sid_upd = session_id.clone();
                let svc_upd = svc.clone();
                let at = Some(tok.access_token);
                let new_rt = tok.refresh_token;
                let exp_c = new_exp.clone();
                let now_c = now_iso.clone();
                if tokio::task::spawn_blocking(move || {
                    svc_upd.db.update_web_session_tokens(&sid_upd, at.as_deref(), new_rt.as_deref(), &exp_c, &now_c)
                })
                .await
                .is_ok_and(|r| r.is_ok())
                {
                    refreshed = true;
                }
            }
            if !refreshed {
                let sid_del = session_id.clone();
                let svc_del = svc.clone();
                let _ = tokio::task::spawn_blocking(move || svc_del.db.delete_web_session(&sid_del)).await;
                return RestAuthOutcome::Anonymous;
            }
        }

        if is_state_changing(method) {
            let allowed = self.config.as_ref().map(|c| c.allowed_origins.as_slice()).unwrap_or(&[]);
            if !check_csrf(headers, allowed) {
                return RestAuthOutcome::Reject {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_REJECTED",
                    message: "cross-site cookie request rejected".into(),
                };
            }
        }

        let issuer = self
            .config
            .as_ref()
            .map(|c| c.identity_issuer.clone())
            .unwrap_or_default();
        let principal = session_to_principal(&record, &issuer);
        RestAuthOutcome::Authenticated(principal)
    }
}

/// Strictly validates that `user_id` matches `^user_[A-Za-z0-9]+$` so it is safe to interpolate
/// into a WorkOS User Management API path segment without path traversal or injection.
pub fn is_valid_workos_user_id(user_id: &str) -> bool {
    let Some(rest) = user_id.strip_prefix("user_") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Strictly validates an OIDC profile picture URL.
///
/// Accepts only valid `https://` URLs with a non-empty host, no whitespace or control characters,
/// and length at most 2048 bytes. Rejects `http://`, `javascript:`, `data:`, empty/blank values,
/// and malformed URLs by returning `None`.
pub fn sanitize_https_picture_url(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    if s.is_empty() || s.len() > 2048 {
        return None;
    }
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    if !s.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        return None;
    }
    if s[8..].starts_with(['/', '\\']) {
        return None;
    }
    let parsed = Url::parse(s).ok()?;
    if parsed.scheme() != "https" || !parsed.has_host() {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    let out = String::from(parsed);
    if out.len() > 2048 {
        return None;
    }
    Some(out)
}

/// Strictly validates `return_to` to prevent open redirects.
///
/// Accepts only relative paths starting with a single `/` (not `//`), containing no `\`,
/// no control characters, and no `:` in the path component (before `?` or `#`).
/// Any invalid or missing value defaults to `"/"`.
pub fn sanitize_return_to(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return "/".to_string();
    };
    if s.is_empty() || s.len() > 2048 {
        return "/".to_string();
    }
    if !s.starts_with('/') || s.starts_with("//") {
        return "/".to_string();
    }
    if s.contains('\\') || s.chars().any(char::is_control) {
        return "/".to_string();
    }
    let path_part = s.split(['?', '#']).next().unwrap_or(s);
    if path_part.contains(':') {
        return "/".to_string();
    }
    s.to_string()
}

/// Generates `num_bytes` of OS CSPRNG entropy encoded as URL-safe base64 without padding.
pub fn random_token_b64url(num_bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf).map_err(|e| format!("CSPRNG failure: {e}"))?;
    Ok(B64URL.encode(buf))
}

/// Computes RFC 7636 PKCE `S256` code challenge: `BASE64URL-ENCODE(SHA256(ASCII(verifier)))`.
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    B64URL.encode(digest)
}

/// Extracts the `tc_session` cookie value from HTTP `Cookie` header(s), if present and non-empty.
pub fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == SESSION_COOKIE_NAME
            {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Builds a `Set-Cookie` header value for `tc_session`.
pub fn build_session_cookie(session_id: &str, max_age_secs: i64, secure: bool) -> String {
    if secure {
        format!("{SESSION_COOKIE_NAME}={session_id}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={max_age_secs}")
    } else {
        format!("{SESSION_COOKIE_NAME}={session_id}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}")
    }
}

/// Builds a `Set-Cookie` header value that clears `tc_session` (`Max-Age=0`).
pub fn build_clear_session_cookie(secure: bool) -> String {
    build_session_cookie("", 0, secure)
}

/// True for HTTP methods that can mutate state and therefore require CSRF validation on cookie auth.
pub fn is_state_changing(method: &Method) -> bool {
    matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE)
}

/// Enforces CSRF protection for cookie-authenticated state-changing requests.
///
/// Requires `Sec-Fetch-Site: same-origin` (without a contradicting `Origin`) OR an `Origin`
/// header matching either a configured `allowed_origins` entry or the request's `Host` header.
pub fn check_csrf(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let sec_fetch_site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase());
    let origin = headers
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let origin_matches = |orig: &str| -> bool {
        if orig == "null" {
            return false;
        }
        let Some(norm) = origin_of(orig) else {
            return false;
        };
        if allowed_origins.iter().any(|a| a.eq_ignore_ascii_case(&norm)) {
            return true;
        }
        if let Some(host) = headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            if norm == format!("https://{host}") || norm == format!("http://{host}") {
                return true;
            }
        }
        false
    };

    if let Some(sfs) = sec_fetch_site.as_deref() {
        if sfs == "same-origin" {
            // If Origin is also sent, ensure it doesn't contradict same-origin.
            return origin.as_deref().is_none_or(origin_matches);
        }
        return false;
    }

    origin.as_deref().is_some_and(origin_matches)
}

/// Decodes the JSON payload (middle segment) of a JWT returned directly from the OIDC token endpoint.
pub fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = B64URL.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

struct ExtractedIdentity {
    user_id: String,
    oidc_sub: Option<String>,
    email: Option<String>,
    email_verified: Option<bool>,
    display_name: Option<String>,
    picture_url: Option<String>,
}

fn claim_nonempty(claims: &Value, key: &str) -> Option<String> {
    claims
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_empty_claim(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

fn merge_missing_claims(dst: &mut Value, src: &Value) {
    let (Some(dst_obj), Some(src_obj)) = (dst.as_object_mut(), src.as_object()) else {
        return;
    };
    for (k, v) in src_obj {
        if is_empty_claim(v) {
            continue;
        }
        let should_insert = match dst_obj.get(k) {
            None => true,
            Some(existing) => is_empty_claim(existing),
        };
        if should_insert {
            dst_obj.insert(k.clone(), v.clone());
        }
    }
}

fn extract_identity(claims: &Value, subject_claim: Option<&str>) -> Option<ExtractedIdentity> {
    let oidc_sub = claim_nonempty(claims, "sub");
    let user_id = subject_claim
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|k| claim_nonempty(claims, k))
        .or_else(|| claim_nonempty(claims, DEFAULT_WEB_SUBJECT_CLAIM))
        .or_else(|| oidc_sub.clone())?;
    let email = claim_nonempty(claims, "email");
    let email_verified = claims.get("email_verified").and_then(Value::as_bool);
    let display_name = ["name", "preferred_username", "email"]
        .iter()
        .find_map(|k| claim_nonempty(claims, k));
    let picture_url = ["picture", "avatar_url"]
        .iter()
        .find_map(|k| claims.get(*k).and_then(Value::as_str).and_then(|s| sanitize_https_picture_url(Some(s))));
    Some(ExtractedIdentity {
        user_id,
        oidc_sub,
        email,
        email_verified,
        display_name,
        picture_url,
    })
}

fn session_to_principal(rec: &WebSessionRecord, issuer: &str) -> Principal {
    let mut claims = serde_json::Map::new();
    if let Some(sub) = &rec.oidc_sub {
        claims.insert("sub".into(), json!(sub));
    } else {
        claims.insert("sub".into(), json!(rec.user_id));
    }
    if rec.oidc_sub.as_deref().is_some_and(|s| s != rec.user_id) {
        claims.insert("workos_id".into(), json!(rec.user_id));
    }
    if let Some(email) = &rec.email {
        claims.insert("email".into(), json!(email));
    }
    if let Some(ev) = rec.email_verified {
        claims.insert("email_verified".into(), json!(ev));
    }
    if let Some(name) = &rec.display_name {
        claims.insert("name".into(), json!(name));
    }
    if let Some(picture_url) = sanitize_https_picture_url(rec.picture_url.as_deref()) {
        claims.insert("picture".into(), json!(picture_url));
    }
    claims.insert(WEB_IS_NEW_USER_CLAIM.into(), json!(rec.is_new_user));
    Principal {
        api_token: None,
        authenticated: true,
        subject: rec.user_id.clone(),
        issuer: issuer.to_string(),
        scopes: vec![],
        claims: Value::Object(claims),
    }
}

fn format_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn is_expired(expires_at: &str, now: DateTime<Utc>) -> bool {
    match DateTime::parse_from_rfc3339(expires_at) {
        Ok(dt) => dt.with_timezone(&Utc) <= now,
        Err(_) => expires_at <= format_rfc3339(now).as_str(),
    }
}

// ---- HTTP handlers mounted at /auth/login, /auth/callback, /auth/logout ----

#[derive(Clone)]
struct AuthRouterState {
    shared: Shared,
    web_auth: WebAuth,
}

#[derive(Deserialize)]
struct LoginQuery {
    return_to: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct LogoutQuery {
    return_to: Option<String>,
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({"error": {"code": code, "message": message}});
    (
        status,
        [(CONTENT_TYPE, "application/json"), (CACHE_CONTROL, "no-store")],
        body.to_string(),
    )
        .into_response()
}

fn not_configured_response() -> Response {
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "WEB_AUTH_NOT_CONFIGURED",
        "browser sign-in not configured",
    )
}

fn build_authorize_url(
    authorization_endpoint: &str,
    cfg: &WebAuthConfig,
    state: &str,
    code_challenge: &str,
) -> Result<Url, emcp::url::ParseError> {
    let mut auth_url = Url::parse(authorization_endpoint)?;
    {
        let mut qp = auth_url.query_pairs_mut();
        qp.append_pair("response_type", "code")
            .append_pair("client_id", &cfg.client_id)
            .append_pair("redirect_uri", &cfg.redirect_uri)
            .append_pair("scope", "openid profile email offline_access")
            .append_pair("state", state)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256");
        if let Some(alias) = cfg.idp_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("kc_idp_hint", alias);
        }
    }
    Ok(auth_url)
}

async fn auth_login(
    State(st): State<AuthRouterState>,
    Query(q): Query<LoginQuery>,
) -> Response {
    let Some(cfg) = st.web_auth.config() else {
        return not_configured_response();
    };
    let Ok(svc) = st.shared.svc() else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", "ledger not started");
    };
    let eps = match st.web_auth.resolve_endpoints().await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(error = %e, "browser login failed to resolve OIDC endpoints");
            return json_error(StatusCode::BAD_GATEWAY, "OIDC_DISCOVERY_FAILED", "identity provider unavailable");
        }
    };

    let return_to = sanitize_return_to(q.return_to.as_deref());
    let Ok(state) = random_token_b64url(32) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "random generator failed");
    };
    let Ok(code_verifier) = random_token_b64url(32) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "random generator failed");
    };
    let code_challenge = pkce_s256_challenge(&code_verifier);

    let now = Utc::now();
    let now_iso = format_rfc3339(now);
    let expires_at = format_rfc3339(now + ChronoDuration::seconds(STATE_TTL_SECS));
    let rec = WebAuthStateRecord {
        state: state.clone(),
        pkce_verifier: code_verifier,
        return_to,
        expires_at,
    };
    let svc_ins = svc.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || svc_ins.db.insert_web_auth_state(&rec, &now_iso))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()))
    {
        tracing::warn!(error = %e, "failed to store browser auth state");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "failed to start sign-in");
    }

    let auth_url = match build_authorize_url(&eps.authorization_endpoint, cfg, &state, &code_challenge) {
        Ok(u) => u,
        Err(_) => {
            return json_error(StatusCode::BAD_GATEWAY, "OIDC_DISCOVERY_FAILED", "invalid authorization_endpoint");
        }
    };

    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(loc) = HeaderValue::from_str(auth_url.as_str()) {
        resp.headers_mut().insert(LOCATION, loc);
    }
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn auth_callback(
    State(st): State<AuthRouterState>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(cfg) = st.web_auth.config() else {
        return not_configured_response();
    };
    let Ok(svc) = st.shared.svc() else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", "ledger not started");
    };

    if q.error.as_deref().is_some_and(|e| !e.trim().is_empty()) {
        return json_error(StatusCode::BAD_REQUEST, "OIDC_ERROR", "identity provider rejected sign-in");
    }
    let Some(code) = q.code.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "INVALID_CALLBACK", "missing authorization code");
    };
    let Some(state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "INVALID_STATE", "missing state");
    };

    let now = Utc::now();
    let now_iso = format_rfc3339(now);
    let state_owned = state.to_string();
    let now_c = now_iso.clone();
    let svc_consume = svc.clone();
    let auth_state = match tokio::task::spawn_blocking(move || {
        svc_consume.db.consume_web_auth_state(&state_owned, &now_c)
    })
    .await
    {
        Ok(Ok(Some(rec))) => rec,
        Ok(Ok(None)) => {
            return json_error(StatusCode::BAD_REQUEST, "INVALID_STATE", "invalid, expired, or replayed auth state");
        }
        _ => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "failed to validate auth state");
        }
    };

    let tokens = match st.web_auth.exchange_code(code, &auth_state.pkce_verifier).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "OIDC code exchange failed");
            return json_error(StatusCode::BAD_GATEWAY, "TOKEN_EXCHANGE_FAILED", "token exchange failed");
        }
    };

    let mut claims = json!({});
    if let Some(id_claims) = tokens.id_token.as_deref().and_then(decode_jwt_payload) {
        merge_missing_claims(&mut claims, &id_claims);
    }
    if let Some(at_claims) = decode_jwt_payload(&tokens.access_token) {
        merge_missing_claims(&mut claims, &at_claims);
    }

    let subject_claim_key = cfg
        .subject_claim
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_WEB_SUBJECT_CLAIM);
    let needs_userinfo = claim_nonempty(&claims, "sub").is_none()
        || claim_nonempty(&claims, subject_claim_key).is_none()
        || claim_nonempty(&claims, "name").is_none()
        || claim_nonempty(&claims, "email").is_none()
        || (claim_nonempty(&claims, "picture").is_none() && claim_nonempty(&claims, "avatar_url").is_none());
    if needs_userinfo
        && let Some(ui) = st.web_auth.fetch_userinfo(&tokens.access_token).await
    {
        merge_missing_claims(&mut claims, &ui);
    }

    let Some(mut ident) = extract_identity(&claims, cfg.subject_claim.as_deref()) else {
        return json_error(StatusCode::BAD_GATEWAY, "IDENTITY_MISSING", "OIDC response missing subject claim");
    };

    if ident.picture_url.is_none() {
        ident.picture_url = st.web_auth.fetch_workos_picture_url(&ident.user_id).await;
    }

    // Atomically upsert user identity + onboarding funnel state on browser login.
    let now2 = Utc::now();
    let now2_iso = format_rfc3339(now2);
    let svc_id = svc.clone();
    let uid_id = ident.user_id.clone();
    let dn_id = ident.display_name.clone();
    let sub_id = ident.oidc_sub.clone();
    let em_id = ident.email.clone();
    let ev_id = ident.email_verified;
    let now_signin = now2_iso.clone();
    let is_new_user = match tokio::task::spawn_blocking(move || {
        svc_id.db.record_web_signin(
            &uid_id,
            dn_id.as_deref(),
            sub_id.as_deref(),
            em_id.as_deref(),
            ev_id,
            &now_signin,
        )
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r.map_err(|e| e.to_string()))
    {
        Ok(outcome) => {
            if outcome.is_new_user {
                st.shared.onboarding_metrics().record_signup_new();
            } else {
                st.shared.onboarding_metrics().record_signin_returning();
            }
            outcome.is_new_user
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to record user web sign-in");
            false
        }
    };

    let Ok(session_id) = random_token_b64url(32) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "random generator failed");
    };
    let expires_at = format_rfc3339(now2 + ChronoDuration::seconds(SESSION_TTL_SECS));
    let session_rec = WebSessionRecord {
        session_id: session_id.clone(),
        user_id: ident.user_id,
        oidc_sub: ident.oidc_sub,
        email: ident.email,
        email_verified: ident.email_verified,
        display_name: ident.display_name,
        picture_url: ident.picture_url,
        access_token: Some(tokens.access_token),
        refresh_token: tokens.refresh_token,
        expires_at,
        created_at: now2_iso.clone(),
        updated_at: now2_iso.clone(),
        is_new_user,
    };
    let svc_sess = svc.clone();
    let previous = extract_session_cookie(&headers);
    if let Err(e) = tokio::task::spawn_blocking(move || {
        svc_sess.db.replace_web_session(previous.as_deref(), &session_rec, &now2_iso)
    })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()))
    {
        tracing::warn!(error = %e, "failed to create web session");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "failed to create session");
    }

    let return_to = sanitize_return_to(Some(&auth_state.return_to));
    let cookie = build_session_cookie(&session_id, SESSION_TTL_SECS, cfg.cookie_secure);
    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(cval) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(SET_COOKIE, cval);
    }
    if let Ok(loc) = HeaderValue::from_str(&return_to) {
        resp.headers_mut().insert(LOCATION, loc);
    }
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn auth_logout(
    State(st): State<AuthRouterState>,
    headers: HeaderMap,
    Query(q): Query<LogoutQuery>,
) -> Response {
    let Some(cfg) = st.web_auth.config() else {
        return not_configured_response();
    };
    let session_cookie = extract_session_cookie(&headers);
    if session_cookie.is_some() && !check_csrf(&headers, &cfg.allowed_origins) {
        return json_error(
            StatusCode::FORBIDDEN,
            "CSRF_REJECTED",
            "cross-site logout request rejected",
        );
    }
    // Sign out of this application only. Already deleted sessions are a success.
    if let Some(sid) = session_cookie {
        let Ok(svc) = st.shared.svc() else {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", "ledger not started");
        };
        let deleted = tokio::task::spawn_blocking(move || svc.db.delete_web_session(&sid)).await;
        if !matches!(deleted, Ok(Ok(_))) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "failed to end session");
        }
    }

    let clear_cookie = build_clear_session_cookie(cfg.cookie_secure);
    let mut resp = if let Some(rt) = q.return_to.as_deref() {
        let target = sanitize_return_to(Some(rt));
        let mut r = StatusCode::FOUND.into_response();
        if let Ok(loc) = HeaderValue::from_str(&target) {
            r.headers_mut().insert(LOCATION, loc);
        }
        r
    } else {
        (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            json!({"ok": true}).to_string(),
        )
            .into_response()
    };
    if let Ok(cval) = HeaderValue::from_str(&clear_cookie) {
        resp.headers_mut().insert(SET_COOKIE, cval);
    }
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Builds the Axum router serving `/auth/login`, `/auth/callback`, and `/auth/logout`.
pub fn web_auth_router(shared: Shared, web_auth: WebAuth) -> Router {
    let state = AuthRouterState { shared, web_auth };
    Router::new()
        .route("/auth/login", get(auth_login))
        .route("/auth/callback", get(auth_callback))
        .route("/auth/logout", post(auth_logout))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_return_to_allows_safe_relative_paths() {
        assert_eq!(sanitize_return_to(Some("/")), "/");
        assert_eq!(sanitize_return_to(Some("/questions/Q4")), "/questions/Q4");
        assert_eq!(sanitize_return_to(Some("/questions/Q4?tab=plan#top")), "/questions/Q4?tab=plan#top");
        assert_eq!(sanitize_return_to(Some("/questions/Q4?since=2026-01-01T00:00:00Z")), "/questions/Q4?since=2026-01-01T00:00:00Z");
    }

    #[test]
    fn sanitize_return_to_blocks_open_redirects_and_schemes() {
        for bad in [
            "",
            "https://evil.com",
            "http://theorycraft.gigamind.io",
            "//evil.com",
            "///evil.com",
            "/\\evil.com",
            "\\evil.com",
            "javascript:alert(1)",
            "/foo:bar",
            " /questions/Q4",
            "/questions/Q4\r\nSet-Cookie: a=b",
            "/questions/Q4\0",
        ] {
            assert_eq!(sanitize_return_to(Some(bad)), "/", "expected {bad:?} to sanitize to /");
        }
        assert_eq!(sanitize_return_to(None), "/");
    }

    #[test]
    fn sanitize_https_picture_url_accepts_valid_https_and_rejects_unsafe_inputs() {
        assert_eq!(
            sanitize_https_picture_url(Some("https://lh3.googleusercontent.com/a/ACg8ocK-photo=s96-c")).as_deref(),
            Some("https://lh3.googleusercontent.com/a/ACg8ocK-photo=s96-c"),
        );
        assert_eq!(
            sanitize_https_picture_url(Some("HTTPS://avatars.githubusercontent.com/u/12345?v=4")).as_deref(),
            Some("https://avatars.githubusercontent.com/u/12345?v=4"),
        );
        let max_len_url = format!("https://example.com/{}", "a".repeat(2048 - "https://example.com/".len()));
        assert_eq!(max_len_url.len(), 2048);
        assert_eq!(sanitize_https_picture_url(Some(&max_len_url)).as_deref(), Some(max_len_url.as_str()));

        let too_long_url = format!("https://example.com/{}", "a".repeat(2049 - "https://example.com/".len()));
        assert_eq!(too_long_url.len(), 2049);
        assert_eq!(sanitize_https_picture_url(Some(&too_long_url)), None);

        assert_eq!(sanitize_https_picture_url(None), None);
        for bad in [
            "",
            "   ",
            "http://lh3.googleusercontent.com/a/photo",
            "javascript:alert(1)",
            "data:image/png;base64,iVBORw0KGgo=",
            "ftp://example.com/avatar.png",
            "//example.com/avatar.png",
            "https://",
            "https:///path-without-host",
            " https://example.com/a.png",
            "https://example.com/a.png ",
            "https://example.com/a b.png",
            "https://example.com/a\nb.png",
            "https://example.com/a\r\nb.png",
            "https://example.com/a\tb.png",
            "https://example.com/a\0b.png",
        ] {
            assert_eq!(
                sanitize_https_picture_url(Some(bad)),
                None,
                "expected {bad:?} to be rejected",
            );
        }
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn session_cookie_parse_and_build() {
        let cookie_str = build_session_cookie("abc123", 86400, true);
        assert!(cookie_str.contains("tc_session=abc123"));
        assert!(cookie_str.contains("HttpOnly"));
        assert!(cookie_str.contains("Secure"));
        assert!(cookie_str.contains("SameSite=Lax"));
        assert!(cookie_str.contains("Max-Age=86400"));

        let insecure = build_session_cookie("abc123", 86400, false);
        assert!(!insecure.contains("Secure"));

        let clear = build_clear_session_cookie(true);
        assert!(clear.contains("Max-Age=0"));

        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("other=1; tc_session=tok-xyz; theme=dark"));
        assert_eq!(extract_session_cookie(&headers).as_deref(), Some("tok-xyz"));
    }

    #[test]
    fn csrf_checks_sec_fetch_site_and_origin() {
        let allowed = vec!["https://theorycraft.gigamind.io".to_string()];

        // Same-origin Sec-Fetch-Site passes
        let mut h = HeaderMap::new();
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(check_csrf(&h, &allowed));

        // Cross-site Sec-Fetch-Site fails
        let mut h = HeaderMap::new();
        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!check_csrf(&h, &allowed));

        // Matching Origin without Sec-Fetch-Site passes
        let mut h = HeaderMap::new();
        h.insert(ORIGIN, HeaderValue::from_static("https://theorycraft.gigamind.io"));
        assert!(check_csrf(&h, &allowed));

        // Mismatched Origin fails
        let mut h = HeaderMap::new();
        h.insert(ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(!check_csrf(&h, &allowed));

        // Matching Host fallback passes
        let mut h = HeaderMap::new();
        h.insert(HOST, HeaderValue::from_static("127.0.0.1:8080"));
        h.insert(ORIGIN, HeaderValue::from_static("http://127.0.0.1:8080"));
        assert!(check_csrf(&h, &[]));

        // Missing both fails
        let h = HeaderMap::new();
        assert!(!check_csrf(&h, &allowed));
    }

    #[test]
    fn is_valid_workos_user_id_validates_strict_format() {
        assert!(is_valid_workos_user_id("user_01MA3ZP27WSFBPSQFMD5BJAQ89"));
        assert!(is_valid_workos_user_id("user_abc123XYZ"));

        for bad in [
            "",
            "user_",
            "../foo",
            "user_../foo",
            "user_foo/bar",
            "user_foo_bar",
            "user_foo?x=1",
            "user_foo#frag",
            "user_foo%2fbar",
            "69b6ec7c-1111-2222-3333-444444444444",
            "USER_01MA3ZP27WSFBPSQFMD5BJAQ89",
            " user_01MA3ZP27WSFBPSQFMD5BJAQ89",
            "user_01MA3ZP27WSFBPSQFMD5BJAQ89 ",
        ] {
            assert!(!is_valid_workos_user_id(bad), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn debug_redacts_secrets_and_tokens() {
        let cfg = WebAuthConfig {
            client_id: "theorycraft-web".into(),
            client_secret: "super-secret-value".into(),
            redirect_uri: "https://theorycraft.gigamind.io/auth/callback".into(),
            issuer: DEFAULT_WEB_ISSUER.into(),
            authorization_endpoint: None,
            token_endpoint: None,
            userinfo_endpoint: None,
            cookie_secure: true,
            subject_claim: None,
            identity_issuer: DEFAULT_WEB_ISSUER.into(),
            allowed_origins: vec![],
            idp_hint: None,
            workos_api_key: Some("sk_live_super_secret_workos_key".into()),
            workos_api_base_url: DEFAULT_WORKOS_API_BASE_URL.into(),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-value"));
        assert!(!dbg.contains("sk_live_super_secret_workos_key"));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn build_authorize_url_includes_kc_idp_hint_only_when_set() {
        let mut cfg = WebAuthConfig {
            client_id: "theorycraft-web".into(),
            client_secret: "secret".into(),
            redirect_uri: "https://theorycraft.gigamind.io/auth/callback".into(),
            issuer: DEFAULT_WEB_ISSUER.into(),
            authorization_endpoint: None,
            token_endpoint: None,
            userinfo_endpoint: None,
            cookie_secure: true,
            subject_claim: None,
            identity_issuer: DEFAULT_WEB_ISSUER.into(),
            allowed_origins: vec![],
            idp_hint: Some("workos-prod".into()),
            workos_api_key: None,
            workos_api_base_url: DEFAULT_WORKOS_API_BASE_URL.into(),
        };

        let url = build_authorize_url(
            "https://auth.example.com/protocol/openid-connect/auth",
            &cfg,
            "st-1",
            "ch-1",
        )
        .unwrap();
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(params.get("kc_idp_hint").map(String::as_str), Some("workos-prod"));

        cfg.idp_hint = None;
        let url_none = build_authorize_url(
            "https://auth.example.com/protocol/openid-connect/auth",
            &cfg,
            "st-1",
            "ch-1",
        )
        .unwrap();
        let params_none: std::collections::HashMap<_, _> = url_none.query_pairs().into_owned().collect();
        assert!(!params_none.contains_key("kc_idp_hint"));

        cfg.idp_hint = Some("   ".into());
        let url_blank = build_authorize_url(
            "https://auth.example.com/protocol/openid-connect/auth",
            &cfg,
            "st-1",
            "ch-1",
        )
        .unwrap();
        let params_blank: std::collections::HashMap<_, _> = url_blank.query_pairs().into_owned().collect();
        assert!(!params_blank.contains_key("kc_idp_hint"));
    }

    #[test]
    fn from_env_parses_idp_hint_default_override_and_disable() {
        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web");
            std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-sec");
            std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "https://example.com/auth/callback");
            std::env::remove_var("THEORYCRAFT_WEB_IDP_HINT");
        }
        let cfg_unset = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_unset.idp_hint.as_deref(), Some(DEFAULT_WEB_IDP_HINT));

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "");
        }
        let cfg_empty = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_empty.idp_hint, None);

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "   ");
        }
        let cfg_blank = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_blank.idp_hint, None);

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "none");
        }
        let cfg_none = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_none.idp_hint, None);

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "  NONE  ");
        }
        let cfg_none_upper = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_none_upper.idp_hint, None);

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "  workos-prod  ");
        }
        let cfg_set = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_set.idp_hint.as_deref(), Some("workos-prod"));

        unsafe {
            std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
        }
        let cfg_sub_default = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_sub_default.subject_claim.as_deref(), Some(DEFAULT_WEB_SUBJECT_CLAIM));

        let cfg_sub_gateway = WebAuthConfig::from_env(None, None, Some("gateway_uid".into()), None).unwrap();
        assert_eq!(cfg_sub_gateway.subject_claim.as_deref(), Some("gateway_uid"));

        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_SUBJECT_CLAIM", "  custom_sub  ");
        }
        let cfg_sub_env = WebAuthConfig::from_env(None, None, Some("gateway_uid".into()), None).unwrap();
        assert_eq!(cfg_sub_env.subject_claim.as_deref(), Some("custom_sub"));

        unsafe {
            std::env::remove_var("WORKOS_API_KEY");
            std::env::remove_var("WORKOS_API_BASE_URL");
        }
        let cfg_workos_default = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_workos_default.workos_api_key, None);
        assert_eq!(cfg_workos_default.workos_api_base_url, DEFAULT_WORKOS_API_BASE_URL);

        unsafe {
            std::env::set_var("WORKOS_API_KEY", "   ");
            std::env::set_var("WORKOS_API_BASE_URL", "  http://127.0.0.1:9999  ");
        }
        let cfg_workos_blank_key = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_workos_blank_key.workos_api_key, None);
        assert_eq!(cfg_workos_blank_key.workos_api_base_url, "http://127.0.0.1:9999");

        unsafe {
            std::env::set_var("WORKOS_API_KEY", "  sk_test_123  ");
        }
        let cfg_workos_set = WebAuthConfig::from_env(None, None, None, None).unwrap();
        assert_eq!(cfg_workos_set.workos_api_key.as_deref(), Some("sk_test_123"));

        for key in [
            "THEORYCRAFT_WEB_CLIENT_ID",
            "THEORYCRAFT_WEB_CLIENT_SECRET",
            "THEORYCRAFT_WEB_REDIRECT_URI",
            "THEORYCRAFT_WEB_IDP_HINT",
            "THEORYCRAFT_WEB_SUBJECT_CLAIM",
            "WORKOS_API_KEY",
            "WORKOS_API_BASE_URL",
        ] {
            unsafe { std::env::remove_var(key) };
        }
    }

    #[test]
    fn merge_missing_claims_respects_precedence_and_skips_empty_values() {
        let mut claims = json!({});
        // ID token has sub + blank workos_id
        merge_missing_claims(&mut claims, &json!({
            "sub": "69b6ec7c-0000-0000-0000-000000000001",
            "workos_id": "   ",
            "email": "id@example.org",
        }));
        // Access token supplies workos_id and tries to overwrite sub/email
        merge_missing_claims(&mut claims, &json!({
            "sub": "different-sub",
            "workos_id": "user_01MA3ZP27WSFBPSQFMD5BJAQ89",
            "email": "at@example.org",
        }));
        // Userinfo supplies name and tries to overwrite workos_id
        merge_missing_claims(&mut claims, &json!({
            "workos_id": "user_from_userinfo",
            "name": "Alice",
        }));
        assert_eq!(claims["sub"], "69b6ec7c-0000-0000-0000-000000000001");
        assert_eq!(claims["workos_id"], "user_01MA3ZP27WSFBPSQFMD5BJAQ89");
        assert_eq!(claims["email"], "id@example.org");
        assert_eq!(claims["name"], "Alice");
    }

    #[test]
    fn extract_identity_resolves_workos_id_and_falls_back_to_sub() {
        let both = json!({
            "sub": "69b6ec7c-1111-2222-3333-444444444444",
            "workos_id": "user_01MA3ZP27WSFBPSQFMD5BJAQ89",
            "email": "alice@example.org",
        });
        let id = extract_identity(&both, None).unwrap();
        assert_eq!(id.user_id, "user_01MA3ZP27WSFBPSQFMD5BJAQ89");
        assert_eq!(id.oidc_sub.as_deref(), Some("69b6ec7c-1111-2222-3333-444444444444"));

        // Explicit sub override selects sub while preserving oidc_sub.
        let id_sub = extract_identity(&both, Some("sub")).unwrap();
        assert_eq!(id_sub.user_id, "69b6ec7c-1111-2222-3333-444444444444");
        assert_eq!(id_sub.oidc_sub.as_deref(), Some("69b6ec7c-1111-2222-3333-444444444444"));

        // Missing or blank workos_id falls back cleanly to sub.
        let no_workos = json!({
            "sub": "69b6ec7c-1111-2222-3333-444444444444",
            "workos_id": "   ",
            "email": "alice@example.org",
        });
        let id_fb = extract_identity(&no_workos, Some("workos_id")).unwrap();
        assert_eq!(id_fb.user_id, "69b6ec7c-1111-2222-3333-444444444444");
        assert_eq!(id_fb.oidc_sub.as_deref(), Some("69b6ec7c-1111-2222-3333-444444444444"));
    }
}
