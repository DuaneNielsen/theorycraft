//! Every signed-in run cites its code (docs/submitting-runs.md): record_run (the runner path, a runner token included)
//! and submit_run both require code_ref {repo, commit} and check it with one helper; a repo on a host that is neither
//! GitHub nor configured is refused (code_host_unsupported); app.run_code_hosts narrows a run's hosts
//! (code_host_not_allowed); every code refusal carries details.how_to. Auth off is unchanged. Stub code hosts (never
//! GitHub or a real GitLab): `cargo test --test run_code_required` (and the nextest pg profile).
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use emcp_ledger::github::{CodeHost, CodeHostKind, NamedCodeHost};
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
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
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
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

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// duane owns frontier-spec-ab (code acme/bench on GitHub) and Q-SPEC; kim submits TH-201. GitHub has kim/th-201 at SHA
/// and acme/bench; a self-hosted GitLab (configured as "forge:8929", also "forge") has jdoe/research at abc1234.
/// `run_hosts` is app.run_code_hosts.
async fn world(run_hosts: Option<Vec<&str>>) -> (LedgerService, Arc<Stub>, Arc<Stub>) {
    let github = Stub::new(&[("acme/bench", &["seed"]), ("kim/th-201", &[SHA]), ("acme/bench-frontier-spec-ab", &[SHA])]);
    let gitlab = Stub::new(&[("jdoe/research", &["abc1234"])]);
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(github.clone())
        .with_named_code_host(NamedCodeHost {
            label: "GitLab forge:8929".into(),
            kind: CodeHostKind::GitLab,
            aliases: vec!["forge:8929".into(), "forge".into()],
            web: "http://forge:8929".into(),
            repo_aliases: vec![],
            host: gitlab.clone(),
        })
        .with_run_code_hosts(run_hosts.map(|v| v.into_iter().map(String::from).collect()));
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
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-201", "name": "Kim's", "question_id": "Q-SPEC"})), Some("kim")).await.unwrap();
    assert_eq!(r["submitted_by"], "kim", "{r}");
    github.asked.lock().unwrap().clear();
    (s, github, gitlab)
}

/// A runner's record_run body (status running, no outcomes yet), with `code_ref` when given.
fn record(id: &str, code_ref: Option<Value>) -> Value {
    let mut b = json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "arm": "TH-201", "theory_id": "TH-201",
        "model": "gemini-x", "status": "running", "tags": {"question": "Q-SPEC"}, "outcomes": []});
    if let Some(c) = code_ref {
        b["code_ref"] = c;
    }
    b
}

fn submit(id: &str, code_ref: Value) -> Value {
    json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "theory_id": "TH-201", "model": "gemini-x", "code_ref": code_ref,
        "outcomes": [{"item_id": "a", "split": "visible", "status": "passed"}]})
}

/// The how-to every code refusal carries: what to send, in the reason and as data, pointing at the skill and the doc.
fn assert_how_to(r: &Value) {
    let reason = r["reason"].as_str().unwrap_or_default();
    let h = &r["details"]["how_to"];
    let msg = h["message"].as_str().unwrap_or_else(|| panic!("no how_to: {r}"));
    assert!(reason.ends_with(msg), "the reason ends with the how-to: {r}");
    for needle in ["code_ref {\"repo\": \"<owner>/<repo>\", \"commit\": \"<sha>\", \"path\": \"theories/TH-201\"}", "get_skill(\"submitting-runs\")",
        "docs/submitting-runs.md", "one monorepo with a path per theory, benchmark or scorer, or a repo of its own"] {
        assert!(msg.contains(needle), "how-to lacks {needle}: {msg}");
    }
    assert!(msg.starts_with("Push your experiment code and cite the commit: "), "{msg}");
    assert_eq!((h["skill"].as_str(), h["docs"].as_str()), (Some("submitting-runs"), Some("docs/submitting-runs.md")), "{r}");
    assert_eq!(h["example"]["code_ref"], json!({"repo": "<owner>/<repo>", "commit": "<full 40-char commit sha>", "path": "theories/TH-201"}), "{r}");
    assert_eq!((h["example"]["benchmark_id"].as_str(), h["example"]["theory_id"].as_str()), (Some("frontier-spec-ab"), Some("TH-201")), "{r}");
}

