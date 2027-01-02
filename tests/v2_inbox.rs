//! What waits for a person's agent: the inbox by topic, one worker per topic, the messages between a page and the agent, and
//! the person's own stream that wakes it. Each person sees their own and nobody else's.
//! emcp-testkit needs one process per test: `cargo nextest run --test v2_inbox` (and `--profile pg`).
use std::path::PathBuf;
use std::time::Duration;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};

const CONNECT: &str = "Connect to Theorycraft and look after my work there. You may commit and push to my benchmarks' own repositories.";

struct World {
    s: TestServer,
    issuer: Issuer,
}

impl World {
    /// Rae owns bm, plain and the question Q1 on bm; Kim owns nothing.
    async fn start() -> Self {
        backend::select_testkit_backend();
        let issuer = Issuer::start().await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let yaml = format!(
            "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n\
             auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
            root.join("scorers").display(),
            root.join("ui").display(),
            issuer.url
        );
        let w = Self { s: TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await, issuer };
        for id in ["bm", "plain"] {
            w.done("rae", "POST", "/api/v1/benchmarks", json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits"})).await;
        }
        w.done("rae", "POST", "/api/v1/questions", json!({"question_id": "Q1", "title": "Does it help?", "question": "Does it help?", "benchmark_ids": ["bm"],
            "baseline": {"arm": "CONTROL", "model": "m-1"}})).await;
        w
    }

    fn bearer(&self, who: &str) -> String {
        format!("Bearer {}", self.issuer.token_with(who, json!({"name": format!("{who} Person")})))
    }

    /// A REST call as `who` (nobody: signed out).
    async fn rest(&self, who: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = (method != "GET").then_some(body);
        let auth = if who.is_empty() { String::new() } else { self.bearer(who) };
        let headers = [("authorization", auth.as_str())];
        self.s.rest().call(method, path, body.as_ref(), if who.is_empty() { &[] } else { &headers }).await
    }

    async fn done(&self, who: &str, method: &str, path: &str, body: Value) -> Value {
        let (st, out) = self.rest(who, method, path, body).await;
        assert!((st == 200 || st == 201) && out["ok"] != json!(false), "{method} {path}: {st} {out}");
        out
    }

    /// An MCP call as `who`: the whole answer.
    async fn call(&self, who: &str, name: &str, args: Value) -> Value {
        let auth = self.bearer(who);
        self.s.mcp_with_headers(&[("authorization", auth.as_str())]).await.call(name, args, Default::default()).await
    }

    async fn tool(&self, who: &str, name: &str, args: Value) -> Value {
        let out = self.call(who, name, args).await;
        assert_ne!(out["isError"], json!(true), "{name}: {out}");
        out["structuredContent"].clone()
    }

    async fn inbox(&self, who: &str) -> Vec<Value> {
        self.tool(who, "read_my_inbox", json!({})).await["topics"].as_array().unwrap().clone()
    }

    async fn write(&self, who: &str, topic: &str, text: &str) -> String {
        let (st, out) = self.rest(who, "POST", "/api/v1/me/messages", json!({"topic": topic, "text": text})).await;
        assert_eq!((st, &out["waiting"]), (201, &json!(true)), "{out}");
        out["message_id"].as_str().unwrap().to_string()
    }

    async fn stream(&self, who: &str) -> Stream {
        let r = reqwest::Client::new().get(format!("{}/api/v1/me/events", self.s.base_url)).header("authorization", self.bearer(who)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        Stream(r, String::new())
    }
}

struct Stream(reqwest::Response, String);

impl Stream {
    /// The data of the next agent.needed; None when none came in time.
    async fn needed(&mut self, within: Duration) -> Option<Value> {
        let until = tokio::time::Instant::now() + within;
        loop {
            if let Some((event, rest)) = self.1.split_once("\n\n").map(|(a, b)| (a.to_string(), b.to_string())) {
                self.1 = rest;
                if event.lines().any(|l| l == "event: agent.needed") {
                    return Some(serde_json::from_str(event.lines().find_map(|l| l.strip_prefix("data: ")).unwrap()).unwrap());
                }
                continue;
            }
            let chunk = tokio::time::timeout_at(until, self.0.chunk()).await.ok()?.unwrap()?;
            self.1 += std::str::from_utf8(&chunk).unwrap();
        }
    }
}

const SOON: Duration = Duration::from_secs(10);

/// (kind, id) of what waits on a topic.
fn waits(topic: &Value) -> Vec<(&str, &str)> {
    topic["waiting"].as_array().unwrap().iter().map(|w| (w["kind"].as_str().unwrap(), w["id"].as_str().unwrap())).collect()
}

#[tokio::test]
async fn what_waits_is_listed_by_topic_until_it_is_dealt_with() {
    let w = World::start().await;
    let empty = w.tool("rae", "read_my_inbox", json!({})).await;
    assert_eq!((&empty["topics"], &empty["next"]), (&json!([]), &json!("Nothing waits for you. Keep your waiting command running.")));

    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    let topics = w.inbox("rae").await;
    assert_eq!(topics, [json!({"topic": "benchmark:bm", "worker": null, "new": true,
        "waiting": [{"kind": "build_task", "id": "bm", "about": "Step 1 of 7 is the agent's"}]})]);

    let taken = w.tool("rae", "take_topic", json!({"topic": "benchmark:bm", "worker": "worker-bm"})).await;
    assert_eq!((&taken["ok"], &taken["read_next"], &taken["messages"]),
        (&json!(true), &json!({"tool": "read_benchmark_build", "args": {"benchmark_id": "bm"}}), &json!([])), "{taken}");
    assert!(taken["carry_on"].is_string() && taken["not_yours"].is_string() && taken.get("taken_over_from").is_none());
    let after = w.tool("rae", "read_my_inbox", json!({})).await;
    assert_eq!((&after["topics"][0]["worker"], &after["topics"][0]["new"]), (&json!("worker-bm"), &json!(false)), "{after}");
    assert!(after["next"].as_str().unwrap().starts_with("Nothing new"), "{after}");

    // the worker's own step is no news, a challenge by someone else is
    w.tool("rae", "set_build_activity", json!({"benchmark_id": "bm", "note": "Reading the repo"})).await;
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false));
    let raised = w.done("kim", "POST", "/api/v1/benchmarks/bm/challenges", json!({"about": "benchmark", "title": "Wrong key", "text": "How I know."})).await;
    let challenge = raised["challenge"]["challenge_id"].as_str().unwrap();
    let said = w.write("rae", "benchmark:bm", "Why step 1 again?").await;
    let topics = w.inbox("rae").await;
    assert_eq!(topics[0]["new"], json!(true));
    assert_eq!(waits(&topics[0]), [("build_task", "bm"), ("challenge", challenge), ("message", said.as_str())]);

