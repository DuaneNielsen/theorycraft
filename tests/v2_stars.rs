//! Stars on benchmarks and questions, over the wire: one per person, taken back at will, counted for everyone, and the lists
//! sorted by them when asked. None of it changes a score, a ranking or an answer.
//! emcp-testkit needs one process per test: `cargo nextest run --test v2_stars` (and `--profile pg`).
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

    /// Everything the ledger says about results that a star must leave alone.
    async fn standing(&self) -> Value {
        let (b, q, t) = (self.get("/api/v1/benchmarks/bm").await, self.get("/api/v1/questions/Q1").await, self.get("/api/v1/theories/TH-1").await);
        json!({"status": b["status"], "theories": b["theories"], "answer": q["answer"], "standings": q["theories"], "contributors": q["contributors"],
            "results": t["results"], "implied_status": t["implied_status"], "answers": self.get("/api/v1/questions/Q1/answer").await["answers"]})
    }
}

const BM: &str = "/api/v1/benchmarks/bm/star";
const Q1: &str = "/api/v1/questions/Q1/star";

fn on(starred: bool) -> Value {
    json!({"starred": starred})
}

/// What a star answers.
fn now(stars: i64, mine: bool) -> Value {
    json!({"ok": true, "applied": true, "stars": stars, "starred_by_me": mine})
}

fn refused<'a>(r: &'a (u16, Value), code: &str) -> &'a Value {
    assert_eq!((r.0, &r.1["ok"], &r.1["applied"], &r.1["code"]), (200, &json!(false), &json!(false), &json!(code)), "{}", r.1);
    assert!(r.1["reason"].as_str().is_some_and(|x| !x.is_empty()), "{}", r.1);
    &r.1["details"]
}

/// Each row of a list as its id, its stars and what it says about the caller's own.
fn rows<'a>(list: &'a Value, of: &str) -> Vec<(&'a str, i64, Option<bool>)> {
    let (rows, id) = (list[of].as_array().unwrap_or_else(|| panic!("{list}")), if of == "questions" { "question_id" } else { "benchmark_id" });
    rows.iter().map(|r| (r[id].as_str().unwrap(), r["stars"].as_i64().unwrap_or_else(|| panic!("{r}")), r.get("starred_by_me").map(|m| m.as_bool().unwrap()))).collect()
}

#[tokio::test]
async fn a_star_is_one_per_person_and_is_taken_back() {
    let w = World::start().await;
    for (path, read) in [(BM, "/api/v1/benchmarks/bm"), (Q1, "/api/v1/questions/Q1")] {
        assert_eq!(w.rest("", "PUT", path, on(true)).await.0, 401);
        assert_eq!(w.rest("kim", "PUT", path, on(false)).await, (200, now(0, false)), "taking back what was never given");
        assert_eq!(w.rest("kim", "PUT", path, on(true)).await, (200, now(1, true)));
        assert_eq!(w.rest("kim", "PUT", path, on(true)).await, (200, now(1, true)), "twice is once");
        assert_eq!(w.rest("rae", "PUT", path, on(true)).await, (200, now(2, true)), "the owner may too");
        assert_eq!(w.rest("kim", "PUT", path, on(false)).await, (200, now(1, false)));
        assert_eq!(w.rest("kim", "PUT", path, on(false)).await, (200, now(1, false)));
        for (who, mine) in [("", None), ("kim", Some(false)), ("rae", Some(true))] {
            let (st, out) = w.rest(who, "GET", read, Value::Null).await;
            assert_eq!((st, &out["stars"], out.get("starred_by_me")), (200, &json!(1), mine.map(Value::Bool).as_ref()), "{who} reads {read}");
        }
    }
    // a star needs to say which way
    let (st, _) = w.rest("kim", "PUT", BM, json!({})).await;
    assert!((400..500).contains(&st), "{st}");
}