#[tokio::test]
async fn a_signed_in_record_run_without_code_ref_is_refused_and_not_recorded() {
    let (s, github, _) = world(None).await;
    for (id, bad) in [("r-1", None), ("r-2", Some(json!({"repo": "kim/th-201"}))), ("r-3", Some(json!({"commit": SHA}))),
        ("r-4", Some(json!({"repo": " ", "commit": " "})))] {
        let r = s.record_run_as(req(record(id, bad)), Some("kim")).await.unwrap();
        assert_eq!((code(&r), r["details"]["field"].as_str()), ("FIELD_REQUIRED", Some("code_ref")), "{r}");
        assert!(r["reason"].as_str().unwrap().starts_with("code_ref {repo, commit} is required: it is what the benchmark owner inspects"), "{r}");
        assert_how_to(&r);
        assert!(s.db.get_run(id).unwrap().is_none(), "{id} not recorded");
    }
    assert_eq!(github.asked(), 0, "nothing to check");
}

#[tokio::test]
async fn a_signed_in_record_run_with_its_code_is_recorded_with_its_submitter_and_code() {
    let (s, github, _) = world(None).await;
    let r = s.record_run_as(req(record("r-ok", Some(json!({"repo": "kim/th-201", "commit": SHA})))), Some("kim")).await.unwrap();
    assert_eq!((r["run_id"].as_str(), r["status"].as_str()), (Some("r-ok"), Some("running")), "{r}");
    assert_eq!(r["code_ref"], json!({"repo": "kim/th-201", "commit": SHA, "path": null, "url": format!("https://github.com/kim/th-201/tree/{SHA}")}), "{r}");
    assert_eq!(*github.asked.lock().unwrap(), vec![("kim/th-201".to_string(), Some(SHA.to_string()))]);
    let p = s.db.run_provenance("r-ok").unwrap().unwrap();
    assert_eq!((p.submitted_by.as_deref(), p.code_repo.as_deref(), p.code_commit.as_deref()), (Some("kim"), Some("kim/th-201"), Some(SHA)));
    // the rest of the runner path takes no code and keeps it
    let more: Vec<emcp_ledger::models::OutcomeRecord> = req(json!([{"item_id": "a", "split": "visible", "status": "passed"}]));
    s.append_run_outcomes("r-ok", &more).unwrap();
    s.complete_run("r-ok", req(json!({"status": "ok"}))).unwrap();
    let run = s.get_run("r-ok").unwrap();
    assert_eq!((run["status"].as_str(), run["code_ref"]["commit"].as_str()), (Some("ok"), Some(SHA)), "{run}");
    // a control run cites the benchmark's repo; code on the configured GitLab is checked there
    let mut ctrl = record("r-ctrl", Some(json!({"repo": "acme/bench-frontier-spec-ab", "commit": SHA})));
    ctrl["arm"] = json!("CONTROL");
    ctrl.as_object_mut().unwrap().remove("theory_id");
    assert_eq!(s.record_run_as(req(ctrl), Some("kim")).await.unwrap()["run_id"], "r-ctrl");
    let r = s.record_run_as(req(record("r-lab", Some(json!({"repo": "jdoe/research", "commit": "abc1234", "host": "forge"})))), Some("kim")).await.unwrap();
    assert_eq!(r["code_ref"]["repo"], "forge/jdoe/research", "{r}");
}