    // answered in the app, neither waits any longer
    let taken = w.tool("rae", "take_topic", json!({"topic": "benchmark:bm", "worker": "worker-bm"})).await;
    assert_eq!(taken["messages"], json!([{"message_id": said, "text": "Why step 1 again?"}]));
    let reply = w.tool("rae", "reply_in_app", json!({"topic": "benchmark:bm", "text": "It is a new build.", "answers": said})).await;
    assert_eq!((&reply["applied"], &reply["still_waiting"]), (&json!(true), &json!(0)), "{reply}");
    w.tool("rae", "reply_in_app", json!({"topic": "benchmark:bm", "text": "The key is right.", "answers": challenge})).await;
    let topics = w.inbox("rae").await;
    assert_eq!((waits(&topics[0]), &topics[0]["new"]), (vec![("build_task", "bm")], &json!(false)));

    let (_, page) = w.rest("rae", "GET", "/api/v1/me/messages?topic=benchmark:bm", Value::Null).await;
    let spoken: Vec<_> = page["messages"].as_array().unwrap().iter().map(|m| (m["from"].as_str().unwrap(), &m["answered"], &m["answers"])).collect();
    assert_eq!(spoken, [("person", &json!(true), &Value::Null), ("agent", &Value::Null, &json!(said)), ("agent", &Value::Null, &json!(challenge))]);
}