#[tokio::test]
async fn the_tool_stars_a_benchmark_or_a_question_and_the_reads_say_so() {
    let w = World::start().await;
    assert_eq!(w.tool("kim", "star", json!({"benchmark_id": "bm", "starred": true})).await, now(1, true));
    assert_eq!(w.tool("kim", "star", json!({"question_id": "Q1", "starred": true})).await, now(1, true));
    assert_eq!(w.tool("ana", "star", json!({"question_id": "Q1", "starred": true})).await, now(2, true));
    assert_eq!(w.tool("ana", "star", json!({"question_id": "Q1", "starred": false})).await, now(1, false));
    let (b, q) = (w.tool("kim", "get_benchmark", json!({"benchmark_id": "bm"})).await, w.tool("ana", "get_research_question", json!({"question_id": "Q1"})).await);
    assert_eq!((&b["stars"], &b["starred_by_me"], &q["stars"], &q["starred_by_me"]), (&json!(1), &json!(true), &json!(1), &json!(false)));
    let list = w.tool("kim", "list_benchmarks", json!({})).await;
    assert_eq!(rows(&list, "benchmarks"), [("bm", 1, Some(true)), ("other", 0, Some(false))]);
    let list = w.tool("ana", "list_research_questions", json!({})).await;
    assert_eq!(rows(&list, "questions"), [("Q1", 1, Some(false))]);
}

#[tokio::test]
async fn a_star_on_nothing_is_refused() {
    let w = World::start().await;
    assert_eq!(*refused(&w.rest("kim", "PUT", "/api/v1/benchmarks/nope/star", on(true)).await, "unknown_benchmark"), json!({"benchmark_id": "nope"}));
    assert_eq!(*refused(&w.rest("kim", "PUT", "/api/v1/questions/Q9/star", on(false)).await, "unknown_question"), json!({"question_id": "Q9"}));
    // an id of the one kind is not one of the other
    refused(&w.rest("kim", "PUT", "/api/v1/questions/bm/star", on(true)).await, "unknown_question");
    for (args, code, field) in [(json!({"starred": true}), "FIELD_REQUIRED", "benchmark_id"), (json!({"benchmark_id": " ", "starred": true}), "FIELD_REQUIRED", "benchmark_id"),
        (json!({"benchmark_id": "bm", "question_id": "Q1", "starred": true}), "REFUSED", "question_id")] {
        let out = (200, w.tool("kim", "star", args).await);
        assert_eq!(*refused(&out, code), json!({"field": field}));
    }
    assert_eq!((&w.get("/api/v1/benchmarks/bm").await["stars"], &w.get("/api/v1/questions/Q1").await["stars"]), (&json!(0), &json!(0)));
}

#[tokio::test]
async fn both_lists_sort_by_stars_only_when_asked() {
    let w = World::start().await;
    for id in ["Q2", "Q3"] {
        w.applied("rae", "POST", "/api/v1/questions", json!({"question_id": id, "title": id, "question": "Is it so?", "benchmark_ids": ["other"]})).await;
    }
    w.applied("rae", "POST", "/api/v1/benchmarks", json!({"benchmark_id": "third", "type": "spec_fidelity", "measurement_class": "binary_battery",
        "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits"})).await;
    let ids = |list: &Value, of: &str| -> Vec<String> { rows(list, of).iter().map(|r| r.0.to_string()).collect() };
    let usual = (ids(&w.get("/api/v1/benchmarks").await, "benchmarks"), ids(&w.get("/api/v1/questions").await, "questions"));
    assert_eq!(usual, (vec!["bm".into(), "other".into(), "third".into()], vec!["Q1".into(), "Q2".into(), "Q3".into()]));
    for (who, path) in [("kim", "benchmarks/third"), ("ana", "benchmarks/third"), ("kim", "benchmarks/other"), ("kim", "questions/Q3"), ("ana", "questions/Q3"), ("ana", "questions/Q2")] {
        w.applied(who, "PUT", &format!("/api/v1/{path}/star"), on(true)).await;
    }
    let (b, q) = (w.get("/api/v1/benchmarks").await, w.get("/api/v1/questions").await);
    assert_eq!((ids(&b, "benchmarks"), ids(&q, "questions")), usual, "the usual order does not move");

    let b = w.get("/api/v1/benchmarks?sort=stars").await;
    assert_eq!(rows(&b, "benchmarks"), [("third", 2, None), ("other", 1, None), ("bm", 0, None)]);
    let (_, q) = w.rest("ana", "GET", "/api/v1/questions?sort=stars", Value::Null).await;
    assert_eq!(rows(&q, "questions"), [("Q3", 2, Some(true)), ("Q2", 1, Some(true)), ("Q1", 0, Some(false))]);
    assert!(q["sorted_by"].as_str().unwrap().starts_with("the number of stars, then "), "{}", q["sorted_by"]);
    // as many stars: the usual order
    w.applied("kim", "PUT", BM, on(true)).await;
    assert_eq!(ids(&w.get("/api/v1/benchmarks?sort=stars").await, "benchmarks"), ["third", "bm", "other"]);
    w.applied("kim", "PUT", Q1, on(true)).await;
    assert_eq!(ids(&w.get("/api/v1/questions?sort=stars").await, "questions"), ["Q3", "Q1", "Q2"]);

    // the page is cut after the sort, and the call for the next one keeps it
    for (tool, of, first, second) in [("list_benchmarks", "benchmarks", "third", "bm"), ("list_research_questions", "questions", "Q3", "Q1")] {
        let page = w.tool("kim", tool, json!({"sort": "stars", "limit": 1})).await;
        assert_eq!((ids(&page, of), &page["next"]), (vec![first.to_string()], &json!(1)));
        assert!(page["more"].as_str().unwrap().contains(&format!("Call {tool} {{ sort: \"stars\", offset: 1 }}")), "{}", page["more"]);
        let page = w.tool("kim", tool, json!({"sort": "stars", "limit": 1, "offset": 1})).await;
        assert_eq!(ids(&page, of), [second]);
    }
    let plain = w.tool("kim", "list_benchmarks", json!({"limit": 1})).await;
    assert!(plain["more"].as_str().unwrap().contains("Call list_benchmarks { offset: 1 }"), "{}", plain["more"]);
    for path in ["benchmarks", "questions"] {
        let (st, _) = w.rest("", "GET", &format!("/api/v1/{path}?sort=weather"), Value::Null).await;
        assert!((400..500).contains(&st), "stars is the only sort there is: {st}");
    }
}

