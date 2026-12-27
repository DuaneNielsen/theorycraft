//! Code on a self-hosted GitLab (docs/code-hosts.md): a code_ref names its host (github.com by default, or a GitLab
//! in `app.code_hosts`), and the code check asks that host whether the repo and commit exist. Two layers, both against
//! mocked hosts (never a real GitLab or GitHub): the service routing (stub `CodeHost`s count what they are asked) and
//! the `GitLab` client itself against a loopback HTTP server that answers like GitLab's API.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use emcp_ledger::github::{CodeHost, CodeHostKind, Forgejo, GitHub, GitLab, NamedCodeHost, RepoAlias};
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use emcp_ledger::v2::CodeHostConfig;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

/// A code host: repo path -> commits. Records every (repo, commit) it is asked about, and every (repo, commit, path) a
/// path check asks; every path exists except one with a segment named "nope".
struct Stub {
    repos: HashMap<&'static str, Vec<&'static str>>,
    asked: Mutex<Vec<(String, Option<String>)>>,
    paths: Mutex<Vec<(String, String, String)>>,
}

impl Stub {
    fn new(repos: &[(&'static str, &[&'static str])]) -> Arc<Self> {
        Arc::new(Stub { repos: repos.iter().map(|(r, c)| (*r, c.to_vec())).collect(), asked: Mutex::new(vec![]), paths: Mutex::new(vec![]) })
    }
    fn paths(&self) -> Vec<(String, String, String)> {
        self.paths.lock().unwrap().clone()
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

    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        self.paths.lock().unwrap().push((repo.to_string(), commit.to_string(), path.to_string()));
        let found = !path.split('/').any(|s| s == "nope");
        Box::pin(async move { Ok(found) })
    }
}

