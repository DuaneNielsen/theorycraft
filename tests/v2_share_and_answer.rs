//! Integration tests for:
//! - `GET /api/v1/questions/{question_id}/answer` (TC-T-UX-ANSWER-ROUTE)
//! - `GET /api/v1/share/questions/{question_id}`
//! - `GET /api/v1/share/theories/{theory_id}[?question_id=...]`
//! - `GET /api/v1/share/questions/{question_id}/theories/{theory_id}`
//! - `GET /assets/og-theorycraft.png`
//! - SSR OpenGraph `<meta>` injection and HTML escaping on `/questions/{id}`, `/theories/{id}`,
//!   `/questions/{qid}/theories/{tid}`, and `/?question={id}`.
use std::path::PathBuf;

use emcp_testkit::{RestClient, TestConfig, TestServer};
use serde_json::json;

#[path = "support/backend.rs"]
mod backend;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn yaml(extra_app: &str) -> String {
    format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", public_origin: \"https://theorycraft.gigamind.io\"{extra_app}}}\n",
        root().join("scorers").display(),
        root().join("ui").display()
    )
}

async fn start() -> (TestServer, String) {
    backend::select_testkit_backend();
    let s = TestServer::start(
        emcp_ledger::v2::build_app(),
        TestConfig::default().yaml(&yaml("")),
    )
    .await;
    let base = s.mcp_url.trim_end_matches("/mcp").to_string();
    (s, base)
}

