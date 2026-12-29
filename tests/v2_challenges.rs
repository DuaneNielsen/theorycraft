//! Challenges to a benchmark, over the wire: anyone signed in raises one, the owner answers it once, the person who raised it
//! can withdraw it, and a new version names the ones it fixes. None of it changes a score, a ranking or a status.
//! emcp-testkit needs one process per test: `cargo nextest run --test v2_challenges` (and `--profile pg`).
use std::path::PathBuf;
use std::time::Duration;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/code_mock.rs"]
mod code_mock;
use issuer::{Issuer, RESOURCE};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct World {
    s: TestServer,
    issuer: Issuer,
}

impl World {
    /// Rae owns bm (items a and b on its list, and runs that also answered c), other, and the question Q1 on bm; TH-1 has
    /// runs on it.
    async fn start() -> Self {
        backend::select_testkit_backend();
        let (issuer, code) = (Issuer::start().await, code_mock::CodeMock::start().await);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let yaml = format!(
            "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", {}}}\n\
             auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
            root.join("scorers").display(),
            root.join("ui").display(),
            code.app_yaml(),
            issuer.url
        );
        let w = Self { s: TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await, issuer };
        for id in ["bm", "other"] {
            w.applied("rae", "POST", "/api/v1/benchmarks", json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
                "items": [{"item_id": "a", "split": "visible"}, {"item_id": "b", "split": "hidden"}]})).await;
        }
        w.applied("rae", "POST", "/api/v1/questions", json!({"question_id": "Q1", "title": "Does it help?", "question": "Does it help?", "benchmark_ids": ["bm"],
            "baseline": {"arm": "CONTROL", "model": "m-1"}})).await;
        w.applied("rae", "POST", "/api/v1/theories/submit", json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})).await;
        for (id, arm, right) in [("c1", "CONTROL", false), ("c2", "CONTROL", false), ("c3", "CONTROL", false), ("t1", "TH-1", true), ("t2", "TH-1", true), ("t3", "TH-1", true)] {
            let status = if right { "passed" } else { "failed" };
            let outcomes: Vec<Value> = ["a", "b", "c"].iter().map(|i| json!({"item_id": i, "split": "hidden", "status": status})).collect();
            w.applied("rae", "POST", "/api/v1/runs", json!({"run_id": id, "benchmark_id": "bm", "arm": arm, "theory_id": (arm != "CONTROL").then_some(arm), "model": "m-1",
                "status": "ok", "tags": {"question": "Q1"}, "code_ref": {"repo": "alice/theory-code", "commit": SHA}, "outcomes": outcomes})).await;
        }
        w
    }

    /// A REST call as `who` (nobody: signed out).
    async fn rest(&self, who: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = (method != "GET").then_some(body);
        if who.is_empty() {
            return self.s.rest().call(method, path, body.as_ref(), &[]).await;
        }
        let auth = format!("Bearer {}", self.issuer.token_with(who, json!({"name": format!("{who} Person")})));
        self.s.rest().call(method, path, body.as_ref(), &[("authorization", auth.as_str())]).await
    }

    async fn applied(&self, who: &str, method: &str, path: &str, body: Value) -> Value {
        let (st, out) = self.rest(who, method, path, body).await;
        assert!((st == 200 || st == 201) && out["ok"] != json!(false), "{method} {path}: {st} {out}");
        out
    }

    async fn get(&self, path: &str) -> Value {
        let (st, out) = self.rest("", "GET", path, Value::Null).await;
        assert_eq!(st, 200, "{path}: {out}");
        out
    }

    /// An MCP tool call as `who`.
    async fn tool(&self, who: &str, name: &str, args: Value) -> Value {
        let auth = format!("Bearer {}", self.issuer.token_with(who, json!({"name": format!("{who} Person")})));
        let m = self.s.mcp_with_headers(&[("authorization", auth.as_str())]).await;
        m.call(name, args, Default::default()).await["structuredContent"].clone()
    }

    /// Raises a challenge about the whole of `benchmark` and answers its id.
    async fn raise(&self, who: &str, benchmark: &str, title: &str) -> String {
        let path = format!("/api/v1/benchmarks/{benchmark}/challenges");
        let (st, out) = self.rest(who, "POST", &path, json!({"about": "benchmark", "title": title, "text": "How I know."})).await;
        assert_eq!((st, &out["ok"], &out["applied"]), (201, &json!(true), &json!(true)), "{out}");
        out["challenge"]["challenge_id"].as_str().unwrap().to_string()
    }

    /// Everything the ledger says about standing that a challenge must leave alone.
    async fn standing(&self) -> Value {
        let (b, q, t) = (self.get("/api/v1/benchmarks/bm").await, self.get("/api/v1/questions/Q1").await, self.get("/api/v1/theories/TH-1").await);
        json!({"status": b["status"], "rev": b["benchmark_rev"], "theories": b["theories"], "answer": q["answer"], "standings": q["theories"],
            "delta": t["results"][0]["delta_signed"], "verdict": t["results"][0]["verdict"]})
    }
}