#[tokio::test]
async fn a_topic_has_one_worker_and_each_person_their_own_inbox() {
    let w = World::start().await;
    w.write("rae", "question:Q1", "How is it going?").await;
    w.write("kim", "question:Q1", "I would like to add a theory.").await;
    for (who, says) in [("rae", "How is it going?"), ("kim", "I would like to add a theory.")] {
        let topics = w.inbox(who).await;
        assert_eq!((topics.len(), &topics[0]["waiting"][0]["about"]), (1, &json!(says)), "{who}");
        let taken = w.tool(who, "take_topic", json!({"topic": "question:Q1", "worker": format!("{who}-1")})).await;
        assert_eq!(taken["read_next"], json!({"tool": "get_research_question", "args": {"question_id": "Q1"}}), "{who}");
    }

    let held = w.tool("rae", "take_topic", json!({"topic": "question:Q1", "worker": "second"})).await;
    assert_eq!((&held["ok"], &held["code"], &held["details"]), (&json!(false), &json!("topic_held"), &json!({"topic": "question:Q1", "worker": "rae-1"})), "{held}");
    let over = w.tool("rae", "take_topic", json!({"topic": "question:Q1", "worker": "second", "replace": true})).await;
    assert_eq!((&over["ok"], &over["taken_over_from"]), (&json!(true), &json!("rae-1")), "{over}");
    assert_eq!(w.inbox("kim").await[0]["worker"], json!("kim-1"));

    assert_eq!(w.call("rae", "take_topic", json!({"topic": "benchmark:none", "worker": "x"})).await["isError"], json!(true));
    let said = w.tool("rae", "reply_in_app", json!({"topic": "general", "text": "Hello.", "answers": "MSG-2"})).await;
    assert_eq!((&said["ok"], &said["code"]), (&json!(false), &json!("REFUSED")), "that message is Kim's: {said}");
    let empty = w.tool("rae", "reply_in_app", json!({"topic": "general", "text": " "})).await;
    assert_eq!(empty["code"], json!("FIELD_REQUIRED"));

    for (method, path) in [("GET", "/api/v1/me/agent"), ("GET", "/api/v1/me/messages"), ("POST", "/api/v1/me/messages"), ("GET", "/api/v1/me/events")] {
        assert_eq!(w.rest("", method, path, json!({"topic": "general", "text": "x"})).await.0, 401, "{method} {path}");
    }
}

#[tokio::test]
async fn an_experiment_waits_for_its_agent_unless_the_step_is_in_hand_or_the_owners() {
    let w = World::start().await;
    w.done("rae", "POST", "/api/v1/theories/submit", json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})).await;
    let made = w.tool("rae", "create_experiment_plan", json!({"question_id": "Q1"})).await;
    assert_ne!(made["ok"], json!(false), "{made}");
    let brief = w.tool("rae", "read_experiment_plan", json!({"question_id": "Q1"})).await;
    let topics = w.inbox("rae").await;
    assert_eq!((&brief["turn"], waits(&topics[0])), (&json!("agent"), vec![("experiment_task", "Q1")]));
    assert_eq!(topics[0]["waiting"][0]["about"], brief["task"]["step"]);
    let taken = w.tool("rae", "take_topic", json!({"topic": "question:Q1", "worker": "worker-Q1"})).await;
    assert_eq!(taken["read_next"]["tool"], json!("read_experiment_plan"));

    let plan = w.tool("rae", "read_experiment_plan", json!({"question_id": "Q1", "detail": "full"})).await;
    let step = plan["nodes"].as_array().unwrap().iter().find(|n| n["status"] != "done").unwrap()["node_id"].clone();
    let ask = json!({"question_id": "Q1", "node_id": step, "decision_id": "D-1", "question_text": "Go?", "options": [{"key": "A", "label": "Go"}, {"key": "B", "label": "Stop"}], "recommended": "A"});
    let asked = w.tool("rae", "raise_plan_decision", ask).await;
    assert_ne!(asked["ok"], json!(false), "{asked}");
    assert_eq!(w.inbox("rae").await, Vec::<Value>::new(), "it is the owner's turn");
    w.done("rae", "POST", "/api/v1/questions/Q1/plan/decisions/D-1/answer", json!({"answer_key": "A"})).await;
    let topics = w.inbox("rae").await;
    assert_eq!((waits(&topics[0]), &topics[0]["new"]), (vec![("experiment_task", "Q1")], &json!(true)), "the answer is news");

    w.tool("rae", "update_experiment_step", json!({"question_id": "Q1", "node_id": step, "status": "running"})).await;
    assert_eq!(w.inbox("rae").await, Vec::<Value>::new(), "an agent has it in hand");
}