#[tokio::test]
async fn a_bad_commit_is_refused_on_record_run_and_submit_run_alike() {
    let (s, github, gitlab) = world(None).await;
    for (id, cr) in [("b-1", json!({"repo": "kim/th-201", "commit": "deadbee"})), ("b-2", json!({"repo": "kim/nope", "commit": SHA})),
        ("b-3", json!({"repo": "git@forge:jdoe/research", "commit": "deadbee"}))] {
        let r = s.record_run_as(req(record(id, Some(cr.clone()))), Some("kim")).await.unwrap();
        assert_eq!(code(&r), "code_not_found", "{r}");
        assert_how_to(&r);
        let r2 = s.submit_run_as(req(submit(id, cr)), Some("kim")).await.unwrap();
        assert_eq!((code(&r2), &r2["details"]), (code(&r), &r["details"]), "record_run and submit_run refuse alike: {r2}");
        assert!(s.db.get_run(id).unwrap().is_none());
    }
    // a commit that is not a ref name is refused without asking the host
    let before = (github.asked(), gitlab.asked());
    let r = s.record_run_as(req(record("b-4", Some(json!({"repo": "kim/th-201", "commit": "abc 123;rm"})))), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!((github.asked(), gitlab.asked()), before);
}

#[tokio::test]
async fn a_repo_on_an_unknown_host_is_refused_not_recorded_unchecked() {
    let (s, github, gitlab) = world(None).await;
    for (id, cr, host) in [
        ("u-1", json!({"repo": "https://gitlab.example/kim/th-201", "commit": SHA}), "gitlab.example"),
        ("u-2", json!({"repo": "kim/th-201", "commit": SHA, "host": "codeberg.org"}), "codeberg.org"),
        ("u-3", json!({"repo": "git@elsewhere:kim/th-201", "commit": SHA}), "elsewhere"),
    ] {
        for r in [
            s.record_run_as(req(record(id, Some(cr.clone()))), Some("kim")).await.unwrap(),
            s.submit_run_as(req(submit(id, cr.clone())), Some("kim")).await.unwrap(),
        ] {
            assert_eq!(code(&r), "code_host_unsupported", "{r}");
            assert_eq!((r["details"]["host"].as_str(), r["details"]["supported"].clone()), (Some(host), json!(["GitHub", "GitLab forge:8929"])), "{r}");
            assert!(r["reason"].as_str().unwrap().contains("which is neither GitHub nor a configured code host (supported: GitHub, GitLab forge:8929)"), "{r}");
            assert_how_to(&r);
        }
        assert!(s.db.get_run(id).unwrap().is_none());
    }
    // benchmarks and scorers too
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "elsewhere", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "github_repo": "https://gitlab.example/kim/bench"})),
            Some("kim"),
        )
        .await
        .unwrap();
    assert_eq!(code(&r), "code_host_unsupported", "{r}");
    assert_eq!(r["details"]["how_to"]["example"], json!({"code_ref": {"repo": "<owner>/<repo>", "commit": "<full 40-char commit sha>", "path": "benchmarks/elsewhere"}}), "{r}");
    assert!(s.db.get_benchmark("elsewhere").unwrap().is_none());
    assert_eq!((github.asked(), gitlab.asked()), (0, 0), "nothing is asked of an unknown host");
}