fn refused<'a>(r: &'a (u16, Value), code: &str) -> &'a Value {
    assert_eq!((r.0, &r.1["ok"], &r.1["applied"], &r.1["code"]), (200, &json!(false), &json!(false), &json!(code)), "{}", r.1);
    assert!(r.1["reason"].as_str().is_some_and(|x| !x.is_empty()), "{}", r.1);
    &r.1["details"]
}

fn ids(list: &Value) -> Vec<&str> {
    list["challenges"].as_array().unwrap_or_else(|| panic!("{list}")).iter().map(|c| c["challenge_id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn anyone_signed_in_raises_a_challenge_and_everyone_reads_it() {
    let w = World::start().await;
    let item = json!({"about": "item", "item_id": "a", "title": "Wrong key", "text": "The key is wrong.", "evidence_url": "https://example.org/proof"});
    assert_eq!(w.rest("", "POST", "/api/v1/benchmarks/bm/challenges", item.clone()).await.0, 401);
    let (st, out) = w.rest("kim", "POST", "/api/v1/benchmarks/bm/challenges", item).await;
    assert_eq!((st, &out["ok"], &out["applied"]), (201, &json!(true), &json!(true)), "{out}");
    let c = &out["challenge"];
    let mut plain = c.clone();
    assert!(plain["raised_at"].as_str().unwrap().ends_with('Z'), "{c}");
    plain["raised_at"] = json!("then");
    assert_eq!(plain, json!({"challenge_id": "CH-1", "benchmark_id": "bm", "benchmark_rev": "v1", "about": "item", "item_id": "a", "title": "Wrong key",
        "text": "The key is wrong.", "evidence_url": "https://example.org/proof", "status": "open", "raised_by": "kim", "raised_by_name": "kim Person",
        "raised_at": "then", "answer": null, "answered_by_name": null, "answered_at": null, "fixed_in_rev": null}));

    // the owner may challenge their own; the tool answers like the route
    let own = w.tool("rae", "challenge_benchmark", json!({"benchmark_id": "bm", "about": "grader", "item_id": "a", "title": "Slow", "text": "It times out."})).await;
    assert_eq!((&own["challenge"]["challenge_id"], &own["challenge"]["item_id"]), (&json!("CH-2"), &Value::Null), "an item is kept only with about item: {own}");

    let b = w.get("/api/v1/benchmarks/bm").await;
    assert_eq!((&b["open_challenges"], ids(&b)), (&json!(2), vec!["CH-2", "CH-1"]), "newest first");
    assert_eq!(b["challenges"][1], *c);
    let list = w.get("/api/v1/benchmarks").await;
    let open: Vec<(&str, i64)> = list["benchmarks"].as_array().unwrap().iter().map(|b| (b["benchmark_id"].as_str().unwrap(), b["open_challenges"].as_i64().unwrap())).collect();
    assert_eq!(open, [("bm", 2), ("other", 0)]);
    let list = w.tool("kim", "list_benchmarks", json!({})).await;
    assert_eq!(list["benchmarks"][0]["open_challenges"], 2, "{list}");
    let other = w.get("/api/v1/benchmarks/other").await;
    assert_eq!((&other["open_challenges"], &other["challenges"]), (&json!(0), &json!([])));
}

#[tokio::test]
async fn a_challenge_that_cannot_be_right_is_refused_and_nothing_is_stored() {
    let w = World::start().await;
    let post = async |benchmark: &str, body: Value| w.rest("kim", "POST", &format!("/api/v1/benchmarks/{benchmark}/challenges"), body).await;
    let good = json!({"about": "item", "item_id": "a", "title": "T", "text": "X"});
    let with = |key: &str, v: Value| {
        let mut b = good.clone();
        b[key] = v;
        b
    };
    assert_eq!(refused(&post("nope", good.clone()).await, "unknown_benchmark")["benchmark_id"], "nope");
    for (key, field) in [("title", "title"), ("text", "text"), ("item_id", "item_id")] {
        assert_eq!(refused(&post("bm", with(key, json!("  "))).await, "FIELD_REQUIRED")["field"], field);
    }
    assert_eq!(*refused(&post("bm", with("item_id", json!("zz"))).await, "item_unknown"), json!({"benchmark_id": "bm", "benchmark_rev": "v1", "item_id": "zz"}));
    assert_eq!(refused(&post("bm", with("benchmark_rev", json!("v9"))).await, "REFUSED")["field"], "benchmark_rev");
    for url in ["javascript:alert(1)", "ftp://x", "https://"] {
        assert_eq!(refused(&post("bm", with("evidence_url", json!(url))).await, "REFUSED")["field"], "evidence_url", "{url}");
    }
    let (st, _) = post("bm", with("about", json!("weather"))).await;
    assert!((400..500).contains(&st), "about is one of three: {st}");
    assert_eq!(w.get("/api/v1/challenges").await, json!({"challenges": [], "total": 0, "next": null}));
    // an item only a run has answered is known too
    assert_eq!(post("bm", with("item_id", json!("c"))).await.0, 201);
}

#[tokio::test]
async fn only_the_owner_answers_and_only_once() {
    let w = World::start().await;
    let (first, second) = (w.raise("kim", "bm", "One").await, w.raise("kim", "bm", "Two").await);
    let answer = |id: &str| format!("/api/v1/challenges/{id}/answer");
    let yes = json!({"accepted": true, "answer": "You are right."});
    assert_eq!(w.rest("", "POST", &answer(&first), yes.clone()).await.0, 401);
    for who in ["kim", "ana"] {
        let no = w.rest(who, "POST", &answer(&first), yes.clone()).await;
        assert_eq!(*refused(&no, "not_owner"), json!({"benchmark_id": "bm", "owner": "rae", "caller": who}));
    }
    assert_eq!(refused(&w.rest("rae", "POST", &answer("CH-99"), yes.clone()).await, "unknown_challenge")["challenge_id"], "CH-99");
    assert_eq!(refused(&w.rest("rae", "POST", &answer(&first), json!({"accepted": false, "answer": " "})).await, "FIELD_REQUIRED")["field"], "answer");

    let (st, out) = w.rest("rae", "POST", &answer(&first), yes.clone()).await;
    let c = &out["challenge"];
    assert_eq!((st, &out["ok"], &out["applied"]), (200, &json!(true), &json!(true)), "{out}");
    assert_eq!((&c["status"], &c["answer"], &c["answered_by_name"]), (&json!("accepted"), &json!("You are right."), &json!("rae Person")), "{c}");
    assert!(c["answered_at"].as_str().is_some_and(|t| t.ends_with('Z')), "{c}");
    assert!(c.get("answered_by").is_none(), "{c}");
    let again = w.rest("rae", "POST", &answer(&first), json!({"accepted": false, "answer": "No."})).await;
    assert_eq!(*refused(&again, "challenge_closed"), json!({"challenge_id": first, "status": "accepted"}));
    let no = w.tool("rae", "answer_challenge", json!({"challenge_id": second, "accepted": false, "answer": "As the spec says."})).await;
    assert_eq!((&no["challenge"]["status"], &no["challenge"]["answer"]), (&json!("not_accepted"), &json!("As the spec says.")), "{no}");
    let b = w.get("/api/v1/benchmarks/bm").await;
    assert_eq!((&b["open_challenges"], b["challenges"].as_array().unwrap().len()), (&json!(0), 2), "answered ones stay: {b}");
}

#[tokio::test]
async fn the_person_who_raised_it_withdraws_it_and_it_stays() {
    let w = World::start().await;
    let id = w.raise("kim", "bm", "One").await;
    let path = format!("/api/v1/challenges/{id}/withdraw");
    assert_eq!(w.rest("", "POST", &path, json!({})).await.0, 401);
    let no = w.rest("rae", "POST", &path, json!({})).await;
    assert_eq!(*refused(&no, "not_challenger"), json!({"challenge_id": id, "raised_by": "kim", "caller": "rae"}), "not even the owner");
    refused(&w.rest("kim", "POST", "/api/v1/challenges/CH-99/withdraw", json!({})).await, "unknown_challenge");
    let (st, out) = w.rest("kim", "POST", &path, json!({})).await;
    assert_eq!((st, &out["applied"], &out["challenge"]["status"], &out["challenge"]["answer"]), (200, &json!(true), &json!("withdrawn"), &Value::Null), "{out}");
    assert_eq!(refused(&w.rest("kim", "POST", &path, json!({})).await, "challenge_closed")["status"], "withdrawn");
    let late = w.rest("rae", "POST", &format!("/api/v1/challenges/{id}/answer"), json!({"accepted": true, "answer": "Yes"})).await;
    assert_eq!(refused(&late, "challenge_closed")["status"], "withdrawn");
    let b = w.get("/api/v1/benchmarks/bm").await;
    assert_eq!((&b["open_challenges"], &b["challenges"][0]["status"]), (&json!(0), &json!("withdrawn")));
}

#[tokio::test]
async fn the_list_is_filtered_and_paged_and_needs_me_is_the_owners() {
    let w = World::start().await;
    w.applied("ana", "POST", "/api/v1/benchmarks", json!({"benchmark_id": "anas", "type": "custom", "measurement_class": "binary_battery",
        "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits"})).await;
    for (b, title) in [("bm", "1"), ("anas", "2"), ("other", "3"), ("bm", "4")] {
        w.raise("kim", b, title).await;
    }
    w.applied("rae", "POST", "/api/v1/challenges/CH-1/answer", json!({"accepted": false, "answer": "No."})).await;
    assert_eq!(ids(&w.get("/api/v1/challenges").await), ["CH-4", "CH-3", "CH-2", "CH-1"]);
    assert_eq!(ids(&w.get("/api/v1/challenges?benchmark_id=bm").await), ["CH-4", "CH-1"]);
    assert_eq!(ids(&w.get("/api/v1/challenges?benchmark_id=bm&status=open").await), ["CH-4"]);
    assert_eq!(ids(&w.get("/api/v1/challenges?status=not_accepted").await), ["CH-1"]);
    let page = w.get("/api/v1/challenges?limit=2&offset=1").await;
    assert_eq!((ids(&page), &page["total"], &page["next"]), (vec!["CH-3", "CH-2"], &json!(4), &json!(3)));
    let nope = w.rest("", "GET", "/api/v1/challenges?benchmark_id=nope", Value::Null).await;
    assert_eq!(refused(&nope, "unknown_benchmark")["benchmark_id"], "nope");

    assert_eq!(w.rest("", "GET", "/api/v1/challenges?needs_me=true", Value::Null).await.0, 401);
    let (st, mine) = w.rest("rae", "GET", "/api/v1/challenges?needs_me=true", Value::Null).await;
    assert_eq!((st, ids(&mine), &mine["total"]), (200, vec!["CH-4", "CH-3"], &json!(2)));
    let tool = w.tool("ana", "list_challenges", json!({"needs_me": true})).await;
    assert_eq!(ids(&tool), ["CH-2"]);
    assert_eq!(ids(&w.tool("kim", "list_challenges", json!({"needs_me": true})).await), Vec::<&str>::new(), "what kim raised waits for others");

    // the tool answers ten at a time
    for n in 0..8 {
        w.raise("kim", "other", &format!("more {n}")).await;
    }
    let tool = w.tool("kim", "list_challenges", json!({})).await;
    assert_eq!((ids(&tool).len(), &tool["total"], &tool["next"]), (10, &json!(12), &json!(10)));
}

#[tokio::test]
async fn a_new_version_names_the_challenges_it_fixes_and_credits_the_people() {
    let w = World::start().await;
    for (who, b) in [("kim", "bm"), ("ana", "bm"), ("kim", "other")] {
        w.raise(who, b, "Broken").await;
    }
    w.applied("rae", "POST", "/api/v1/challenges/CH-1/answer", json!({"accepted": true, "answer": "Yes."})).await;
    let version = async |v: &str, fixes: Value| w.rest("rae", "POST", "/api/v1/benchmarks/bm/versions", json!({"version": v, "reason": "Fixed", "fixes_challenges": fixes})).await;
    for wrong in ["CH-3", "CH-99"] {
        let no = version("v2", json!(["CH-1", wrong])).await;
        assert_eq!(*refused(&no, "unknown_challenge"), json!({"challenge_id": wrong, "benchmark_id": "bm"}));
    }
    let b = w.get("/api/v1/benchmarks/bm").await;
    assert_eq!((&b["benchmark_rev"], &b["challenges"][1]["fixed_in_rev"]), (&json!("v1"), &Value::Null), "a refusal publishes nothing");
    let (st, _) = w.rest("kim", "POST", "/api/v1/benchmarks/bm/versions", json!({"version": "v2", "fixes_challenges": ["CH-1"]})).await;
    assert_eq!(st, 200, "the owner's alone");

    let (st, out) = version("v2", json!(["CH-1", "CH-2", "CH-1"])).await;
    assert_eq!((st, &out["current_version"]), (201, &json!("v2")), "{out}");
    assert_eq!(out["fixes_challenges"], json!([
        {"challenge_id": "CH-1", "title": "Broken", "raised_by": "kim", "raised_by_name": "kim Person"},
        {"challenge_id": "CH-2", "title": "Broken", "raised_by": "ana", "raised_by_name": "ana Person"}]));
    let b = w.get("/api/v1/benchmarks/bm").await;
    let seen: Vec<_> = b["challenges"].as_array().unwrap().iter().map(|c| (c["status"].as_str().unwrap(), c["fixed_in_rev"].as_str().unwrap(), c["benchmark_rev"].as_str().unwrap())).collect();
    assert_eq!(seen, [("open", "v2", "v1"), ("accepted", "v2", "v1")], "an unanswered one still waits for its answer");
    let twice = version("v3", json!(["CH-1"])).await;
    assert_eq!(*refused(&twice, "challenge_closed"), json!({"challenge_id": "CH-1", "fixed_in_rev": "v2"}));
    // naming none is as before
    let (st, plain) = w.rest("rae", "POST", "/api/v1/benchmarks/bm/versions", json!({"version": "v3"})).await;
    assert_eq!((st, plain.get("fixes_challenges")), (201, None), "{plain}");
    let next = w.rest("kim", "POST", "/api/v1/benchmarks/bm/challenges", json!({"about": "benchmark", "title": "T", "text": "X"})).await.1;
    assert_eq!(next["challenge"]["benchmark_rev"], "v3", "the current version by default");
    let old = w.rest("kim", "POST", "/api/v1/benchmarks/bm/challenges", json!({"about": "item", "item_id": "c", "benchmark_rev": "v1", "title": "T", "text": "X"})).await.1;
    assert_eq!(old["challenge"]["benchmark_rev"], "v1", "{old}");
}

#[tokio::test]
async fn open_challenges_show_beside_the_results_and_change_none_of_them() {
    let w = World::start().await;
    let before = w.standing().await;
    assert_eq!(before["standings"].as_array().unwrap().len(), 1, "{before}");
    w.raise("kim", "bm", "One").await;
    w.raise("kim", "bm", "Two").await;
    let q = w.get("/api/v1/questions/Q1").await;
    assert_eq!((&q["baselines"][0]["benchmark_id"], &q["baselines"][0]["open_challenges"]), (&json!("bm"), &json!(2)), "{q}");
    let t = w.get("/api/v1/theories/TH-1").await;
    let shown: Vec<_> = t["results"].as_array().unwrap().iter().map(|r| (r["benchmark_id"].as_str().unwrap(), r["open_challenges"].as_i64().unwrap())).collect();
    assert!(shown.contains(&("bm", 2)), "{t}");
    let answer = w.get("/api/v1/questions/Q1/answer").await;
    assert_eq!(answer["answers"][0]["benchmarks"][0]["open_challenges"], 2, "{answer}");
    assert_eq!(w.standing().await, before);
    w.applied("rae", "POST", "/api/v1/challenges/CH-1/answer", json!({"accepted": true, "answer": "Yes."})).await;
    w.applied("kim", "POST", "/api/v1/challenges/CH-2/withdraw", json!({})).await;
    assert_eq!(w.standing().await, before, "whatever the answer");
    assert_eq!(w.get("/api/v1/questions/Q1").await["baselines"][0]["open_challenges"], 0);
}

#[tokio::test]
async fn raising_and_answering_are_live_events() {
    let w = World::start().await;
    let hear = async |event: &str| {
        let url = format!("{}/api/v1/events?benchmark_id=bm&event={event}&limit=1", w.s.base_url);
        reqwest::get(url).await.unwrap()
    };
    let read = async |r: reqwest::Response| -> Value {
        let text = tokio::time::timeout(Duration::from_secs(10), r.text()).await.expect("the event came").unwrap();
        serde_json::from_str(text.lines().find_map(|l| l.strip_prefix("data:")).unwrap_or_else(|| panic!("{text}")).trim()).unwrap()
    };
    let raised = hear("benchmark.challenge_raised").await;
    w.raise("ana", "other", "Not this one").await;
    let id = w.raise("kim", "bm", "Wrong key").await;
    let e = read(raised).await;
    assert_eq!((&e["benchmark_id"], &e["benchmark_owner"], &e["challenge_id"], &e["title"], &e["status"], &e["raised_by"]),
        (&json!("bm"), &json!("rae"), &json!(id), &json!("Wrong key"), &json!("open"), &json!("kim")), "{e}");
    let answered = hear("benchmark.challenge_answered").await;
    w.applied("rae", "POST", &format!("/api/v1/challenges/{id}/answer"), json!({"accepted": false, "answer": "No."})).await;
    let e = read(answered).await;
    assert_eq!((&e["challenge_id"], &e["status"], &e["raised_by"]), (&json!(id), &json!("not_accepted"), &json!("kim")), "{e}");
}