#[tokio::test]
async fn the_persons_own_stream_wakes_their_agent_and_says_it_is_connected() {
    let w = World::start().await;
    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    let (_, before) = w.rest("rae", "GET", "/api/v1/me/agent", Value::Null).await;
    assert_eq!(before, json!({"connected": false, "topics_waiting": 1, "paste": CONNECT}));

    let (mut rae, mut kim) = (w.stream("rae").await, w.stream("kim").await);
    let (_, now) = w.rest("rae", "GET", "/api/v1/me/agent", Value::Null).await;
    assert_eq!(now, json!({"connected": true, "topics_waiting": 1}));

    // what waited already is the agent's to read; what comes is said at once, without the words
    assert_eq!(rae.needed(Duration::from_secs(2)).await, None);
    w.write("rae", "question:Q1", "Something private.").await;
    assert_eq!(rae.needed(SOON).await, Some(json!({"for": "rae", "topic": "question:Q1", "kind": "message"})));
    // an event of the ledger that puts something in the inbox
    w.done("kim", "POST", "/api/v1/benchmarks/plain/challenges", json!({"about": "benchmark", "title": "Off", "text": "How I know."})).await;
    assert_eq!(rae.needed(SOON).await, Some(json!({"for": "rae", "topic": "benchmark:plain", "kind": "challenge"})));
    assert_eq!(kim.needed(Duration::from_secs(2)).await, None, "none of it is Kim's");
}

/// The waiting command is no part of the agent's sign-in: it listens with the key the inbox gives, which does nothing else.
#[tokio::test]
async fn the_key_of_an_inbox_opens_its_stream_and_nothing_else() {
    let w = World::start().await;
    let key = w.tool("rae", "read_my_inbox", json!({})).await["listen_key"].as_str().unwrap().to_owned();
    assert_eq!(w.tool("rae", "read_my_inbox", json!({})).await["listen_key"], json!(key), "the same one each time");
    assert_ne!(w.tool("kim", "read_my_inbox", json!({})).await["listen_key"], json!(key));

    let http = reqwest::Client::new();
    let ask = |path: &str, key: &str| http.get(format!("{}{path}", w.s.base_url)).header("x-listen-key", key).send();
    let open = ask("/api/v1/me/events?limit=1", &key).await.unwrap();
    assert_eq!(open.status(), 200);
    assert_eq!(w.rest("rae", "GET", "/api/v1/me/agent", Value::Null).await.1["connected"], json!(true));
    assert_eq!(w.rest("kim", "GET", "/api/v1/me/agent", Value::Null).await.1["connected"], json!(false));
    w.write("rae", "general", "Hello.").await;
    let heard = tokio::time::timeout(SOON, open.text()).await.expect("ends after one event").unwrap();
    assert!(heard.contains("agent.needed") && heard.contains("general") && !heard.contains("Hello."), "{heard}");

    assert_eq!(ask("/api/v1/me/events", "listen-other").await.unwrap().status(), 401);
    for path in ["/api/v1/me/messages", "/api/v1/me/agent"] {
        assert_eq!(ask(path, &key).await.unwrap().status(), 401, "{path}");
    }
}

