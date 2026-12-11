//! Code on a self-hosted GitLab (docs/code-hosts.md): a code_ref names its host (github.com by default, or a GitLab
//! in `app.code_hosts`), and the code check asks that host whether the repo and commit exist. Two layers, both against
//! mocked hosts (never a real GitLab or GitHub): the service routing (stub `CodeHost`s count what they are asked) and
//! the `GitLab` client itself against a loopback HTTP server that answers like GitLab's API.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use emcp_ledger::github::{CodeHost, GitLab, NamedCodeHost};
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use emcp_ledger::v2::CodeHostConfig;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

/// A code host: repo path -> commits. Records every (repo, commit) it is asked about.
struct Stub {
    repos: HashMap<&'static str, Vec<&'static str>>,
    asked: Mutex<Vec<(String, Option<String>)>>,
}

impl Stub {
    fn new(repos: &[(&'static str, &[&'static str])]) -> Arc<Self> {
        Arc::new(Stub { repos: repos.iter().map(|(r, c)| (*r, c.to_vec())).collect(), asked: Mutex::new(vec![]) })
    }
    fn asked(&self) -> Vec<(String, Option<String>)> {
        self.asked.lock().unwrap().clone()
    }
}

impl CodeHost for Stub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        self.asked.lock().unwrap().push((repo.to_string(), commit.map(str::to_owned)));
        let found = self.repos.get(repo).is_some_and(|c| commit.is_none_or(|x| c.contains(&x)));
        Box::pin(async move { Ok(found) })
    }
}

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn code(v: &Value) -> &str {
    v["code"].as_str().unwrap_or("")
}

/// A code refusal's details without the how-to every one carries (asserted present; its content: tests/run_code_required.rs).
fn sans_how_to(r: &Value) -> Value {
    let mut d = r["details"].clone();
    assert!(d["how_to"]["message"].as_str().is_some_and(|m| m.contains("submitting-runs")), "no how_to: {r}");
    d.as_object_mut().unwrap().remove("how_to");
    d
}

fn outcomes() -> Value {
    json!([{"item_id": "vis_01_parse", "split": "visible", "category": "parser", "status": "passed"}])
}

/// duane owns frontier-spec-ab (code on GitHub) and Q-SPEC; q4 submits TH-400. GitHub has acme/bench and kim/ctrl; the
/// self-hosted GitLab (configured as "forge:8929", the url's host) has jdoe/research at abc1234.
async fn world() -> (LedgerService, Arc<Stub>, Arc<Stub>) {
    let github = Stub::new(&[("acme/bench", &["seed"]), ("kim/ctrl", &["c0ffee"])]);
    let gitlab = Stub::new(&[("jdoe/research", &["abc1234"]), ("jdoe/scorers", &["5ca1ab1"])]);
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(github.clone())
        .with_named_code_host(NamedCodeHost { label: "GitLab forge:8929".into(), aliases: vec!["forge:8929".into()], web: "http://forge:8929".into(), host: gitlab.clone() });
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "frontier-spec-ab", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "github_repo": "acme/bench"})),
            Some("duane"),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "Typed spec", "benchmark_ids": ["frontier-spec-ab"]})), Some("duane")).unwrap();
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-400", "name": "Q4", "question_id": "Q-SPEC"})), Some("q4")).await.unwrap();
    assert_eq!(r["submitted_by"], "q4", "{r}");
    github.asked.lock().unwrap().clear();
    (s, github, gitlab)
}

fn run(id: &str, code_ref: Value) -> Value {
    json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "theory_id": "TH-400", "code_ref": code_ref, "outcomes": outcomes()})
}

fn asked(repo: &str, commit: &str) -> Vec<(String, Option<String>)> {
    vec![(repo.to_string(), Some(commit.to_string()))]
}

#[tokio::test]
async fn a_run_on_a_self_hosted_gitlab_is_checked_there_by_any_form_of_its_url() {
    for (i, repo) in [
        "git@forge:jdoe/research",
        "git@forge:jdoe/research.git",
        "http://forge:8929/jdoe/research",
        "https://FORGE:8929/jdoe/research.git/",
        "ssh://git@forge:2222/jdoe/research.git",
        "forge:8929/jdoe/research",
    ]
    .iter()
    .enumerate()
    {
        let (s, github, gitlab) = world().await;
        let id = format!("q4-{i}");
        let r = s.submit_run_as(req(run(&id, json!({"repo": repo, "commit": "abc1234"}))), Some("q4")).await.unwrap();
        assert_eq!(r["ok"], true, "{repo}: {r}");
        assert_eq!(gitlab.asked(), asked("jdoe/research", "abc1234"), "{repo}");
        assert!(github.asked().is_empty(), "{repo}: GitHub is not asked");
        let p = s.db.run_provenance(&id).unwrap().unwrap();
        assert_eq!((p.code_repo.as_deref(), p.code_commit.as_deref()), (Some(*repo), Some("abc1234")), "recorded as given");
    }
}

