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
    id_claims: Value,
}

struct MockOidc {
    url: String,
    state: MockOidcState,
}

impl MockOidc {
    async fn start(client_id: &str, client_secret: &str, id_claims: Value) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockOidcState {
            expected_client_id: client_id.to_string(),
            expected_client_secret: client_secret.to_string(),
            expected_challenge: Arc::new(Mutex::new(None)),
            id_claims,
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
                            let id_token = fake_jwt(&st.id_claims);
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "mock-access-token",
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