/// Seen live on 31 December: the owner told the agent to leave Q5, so no worker took it, and it was said again every minute.
#[tokio::test]
async fn a_topic_left_as_it_is_wakes_nobody_until_something_on_it_changes() {
    let w = World::start().await;
    w.done("rae", "POST", "/api/v1/theories/submit", json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})).await;
    w.tool("rae", "create_experiment_plan", json!({"question_id": "Q1"})).await;
    let leave = |reason: &'static str| json!({"topic": "question:Q1", "reason": reason});
    let page = async || w.rest("rae", "GET", "/api/v1/me/messages?topic=question:Q1", Value::Null).await.1["left"].clone();
    assert_eq!((w.inbox("rae").await[0]["new"].clone(), page().await), (json!(true), Value::Null));

    let left = w.tool("rae", "leave_topic", leave("Rae said to leave Q1 for now.")).await;
    assert_eq!((&left["ok"], &left["topic"]), (&json!(true), &json!("question:Q1")), "{left}");
    let inbox = w.tool("rae", "read_my_inbox", json!({})).await;
    let topic = &inbox["topics"][0];
    assert_eq!((&topic["new"], &topic["worker"], waits(topic)), (&json!(false), &Value::Null, vec![("experiment_task", "Q1")]), "{inbox}");
    assert_eq!(topic["left"]["reason"], json!("Rae said to leave Q1 for now."), "{inbox}");
    assert!(inbox["next"].as_str().unwrap().starts_with("Nothing new"), "{inbox}");
    assert_eq!(page().await, topic["left"], "the page of the topic says that it was left and why");

    // the owner writes there: it is new again, and says so at once
    let mut stream = w.stream("rae").await;
    let said = w.write("rae", "question:Q1", "Go on with it after all.").await;
    assert_eq!(stream.needed(SOON).await, Some(json!({"for": "rae", "topic": "question:Q1", "kind": "message"})));
    let topic = w.inbox("rae").await.remove(0);
    assert_eq!((&topic["new"], topic.get("left"), page().await), (&json!(true), None, Value::Null));
    let unread = w.tool("rae", "leave_topic", leave("Later.")).await;
    assert_eq!((&unread["ok"], &unread["code"], &unread["details"]["message_ids"]), (&json!(false), &json!("message_waits"), &json!([said])), "{unread}");

    // left again, then somebody changes the plan
    w.tool("rae", "reply_in_app", json!({"topic": "question:Q1", "text": "I will.", "answers": said})).await;
    assert_eq!(w.tool("rae", "leave_topic", leave("It waits for the new model.")).await["ok"], json!(true));
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false));
    let plan = w.tool("rae", "read_experiment_plan", json!({"question_id": "Q1", "detail": "full"})).await;
    let step = plan["nodes"].as_array().unwrap().iter().find(|n| n["status"] != "done").unwrap()["node_id"].clone();
    w.tool("rae", "update_experiment_step", json!({"question_id": "Q1", "node_id": step, "title": "Another title"})).await;
    assert_eq!((w.inbox("rae").await[0]["new"].clone(), page().await), (json!(true), Value::Null));

    // a worker that takes it ends the leaving too
    w.tool("rae", "leave_topic", leave("Later.")).await;
    w.tool("rae", "take_topic", json!({"topic": "question:Q1", "worker": "worker-Q1"})).await;
    let topic = w.inbox("rae").await.remove(0);
    assert_eq!((&topic["worker"], topic.get("left"), page().await), (&json!("worker-Q1"), None, Value::Null));

    let refused = async |topic: &str, reason: &str| w.tool("rae", "leave_topic", json!({"topic": topic, "reason": reason})).await["code"].clone();
    assert_eq!(refused("question:Q1", " ").await, json!("FIELD_REQUIRED"));
    assert_eq!(refused("benchmark:plain", "Nothing to do.").await, json!("nothing_waits"));
    assert_eq!(w.call("rae", "leave_topic", json!({"topic": "question:none", "reason": "x"})).await["isError"], json!(true));
}

#[tokio::test]
async fn a_build_left_as_it_is_is_new_again_with_a_challenge() {
    let w = World::start().await;
    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    w.tool("rae", "leave_topic", json!({"topic": "benchmark:bm", "reason": "The owner is rewriting the spec."})).await;
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false));
    w.done("kim", "POST", "/api/v1/benchmarks/bm/challenges", json!({"about": "benchmark", "title": "Wrong key", "text": "How I know."})).await;
    assert_eq!(w.inbox("rae").await[0]["new"], json!(true));
}

/// Seen live on 2 January: the person had given up five builds, and a new agent was still offered them.
#[tokio::test]
async fn a_build_out_of_service_waits_for_nobody_until_it_is_back() {
    let w = World::start().await;
    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    for status in ["quarantined", "invalidated"] {
        w.tool("rae", "update_benchmark", json!({"benchmark_id": "bm", "status": status, "reason": "Started over."})).await;
        assert_eq!(w.inbox("rae").await, Vec::<Value>::new(), "{status}");
    }
    w.tool("rae", "update_benchmark", json!({"benchmark_id": "bm", "status": "active", "reason": "Back."})).await;
    assert_eq!(waits(&w.inbox("rae").await[0]), [("build_task", "bm")]);
}