async fn seed_scored_question(rest: &RestClient) {
    // Benchmark with log_gap_score-compatible binary outcomes (overall_pass_rate)
    let (st, body) = rest
        .post(
            "/api/v1/benchmarks",
            &json!({
                "benchmark_id": "bm-share",
                "type": "spec_fidelity",
                "version": "v1",
                "official_scorer": "overall_pass_rate",
                "official_scorer_direction": "higher"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "{body}");

    // Question Q1 with HTML-special characters in title to exercise XSS escaping
    let (st, body) = rest
        .post(
            "/api/v1/questions",
            &json!({
                "question_id": "Q1",
                "title": "Does <script>\"plan-first\"</script> & check beat baseline?",
                "question": "Compare structured pre-planning against default prompting.",
                "benchmark_ids": ["bm-share"]
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "{body}");

    // Question Q2 with zero runs (unlinked from TH-1)
    let (st, body) = rest
        .post(
            "/api/v1/questions",
            &json!({
                "question_id": "Q2",
                "title": "Empty question with no runs yet",
                "benchmark_ids": ["bm-share"]
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "{body}");

    // Theory TH-1 linked ONLY to Q1
    let (st, body) = rest
        .post(
            "/api/v1/theories",
            &json!({
                "theory_id": "TH-1",
                "name": "Two-pass <plan> & 'verify'",
                "hypothesis": "Generating a concise plan before editing improves pass rates.",
                "owner_question_id": "Q1",
                "reference_url": "https://example.org/paper"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "{body}");

    // Record 3 CONTROL runs and 3 TH-1 runs on bm-share
    for i in 0..3 {
        let (st, body) = rest
            .post(
                "/api/v1/runs",
                &json!({
                    "run_id": format!("ctrl-{i}"),
                    "benchmark_id": "bm-share",
                    "arm": "CONTROL",
                    "model": "claude-sonnet-5",
                    "status": "ok",
                    "tags": {"question": "Q1"},
                    "outcomes": [
                        {"item_id": "i1", "status": "passed"},
                        {"item_id": "i2", "status": "failed"},
                        {"item_id": "i3", "status": "failed"},
                        {"item_id": "i4", "status": "failed"}
                    ]
                }),
                None,
            )
            .await;
        assert_eq!(st, 201, "{body}");
    }
    for i in 0..3 {
        let (st, body) = rest
            .post(
                "/api/v1/runs",
                &json!({
                    "run_id": format!("treat-{i}"),
                    "benchmark_id": "bm-share",
                    "arm": "TH-1",
                    "theory_id": "TH-1",
                    "model": "claude-sonnet-5",
                    "status": "ok",
                    "tags": {"question": "Q1"},
                    "outcomes": [
                        {"item_id": "i1", "status": "passed"},
                        {"item_id": "i2", "status": "passed"},
                        {"item_id": "i3", "status": "passed"},
                        {"item_id": "i4", "status": "failed"}
                    ]
                }),
                None,
            )
            .await;
        assert_eq!(st, 201, "{body}");
    }
}

#[tokio::test]
async fn question_answer_rest_route_mirrors_mcp_and_404s_unknown() {
    let (s, _base) = start().await;
    let rest = s.rest();
    seed_scored_question(&rest).await;

    // 1. OpenAPI documents the new route and share routes
    let (st, openapi) = rest.get("/api/v1/openapi", None).await;
    assert_eq!(st, 200);
    let paths = openapi["paths"].as_object().expect("openapi paths");
    assert!(paths.contains_key("/api/v1/questions/{question_id}/answer"));
    assert!(paths.contains_key("/api/v1/share/questions/{question_id}"));
    assert!(paths.contains_key("/api/v1/share/theories/{theory_id}"));
    assert!(paths.contains_key("/api/v1/share/questions/{question_id}/theories/{theory_id}"));

    // 2. REST GET /api/v1/questions/Q1/answer matches MCP question_answer({question_id: "Q1"})
    let (st, rest_ans) = rest.get("/api/v1/questions/Q1/answer", None).await;
    assert_eq!(st, 200, "{rest_ans}");

    let mcp_resp = s
        .mcp(None)
        .await
        .call("question_answer", json!({"question_id": "Q1"}), Default::default())
        .await;
    assert_eq!(
        rest_ans, mcp_resp["structuredContent"],
        "REST /questions/{{id}}/answer must mirror MCP question_answer"
    );

    // 3. Unknown question_id returns 404
    let (st, err) = rest.get("/api/v1/questions/Q9999/answer", None).await;
    assert_eq!(st, 404, "{err}");

    s.stop().await;
}

#[tokio::test]
async fn share_endpoints_cover_scored_empty_and_mismatched_pairs() {
    let (s, _base) = start().await;
    let rest = s.rest();
    seed_scored_question(&rest).await;

    // 1. Scored question (case-insensitive id `q1` -> `Q1`)
    let (st, q1) = rest.get("/api/v1/share/questions/q1", None).await;
    assert_eq!(st, 200, "{q1}");
    assert_eq!(q1["kind"], "question");
    assert_eq!(q1["id"], "Q1");
    assert_eq!(q1["question_id"], "Q1");
    assert_eq!(q1["canonical_path"], "/questions/Q1");
    assert_eq!(q1["canonical_url"], "https://theorycraft.gigamind.io/questions/Q1");
    assert_eq!(q1["og"]["url"], "https://theorycraft.gigamind.io/questions/Q1");
    assert_eq!(q1["og"]["image_url"], "https://theorycraft.gigamind.io/assets/og-theorycraft.png");
    assert_eq!(q1["lead"]["theory_id"], "TH-1");
    assert!(q1["evidence"].is_object(), "scored question has evidence: {q1}");
    assert!(q1["caveats"].is_array());
    let md = q1["copy_summary_markdown"].as_str().expect("markdown");
    assert!(md.contains("**Question:**"), "{md}");
    assert!(md.contains("**Best method:**"), "{md}");
    assert!(md.contains("https://theorycraft.gigamind.io/questions/Q1"), "{md}");

    // 2. Question with 0 runs -> lead: null, evidence: null
    let (st, q2) = rest.get("/api/v1/share/questions/Q2", None).await;
    assert_eq!(st, 200, "{q2}");
    assert_eq!(q2["kind"], "question");
    assert_eq!(q2["verdict_tier"], "no_data");
    assert!(q2["lead"].is_null(), "0-run question must have lead: null, got {q2}");
    assert!(q2["evidence"].is_null(), "0-run question must have evidence: null, got {q2}");

    // 3. Unknown question -> 404
    let (st, _) = rest.get("/api/v1/share/questions/Q9999", None).await;
    assert_eq!(st, 404);

    // 4. Global theory share
    let (st, th) = rest.get("/api/v1/share/theories/th-1", None).await;
    assert_eq!(st, 200, "{th}");
    assert_eq!(th["kind"], "theory");
    assert_eq!(th["id"], "TH-1");
    assert_eq!(th["canonical_path"], "/theories/TH-1");
    assert_eq!(th["canonical_url"], "https://theorycraft.gigamind.io/theories/TH-1");
    assert_eq!(th["question_id"], "Q1");
    assert_eq!(th["og"]["image_url"], "https://theorycraft.gigamind.io/assets/og-theorycraft.png");
    assert!(th["evidence"].is_object(), "{th}");

    // 5. Theory share with matching ?question_id=Q1
    let (st, th_q1) = rest.get("/api/v1/share/theories/TH-1?question_id=Q1", None).await;
    assert_eq!(st, 200, "{th_q1}");
    assert_eq!(th_q1["canonical_path"], "/questions/Q1/theories/TH-1");

    // 6. Theory share with nested valid (Q1, TH-1) pair
    let (st, nested) = rest.get("/api/v1/share/questions/Q1/theories/TH-1", None).await;
    assert_eq!(st, 200, "{nested}");
    assert_eq!(nested["canonical_path"], "/questions/Q1/theories/TH-1");
    assert_eq!(nested["canonical_url"], "https://theorycraft.gigamind.io/questions/Q1/theories/TH-1");

    // 7. Mismatched (Q2, TH-1) pair MUST return 404 on BOTH endpoints (BLUEJAY m2230)
    let (st, _) = rest.get("/api/v1/share/theories/TH-1?question_id=Q2", None).await;
    assert_eq!(st, 404, "mismatched ?question_id= must return 404");

    let (st, _) = rest.get("/api/v1/share/questions/Q2/theories/TH-1", None).await;
    assert_eq!(st, 404, "mismatched nested (question_id, theory_id) must return 404");

    // 8. Unknown theory -> 404
    let (st, _) = rest.get("/api/v1/share/theories/TH-9999", None).await;
    assert_eq!(st, 404);

    s.stop().await;
}

#[tokio::test]
async fn static_og_png_and_ssr_opengraph_html_escaping() {
    let (s, base) = start().await;
    let rest = s.rest();
    seed_scored_question(&rest).await;

    let http = reqwest::Client::new();

    // 1. Static OG PNG asset returns 200 image/png with PNG magic bytes
    let png_resp = http
        .get(format!("{base}/assets/og-theorycraft.png"))
        .send()
        .await
        .expect("GET /assets/og-theorycraft.png");
    assert_eq!(png_resp.status(), 200);
    let ct = png_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(ct, "image/png");
    let png_bytes = png_resp.bytes().await.expect("png bytes");
    assert!(
        png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "PNG must begin with valid PNG signature"
    );

    // 2. SSR OG tags on /questions/Q1 escape HTML safely
    let q_resp = http
        .get(format!("{base}/questions/Q1"))
        .send()
        .await
        .expect("GET /questions/Q1");
    assert_eq!(q_resp.status(), 200);
    let q_html = q_resp.text().await.expect("q_html");
    assert!(q_html.contains("property=\"og:title\""));
    assert!(q_html.contains("property=\"og:description\""));
    assert!(q_html.contains("property=\"og:image\" content=\"https://theorycraft.gigamind.io/assets/og-theorycraft.png\""));
    assert!(q_html.contains("&lt;script&gt;&quot;plan-first&quot;&lt;/script&gt; &amp; check"));
    assert!(!q_html.contains("<script>\"plan-first\"</script>"), "raw script tag must never appear");

    // 3. SSR OG tags on /theories/TH-1 escape HTML safely
    let t_resp = http
        .get(format!("{base}/theories/TH-1"))
        .send()
        .await
        .expect("GET /theories/TH-1");
    assert_eq!(t_resp.status(), 200);
    let t_html = t_resp.text().await.expect("t_html");
    assert!(t_html.contains("property=\"og:title\" content=\"Two-pass &lt;plan&gt; &amp; &#39;verify&#39; (TH-1) — Theorycraft\""));
    assert!(t_html.contains("property=\"og:image\" content=\"https://theorycraft.gigamind.io/assets/og-theorycraft.png\""));

    // 4. Unknown question HTML route returns 404 with noindex
    let nf_resp = http
        .get(format!("{base}/questions/Q9999"))
        .send()
        .await
        .expect("GET /questions/Q9999");
    assert_eq!(nf_resp.status(), 404);
    let nf_html = nf_resp.text().await.expect("nf_html");
    assert!(nf_html.contains("name=\"robots\" content=\"noindex\""));

    // 5. Mismatched /questions/Q2/theories/TH-1 HTML route returns 404 with noindex
    let mm_resp = http
        .get(format!("{base}/questions/Q2/theories/TH-1"))
        .send()
        .await
        .expect("GET /questions/Q2/theories/TH-1");
    assert_eq!(mm_resp.status(), 404);

    s.stop().await;
}