fn paths(repo: &str, commit: &str, path: &str) -> Vec<(String, String, String)> {
    vec![(repo.to_string(), commit.to_string(), path.to_string())]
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
        .with_named_code_host(NamedCodeHost {
            label: "GitLab forge:8929".into(),
            kind: CodeHostKind::GitLab,
            aliases: vec!["forge:8929".into()],
            web: "http://forge:8929".into(),
            repo_aliases: vec![],
            host: gitlab.clone(),
        });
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
    assert!(r["reason"].as_str().unwrap().starts_with("the run names git@forge:jdoe/research@deadbee, which is not on GitLab forge:8929"), "{r}");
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
    // details), and the how-to says how to name a self-hosted GitLab
    let r = s.submit_run_as(req(run("q4-gh", json!({"repo": "jdoe/research", "commit": "abc1234"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "jdoe/research", "commit": "abc1234"}));
    assert!(r["reason"].as_str().unwrap().contains("which is not on GitHub"), "{r}");
    assert!(r["details"]["how_to"]["message"].as_str().unwrap().contains("GitLab forge:8929 by URL or code_ref.host"), "{r}");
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
    assert_eq!(r["code_ref"], json!({"repo": "forge/jdoe/scorers", "commit": "5ca1ab1", "path": "hidden_s_test.mjs",
        "url": "http://forge:8929/jdoe/scorers/-/tree/5ca1ab1/hidden_s_test.mjs"}), "{r}");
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

// ---- code anywhere: {repo, commit, path?} (docs/submitting-runs.md) ----

/// A run in a monorepo cites the folder its code is in: the path is cleaned, checked at that commit on the repo's own
/// host, recorded and returned with a link to that folder; the repo root needs no path and asks nothing more.
#[tokio::test]
async fn a_run_in_a_monorepo_cites_its_path_checked_on_the_repos_host() {
    let (s, github, gitlab) = world().await;
    let r = s.submit_run_as(req(run("mono", json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": " ./theories/TH-400/ "}))), Some("q4")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(github.paths(), paths("kim/ctrl", "c0ffee", "theories/TH-400"), "the cleaned path, asked of GitHub");
    assert!(gitlab.paths().is_empty());
    assert_eq!(
        s.get_run("mono").unwrap()["code_ref"],
        json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": "theories/TH-400", "url": "https://github.com/kim/ctrl/tree/c0ffee/theories/TH-400"})
    );
    let p = s.db.run_provenance("mono").unwrap().unwrap();
    assert_eq!(p.code_path.as_deref(), Some("theories/TH-400"));
    // the runner path (record_run) records it too, on the GitLab
    let r = s
        .record_run_as(req(json!({"run_id": "mono-lab", "benchmark_id": "frontier-spec-ab", "arm": "TH-400", "theory_id": "TH-400",
            "status": "running", "tags": {"question": "Q-SPEC"},
            "code_ref": {"repo": "git@forge:jdoe/research", "commit": "abc1234", "path": "q4/exp.py"}})), Some("q4"))
        .await
        .unwrap();
    assert_eq!(r["code_ref"]["url"], "http://forge:8929/jdoe/research/-/tree/abc1234/q4/exp.py", "{r}");
    assert_eq!(gitlab.paths(), paths("jdoe/research", "abc1234", "q4/exp.py"));
    // the repo root ("/", ".", or no path) is no path: nothing more is asked, and the read says null
    let before = github.paths().len();
    for (i, root) in [json!("/"), json!("."), Value::Null].into_iter().enumerate() {
        let id = format!("root-{i}");
        let r = s.submit_run_as(req(run(&id, json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": root}))), Some("q4")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(s.get_run(&id).unwrap()["code_ref"]["path"], Value::Null);
    }
    assert_eq!(github.paths().len(), before, "the root is not asked");
}

#[tokio::test]
async fn a_path_missing_at_that_commit_is_refused_with_details_path_and_nothing_is_recorded() {
    let (s, github, _) = world().await;
    let r = s.submit_run_as(req(run("gone", json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": "theories/nope"}))), Some("q4")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": "theories/nope"}));
    assert!(r["reason"].as_str().unwrap().contains("names kim/ctrl@c0ffee, which has no theories/nope"), "{r}");
    assert!(s.db.get_run("gone").unwrap().is_none());
    // a path that climbs out of the repo, or has an empty segment, is refused before any host is asked about it
    let before = github.paths().len();
    for bad in ["../etc", "theories//TH-400", "a/./b"] {
        let r = s.submit_run_as(req(run("bad", json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": bad}))), Some("q4")).await.unwrap();
        assert_eq!((code(&r), r["details"]["path"].as_str()), ("code_not_found", Some(bad)), "{r}");
    }
    assert_eq!(github.paths().len(), before);
    // a missing repo or commit is refused as before, without asking about the path
    let r = s.submit_run_as(req(run("gone2", json!({"repo": "kim/ctrl", "commit": "deadbee", "path": "theories/TH-400"}))), Some("q4")).await.unwrap();
    assert_eq!(sans_how_to(&r), json!({"repo": "kim/ctrl", "commit": "deadbee"}), "{r}");
    assert_eq!(github.paths().len(), before);
}

/// Any repo is accepted, under no naming convention: a benchmark and a scorer cite {repo, commit, path?} as runs do, and
/// a read of the benchmark returns its code and each scorer's.
#[tokio::test]
async fn a_benchmark_and_a_scorer_cite_code_like_a_run_and_read_it_back() {
    let (s, github, _) = world().await;
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "mono-bench", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "code_ref": {"repo": "acme/bench", "commit": "seed", "path": "benchmarks/mono-bench"}})),
            Some("q4"),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["github_repo"], "acme/bench", "{r}");
    let want = json!({"repo": "acme/bench", "commit": "seed", "path": "benchmarks/mono-bench", "url": "https://github.com/acme/bench/tree/seed/benchmarks/mono-bench"});
    assert_eq!(r["code_ref"], want, "{r}");
    assert_eq!(github.paths(), paths("acme/bench", "seed", "benchmarks/mono-bench"));
    assert_eq!(s.get_benchmark("mono-bench").unwrap()["code_ref"], want);
    let r = s
        .register_scorer_as("mono-bench", req(json!({"scorer_id": "hidden_s_test", "unit": "pass rate",
            "code_ref": {"repo": "acme/bench", "commit": "seed", "path": "scorers/hidden_s_test.mjs"}})), Some("q4"))
        .await
        .unwrap();
    assert_eq!(r["code_ref"]["path"], "scorers/hidden_s_test.mjs", "{r}");
    let b = s.get_benchmark("mono-bench").unwrap();
    let sc: HashMap<String, Value> = b["scorers"].as_array().unwrap().iter().map(|x| (x["scorer_id"].as_str().unwrap().to_string(), x["code_ref"].clone())).collect();
    assert_eq!(sc["hidden_s_test"]["url"], "https://github.com/acme/bench/tree/seed/scorers/hidden_s_test.mjs", "{b}");
    assert_eq!(sc["jeffreys_net_bits"], Value::Null, "a scorer with no code on record: {b}");
    // a path the benchmark's repo lacks is refused, nothing created
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "mono-gone", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "code_ref": {"repo": "acme/bench", "commit": "seed", "path": "benchmarks/nope"}})),
            Some("q4"),
        )
        .await
        .unwrap();
    assert_eq!((code(&r), r["details"]["path"].as_str()), ("code_not_found", Some("benchmarks/nope")), "{r}");
    assert!(s.db.get_benchmark("mono-gone").unwrap().is_none());
    // a benchmark that named only its repo (github_repo) reads back with no commit and no path, linked to the repo
    assert_eq!(
        s.get_benchmark("frontier-spec-ab").unwrap()["code_ref"],
        json!({"repo": "acme/bench", "commit": null, "path": null, "url": "https://github.com/acme/bench"})
    );
}

// ---- the GitLab client against a loopback server that answers like GitLab's API ----

const TOKEN: &str = "glpat-test-secret-token";

/// Serves /api/v4/projects/jdoe%2Fresearch[/repository/commits/abc1234], the folder q4/exp in its tree and the file
/// q4/exp/run.py in its files at abc1234, with 200 when the PRIVATE-TOKEN is right, 404 otherwise (GitLab hides a
/// private project; a file asked of the tree is 404 too); /api/v4/projects/broken... answers 500. Records raw paths
/// with their queries.
async fn mock_gitlab() -> (String, Arc<Mutex<Vec<String>>>) {
    use axum::http::{HeaderMap, StatusCode, Uri};
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let seen = seen2.clone();
        async move {
            let path = uri.path().to_string();
            // the path, with the query when there is one (a path check's path and ref are query parameters)
            let full = uri.path_and_query().map_or_else(|| path.clone(), |p| p.as_str().to_string());
            seen.lock().unwrap().push(full.clone());
            let authed = headers.get("PRIVATE-TOKEN").and_then(|v| v.to_str().ok()) == Some(TOKEN);
            if path.starts_with("/api/v4/projects/broken") {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            let known = matches!(
                full.as_str(),
                "/api/v4/projects/jdoe%2Fresearch"
                    | "/api/v4/projects/jdoe%2Fresearch/repository/commits/abc1234"
                    | "/api/v4/projects/jdoe%2Fresearch/repository/tree?path=q4%2Fexp&ref=abc1234&per_page=1"
                    | "/api/v4/projects/jdoe%2Fresearch/repository/files/q4%2Fexp%2Frun.py?ref=abc1234"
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

/// A folder is found in the repository tree; GitLab answers a file there with 404, so a file is then asked of the
/// files API; a path in neither is not found. Both carry the token and the URL-encoded path and commit.
#[tokio::test]
async fn the_gitlab_client_finds_a_folder_in_the_tree_and_a_file_in_the_files_api() {
    let (url, seen) = mock_gitlab().await;
    let gl = GitLab::new(&url, "GitLab test", Some(TOKEN.into())).unwrap();
    assert!(gl.path_exists("jdoe/research", "abc1234", "q4/exp").await.unwrap());
    assert!(gl.path_exists("jdoe/research", "abc1234", "q4/exp/run.py").await.unwrap());
    assert!(!gl.path_exists("jdoe/research", "abc1234", "q4/missing").await.unwrap());
    let tree = "/api/v4/projects/jdoe%2Fresearch/repository/tree";
    let files = "/api/v4/projects/jdoe%2Fresearch/repository/files";
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            format!("{tree}?path=q4%2Fexp&ref=abc1234&per_page=1"),
            format!("{tree}?path=q4%2Fexp%2Frun.py&ref=abc1234&per_page=1"),
            format!("{files}/q4%2Fexp%2Frun.py?ref=abc1234"),
            format!("{tree}?path=q4%2Fmissing&ref=abc1234&per_page=1"),
            format!("{files}/q4%2Fmissing?ref=abc1234"),
        ]
    );
    // without the token the private project's paths are not found either; an outage is an error, never a pass
    let anon = GitLab::new(&url, "GitLab test", None).unwrap();
    assert!(!anon.path_exists("jdoe/research", "abc1234", "q4/exp").await.unwrap());
    let e = gl.path_exists("broken/repo", "abc1234", "x").await.unwrap_err().to_string();
    assert!(e.contains("GitLab test check of broken/repo/x answered HTTP 500") && !e.contains(TOKEN), "{e}");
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

async fn mock_forgejo() -> (String, Arc<Mutex<Vec<String>>>) {
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::routing::any;
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(any(move |req: Request| {
        let log = log.clone();
        async move {
            let path = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
            log.lock().unwrap().push(path.clone());
            let authed = req.headers().get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("token {TOKEN}"));
            match (authed, path.as_str()) {
                (_, p) if p.contains("broken/repo") => StatusCode::INTERNAL_SERVER_ERROR,
                (true, "/api/v1/repos/theorycraft/research") => StatusCode::OK,
                (true, "/api/v1/repos/theorycraft/research/git/commits/abc1234") => StatusCode::OK,
                (true, "/api/v1/repos/theorycraft/research/contents/theories/TH-1?ref=abc1234") => StatusCode::OK,
                (true, "/api/v1/repos/theorycraft/research/contents/theories/TH-1/run.py?ref=abc1234") => StatusCode::OK,
                _ => StatusCode::NOT_FOUND,
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn the_forgejo_client_checks_repos_commits_and_paths_with_token_auth() {
    let (url, seen) = mock_forgejo().await;
    let fj = Forgejo::new(&url, "Forgejo test", Some(TOKEN.into())).unwrap();
    assert!(fj.exists("theorycraft/research", Some("abc1234")).await.unwrap());
    assert!(fj.exists("theorycraft/research", None).await.unwrap());
    assert!(!fj.exists("theorycraft/research", Some("deadbee")).await.unwrap());
    assert!(!fj.exists("theorycraft/nope", None).await.unwrap());
    assert!(fj.path_exists("theorycraft/research", "abc1234", "theories/TH-1").await.unwrap());
    assert!(fj.path_exists("theorycraft/research", "abc1234", "theories/TH-1/run.py").await.unwrap());
    assert!(!fj.path_exists("theorycraft/research", "abc1234", "theories/missing").await.unwrap());
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            "/api/v1/repos/theorycraft/research/git/commits/abc1234",
            "/api/v1/repos/theorycraft/research",
            "/api/v1/repos/theorycraft/research/git/commits/deadbee",
            "/api/v1/repos/theorycraft/nope",
            "/api/v1/repos/theorycraft/research/contents/theories/TH-1?ref=abc1234",
            "/api/v1/repos/theorycraft/research/contents/theories/TH-1/run.py?ref=abc1234",
            "/api/v1/repos/theorycraft/research/contents/theories/missing?ref=abc1234",
        ]
    );
    // trailing /api/v1 is stripped
    let fj_v1 = Forgejo::new(&format!("{url}/api/v1/"), "Forgejo test", Some(TOKEN.into())).unwrap();
    assert!(fj_v1.exists("theorycraft/research", Some("abc1234")).await.unwrap());
    // without token: private repo is not found; HTTP 500 is an error without leaking the token
    let anon = Forgejo::new(&url, "Forgejo test", None).unwrap();
    assert!(!anon.exists("theorycraft/research", Some("abc1234")).await.unwrap());
    let e = fj.exists("broken/repo", Some("abc1234")).await.unwrap_err().to_string();
    assert!(e.contains("Forgejo test check of broken/repo answered HTTP 500") && !e.contains(TOKEN), "{e}");
}

#[tokio::test]
async fn forgejo_repo_aliases_normalize_legacy_repo_urls_at_write_time() {
    let forgejo_stub = Stub::new(&[("theorycraft/research", &["abc1234"])]);
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(Stub::new(&[("acme/bench", &["seed"])]))
        .with_named_code_host(NamedCodeHost {
            label: "Forgejo git.example.com".into(),
            kind: CodeHostKind::Forgejo,
            aliases: vec!["git.example.com".into()],
            web: "https://git.example.com".into(),
            repo_aliases: vec![RepoAlias::parse("legacy:8929/oldorg/research", "theorycraft/research").unwrap()],
            host: forgejo_stub.clone(),
        });
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "bm-1", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "github_repo": "acme/bench"})),
            Some("duane"),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    s.create_question_as(req(json!({"question_id": "Q-1", "title": "Q1", "benchmark_ids": ["bm-1"]})), Some("duane")).unwrap();
    s.submit_theory_as(req(json!({"theory_id": "TH-1", "name": "T1", "question_id": "Q-1"})), Some("q4")).await.unwrap();

    for (idx, legacy_repo) in [
        "legacy:8929/oldorg/research",
        "http://legacy:8929/oldorg/research",
        "legacy/oldorg/research",
        "git@legacy:oldorg/research.git",
    ]
    .into_iter()
    .enumerate()
    {
        let run_id = format!("r-alias-{idx}");
        let r = s
            .submit_run_as(
                req(json!({
                    "run_id": run_id,
                    "benchmark_id": "bm-1",
                    "question_id": "Q-1",
                    "arm": "TH-1",
                    "theory_id": "TH-1",
                    "outcomes": outcomes(),
                    "code_ref": {"repo": legacy_repo, "commit": "abc1234", "path": "theories/TH-1"},
                })),
                Some("q4"),
            )
            .await
            .unwrap();
        assert_eq!(r["ok"], true, "{legacy_repo}: {r}");
        let stored = s.get_run(&run_id).unwrap();
        assert_eq!(stored["code_ref"]["repo"], "https://git.example.com/theorycraft/research", "{legacy_repo}");
        assert_eq!(
            stored["code_ref"]["url"],
            "https://git.example.com/theorycraft/research/src/commit/abc1234/theories/TH-1",
            "{legacy_repo}"
        );
    }
}

#[tokio::test]
async fn forgejo_admin_basic_auth_verifies_private_personal_fork_and_falls_back_to_token() {
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::routing::any;
    use base64::Engine as _;

    const ADMIN_USER: &str = "tc-admin";
    const ADMIN_PASS: &str = "s3cr3t-admin-pass-xyz";
    const BOT_TOKEN: &str = "bot-read-token-xyz";
    let expected_basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{ADMIN_USER}:{ADMIN_PASS}"))
    );
    let expected_bot = format!("token {BOT_TOKEN}");

    let seen: Arc<Mutex<Vec<(Option<String>, String)>>> = Arc::default();
    let log = seen.clone();
    let expected_basic_srv = expected_basic.clone();
    let expected_bot_srv = expected_bot.clone();
    let app = axum::Router::new().fallback(any(move |req: Request| {
        let log = log.clone();
        let expected_basic = expected_basic_srv.clone();
        let expected_bot = expected_bot_srv.clone();
        async move {
            let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
            let path = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
            log.lock().unwrap().push((auth.clone(), path.clone()));
            let is_admin = auth.as_deref() == Some(expected_basic.as_str());
            let is_bot = auth.as_deref() == Some(expected_bot.as_str());
            match path.as_str() {
                p if p.contains("broken/private-fork") => (StatusCode::INTERNAL_SERVER_ERROR, ""),
                // Private personal fork: ONLY admin Basic Auth sees it; unauthenticated & bot token get 404.
                "/api/v1/repos/alice/research-archive"
                | "/api/v1/repos/alice/research-archive/git/commits/a1b2c3d4"
                | "/api/v1/repos/alice/research-archive/contents/benchmarks/foo?ref=a1b2c3d4" => {
                    if is_admin {
                        (StatusCode::OK, r#"{"content":"PRIVATE_SECRET_CONTENT_MUST_NOT_BE_STORED"}"#)
                    } else {
                        (StatusCode::NOT_FOUND, "")
                    }
                }
                // Shared org repo: accessible to both admin Basic Auth and bot token.
                "/api/v1/repos/theorycraft/research"
                | "/api/v1/repos/theorycraft/research/git/commits/abc1234"
                | "/api/v1/repos/theorycraft/research/contents/benchmarks/bar?ref=abc1234" => {
                    if is_admin || is_bot {
                        (StatusCode::OK, "{}")
                    } else {
                        (StatusCode::NOT_FOUND, "")
                    }
                }
                _ => (StatusCode::NOT_FOUND, ""),
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let url = format!("http://{addr}");

    // 1. Unauthenticated and bot-token clients get 404 on Alice's private personal fork.
    let anon = Forgejo::new(&url, "Forgejo test", None).unwrap();
    assert!(!anon.exists("alice/research-archive", Some("a1b2c3d4")).await.unwrap());
    assert!(!anon.path_exists("alice/research-archive", "a1b2c3d4", "benchmarks/foo").await.unwrap());

    let bot = Forgejo::new(&url, "Forgejo test", Some(BOT_TOKEN.into())).unwrap();
    assert!(!bot.exists("alice/research-archive", Some("a1b2c3d4")).await.unwrap());
    assert!(!bot.path_exists("alice/research-archive", "a1b2c3d4", "benchmarks/foo").await.unwrap());

    // 2. CodeHostConfig::build() prefers THEORYCRAFT_FORGEJO_ADMIN_USER + THEORYCRAFT_FORGEJO_ADMIN_PASSWORD
    //    (HTTP Basic Auth) when both are set, even when THEORYCRAFT_FORGEJO_TOKEN is set to the bot token.
    struct EnvRestore(Vec<(&'static str, Option<String>)>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }
    let _restore = EnvRestore(vec![
        ("THEORYCRAFT_FORGEJO_ADMIN_USER", std::env::var("THEORYCRAFT_FORGEJO_ADMIN_USER").ok()),
        ("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD", std::env::var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD").ok()),
        ("THEORYCRAFT_FORGEJO_TOKEN", std::env::var("THEORYCRAFT_FORGEJO_TOKEN").ok()),
    ]);

    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_USER", ADMIN_USER);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD", ADMIN_PASS);
        std::env::set_var("THEORYCRAFT_FORGEJO_TOKEN", BOT_TOKEN);
    }

    let cfg: CodeHostConfig = serde_json::from_value(json!({
        "kind": "forgejo",
        "url": url,
        "token_env": "THEORYCRAFT_FORGEJO_TOKEN"
    }))
    .unwrap();
    let named_admin = cfg.build().unwrap().unwrap();
    assert!(named_admin.host.exists("alice/research-archive", Some("a1b2c3d4")).await.unwrap());
    assert!(named_admin.host.path_exists("alice/research-archive", "a1b2c3d4", "benchmarks/foo").await.unwrap());
    assert!(!named_admin.host.path_exists("alice/research-archive", "a1b2c3d4", "benchmarks/missing").await.unwrap());

    // Errors never leak admin credentials.
    let err_msg = named_admin.host.exists("broken/private-fork", Some("a1b2c3d4")).await.unwrap_err().to_string();
    assert!(err_msg.contains("answered HTTP 500"), "{err_msg}");
    assert!(!err_msg.contains(ADMIN_PASS), "admin password leaked in error: {err_msg}");
    assert!(!err_msg.contains(ADMIN_USER), "admin user leaked in error: {err_msg}");

    // End-to-end submit_run with Alice's private fork succeeds and never persists file content.
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(Stub::new(&[("acme/bench", &["seed"])]))
        .with_named_code_host(named_admin);
    s.create_benchmark_as(
        req(json!({
            "benchmark_id": "bm-priv",
            "type": "spec_fidelity",
            "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "official_scorer_unit": "bits",
            "github_repo": "acme/bench"
        })),
        Some("duane"),
    )
    .await
    .unwrap();
    s.create_question_as(req(json!({"question_id": "Q-PRIV", "title": "Q", "benchmark_ids": ["bm-priv"]})), Some("duane")).unwrap();
    s.submit_theory_as(req(json!({"theory_id": "TH-PRIV", "name": "T", "question_id": "Q-PRIV"})), Some("alice")).await.unwrap();
    let res = s
        .submit_run_as(
            req(json!({
                "run_id": "r-priv-fork",
                "benchmark_id": "bm-priv",
                "question_id": "Q-PRIV",
                "arm": "TH-PRIV",
                "theory_id": "TH-PRIV",
                "outcomes": outcomes(),
                "code_ref": {
                    "repo": format!("{url}/alice/research-archive"),
                    "commit": "a1b2c3d4",
                    "path": "benchmarks/foo"
                }
            })),
            Some("alice"),
        )
        .await
        .unwrap();
    assert_eq!(res["ok"], true, "{res}");
    let stored = s.get_run("r-priv-fork").unwrap();
    assert!(!stored.to_string().contains("PRIVATE_SECRET_CONTENT_MUST_NOT_BE_STORED"));
    assert_eq!(stored["code_ref"]["url"], format!("{url}/alice/research-archive/src/commit/a1b2c3d4/benchmarks/foo"));

    // 3. When admin Basic Auth env vars are unset, falls back to THEORYCRAFT_FORGEJO_TOKEN.
    unsafe {
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }
    let named_fallback = cfg.build().unwrap().unwrap();
    assert!(named_fallback.host.exists("theorycraft/research", Some("abc1234")).await.unwrap());
    assert!(named_fallback.host.path_exists("theorycraft/research", "abc1234", "benchmarks/bar").await.unwrap());
    assert!(!named_fallback.host.exists("alice/research-archive", Some("a1b2c3d4")).await.unwrap());

    // Confirm mock observed both Basic Auth (for private fork) and token fallback (for shared repo).
    let calls = seen.lock().unwrap();
    assert!(
        calls.iter().any(|(a, p)| a.as_deref() == Some(expected_basic.as_str())
            && p == "/api/v1/repos/alice/research-archive/git/commits/a1b2c3d4"),
        "expected admin Basic Auth commit check on private fork: {calls:?}"
    );
    assert!(
        calls.iter().any(|(a, p)| a.as_deref() == Some(expected_basic.as_str())
            && p == "/api/v1/repos/alice/research-archive/contents/benchmarks/foo?ref=a1b2c3d4"),
        "expected admin Basic Auth path check on private fork: {calls:?}"
    );
    assert!(
        calls.iter().any(|(a, p)| a.as_deref() == Some(expected_bot.as_str())
            && p == "/api/v1/repos/theorycraft/research/git/commits/abc1234"),
        "expected token fallback check on org repo: {calls:?}"
    );
}

/// The text of a scorer plugin is read from each kind of host at its commit; a file that is not there is None.
#[tokio::test]
async fn every_kind_of_host_reads_a_file_at_a_commit() {
    use axum::http::{StatusCode, Uri};
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let asked = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        asked.lock().unwrap().push(uri.path_and_query().unwrap().as_str().to_string());
        async move { if uri.path().contains("nope") { (StatusCode::NOT_FOUND, "") } else { (StatusCode::OK, "id: 'mine'") } }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let hosts: [Arc<dyn CodeHost>; 3] = [
        Arc::new(GitHub::new(&url, None).unwrap()),
        Arc::new(GitLab::new(&url, "GitLab test", None).unwrap()),
        Arc::new(Forgejo::new(&url, "Forgejo test", None).unwrap()),
    ];
    for h in &hosts {
        assert_eq!(h.read_file("kim/lab", "abc1234", "scorers/mine.mjs").await.unwrap().as_deref(), Some("id: 'mine'"));
        assert_eq!(h.read_file("kim/lab", "abc1234", "nope.mjs").await.unwrap(), None);
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        [&seen[0], &seen[2], &seen[4]],
        [
            "/repos/kim/lab/contents/scorers/mine.mjs?ref=abc1234",
            "/api/v4/projects/kim%2Flab/repository/files/scorers%2Fmine.mjs/raw?ref=abc1234",
            "/api/v1/repos/kim/lab/raw/scorers/mine.mjs?ref=abc1234",
        ]
    );
}