#[tokio::test]
async fn stars_change_no_result_and_hide_no_challenge() {
    let w = World::start().await;
    let before = w.standing().await;
    assert_eq!(before["standings"].as_array().unwrap().len(), 1, "{before}");
    w.applied("kim", "POST", "/api/v1/benchmarks/bm/challenges", json!({"about": "grader", "title": "It times out", "text": "Seen twice."})).await;
    let challenged = w.standing().await;
    for who in ["rae", "kim", "ana"] {
        w.applied(who, "PUT", BM, on(true)).await;
        w.applied(who, "PUT", Q1, on(true)).await;
    }
    assert_eq!(w.standing().await, challenged);
    let (b, list) = (w.get("/api/v1/benchmarks/bm").await, w.get("/api/v1/benchmarks?sort=stars").await);
    for b in [&b, &list["benchmarks"][0]] {
        assert_eq!((&b["benchmark_id"], &b["stars"], &b["open_challenges"]), (&json!("bm"), &json!(3), &json!(1)));
    }
}

#[tokio::test]
async fn the_stars_of_a_deleted_question_go_with_it() {
    let w = World::start().await;
    w.applied("rae", "POST", "/api/v1/questions", json!({"question_id": "Q2", "title": "Q2", "question": "Is it so?", "benchmark_ids": ["other"]})).await;
    w.applied("kim", "PUT", "/api/v1/questions/Q2/star", on(true)).await;
    w.applied("kim", "PUT", Q1, on(true)).await;
    w.applied("rae", "DELETE", "/api/v1/questions/Q2", json!({})).await;
    assert_eq!(rows(&w.get("/api/v1/questions").await, "questions"), [("Q1", 1, None)]);
    refused(&w.rest("kim", "PUT", "/api/v1/questions/Q2/star", on(true)).await, "unknown_question");
}

#[tokio::test]
async fn open_pages_hear_of_a_star_that_changed_something() {
    let w = World::start().await;
    let events = reqwest::get(format!("{}/api/v1/events?event=ledger.updated&limit=2", w.s.base_url)).await.unwrap();
    w.applied("kim", "PUT", BM, on(false)).await; // nothing to take back: nothing to say
    w.applied("kim", "PUT", BM, on(true)).await;
    w.applied("kim", "PUT", BM, on(true)).await;
    w.applied("kim", "PUT", Q1, on(true)).await;
    let text = tokio::time::timeout(Duration::from_secs(10), events.text()).await.expect("two events").unwrap();
    let heard: Vec<Value> = text.lines().filter_map(|l| l.strip_prefix("data:")).map(|d| serde_json::from_str(d.trim()).unwrap()).collect();
    let what: Vec<_> = heard.iter().map(|e| (e["entity"].as_str().unwrap(), e["id"].as_str().unwrap())).collect();
    assert_eq!(what, [("benchmark", "bm"), ("question", "Q1")], "{text}");
}
