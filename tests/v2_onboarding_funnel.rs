//! End-to-end tests for onboarding funnel telemetry (`TC-T-ONBOARDING-FUNNEL`):
//! - Brand-new user BFF web sign-in -> `signup_new` (+1), `is_new_user: true`, `mcp_connected: false`
//! - Returning user BFF web sign-in -> `signin_returning` (+1), `is_new_user: false`
//! - Pre-existing user (created before web sign-in) doing first web sign-in -> `signin_returning` (+1), NOT `signup_new`
//! - First successful authenticated MCP `tools/list` / `tools/call` for new-web user -> `first_mcp_success` (+1) AND `new_account_activated` (+1); subsequent calls deduped; `/api/v1/whoami` shows `mcp_connected: true`
//! - First successful authenticated MCP call for pre-existing user -> `first_mcp_success` (+1), `new_account_activated` stays 0
//! - Unauthenticated / failed MCP calls & REST calls -> NO MCP activation increment; anonymous `/api/v1/whoami` has `onboarding: null`
//!
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_onboarding_funnel`.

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
#[path = "support/issuer.rs"]
mod issuer;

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
            id_claims: Arc::new(Mutex::new(id_claims)),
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
                    let verifier = params.get("code_verifier").map(String::as_str).unwrap_or("");
                    if let Some(expected) = st.expected_challenge.lock().unwrap().clone() {
                        if pkce_s256_challenge(verifier) != expected {
                            return (StatusCode::BAD_REQUEST, Json(json!({"error": "pkce_mismatch"}))).into_response();
                        }
                    }
                    let claims = st.id_claims.lock().unwrap().clone();
                    let id_token = fake_jwt(&claims);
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

async fn start_ledger_with_shared(iss: &Issuer) -> (TestServer, Shared) {
    let shared = Shared::default();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        iss.url,
    );
    let server = TestServer::start(
        emcp_ledger::v2::build_app_with(shared.clone()),
        TestConfig::default().yaml(&yaml),
    )
    .await;
    (server, shared)
}

fn configure_web_auth_env(oidc_url: &str) {
    unsafe {
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_ID", "tc-web-client");
        std::env::set_var("THEORYCRAFT_WEB_CLIENT_SECRET", "tc-web-secret");
        std::env::set_var("THEORYCRAFT_WEB_REDIRECT_URI", "http://127.0.0.1/auth/callback");
        std::env::set_var("THEORYCRAFT_WEB_ISSUER", oidc_url);
        std::env::set_var("THEORYCRAFT_WEB_COOKIE_SECURE", "false");
    }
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

/// Completes a full `/auth/login` -> `/auth/callback` BFF sign-in and returns the `tc_session=...` cookie pair.
async fn bff_signin(base: &str, oidc: &MockOidc) -> String {
    let client = no_redirect_client();
    let login_resp = client.get(format!("{base}/auth/login?return_to=/")).send().await.unwrap();
    assert_eq!(login_resp.status(), 302);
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
    assert_eq!(cb_resp.status(), 302);
    let set_cookie = cb_resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    extract_cookie_pair(set_cookie)
}

#[tokio::test]
async fn new_web_user_signup_returning_and_mcp_activation_deduped() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "kc-sub-new-alice",
            "workos_id": "new_alice",
            "email": "new_alice@example.org",
            "email_verified": true,
            "name": "New Alice"
        }),
    )
    .await;
    configure_web_auth_env(&oidc.url);

    let iss = Issuer::start().await;
    let (s, shared) = start_ledger_with_shared(&iss).await;
    let base = s.base_url.trim_end_matches('/');

    // 0. Anonymous /api/v1/whoami returns onboarding: null.
    let (st, anon) = s.rest().get("/api/v1/whoami", None).await;
    assert_eq!(st, 200);
    assert_eq!(anon["authenticated"], false);
    assert!(anon["onboarding"].is_null(), "anonymous whoami must have onboarding: null, got {anon}");

    // 1. Brand-new user BFF web sign-in -> signup_new +1, is_new_user: true, mcp_connected: false.
    let cookie1 = bff_signin(base, &oidc).await;
    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.signup_new, 1);
    assert_eq!(snap.signin_returning, 0);
    assert_eq!(snap.first_mcp_success, 0);
    assert_eq!(snap.new_account_activated, 0);

    let (st, who1) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie1.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who1["authenticated"], true);
    assert_eq!(who1["identity"], "new_alice");
    assert_eq!(who1["onboarding"]["is_new_user"], true);
    let first_web_signin = who1["onboarding"]["first_web_signin_at"].as_str().expect("first_web_signin_at set").to_string();
    assert!(who1["onboarding"]["first_mcp_connected_at"].is_null());
    assert_eq!(who1["onboarding"]["mcp_connected"], false);

    // 2. Returning web BFF sign-in for the same user -> signin_returning +1, is_new_user: false.
    let cookie2 = bff_signin(base, &oidc).await;
    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.signup_new, 1);
    assert_eq!(snap.signin_returning, 1);

    let (st, who2) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie2.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who2["onboarding"]["is_new_user"], false);
    assert_eq!(who2["onboarding"]["first_web_signin_at"], first_web_signin);
    assert_eq!(who2["onboarding"]["mcp_connected"], false);

    // 3. Authenticated REST calls must NOT increment MCP activation counters.
    let alice_tok = iss.token_with("new_alice", json!({"name": "New Alice"}));
    let auth_hdr = format!("Bearer {alice_tok}");
    let (st, who_bearer) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("authorization", auth_hdr.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who_bearer["onboarding"]["is_new_user"], false);
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);
    assert_eq!(shared.onboarding_metrics().snapshot().new_account_activated, 0);

    // 4. First successful authenticated MCP tools/list -> first_mcp_success +1 AND new_account_activated +1.
    let mcp = s.mcp_with_headers(&[("authorization", auth_hdr.as_str())]).await;
    let tools = mcp.list_tools().await;
    assert!(!tools.is_empty());

    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.first_mcp_success, 1, "first authenticated MCP tools/list must increment first_mcp_success");
    assert_eq!(snap.new_account_activated, 1, "web-created account must also increment new_account_activated");

    // 5. Subsequent MCP tools/list and tools/call -> NO further increments (deduped once per account).
    let _ = mcp.list_tools().await;
    let _ = mcp.call("whoami", json!({}), Default::default()).await;
    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.first_mcp_success, 1, "second MCP call must be deduped");
    assert_eq!(snap.new_account_activated, 1, "second MCP call must be deduped");

    // 6. /api/v1/whoami now reflects mcp_connected: true and non-null first_mcp_connected_at.
    let (st, who3) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie1.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who3["onboarding"]["mcp_connected"], true);
    assert!(who3["onboarding"]["first_mcp_connected_at"].as_str().is_some());

    s.stop().await;
}

#[tokio::test]
async fn preexisting_user_web_signin_and_mcp_activation_not_counted_as_new() {
    backend::select_testkit_backend();
    let oidc = MockOidc::start(
        "tc-web-client",
        "tc-web-secret",
        json!({
            "sub": "kc-sub-legacy-bob",
            "workos_id": "legacy_bob",
            "email": "bob@example.org",
            "email_verified": true,
            "name": "Legacy Bob"
        }),
    )
    .await;
    configure_web_auth_env(&oidc.url);

    let iss = Issuer::start().await;
    let (s, shared) = start_ledger_with_shared(&iss).await;
    let base = s.base_url.trim_end_matches('/');

    // 1. Seed a pre-existing user BEFORE any web sign-in (simulating pre-migration or earlier API/OAuth user).
    let bob_tok = iss.token_with("legacy_bob", json!({"name": "Legacy Bob"}));
    let bob_auth = format!("Bearer {bob_tok}");
    let (st, _) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("authorization", bob_auth.as_str())])
        .await;
    assert_eq!(st, 200);

    let ob_before = shared.svc().unwrap().db.user_onboarding("legacy_bob").unwrap();
    assert!(!ob_before.created_via_web);
    assert!(ob_before.first_web_signin_at.is_none());

    // 2. Pre-existing user does their FIRST web BFF sign-in -> signin_returning (+1), NOT signup_new (0).
    let cookie = bff_signin(base, &oidc).await;
    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.signup_new, 0, "pre-existing user must NEVER increment signup_new");
    assert_eq!(snap.signin_returning, 1, "pre-existing user must increment signin_returning");

    let ob_after_web = shared.svc().unwrap().db.user_onboarding("legacy_bob").unwrap();
    assert!(!ob_after_web.created_via_web, "created_via_web must remain false");
    assert!(ob_after_web.first_web_signin_at.is_some());

    let (st, who) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("cookie", cookie.as_str())])
        .await;
    assert_eq!(st, 200);
    assert_eq!(who["onboarding"]["is_new_user"], false);
    assert_eq!(who["onboarding"]["mcp_connected"], false);

    // 3. First successful authenticated MCP tools/call for pre-existing user -> first_mcp_success +1, new_account_activated stays 0.
    let mcp = s.mcp_with_headers(&[("authorization", bob_auth.as_str())]).await;
    let res = mcp.call("whoami", json!({}), Default::default()).await;
    assert_eq!(res["structuredContent"]["identity"], "legacy_bob");

    let snap = shared.onboarding_metrics().snapshot();
    assert_eq!(snap.first_mcp_success, 1);
    assert_eq!(snap.new_account_activated, 0, "pre-existing user must NOT increment new_account_activated");

    // Second MCP call is deduped.
    let _ = mcp.list_tools().await;
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 1);
    assert_eq!(shared.onboarding_metrics().snapshot().new_account_activated, 0);

    s.stop().await;
}

#[tokio::test]
async fn unauthenticated_and_failed_mcp_calls_do_not_increment() {
    backend::select_testkit_backend();
    let iss = Issuer::start().await;
    let (s, shared) = start_ledger_with_shared(&iss).await;

    // 1. Unauthenticated MCP tools/list (anonymous) -> NO increment.
    let anon_mcp = s.mcp(None).await;
    let tools = anon_mcp.list_tools().await;
    assert!(!tools.is_empty());
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);
    assert_eq!(shared.onboarding_metrics().snapshot().new_account_activated, 0);

    // 2. Unauthenticated MCP tools/call to REQUIRES_AUTH tool -> 401 -> NO increment.
    let resp = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "create_research_question", "arguments": {"question_id": "Q1", "title": "Nope"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);

    // 3. Invalid Bearer token -> 401 -> NO increment.
    let resp = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("authorization", "Bearer invalid-jwt-token")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);

    // 4. Authenticated MCP call that fails (unknown tool / invalid input) -> NO increment.
    let carol_tok = iss.token_with("carol", json!({"name": "Carol"}));
    let auth_hdr = format!("Bearer {carol_tok}");
    let resp = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("authorization", auth_hdr.as_str())
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "nonexistent_tool", "arguments": {}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);
    assert!(shared.svc().unwrap().db.user_onboarding("carol").unwrap().first_mcp_connected_at.is_none());

    // 5. Authenticated MCP call to a real tool that returns an error (404 NOT_FOUND) -> NO increment.
    let carol_mcp = s.mcp_with_headers(&[("authorization", auth_hdr.as_str())]).await;
    let err_res = carol_mcp.call("get_benchmark", json!({"benchmark_id": "does-not-exist"}), Default::default()).await;
    assert_eq!(err_res["isError"], true);
    assert_eq!(shared.onboarding_metrics().snapshot().first_mcp_success, 0);
    assert!(shared.svc().unwrap().db.user_onboarding("carol").unwrap().first_mcp_connected_at.is_none());

    s.stop().await;
}

#[tokio::test]
async fn startup_primes_all_four_otel_onboarding_series_at_zero() {
    use std::collections::BTreeMap;

    use emcp_ledger::onboarding::{ALL_ONBOARDING_METRICS, OnboardingMetricsSnapshot};
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};

    backend::select_testkit_backend();

    // Install an in-memory global meter provider before server startup so emcp's
    // `AppLifecycle::start` attaches a real OTel-backed `emcp::Metrics` facade.
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());

    let iss = Issuer::start().await;
    let (s, shared) = start_ledger_with_shared(&iss).await;

    // No web sign-in or MCP call has occurred yet; in-memory event counts must remain 0.
    assert_eq!(
        shared.onboarding_metrics().snapshot(),
        OnboardingMetricsSnapshot::default(),
        "startup priming must not increment in-memory event counts"
    );

    provider.force_flush().expect("force_flush succeeds");
    let finished = exporter
        .get_finished_metrics()
        .expect("finished metrics exported");

    let mut observed: BTreeMap<String, Vec<(u64, usize, bool)>> = BTreeMap::new();
    for rm in &finished {
        for sm in rm.scope_metrics() {
            for metric in sm.metrics() {
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    let pts = sum
                        .data_points()
                        .map(|dp| (dp.value(), dp.attributes().count(), sum.is_monotonic()))
                        .collect();
                    observed.insert(metric.name().to_string(), pts);
                }
            }
        }
    }

    for name in ALL_ONBOARDING_METRICS {
        let pts = observed
            .get(name)
            .unwrap_or_else(|| panic!("expected startup-primed series {name} in OTel export, got {observed:?}"));
        assert_eq!(
            pts.as_slice(),
            &[(0, 0, true)],
            "startup-primed series {name} must export value 0 with zero attributes"
        );
    }

    s.stop().await;
    let _ = provider.shutdown();
}