#[tokio::test]
async fn code_ref_host_names_the_gitlab_for_a_bare_path_and_is_folded_into_the_recorded_repo() {
    for host in ["forge", "forge:8929", "FORGE"] {
        let (s, github, gitlab) = world().await;
        let r = s
            .submit_run_as(req(run("q4-h", json!({"repo": "jdoe/research", "commit": "abc1234", "host": host}))), Some("q4"))
            .await
            .unwrap();
        assert_eq!(r["ok"], true, "{host}: {r}");
        assert_eq!(gitlab.asked(), asked("jdoe/research", "abc1234"));
        assert!(github.asked().is_empty());
        let p = s.db.run_provenance("q4-h").unwrap().unwrap();
        assert_eq!(p.code_repo, Some(format!("{host}/jdoe/research")));
    }
}

#[tokio::test]
async fn a_commit_or_repo_missing_from_the_gitlab_is_refused_naming_that_host() {
    let (s, _, gitlab) = world().await;
    let r = s.submit_run_as(req(run("q4-x", json!({"repo": "git@forge:jdoe/research", "commit": "deadbee"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "git@forge:jdoe/research", "commit": "deadbee", "host": "GitLab forge:8929"}));
    assert!(r["reason"].as_str().unwrap().starts_with("the run names git@forge:jdoe/research@deadbee, which is not on GitLab forge:8929. Push"), "{r}");
    assert!(s.db.get_run("q4-x").unwrap().is_none(), "not recorded");
    let r = s.submit_run_as(req(run("q4-y", json!({"repo": "jdoe/nope", "commit": "abc1234", "host": "forge"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    // a path GitLab cannot have is refused without asking
    let before = gitlab.asked().len();
    let r = s.submit_run_as(req(run("q4-z", json!({"repo": "git@forge:research", "commit": "abc1234"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(gitlab.asked().len(), before);
}

#[tokio::test]
async fn github_behaviour_is_unchanged() {
    let (s, github, gitlab) = world().await;
    // a bare owner/name is GitHub, as before; host github.com says the same
    for (id, cr) in [("k-1", json!({"repo": "kim/ctrl", "commit": "c0ffee"})), ("k-2", json!({"repo": "kim/ctrl", "commit": "c0ffee", "host": "github.com"}))] {
        let r = s.submit_run_as(req(run(id, cr)), Some("q4")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(s.db.run_provenance(id).unwrap().unwrap().code_repo.as_deref(), Some("kim/ctrl"));
    }
    assert_eq!(github.asked().len(), 2);
    // Q4's original friction: the GitLab path without its host is a GitHub repo, refused as before (same code and
    // details), and the reason says how to name a self-hosted GitLab
    let r = s.submit_run_as(req(run("q4-gh", json!({"repo": "jdoe/research", "commit": "abc1234"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "jdoe/research", "commit": "abc1234"}));
    assert!(r["reason"].as_str().unwrap().contains("which is not on GitHub"), "{r}");
    assert!(r["reason"].as_str().unwrap().contains("git@forge:group/name"), "{r}");
    assert!(gitlab.asked().is_empty());
}

#[tokio::test]
async fn a_repo_on_a_host_that_is_not_configured_is_refused() {
    let (s, github, gitlab) = world().await;
    for (id, cr, host) in [
        ("o-1", json!({"repo": "https://gitlab.example/alice/runner", "commit": "abc123"}), "gitlab.example"),
        ("o-2", json!({"repo": "alice/runner", "commit": "abc123", "host": "codeberg.org"}), "codeberg.org"),
        ("o-3", json!({"repo": "git@elsewhere:alice/runner", "commit": "abc123"}), "elsewhere"),
    ] {
        let r = s.submit_run_as(req(run(id, cr.clone())), Some("q4")).await.unwrap();
        assert_eq!(code(&r), "code_host_unsupported", "{cr}: {r}");
        assert_eq!(r["details"]["host"], host, "{r}");
        assert_eq!(r["details"]["supported"], json!(["GitHub", "GitLab forge:8929"]), "{r}");
        assert!(s.db.get_run(id).unwrap().is_none(), "{id} not recorded");
    }
    assert!(github.asked().is_empty() && gitlab.asked().is_empty());
}

#[tokio::test]
async fn the_benchmark_owner_certifies_a_run_whose_code_is_on_the_gitlab() {
    let (s, _, _) = world().await;
    let r = s.submit_run_as(req(run("q4-c", json!({"repo": "git@forge:jdoe/research", "commit": "abc1234"}))), Some("q4")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["certification"].as_str()), (Some(true), Some("uncertified")), "{r}");
    let r = s.certify_run("q4-c", req(json!({"note": "reran abc1234 from forge"})), Some("duane")).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let p = s.db.run_provenance("q4-c").unwrap().unwrap();
    assert_eq!(p.certified_by.as_deref(), Some("duane"));
    assert_eq!(p.code_repo.as_deref(), Some("git@forge:jdoe/research"));
}

#[tokio::test]
async fn a_scorer_and_a_benchmark_may_keep_their_code_on_the_gitlab() {
    let (s, _, gitlab) = world().await;
    let r = s
        .register_scorer_as(
            "frontier-spec-ab",
            req(json!({"scorer_id": "hidden_s_test", "direction": "higher", "unit": "pass rate",
                "code_ref": {"repo": "jdoe/scorers", "commit": "5ca1ab1", "path": "hidden_s_test.mjs", "host": "forge"}})),
            Some("duane"),
        )
        .await
        .unwrap();
    assert_ne!(code(&r), "code_not_found", "{r}");
    assert_eq!(r["code_ref"], json!({"repo": "forge/jdoe/scorers", "commit": "5ca1ab1", "path": "hidden_s_test.mjs"}), "{r}");
    assert_eq!(gitlab.asked(), asked("jdoe/scorers", "5ca1ab1"));
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "q4-bench", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "github_repo": "http://forge:8929/jdoe/research"})),
            Some("q4"),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(gitlab.asked().last().unwrap(), &("jdoe/research".to_string(), None));
}

// ---- the GitLab client against a loopback server that answers like GitLab's API ----

const TOKEN: &str = "glpat-test-secret-token";

/// Serves /api/v4/projects/jdoe%2Fresearch[/repository/commits/abc1234] with 200 when the PRIVATE-TOKEN is
/// right, 404 otherwise (GitLab hides a private project); /api/v4/projects/broken... answers 500. Records raw paths.
async fn mock_gitlab() -> (String, Arc<Mutex<Vec<String>>>) {
    use axum::http::{HeaderMap, StatusCode, Uri};
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let seen = seen2.clone();
        async move {
            let path = uri.path().to_string();
            seen.lock().unwrap().push(path.clone());
            let authed = headers.get("PRIVATE-TOKEN").and_then(|v| v.to_str().ok()) == Some(TOKEN);
            if path.starts_with("/api/v4/projects/broken") {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            let known = matches!(
                path.as_str(),
                "/api/v4/projects/jdoe%2Fresearch" | "/api/v4/projects/jdoe%2Fresearch/repository/commits/abc1234"
            );
            if known && authed { StatusCode::OK } else { StatusCode::NOT_FOUND }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn the_gitlab_client_asks_the_commits_api_with_the_url_encoded_path_and_the_token() {
    let (url, seen) = mock_gitlab().await;
    let gl = GitLab::new(&url, "GitLab test", Some(TOKEN.into())).unwrap();
    assert!(gl.exists("jdoe/research", Some("abc1234")).await.unwrap());
    assert!(gl.exists("jdoe/research", None).await.unwrap());
    assert!(!gl.exists("jdoe/research", Some("deadbee")).await.unwrap());
    assert!(!gl.exists("jdoe/nope", None).await.unwrap());
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            "/api/v4/projects/jdoe%2Fresearch/repository/commits/abc1234",
            "/api/v4/projects/jdoe%2Fresearch",
            "/api/v4/projects/jdoe%2Fresearch/repository/commits/deadbee",
            "/api/v4/projects/jdoe%2Fnope",
        ]
    );
    // a url given with its /api/v4 suffix is the same instance
    let gl = GitLab::new(&format!("{url}/api/v4/"), "GitLab test", Some(TOKEN.into())).unwrap();
    assert!(gl.exists("jdoe/research", Some("abc1234")).await.unwrap());
}

#[tokio::test]
async fn without_the_token_a_private_project_is_not_found_and_an_outage_is_an_error_without_the_token() {
    let (url, _) = mock_gitlab().await;
    let anon = GitLab::new(&url, "GitLab test", None).unwrap();
    assert!(!anon.exists("jdoe/research", Some("abc1234")).await.unwrap());
    let gl = GitLab::new(&url, "GitLab test", Some(TOKEN.into())).unwrap();
    let e = gl.exists("broken/repo", Some("abc1234")).await.unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("GitLab test check of broken/repo answered HTTP 500"), "{msg}");
    assert!(!msg.contains(TOKEN), "the token is never in an error");
    // an unreachable host is an error, never a pass
    let dead = GitLab::new("http://127.0.0.1:9", "GitLab dead", Some(TOKEN.into())).unwrap();
    let e = dead.exists("jdoe/research", Some("abc1234")).await.unwrap_err().to_string();
    assert!(e.starts_with("GitLab dead check of jdoe/research failed") && !e.contains(TOKEN), "{e}");
}

#[tokio::test]
async fn a_configured_host_whose_token_variable_is_unset_stays_unchecked() {
    let cfg: CodeHostConfig =
        serde_json::from_value(json!({"url": "http://forge:8929", "hosts": ["forge"], "token_env": "THEORYCRAFT_TEST_UNSET_TOKEN_11293"})).unwrap();
    // still a supported host (its runs are not refused as unsupported), but nothing is asked of it
    let h = cfg.build().unwrap().expect("configured without a token: supported, unchecked");
    assert_eq!((h.label.as_str(), h.aliases.clone()), ("GitLab forge:8929", vec!["forge:8929".to_string(), "forge".to_string()]));
    assert!(h.host.exists("jdoe/anything", Some("deadbee")).await.unwrap(), "unchecked: every reference passes");
    let cfg: CodeHostConfig = serde_json::from_value(json!({"url": "http://forge:8929/", "hosts": ["gitlab.forge"]})).unwrap();
    let h = cfg.build().unwrap().unwrap();
    assert_eq!((h.label.as_str(), h.aliases.clone()), ("GitLab forge:8929", vec!["forge:8929".to_string(), "gitlab.forge".to_string()]));
    let bad: CodeHostConfig = serde_json::from_value(json!({"kind": "bitbucket", "url": "http://x"})).unwrap();
    assert!(bad.build().is_err());
    assert!(serde_json::from_value::<CodeHostConfig>(json!({"url": "http://x", "token": "inline"})).is_err(), "no inline token field");
}

/// A run lists the code it ran with a link to that commit's page: github.com/<repo>/tree/<commit> for GitHub,
/// <web root>/<path>/-/tree/<commit> for a self-hosted GitLab, and null where the host is not one the ledger knows.
#[tokio::test]
async fn a_run_lists_its_code_with_a_link_to_the_commit() {
    let (s, _, _) = world().await;
    for (id, code_ref) in [
        ("gh", json!({"repo": "kim/ctrl", "commit": "c0ffee"})),
        ("lab", json!({"repo": "git@forge:jdoe/research", "commit": "abc1234"})),
        ("lab2", json!({"repo": "jdoe/research", "commit": "abc1234", "host": "forge"})),
    ] {
        let r = s.submit_run_as(req(run(id, code_ref)), Some("q4")).await.unwrap();
        assert_eq!(r["ok"], true, "{id}: {r}");
    }
    // auth off, a code_ref on any host is recorded unchecked (no link for a host the ledger does not know)
    s.record_run(req(json!({"run_id": "elsewhere", "benchmark_id": "frontier-spec-ab", "arm": "TH-400", "theory_id": "TH-400",
        "code_ref": {"repo": "https://git.example.org/team/code", "commit": "f00d"}}))).unwrap();
    // a run recorded without code (record_run) carries none
    s.record_run(req(json!({"run_id": "plain", "benchmark_id": "frontier-spec-ab", "arm": "TH-400", "theory_id": "TH-400"}))).unwrap();
    let page = s.list_runs(&req(json!({"fields": "run_id,code_ref", "limit": 50}))).unwrap();
    let url = |id: &str| -> Value {
        let row = page["runs"].as_array().unwrap().iter().find(|r| r["run_id"] == id).unwrap_or_else(|| panic!("{id} listed"));
        row["code_ref"].clone()
    };
    assert_eq!(url("gh")["url"], "https://github.com/kim/ctrl/tree/c0ffee");
    assert_eq!(url("gh")["commit"], "c0ffee");
    assert_eq!(url("lab")["url"], "http://forge:8929/jdoe/research/-/tree/abc1234");
    assert_eq!(url("lab2")["url"], "http://forge:8929/jdoe/research/-/tree/abc1234");
    assert_eq!(url("lab2")["repo"], "forge/jdoe/research");
    assert_eq!(url("elsewhere")["url"], Value::Null, "an unconfigured host has no link, but the repo is still reported");
    assert_eq!(url("elsewhere")["repo"], "https://git.example.org/team/code");
    assert_eq!(url("plain"), Value::Null, "no code recorded, no code_ref");
    assert_eq!(s.get_run("lab").unwrap()["code_ref"]["url"], "http://forge:8929/jdoe/research/-/tree/abc1234");
}