#[tokio::test]
async fn by_default_a_run_may_cite_github_or_a_configured_code_host() {
    let (s, _, gitlab) = world(None).await;
    assert_eq!(s.code_hosts_for(emcp_ledger::service::CodeUse::Run), ["GitHub", "GitLab forge:8929"]);
    let r = s.submit_run_as(req(submit("d-lab", json!({"repo": "git@forge:jdoe/research", "commit": "abc1234"}))), Some("kim")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(gitlab.asked(), 1);
}

#[tokio::test]
async fn run_code_hosts_github_only_refuses_a_run_on_the_gitlab() {
    let (s, github, gitlab) = world(Some(vec!["github"])).await;
    assert_eq!(s.code_hosts_for(emcp_ledger::service::CodeUse::Run), ["GitHub"]);
    for cr in [json!({"repo": "git@forge:jdoe/research", "commit": "abc1234"}), json!({"repo": "jdoe/research", "commit": "abc1234", "host": "forge"})] {
        for r in [
            s.record_run_as(req(record("g-lab", Some(cr.clone()))), Some("kim")).await.unwrap(),
            s.submit_run_as(req(submit("g-lab", cr.clone())), Some("kim")).await.unwrap(),
        ] {
            assert_eq!(code(&r), "code_host_not_allowed", "{r}");
            assert_eq!((r["details"]["host"].as_str(), r["details"]["allowed"].clone()), (Some("GitLab forge:8929"), json!(["GitHub"])), "{r}");
            assert!(r["reason"].as_str().unwrap().contains("(app.run_code_hosts)"), "{r}");
            assert!(r["details"]["how_to"]["message"].as_str().unwrap().contains("\"} (GitHub)."), "{r}");
            assert_how_to(&r);
        }
    }
    assert!(s.db.get_run("g-lab").unwrap().is_none());
    assert_eq!(gitlab.asked(), 0, "a host that is not allowed is not asked");
    // GitHub still works, for both writes
    let r = s.record_run_as(req(record("g-gh", Some(json!({"repo": "kim/th-201", "commit": SHA})))), Some("kim")).await.unwrap();
    assert_eq!(r["run_id"], "g-gh", "{r}");
    let r = s.submit_run_as(req(submit("g-gh2", json!({"repo": "kim/th-201", "commit": SHA}))), Some("kim")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(github.asked(), 2);
    // benchmarks are not narrowed: one whose code is on the GitLab is still created
    let r = s
        .create_benchmark_as(
            req(json!({"benchmark_id": "lab-bench", "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "github_repo": "http://forge:8929/jdoe/research"})),
            Some("kim"),
        )
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
}

#[tokio::test]
async fn run_code_hosts_may_name_a_configured_host_and_leave_out_github() {
    let (s, _, _) = world(Some(vec!["forge"])).await;
    let r = s.record_run_as(req(record("t-gh", Some(json!({"repo": "kim/th-201", "commit": SHA})))), Some("kim")).await.unwrap();
    assert_eq!((code(&r), r["details"]["allowed"].clone()), ("code_host_not_allowed", json!(["GitLab forge:8929"])), "{r}");
    assert!(r["details"]["how_to"]["message"].as_str().unwrap().contains("(GitLab forge:8929 by URL or code_ref.host)"), "{r}");
    let r = s.record_run_as(req(record("t-lab", Some(json!({"repo": "git@forge:jdoe/research", "commit": "abc1234"})))), Some("kim")).await.unwrap();
    assert_eq!(r["run_id"], "t-lab", "{r}");
}

#[tokio::test]
async fn auth_off_record_run_and_submit_run_are_unchanged() {
    let (s, github, gitlab) = world(Some(vec!["github"])).await;
    // nothing required, nothing checked
    let r = s.record_run_as(req(record("off-1", None)), None).await.unwrap();
    assert_eq!(r["run_id"], "off-1", "{r}");
    assert!(r.get("code_ref").is_none(), "{r}");
    let p = s.db.run_provenance("off-1").unwrap().unwrap();
    assert_eq!((p.submitted_by, p.code_repo), (None, None));
    // a given code_ref is recorded unchecked, whatever its host
    let r = s.record_run_as(req(record("off-2", Some(json!({"repo": "https://gitlab.example/kim/th-201", "commit": "deadbee"})))), None).await.unwrap();
    assert_eq!(r["code_ref"]["repo"], "https://gitlab.example/kim/th-201", "{r}");
    let r = s.submit_run_as(req(submit("off-3", json!({"repo": "git@elsewhere:x/y", "commit": "deadbee"}))), None).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(s.record_run(req(record("off-4", None))).unwrap()["run_id"], "off-4");
    assert_eq!((github.asked(), gitlab.asked()), (0, 0));
}

#[tokio::test]
async fn a_record_run_naming_its_theory_only_by_arm_gets_that_theorys_how_to() {
    let (s, _, _) = world(None).await;
    let mut b = record("arm-only", None);
    b.as_object_mut().unwrap().remove("theory_id");
    let r = s.record_run_as(req(b), Some("kim")).await.unwrap();
    assert_how_to(&r);
    // a control run's how-to names the benchmark's folder
    let mut c = record("ctrl", None);
    c["arm"] = json!("CONTROL");
    c.as_object_mut().unwrap().remove("theory_id");
    let r = s.record_run_as(req(c), Some("kim")).await.unwrap();
    assert_eq!(r["details"]["how_to"]["example"]["code_ref"]["path"], "benchmarks/frontier-spec-ab", "{r}");
    assert!(r["details"]["how_to"]["example"].get("theory_id").is_none(), "{r}");
}
