//! End-to-end tests for confidential BFF browser sign-in (`TC-T-BROWSER-AUTH-BFF`):
//! - `/auth/login`, `/auth/callback`, `/auth/logout`
//! - Open-redirect protection on `return_to`
//! - Single-use PKCE state replay rejection (`400`)
//! - `tc_session` cookie authentication on `/api/v1/whoami`, `/api/v1/profile/pull-requests`, and writes
//! - CSRF rejection (`403 CSRF_REJECTED`) on cross-site cookie writes and logout
//! - `503` when unconfigured, with Bearer auth 100% unchanged
//!
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_browser_auth`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use emcp_ledger::v2::Shared;
use emcp_ledger::web_auth::pkce_s256_challenge;
use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
#[path = "support/issuer.rs"]
mod issuer;

use forgejo_mock::{ForgejoMock, MockUser};
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn fake_jwt(claims: &Value) -> String {
    let hdr = B64.encode(br#"{"alg":"ES256","typ":"JWT"}"#);
    let body = B64.encode(serde_json::to_vec(claims).unwrap());
    format!("{hdr}.{body}.sig")
}

#[derive(Clone, Default)]
struct MockOidcState {
    expected_client_id: String,
    expected_client_secret: String,
    expected_challenge: Arc<Mutex<Option<String>>>,
    id_claims: Arc<Mutex<Value>>,
    access_claims: Option<Value>,
    userinfo_claims: Option<Value>,
}

struct MockOidc {
    url: String,
    state: MockOidcState,
}

impl MockOidc {
    async fn start(client_id: &str, client_secret: &str, id_claims: Value) -> Self {
        Self::start_with_tokens(client_id, client_secret, id_claims, None, None).await
    }

    async fn start_with_tokens(
        client_id: &str,
        client_secret: &str,
        id_claims: Value,
        access_claims: Option<Value>,
        userinfo_claims: Option<Value>,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockOidcState {
            expected_client_id: client_id.to_string(),
            expected_client_secret: client_secret.to_string(),
            expected_challenge: Arc::new(Mutex::new(None)),
            id_claims: Arc::new(Mutex::new(id_claims)),
            access_claims,
            userinfo_claims,
        };
        let disc_url = url.clone();
        let routes = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let u = disc_url.clone();
                    async move {
                        Json(json!({
                            "issuer": u,
                            "authorization_endpoint": format!("{u}/authorize"),
                            "token_endpoint": format!("{u}/token"),
                            "userinfo_endpoint": format!("{u}/userinfo"),
                            "jwks_uri": format!("{u}/jwks.json"),
                        }))
                    }
                }),
            )
            .route(
                "/userinfo",
                get(|State(st): State<MockOidcState>| async move {
                    match st.userinfo_claims {
                        Some(ui) => (StatusCode::OK, Json(ui)).into_response(),
                        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
                    }
                }),
            )
            .route(
                "/token",
                post(|State(st): State<MockOidcState>, body: String| async move {
                    let params: HashMap<String, String> =
                        emcp::url::form_urlencoded::parse(body.as_bytes())
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect();
                    if params.get("client_id").map(String::as_str) != Some(st.expected_client_id.as_str())
                        || params.get("client_secret").map(String::as_str) != Some(st.expected_client_secret.as_str())
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid_client"}))).into_response();
                    }
                    match params.get("grant_type").map(String::as_str) {
                        Some("authorization_code") => {
                            if params.get("code").map(String::as_str) != Some("good-code") {
                                return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response();
                            }
                            let verifier = params.get("code_verifier").map(String::as_str).unwrap_or("");
                            if let Some(expected) = st.expected_challenge.lock().unwrap().clone() {
                                if pkce_s256_challenge(verifier) != expected {
                                    return (
                                        StatusCode::BAD_REQUEST,
                                        Json(json!({"error": "invalid_grant", "detail": "pkce mismatch"})),
                                    )
                                        .into_response();
                                }
                            }
                            let id_token = fake_jwt(&st.id_claims.lock().unwrap());
                            let access_token = st
                                .access_claims
                                .as_ref()
                                .map(fake_jwt)
                                .unwrap_or_else(|| "mock-access-token".to_string());
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": access_token,
                                    "id_token": id_token,
                                    "refresh_token": "mock-refresh-token",
                                    "token_type": "Bearer",
                                    "expires_in": 3600
                                })),
                            )
                                .into_response()
                        }
                        Some("refresh_token") => (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "mock-refreshed-access-token",
                                "refresh_token": "mock-refreshed-token",
                                "token_type": "Bearer",
                                "expires_in": 3600
                            })),
                        )
                            .into_response(),
                        _ => (StatusCode::BAD_REQUEST, Json(json!({"error": "unsupported_grant_type"}))).into_response(),
                    }
                }),
            )
            .with_state(state.clone());

        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self { url, state }
    }

    fn set_expected_challenge(&self, challenge: String) {
        *self.state.expected_challenge.lock().unwrap() = Some(challenge);
    }
}

async fn start_ledger(iss: &Issuer, extra_app: &str) -> TestServer {
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\"{extra_app}}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

fn parse_query_params(location: &str) -> HashMap<String, String> {
    let u = emcp::Url::parse(location).expect("valid redirect URL");
    u.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn extract_cookie_pair(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().trim().to_string()
}

#[tokio::test]
async fn unconfigured_auth_routes_return_503_and_bearer_auth_unchanged() {
    backend::select_testkit_backend();
    // Ensure web auth env vars are unset in this process.
    for key in [
        "THEORYCRAFT_WEB_CLIENT_ID",
        "THEORYCRAFT_WEB_CLIENT_SECRET",
        "THEORYCRAFT_WEB_REDIRECT_URI",
        "THEORYCRAFT_WEB_ISSUER",
        "THEORYCRAFT_WEB_COOKIE_SECURE",
    ] {
        unsafe { std::env::remove_var(key) };
    }

    let iss = Issuer::start().await;
    let s = start_ledger(&iss, "").await;
    let client = no_redirect_client();
    let base = s.base_url.trim_end_matches('/');

    let r1 = client.get(format!("{base}/auth/login")).send().await.unwrap();
    assert_eq!(r1.status(), 503);
    let r2 = client.get(format!("{base}/auth/callback?code=x&state=y")).send().await.unwrap();
    assert_eq!(r2.status(), 503);
    let r3 = client.post(format!("{base}/auth/logout")).send().await.unwrap();
    assert_eq!(r3.status(), 503);

    // Bearer auth continues to work identically.
    let tok = iss.token_with("alice", json!({"name": "Alice"}));
    let auth_hdr = format!("Bearer {tok}");
    let (st, who) = s.rest().call("GET", "/api/v1/whoami", None, &[("authorization", auth_hdr.as_str())]).await;
    assert_eq!(st, 200);
    assert_eq!(who["authenticated"], true);
    assert_eq!(who["identity"], "alice");

    let (st, _) = s.rest().call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q99", "title": "Bearer test"})), &[("authorization", auth_hdr.as_str())]).await;
    assert_eq!(st, 201);

    s.stop().await;
}

#[tokio::test]
async fn open_redirect_protection_on_return_to() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": "kc-sub-1", "email": "alice@example.org", "email_verified": true, "name": "Alice"}),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(&iss, "").await;
    let client = no_redirect_client();
    let base = s.base_url.trim_end_matches('/');

    let cases = [
        ("/questions/Q4", "/questions/Q4"),
        ("https://evil.com", "/"),
        ("//evil.com", "/"),
        ("/\\evil.com", "/"),
        ("javascript:alert(1)", "/"),
        ("http://theorycraft.gigamind.io", "/"),
    ];

    for (raw_return_to, expected_location) in cases {
        let encoded = emcp::url::form_urlencoded::byte_serialize(raw_return_to.as_bytes()).collect::<String>();
        let login_resp = client
            .get(format!("{base}/auth/login?return_to={encoded}"))
            .send()
            .await
            .unwrap();
        assert_eq!(login_resp.status(), 302, "login for {raw_return_to}");
        let loc = login_resp.headers().get("location").unwrap().to_str().unwrap();
        let params = parse_query_params(loc);
        let state = params.get("state").unwrap().clone();
        let challenge = params.get("code_challenge").unwrap().clone();
        oidc.set_expected_challenge(challenge);

        let cb_resp = client
            .get(format!("{base}/auth/callback?code=good-code&state={state}"))
            .send()
            .await
            .unwrap();
        assert_eq!(cb_resp.status(), 302, "callback for {raw_return_to}");
        assert_eq!(
            cb_resp.headers().get("location").unwrap().to_str().unwrap(),
            expected_location,
            "return_to={raw_return_to:?}"
        );
    }

    s.stop().await;
}

#[tokio::test]
async fn full_mock_oidc_bff_round_trip_and_csrf_and_logout() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "kc-sub-alice",
            "workos_id": "user_alice_workos",
            "email": "alice@example.org",
            "email_verified": true,
            "name": "Alice Researcher"
        }),
    )
    .await;

    let forgejo = ForgejoMock::start(Some("token fj-admin-secret".into()), true).await;
    forgejo.state.lock().unwrap().users.push(MockUser {
        id: 7,
        login: "alice".into(),
        login_name: "kc-sub-alice".into(),
        email: "alice@example.org".into(),
        full_name: "Alice Researcher".into(),
        source_id: 2,
    });
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_IDP_HINT");
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &forgejo.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "fj-admin-secret");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "2");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(&iss, "").await;
    let client = no_redirect_client();
    let base = s.base_url.trim_end_matches('/');

    // 1. GET /auth/login?return_to=/questions/Q4 -> 302 to mock OIDC with PKCE S256
    let login_resp = client
        .get(format!("{base}/auth/login?return_to=/questions/Q4"))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), 302);
    let loc = login_resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(loc.starts_with(&format!("{}/authorize?", oidc.url)), "location={loc}");
    let params = parse_query_params(loc);
    assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
    assert_eq!(params.get("client_id").map(String::as_str), Some("tc-web-client"));
    assert_eq!(params.get("redirect_uri").map(String::as_str), Some("http://127.0.0.1/auth/callback"));
    assert_eq!(params.get("scope").map(String::as_str), Some("openid profile email offline_access"));
    assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
    assert_eq!(params.get("kc_idp_hint").map(String::as_str), Some("workos"));
    let state = params.get("state").unwrap().clone();
    let challenge = params.get("code_challenge").unwrap().clone();
    oidc.set_expected_challenge(challenge);

    // 2. GET /auth/callback -> sets HttpOnly SameSite=Lax tc_session cookie + 302 /questions/Q4
    let cb_resp = client
        .get(format!("{base}/auth/callback?code=good-code&state={state}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), 302);
    assert_eq!(cb_resp.headers().get("location").unwrap().to_str().unwrap(), "/questions/Q4");
    let set_cookie = cb_resp.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
    assert!(set_cookie.starts_with("tc_session="), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Lax"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=86400"), "{set_cookie}");
    let cookie_hdr = extract_cookie_pair(&set_cookie);

    // 3. Replaying the same state on /auth/callback returns 400
    let replay_resp = client
        .get(format!("{base}/auth/callback?code=good-code&state={state}"))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), 400);

    // 4. GET /api/v1/whoami with cookie returns authenticated: true
    let (st, who) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_hdr.as_str())])
        .await;
    assert_eq!(st, 200, "{who}");
    assert_eq!(who["authenticated"], true);
    assert_eq!(who["identity"], "user_alice_workos");

    // 5. GET /api/v1/profile/pull-requests with cookie returns 200 (uses OIDC link recorded on login)
    let (st, prs) = s
        .rest()
        .call("GET", "/api/v1/profile/pull-requests", None, &[("cookie", cookie_hdr.as_str())])
        .await;
    assert_eq!(st, 200, "{prs}");

    // 6. POST /api/v1/questions with cookie + cross-site Origin returns 403 CSRF_REJECTED
    let (st, csrf_err) = s
        .rest()
        .call(
            "POST",
            "/api/v1/questions",
            Some(&json!({"question_id": "Q4", "title": "Cross-site attempt"})),
            &[("cookie", cookie_hdr.as_str()), ("origin", "https://evil.example")],
        )
        .await;
    assert_eq!(st, 403, "{csrf_err}");
    assert_eq!(csrf_err["error"]["code"], "CSRF_REJECTED");

    // 7. POST /api/v1/questions with cookie + Sec-Fetch-Site: same-origin succeeds (201)
    let (st, created) = s
        .rest()
        .call(
            "POST",
            "/api/v1/questions",
            Some(&json!({"question_id": "Q4", "title": "Browser BFF question"})),
            &[("cookie", cookie_hdr.as_str()), ("sec-fetch-site", "same-origin")],
        )
        .await;
    assert_eq!(st, 201, "{created}");

    // 8. POST /auth/logout with cross-site Origin returns 403 CSRF_REJECTED
    let bad_logout = client
        .post(format!("{base}/auth/logout"))
        .header("cookie", &cookie_hdr)
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_logout.status(), 403);

    // 9. POST /auth/logout with same-origin clears cookie & invalidates session
    let logout_resp = client
        .post(format!("{base}/auth/logout"))
        .header("cookie", &cookie_hdr)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), 200);
    let clear_cookie = logout_resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(clear_cookie.contains("Max-Age=0"), "{clear_cookie}");
    let logout_body: Value = logout_resp.json().await.unwrap();
    assert_eq!(logout_body["ok"], true);

    // 10. Subsequent GET /api/v1/whoami with invalidated cookie returns authenticated: false
    let (st, who_after) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_hdr.as_str())])
        .await;
    assert_eq!(st, 200, "{who_after}");
    assert_eq!(who_after["authenticated"], false);

    s.stop().await;
}

#[tokio::test]
async fn login_appends_custom_kc_idp_hint_when_configured() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": "kc-sub-hint", "email": "hint@example.org", "email_verified": true}),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", "workos-prod");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(&iss, "").await;
    let client = no_redirect_client();
    let base = s.base_url.trim_end_matches('/');

    let resp = client.get(format!("{base}/auth/login")).send().await.unwrap();
    assert_eq!(resp.status(), 302);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    let params = parse_query_params(loc);
    assert_eq!(params.get("kc_idp_hint").map(String::as_str), Some("workos-prod"));

    s.stop().await;
}

#[tokio::test]
async fn login_omits_kc_idp_hint_when_empty_or_none() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": "kc-sub-nohint", "email": "nohint@example.org", "email_verified": true}),
    )
    .await;
    let iss = Issuer::start().await;
    let client = no_redirect_client();

    for disabled_val in ["", "   ", "none", "NONE"] {
        unsafe {
            std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
            std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
            std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
            std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
            std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
            std::env::set_var("THEORYCRAFT_WEB_IDP_HINT", disabled_val);
        }

        let s = start_ledger(&iss, "").await;
        let base = s.base_url.trim_end_matches('/');
        let resp = client.get(format!("{base}/auth/login")).send().await.unwrap();
        assert_eq!(resp.status(), 302, "disabled_val={disabled_val:?}");
        let loc = resp.headers().get("location").unwrap().to_str().unwrap();
        let params = parse_query_params(loc);
        assert!(
            !params.contains_key("kc_idp_hint"),
            "expected kc_idp_hint to be omitted for {disabled_val:?}, got location={loc}"
        );
        s.stop().await;
    }
}

async fn bff_signin_with_hop(base: &str, oidc: &MockOidc, hop: Option<&str>) -> String {
    browser_signin(base, oidc, hop, None).await
}

async fn browser_signin(base: &str, oidc: &MockOidc, hop: Option<&str>, cookie: Option<&str>) -> String {
    let client = no_redirect_client();
    let mut login_req = client.get(format!("{base}/auth/login?return_to=/"));
    if let Some(h) = hop {
        login_req = login_req.header("x-emcp-gateway-hop", h);
    }
    let login_resp = login_req.send().await.unwrap();
    assert_eq!(login_resp.status(), 302);
    let loc = login_resp.headers().get("location").unwrap().to_str().unwrap();
    let params = parse_query_params(loc);
    let state = params.get("state").unwrap().clone();
    let challenge = params.get("code_challenge").unwrap().clone();
    oidc.set_expected_challenge(challenge);

    let mut cb_req = client.get(format!("{base}/auth/callback?code=good-code&state={state}"));
    if let Some(h) = hop {
        cb_req = cb_req.header("x-emcp-gateway-hop", h);
    }
    if let Some(previous) = cookie {
        cb_req = cb_req.header("cookie", previous);
    }
    let cb_resp = cb_req.send().await.unwrap();
    assert_eq!(cb_resp.status(), 302);
    let set_cookie = cb_resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    extract_cookie_pair(set_cookie)
}

#[tokio::test]
async fn workos_id_unifies_bff_and_gateway_identity_and_preserves_oidc_sub() {
    backend::select_testkit_backend();
    let kc_sub = "69b6ec7c-1111-2222-3333-444444444444";
    let workos_id = "user_01MA3ZP27WSFBPSQFMD5BJAQ89";

    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": kc_sub,
            "workos_id": workos_id,
            "email": "duane@example.org",
            "email_verified": true,
            "name": "Duane"
        }),
    )
    .await;

    let forgejo = ForgejoMock::start(Some("token fj-admin-secret".into()), true).await;
    forgejo.state.lock().unwrap().users.push(MockUser {
        id: 42,
        login: "duane".into(),
        login_name: kc_sub.into(),
        email: "duane@example.org".into(),
        full_name: "Duane".into(),
        source_id: 1,
    });

    let tmp = tempfile::tempdir().unwrap();
    let hop = "0".repeat(64);
    let hop = hop.as_str();
    let hop_path = tmp.path().join("hop_token");
    let rev_path = tmp.path().join("revocations.json");
    std::fs::write(&hop_path, format!("{hop}\n")).unwrap();
    std::fs::write(&rev_path, r#"{"subjects":[],"session_ids":[]}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hop_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&rev_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &forgejo.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "fj-admin-secret");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
    }

    let iss = Issuer::start().await;
    let shared = Shared::default();
    let yaml = format!(
        concat!(
            "server: {{mcp: {{session_mode: stateless}}}}\n",
            "app: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
            "auth:\n",
            "  enabled: true\n",
            "  mode: optional\n",
            "  protect: [mcp, rest]\n",
            "  issuer: {}\n",
            "  audience: [{RESOURCE}]\n",
            "  resource: {RESOURCE}\n",
            "  gateway:\n",
            "    enabled: true\n",
            "    hop_token_file: \"{}\"\n",
            "    subject_claim: workos_id\n",
            "    identity_issuer: \"{}\"\n",
            "    revocations_file: \"{}\"\n",
        ),
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
        hop_path.display(),
        oidc.url,
        rev_path.display(),
        RESOURCE = RESOURCE,
    );
    let s = TestServer::start(
        emcp_ledger::v2::build_app_with(shared.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    let base = s.base_url.trim_end_matches('/');
    let http = reqwest::Client::new();

    // 1. Authenticate via MCP/gateway Bearer JWT with sub=kc_sub and workos_id=workos_id.
    let jwt = iss.token_with(
        kc_sub,
        json!({"workos_id": workos_id, "email": "duane@example.org", "email_verified": true, "name": "Duane"}),
    );
    let gw_who: Value = http
        .get(format!("{base}/api/v1/whoami"))
        .header("x-emcp-gateway-hop", hop)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(gw_who["authenticated"], true);
    assert_eq!(gw_who["identity"], workos_id);

    let create_q = http
        .post(format!("{base}/api/v1/questions"))
        .header("x-emcp-gateway-hop", hop)
        .bearer_auth(&jwt)
        .json(&json!({"question_id": "Q-WORKOS-UNIFIED", "title": "Gateway-created question"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create_q.status(), 201);

    // 2. Sign in via BFF /auth/callback with the same Keycloak user.
    let cookie_hdr = bff_signin_with_hop(base, &oidc, Some(hop)).await;

    // 3. GET /api/v1/whoami with BFF cookie returns the EXACT same user_id and ownership.
    let bff_who: Value = http
        .get(format!("{base}/api/v1/whoami"))
        .header("x-emcp-gateway-hop", hop)
        .header("cookie", &cookie_hdr)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bff_who["authenticated"], true);
    assert_eq!(bff_who["identity"], workos_id);
    assert_eq!(bff_who["identity"], gw_who["identity"]);
    let owned_qs = bff_who["owns"]["questions"].as_array().expect("owns.questions array");
    assert!(
        owned_qs.iter().any(|v| v.as_str() == Some("Q-WORKOS-UNIFIED")),
        "BFF session should own gateway-created question, got {bff_who}"
    );

    // 4. Verify users table has user_id=workos_id with oidc_sub=kc_sub, and NO duplicate row under kc_sub.
    let svc = shared.svc().unwrap();
    let unified = svc
        .db
        .user_identity(workos_id)
        .unwrap()
        .expect("users row under workos_id");
    assert_eq!(unified.oidc_sub.as_deref(), Some(kc_sub));
    assert!(
        svc.db.user_identity(kc_sub).unwrap().is_none(),
        "must not create a duplicate users row keyed by Keycloak sub"
    );

    // 5. Forgejo OIDC linking (source_id=1 && login_name == oidc_sub) continues working via oidc_sub.
    let prs_resp = http
        .get(format!("{base}/api/v1/profile/pull-requests"))
        .header("x-emcp-gateway-hop", hop)
        .header("cookie", &cookie_hdr)
        .send()
        .await
        .unwrap();
    assert_eq!(prs_resp.status(), 200);

    s.stop().await;
}

#[tokio::test]
async fn workos_id_resolved_from_access_token_or_userinfo_and_falls_back_to_sub() {
    backend::select_testkit_backend();
    let iss = Issuer::start().await;

    // Case A: workos_id only in access_token JWT (not in id_token).
    let workos_id = "user_01MA3ZP27WSFBPSQFMD5BJAQ89";
    let oidc_at = MockOidc::start_with_tokens(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": "69b6ec7c-at", "email": "at@example.org", "email_verified": true}),
        Some(json!({"sub": "69b6ec7c-at", "workos_id": workos_id})),
        None,
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_at.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
    }
    let shared_at = Shared::default();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
    );
    let s_at = TestServer::start(
        emcp_ledger::v2::build_app_with(shared_at.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    let cookie_at = bff_signin_with_hop(s_at.base_url.trim_end_matches('/'), &oidc_at, None).await;
    let (st, who_at) = s_at
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_at.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_at["identity"], workos_id);
    let db_at = shared_at.svc().unwrap().db.user_identity(workos_id).unwrap().unwrap();
    assert_eq!(db_at.oidc_sub.as_deref(), Some("69b6ec7c-at"));
    s_at.stop().await;

    // Case B: workos_id only in /userinfo (id_token has sub+email, access_token is opaque).
    let oidc_ui = MockOidc::start_with_tokens(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": "69b6ec7c-ui", "email": "ui@example.org", "email_verified": true}),
        None,
        Some(json!({"sub": "69b6ec7c-ui", "workos_id": workos_id})),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_ui.url);
    }
    let shared_ui = Shared::default();
    let s_ui = TestServer::start(
        emcp_ledger::v2::build_app_with(shared_ui.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    let cookie_ui = bff_signin_with_hop(s_ui.base_url.trim_end_matches('/'), &oidc_ui, None).await;
    let (st, who_ui) = s_ui
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_ui.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_ui["identity"], workos_id);
    let db_ui = shared_ui.svc().unwrap().db.user_identity(workos_id).unwrap().unwrap();
    assert_eq!(db_ui.oidc_sub.as_deref(), Some("69b6ec7c-ui"));
    s_ui.stop().await;

    // Case C: workos_id absent everywhere -> falls back cleanly to Keycloak sub.
    let fallback_sub = "69b6ec7c-fallback-only";
    let oidc_fb = MockOidc::start_with_tokens(
        "tc-web-client",
        "tc-web-secret",
        json!({"sub": fallback_sub, "email": "fb@example.org", "email_verified": true}),
        None,
        Some(json!({"sub": fallback_sub, "email": "fb@example.org"})),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_fb.url);
    }
    let shared_fb = Shared::default();
    let s_fb = TestServer::start(
        emcp_ledger::v2::build_app_with(shared_fb.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    let cookie_fb = bff_signin_with_hop(s_fb.base_url.trim_end_matches('/'), &oidc_fb, None).await;
    let (st, who_fb) = s_fb
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_fb.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_fb["identity"], fallback_sub);
    let db_fb = shared_fb.svc().unwrap().db.user_identity(fallback_sub).unwrap().unwrap();
    assert_eq!(db_fb.oidc_sub.as_deref(), Some(fallback_sub));
    s_fb.stop().await;
}

#[tokio::test]
async fn whoami_returns_sanitized_profile_only_for_authenticated_callers() {
    backend::select_testkit_backend();
    let iss = Issuer::start().await;
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
    );

    // Case A: Authenticated browser session with name + HTTPS picture -> returns both.
    let avatar = "https://lh3.googleusercontent.com/a/ACg8ocK-alice-avatar=s96-c";
    let oidc_ok = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "sub-alice-profile",
            "workos_id": "user_alice_profile",
            "name": "  Alice Researcher  ",
            "email": "alice@example.org",
            "email_verified": true,
            "picture": avatar,
        }),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_ok.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
    }
    let s_ok = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;

    // Unauthenticated GET /api/v1/whoami must NOT include display_name or picture_url.
    let (st, anon) = s_ok.rest().get("/api/v1/whoami", None).await;
    assert_eq!(st, 200);
    assert_eq!(anon["authenticated"], false);
    assert!(anon.get("display_name").is_none(), "anonymous whoami must omit display_name, got {anon}");
    assert!(anon.get("picture_url").is_none(), "anonymous whoami must omit picture_url, got {anon}");

    let cookie_ok = bff_signin_with_hop(s_ok.base_url.trim_end_matches('/'), &oidc_ok, None).await;
    let (st, who_ok) = s_ok
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_ok.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_ok["authenticated"], true);
    assert_eq!(who_ok["display_name"], "Alice Researcher");
    assert_eq!(who_ok["picture_url"], avatar);

    // A new authorization round trip replaces this browser's snapshot, even for the same user.
    let base = s_ok.base_url.trim_end_matches('/');
    let other = browser_signin(base, &oidc_ok, None, None).await;
    {
        let mut claims = oidc_ok.state.id_claims.lock().unwrap();
        claims["name"] = json!("Alice Updated");
        claims["picture"] = Value::Null;
    }
    let fresh = browser_signin(base, &oidc_ok, None, Some(&cookie_ok)).await;
    for (cookie, authenticated, name, photo) in [
        (&cookie_ok, false, Value::Null, Value::Null),
        (&fresh, true, json!("Alice Updated"), Value::Null),
        (&other, true, json!("Alice Researcher"), json!(avatar)),
    ] {
        let (status, profile) = s_ok.rest().call("GET", "/api/v1/whoami", None, &[("cookie", cookie.as_str())]).await;
        assert_eq!(status, 200);
        assert_eq!(profile["authenticated"], authenticated);
        assert_eq!(profile["display_name"], name);
        assert_eq!(profile["picture_url"], photo);
    }

    // Bearer JWT with HTTPS picture also returns display_name + picture_url; non-HTTPS picture becomes null.
    let jwt_ok = iss.token_with("jwt-alice", json!({"name": "JWT Alice", "picture": avatar}));
    let jwt_ok_hdr = format!("Bearer {jwt_ok}");
    let (st, who_jwt_ok) = s_ok
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("authorization", jwt_ok_hdr.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_jwt_ok["display_name"], "JWT Alice");
    assert_eq!(who_jwt_ok["picture_url"], avatar);

    let jwt_bad_pic = iss.token_with("jwt-bob", json!({"name": "JWT Bob", "picture": "javascript:alert(1)"}));
    let jwt_bad_hdr = format!("Bearer {jwt_bad_pic}");
    let (st, who_jwt_bad) = s_ok
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("authorization", jwt_bad_hdr.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_jwt_bad["display_name"], "JWT Bob");
    assert!(who_jwt_bad.get("picture_url").is_some_and(Value::is_null), "non-HTTPS JWT picture must be null, got {who_jwt_bad}");

    s_ok.stop().await;

    // Case B: Authenticated browser session with non-HTTPS picture and missing/blank name -> picture_url: null, display_name: null.
    let oidc_bad = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "sub-unsafe-profile",
            "workos_id": "user_unsafe_profile",
            "name": "   ",
            "picture": "http://insecure.example.com/avatar.png",
        }),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_bad.url);
    }
    let s_bad = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;
    let cookie_bad = bff_signin_with_hop(s_bad.base_url.trim_end_matches('/'), &oidc_bad, None).await;
    let (st, who_bad) = s_bad
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_bad.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_bad["authenticated"], true);
    assert!(who_bad.get("display_name").is_some_and(Value::is_null), "blank name must yield display_name: null, got {who_bad}");
    assert!(who_bad.get("picture_url").is_some_and(Value::is_null), "http:// picture must yield picture_url: null, got {who_bad}");
    s_bad.stop().await;
}

#[derive(Clone)]
enum MockWorkosBehavior {
    OkJson(Value),
    Status(StatusCode),
    Delay(std::time::Duration, Value),
}

#[derive(Clone)]
struct MockWorkosState {
    behavior: Arc<Mutex<MockWorkosBehavior>>,
    requests: Arc<Mutex<Vec<(String, Option<String>)>>>,
}

struct MockWorkos {
    url: String,
    state: MockWorkosState,
}

impl MockWorkos {
    async fn start(behavior: MockWorkosBehavior) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockWorkosState {
            behavior: Arc::new(Mutex::new(behavior)),
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let routes = Router::new()
            .route(
                "/user_management/users/{user_id}",
                get(
                    |State(st): State<MockWorkosState>,
                     axum::extract::Path(user_id): axum::extract::Path<String>,
                     headers: axum::http::HeaderMap| async move {
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(ToOwned::to_owned);
                        st.requests.lock().unwrap().push((user_id, auth));
                        let behavior = st.behavior.lock().unwrap().clone();
                        match behavior {
                            MockWorkosBehavior::OkJson(val) => (StatusCode::OK, Json(val)).into_response(),
                            MockWorkosBehavior::Status(code) => {
                                (code, Json(json!({"error": "upstream_error"}))).into_response()
                            }
                            MockWorkosBehavior::Delay(dur, val) => {
                                tokio::time::sleep(dur).await;
                                (StatusCode::OK, Json(val)).into_response()
                            }
                        }
                    },
                ),
            )
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self { url, state }
    }

    fn set_behavior(&self, behavior: MockWorkosBehavior) {
        *self.state.behavior.lock().unwrap() = behavior;
    }

    fn requests(&self) -> Vec<(String, Option<String>)> {
        self.state.requests.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn workos_photo_lookup_populates_whoami_and_sanitizes_non_https_urls() {
    backend::select_testkit_backend();
    let workos_id = "user_01MA3ZP27WSFBPSQFMD5BJAQ89";
    let avatar = "https://lh3.googleusercontent.com/a/ACg8ocK-workos-photo=s96-c";
    let workos = MockWorkos::start(MockWorkosBehavior::OkJson(json!({
        "id": workos_id,
        "profile_picture_url": avatar,
    })))
    .await;

    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "69b6ec7c-workos-photo",
            "workos_id": workos_id,
            "name": "Alice Photo",
            "email": "alice@example.org",
            "email_verified": true,
        }),
    )
    .await;

    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
        std::env::set_var("WORKOS_API_KEY", "sk_test_workos_key");
        std::env::set_var("WORKOS_API_BASE_URL", &workos.url);
    }

    let iss = Issuer::start().await;
    let shared = Shared::default();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
    );
    let s = TestServer::start(
        emcp_ledger::v2::build_app_with(shared.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    let base = s.base_url.trim_end_matches('/');

    // Case A: OIDC omits picture -> WorkOS lookup populates web_sessions and /api/v1/whoami.
    let cookie = bff_signin_with_hop(base, &oidc, None).await;
    let sid = cookie.strip_prefix("tc_session=").unwrap();
    let stored = shared.svc().unwrap().db.get_web_session(sid).unwrap().unwrap();
    assert_eq!(stored.picture_url.as_deref(), Some(avatar));

    let (st, who) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie.as_str())])
        .await;
    assert_eq!(st, 200, "{who}");
    assert_eq!(who["authenticated"], true);
    assert_eq!(who["picture_url"], avatar);

    let reqs = workos.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, workos_id);
    assert_eq!(reqs[0].1.as_deref(), Some("Bearer sk_test_workos_key"));

    // Case B: Non-HTTPS profile_picture_url from WorkOS (http:// and javascript:) -> stored/returned as null.
    for bad_url in [
        "http://insecure.example.com/photo.png",
        "javascript:alert(1)",
    ] {
        workos.set_behavior(MockWorkosBehavior::OkJson(json!({
            "id": workos_id,
            "profile_picture_url": bad_url,
        })));
        let bad_cookie = bff_signin_with_hop(base, &oidc, None).await;
        let bad_sid = bad_cookie.strip_prefix("tc_session=").unwrap();
        let bad_stored = shared.svc().unwrap().db.get_web_session(bad_sid).unwrap().unwrap();
        assert_eq!(bad_stored.picture_url, None, "bad_url={bad_url}");

        let (st, who_bad) = s
            .rest()
            .call("GET", "/api/v1/whoami", None, &[("cookie", bad_cookie.as_str())])
            .await;
        assert_eq!(st, 200, "{who_bad}");
        assert!(
            who_bad.get("picture_url").is_some_and(Value::is_null),
            "expected picture_url: null for {bad_url}, got {who_bad}"
        );
    }

    s.stop().await;
}

#[tokio::test]
async fn workos_photo_lookup_fails_open_on_http_500_and_timeout() {
    backend::select_testkit_backend();
    let workos_id = "user_01MA3ZP27WSFBPSQFMD5BJAQ89";
    let workos = MockWorkos::start(MockWorkosBehavior::Status(StatusCode::INTERNAL_SERVER_ERROR)).await;

    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "69b6ec7c-workos-failopen",
            "workos_id": workos_id,
            "name": "Bob FailOpen",
            "email": "bob@example.org",
            "email_verified": true,
        }),
    )
    .await;

    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
        std::env::set_var("WORKOS_API_KEY", "sk_test_workos_key");
        std::env::set_var("WORKOS_API_BASE_URL", &workos.url);
    }

    let iss = Issuer::start().await;
    let s = start_ledger(&iss, "").await;
    let base = s.base_url.trim_end_matches('/');

    // HTTP 500 -> sign-in still succeeds with picture_url: null.
    let cookie_500 = bff_signin_with_hop(base, &oidc, None).await;
    let (st, who_500) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_500.as_str())])
        .await;
    assert_eq!(st, 200, "{who_500}");
    assert_eq!(who_500["authenticated"], true);
    assert!(who_500.get("picture_url").is_some_and(Value::is_null), "{who_500}");

    // Timeout (>5s) -> sign-in still succeeds with picture_url: null.
    workos.set_behavior(MockWorkosBehavior::Delay(
        std::time::Duration::from_secs(7),
        json!({"id": workos_id, "profile_picture_url": "https://example.com/late.png"}),
    ));
    let cookie_timeout = bff_signin_with_hop(base, &oidc, None).await;
    let (st, who_timeout) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_timeout.as_str())])
        .await;
    assert_eq!(st, 200, "{who_timeout}");
    assert_eq!(who_timeout["authenticated"], true);
    assert!(who_timeout.get("picture_url").is_some_and(Value::is_null), "{who_timeout}");
    assert_eq!(workos.requests().len(), 2);

    s.stop().await;
}

#[tokio::test]
async fn workos_photo_lookup_skipped_when_unconfigured_or_oidc_has_picture() {
    backend::select_testkit_backend();
    let workos_id = "user_01MA3ZP27WSFBPSQFMD5BJAQ89";
    let workos = MockWorkos::start(MockWorkosBehavior::OkJson(json!({
        "id": workos_id,
        "profile_picture_url": "https://example.com/should-not-be-fetched.png",
    })))
    .await;

    let oidc_no_pic = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "69b6ec7c-no-key",
            "workos_id": workos_id,
            "name": "Carol Unconfigured",
            "email": "carol@example.org",
            "email_verified": true,
        }),
    )
    .await;

    // Case D: WORKOS_API_KEY unset -> zero requests to WorkOS, callback succeeds normally.
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_no_pic.url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
        std::env::remove_var("THEORYCRAFT_WEB_SUBJECT_CLAIM");
        std::env::remove_var("WORKOS_API_KEY");
        std::env::set_var("WORKOS_API_BASE_URL", &workos.url);
    }

    let iss = Issuer::start().await;
    let s_unconf = start_ledger(&iss, "").await;
    let cookie_unconf = bff_signin_with_hop(s_unconf.base_url.trim_end_matches('/'), &oidc_no_pic, None).await;
    let (st, who_unconf) = s_unconf
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_unconf.as_str())])
        .await;
    assert_eq!(st, 200, "{who_unconf}");
    assert_eq!(who_unconf["authenticated"], true);
    assert!(who_unconf.get("picture_url").is_some_and(Value::is_null), "{who_unconf}");
    assert!(workos.requests().is_empty(), "expected zero WorkOS calls when WORKOS_API_KEY is unset");
    s_unconf.stop().await;

    // Case E: OIDC already provides valid HTTPS picture -> WorkOS is NOT called.
    let oidc_pic = "https://lh3.googleusercontent.com/a/ACg8ocK-oidc-direct=s96-c";
    let oidc_with_pic = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "69b6ec7c-has-pic",
            "workos_id": workos_id,
            "name": "Dave OidcPic",
            "email": "dave@example.org",
            "email_verified": true,
            "picture": oidc_pic,
        }),
    )
    .await;
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", &oidc_with_pic.url);
        std::env::set_var("WORKOS_API_KEY", "sk_test_workos_key");
    }

    let s_pic = start_ledger(&iss, "").await;
    let cookie_pic = bff_signin_with_hop(s_pic.base_url.trim_end_matches('/'), &oidc_with_pic, None).await;
    let (st, who_pic) = s_pic
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie_pic.as_str())])
        .await;
    assert_eq!(st, 200, "{who_pic}");
    assert_eq!(who_pic["authenticated"], true);
    assert_eq!(who_pic["picture_url"], oidc_pic);
    assert!(workos.requests().is_empty(), "expected zero WorkOS calls when OIDC already supplied picture");
    s_pic.stop().await;
}