/// An agent's own app wants the person's yes in the app. The coordinator sits there, so that is what wakes it, once.
#[tokio::test]
async fn an_approval_the_app_wants_wakes_the_coordinator_to_ask_for_it_there() {
    let w = World::start().await;
    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    w.tool("rae", "take_topic", json!({"topic": "benchmark:bm", "worker": "worker-bm"})).await;
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false));

    let note = "Approve 10 pilot runs on m-1: each sends every task to its provider.";
    w.tool("rae", "set_build_activity", json!({"benchmark_id": "bm", "note": note, "waits_in_app": "Codex"})).await;
    let topic = w.inbox("rae").await.remove(0);
    assert_eq!((&topic["new"], &topic["worker"], waits(&topic)), (&json!(true), &json!("worker-bm"), vec![("app_approval", "bm")]), "{topic}");
    let about = topic["waiting"][0]["about"].as_str().unwrap();
    assert!(about.contains("Ask them in the app") && about.contains("leave_topic") && about.ends_with(note), "{about}");

    // asked, it is left until the worker goes on, and that is no news either
    let left = w.tool("rae", "leave_topic", json!({"topic": "benchmark:bm", "reason": "It waits for your answer in the app."})).await;
    assert_eq!(left["ok"], true, "{left}");
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false));
    w.tool("rae", "set_build_activity", json!({"benchmark_id": "bm", "note": "Running the pilot"})).await;
    let topic = w.inbox("rae").await.remove(0);
    assert_eq!((&topic["new"], waits(&topic)), (&json!(false), vec![("build_task", "bm")]), "{topic}");
}

/// Seen live on 1 January: the worker had stopped for an approval in its app and had only said so with leave_topic. The page
/// went on saying that an agent is working, and the owner could not tell what was wrong.
#[tokio::test]
async fn an_agent_that_stopped_and_left_the_topic_is_not_shown_as_working() {
    let w = World::start().await;
    w.tool("rae", "create_benchmark_build", json!({"benchmark_id": "bm"})).await;
    w.tool("rae", "take_topic", json!({"topic": "benchmark:bm", "worker": "worker-bm"})).await;
    let read = async |who: &str| w.tool(who, "read_benchmark_build", json!({"benchmark_id": "bm", "detail": "full"})).await;
    let why = "The pilot requires direct approval in Codex: 10 runs on m-1, each sends every task to its provider.";
    let leave = async || assert_eq!(w.tool("rae", "leave_topic", json!({"topic": "benchmark:bm", "reason": why})).await["ok"], true);
    assert_eq!(read("rae").await["now"]["state"], "agent_working");

    leave().await;
    // a read by an agent comes after it, as it did live
    for _ in 0..2 {
        let build = read("rae").await;
        let now = &build["now"];
        assert_eq!((&now["state"], &build["turn"], &now["can_hand_to_agent"]), (&json!("your_turn"), &json!("owner"), &json!(false)), "{build}");
        let action = now["action"].as_str().unwrap();
        assert!(action.contains(why) && action.contains("answer in that app"), "{action}");
        assert_eq!((&now["left"]["reason"], now.get("paste"), now.get("note")), (&json!(why), None, None), "{now}");
    }
    // the reason was written to its owner: others see that it waits, and not why
    let (_, theirs) = w.rest("", "GET", "/api/v1/benchmarks/bm/build?detail=full", Value::Null).await;
    assert_eq!(theirs["now"]["state"], "your_turn", "{theirs}");
    assert!(!theirs.to_string().contains("direct approval"), "{theirs}");
    assert_eq!(w.inbox("rae").await[0]["new"], json!(false), "it stays left");

    // what ends it: the agent says what it does now, or the owner writes to it
    w.tool("rae", "set_build_activity", json!({"benchmark_id": "bm", "note": "Going on"})).await;
    let build = read("rae").await;
    assert_eq!((&build["now"]["state"], &build["now"]["note"], &build["turn"]), (&json!("agent_working"), &json!("Going on"), &json!("agent")), "{build}");
    leave().await;
    assert_eq!(read("rae").await["now"]["state"], "your_turn");
    w.write("rae", "benchmark:bm", "Go on.").await;
    assert_eq!(read("rae").await["now"]["state"], "agent_working");
}
