//! What the sim's unit cases do not reach of benchmark builds: who counts as an agent on a build, what each write tells the
//! page, the rounds of a write-up, the review queues, and what other tools ask of a build. The cases themselves are in sim_unit_cases.rs.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emcp_ledger::builds::{SignedOut, Waiver};
use emcp_ledger::db::{LedgerDb, WebSessionRecord};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[path = "support/sim_world.rs"]
mod sim_world;

use sim_process::Server;

const B: &str = "promql-fix";

/// World 9: the pilot is running on promql-fix. World 10: its agent went quiet, and the one on lit-review is signed out.
async fn world(n: u32) -> Server {
    let text = match n {
        8 => include_str!("fixtures/spec/8-building-a-benchmark-starting-the-build.json"),
        9 => include_str!("fixtures/spec/9-building-a-benchmark-from-pilot-to-version-1.json"),
        _ => include_str!("fixtures/spec/10-building-a-benchmark-when-the-agent-is-not-there.json"),
    };
    Server::start(&serde_json::from_str(text).unwrap()).await
}

/// How a REST caller signs in.
enum Via<'a> {
    Nobody,
    Browser(&'a str),
    Token(&'a str),
    /// A subject, and the OAuth client its token was issued to.
    Client(&'a str, &'a str),
}

async fn rest(s: &Server, via: Via<'_>, method: &str, path: &str, body: Option<Value>) -> Value {
    let mut r = reqwest::Client::new().request(method.parse().unwrap(), s.url(path));
    r = match via {
        Via::Nobody => r,
        Via::Browser(session) => r.header("cookie", format!("tc_session={session}")).header("sec-fetch-site", "same-origin"),
        Via::Token(who) => r.bearer_auth(s.token(who)),
        Via::Client(who, client) => r.bearer_auth(s.token_of(who, client)),
    };
    if let Some(b) = body {
        r = r.json(&b);
    }
    r.send().await.unwrap().json().await.unwrap()
}

/// Signs `who` in to the web app and answers with the session's id.
fn sign_in_browser(s: &Server, who: &str) -> String {
    let id = format!("session-of-{who}");
    let rec = WebSessionRecord {
        session_id: id.clone(),
        user_id: who.into(),
        oidc_sub: None,
        email: None,
        email_verified: None,
        display_name: None,
        picture_url: None,
        access_token: None,
        refresh_token: None,
        expires_at: "2999-01-01T00:00:00Z".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        is_new_user: false,
    };
    LedgerDb::open(s.db_file()).unwrap().replace_web_session(None, &rec, "2026-01-01T00:00:00Z").unwrap();
    id
}

/// Whose turn the page shows, read as the page reads it.
async fn now(s: &Server, benchmark: &str) -> Value {
    rest(s, Via::Nobody, "GET", &format!("/api/v1/benchmarks/{benchmark}/build?detail=full"), None).await["now"].clone()
}

#[tokio::test]
async fn a_person_in_the_web_app_is_no_sign_of_an_agent() {
    let s = world(10).await;
    let session = sign_in_browser(&s, "rae");
    let quiet = now(&s, B).await;
    assert_eq!((&quiet["state"], &quiet["reason"], &quiet["was_doing"]),
        (&json!("no_agent"), &json!("quiet"), &json!("Reading the items in the repo")), "{quiet}");

    let path = format!("/api/v1/benchmarks/{B}/build");
    let read = rest(&s, Via::Browser(&session), "GET", &path, None).await;
    assert_eq!(read["turn"], "agent", "{read}");
    let configured = rest(&s, Via::Browser(&session), "PATCH", &path, Some(json!({"pilot_model": "claude-opus-5"}))).await;
    assert_eq!(configured["applied"], true, "{configured}");
    let accepted = rest(&s, Via::Browser(&session), "POST", &format!("{path}/writeup/accept"), Some(json!({}))).await;
    assert_eq!(accepted["applied"], true, "{accepted}");
    assert_eq!(now(&s, B).await, quiet, "the owner's clicks and reads left the agent as quiet as it was");
    // the app says so itself when it asks for a change
    let change = json!({"benchmark_id": B, "text": "Make one of the examples an alerting rule.", "as": "human"});
    assert_eq!(s.call("rae", "request_writeup_change", change).await["applied"], true);
    assert_eq!(now(&s, B).await["reason"], "quiet");

    rest(&s, Via::Token("rae"), "PATCH", &path, Some(json!({"measures": "Query repair."}))).await;
    let back = now(&s, B).await;
    assert_eq!((&back["state"], &back["by"], &back["note"]), (&json!("agent_working"), &json!("rae"), &json!("")), "{back}");
}

/// Seen in the practice run of 31 December: one read from another session made the page say that an agent was working. It hid
/// the line to paste for ten minutes, and where an agent had really stopped it erased what that one had been doing.
#[tokio::test]
async fn a_read_is_no_sign_of_life_and_taking_the_topic_is() {
    let s = world(10).await;
    let quiet = now(&s, B).await;
    let signed_out = now(&s, "lit-review").await;
    assert_eq!((&quiet["reason"], &signed_out["reason"]), (&json!("quiet"), &json!("signed_out")), "{quiet} {signed_out}");
    let db = LedgerDb::open(s.db_file()).unwrap();
    let path = format!("/api/v1/benchmarks/{B}/build");
    let reads = async || {
        for id in [B, "lit-review"] {
            s.call("rae", "read_benchmark_build", json!({"benchmark_id": id})).await;
            s.call("rae", "read_benchmark_build", json!({"benchmark_id": id, "detail": "full", "criterion_id": "ENGINE"})).await;
            s.call("rae", "read_review_queue", json!({"benchmark_id": id, "queue": "item_review"})).await;
            s.call("rae", "get_benchmark", json!({"benchmark_id": id})).await;
        }
        rest(&s, Via::Token("rae"), "GET", &path, None).await;
        s.call("rae", "read_my_inbox", json!({})).await;
    };
    reads().await;
    assert_eq!((now(&s, B).await, now(&s, "lit-review").await), (quiet, signed_out), "the reads left both as they were");
    db.update_build(B, |b| Ok(b.agent = None)).unwrap();
    reads().await;
    let never = now(&s, B).await;
    assert_eq!((&never["state"], &never["reason"]), (&json!("no_agent"), &json!("never")), "{never}");
    assert!(never["paste"].is_string(), "the page shows the line to paste: {never}");

    let topic = |id: &str| json!({"topic": format!("benchmark:{id}"), "worker": "worker-1"});
    for id in [B, "lit-review"] {
        assert_eq!(s.call("rae", "take_topic", topic(id)).await["ok"], true);
        let at = now(&s, id).await;
        assert_eq!((&at["state"], &at["by"]), (&json!("agent_working"), &json!("rae")), "{at}");
    }
    // one that is not its owner's agent holds the topic for messages only
    db.update_build(B, |b| Ok(b.agent = None)).unwrap();
    assert_eq!(s.call("kim", "take_topic", topic(B)).await["ok"], true);
    assert_eq!(now(&s, B).await["reason"], "never");
}

#[tokio::test]
async fn a_person_in_a_listed_web_app_is_no_sign_of_an_agent() {
    let s = world(10).await;
    let quiet = now(&s, B).await;
    assert_eq!((&quiet["state"], &quiet["reason"]), (&json!("no_agent"), &json!("quiet")), "{quiet}");

    let path = format!("/api/v1/benchmarks/{B}/build");
    let studio = |who| Via::Client(who, "theorycraft-studio");
    assert_eq!(rest(&s, studio("rae"), "GET", &path, None).await["turn"], "agent");
    let configured = rest(&s, studio("rae"), "PATCH", &path, Some(json!({"pilot_model": "claude-opus-5"}))).await;
    assert_eq!(configured["applied"], true, "{configured}");
    let accept = format!("{path}/writeup/accept");
    assert_eq!(rest(&s, studio("ana"), "POST", &accept, Some(json!({}))).await["code"], "not_owner", "it signs a person in, no more");
    let accepted = rest(&s, studio("rae"), "POST", &accept, Some(json!({}))).await;
    assert_eq!(accepted["applied"], true, "{accepted}");
    assert_eq!(now(&s, B).await, quiet, "the owner's clicks and reads left the agent as quiet as it was");

    // over MCP the same token is an agent's, and so is a token of any other client over REST
    let mcp = s.post("set_build_activity", json!({"benchmark_id": B, "note": "Reading"}), Some(&s.token_of("rae", "theorycraft-studio"))).await;
    assert!(mcp.status().is_success());
    mcp.text().await.unwrap();
    assert_eq!(now(&s, B).await["state"], "agent_working");
    let s = world(10).await;
    rest(&s, Via::Client("rae", "some-agent"), "PUT", &format!("{path}/activity"), Some(json!({"note": "Reading"}))).await;
    assert_eq!(now(&s, B).await["state"], "agent_working");
}

#[tokio::test]
async fn an_agent_that_signs_in_again_is_no_longer_signed_out() {
    let s = world(10).await;
    let out = now(&s, "lit-review").await;
    assert_eq!((&out["state"], &out["reason"], &out["refused_calls"]), (&json!("no_agent"), &json!("signed_out"), &json!(3)), "{out}");
    let refused = s.ask(None, "read_benchmark_build", json!({"benchmark_id": "lit-review"})).await.unwrap_err();
    assert!(refused.contains("sign in first"), "{refused}");
    assert_eq!(now(&s, "lit-review").await, out);

    s.call("rae", "set_build_activity", json!({"benchmark_id": "lit-review", "note": "Back"})).await;
    assert_eq!(now(&s, "lit-review").await["state"], "agent_working");
}

/// The page of a build whose agent stopped still says what is unmet, and its review queue why.
#[tokio::test]
async fn an_agent_that_stops_leaves_what_is_unmet_on_the_page() {
    let s = world(9).await;
    let note = "The tests require a label the task never names.";
    let reviews = json!([judged("hid_01", "task_says_enough", "severe", note), judged("hid_02", "rejects_wrong_answers", "major", "Doing nothing passes.")]);
    let sent = s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": reviews})).await;
    assert_eq!(sent["recorded"], 2, "{sent}");
    let unmet = json!("2 items to fix or drop: hid_01, hid_02");
    let working = now(&s, B).await;
    assert_eq!((&working["state"], &working["doing"]), (&json!("agent_working"), &unmet), "{working}");

    let db = LedgerDb::open(s.db_file()).unwrap();
    let is_gone = |reason: &'static str, at: Value| (at["state"] == "no_agent" && at["reason"] == reason, at["action"].clone());
    db.update_build(B, |b| Ok(b.agent.as_mut().unwrap().last_seen = "2026-01-01T00:00:00Z".into())).unwrap();
    assert_eq!(is_gone("quiet", now(&s, B).await), (true, unmet.clone()));
    db.update_build(B, |b| Ok(b.signed_out = Some(SignedOut { at: "2026-01-01T00:00:00Z".into(), refused: 1 }))).unwrap();
    assert_eq!(is_gone("signed_out", now(&s, B).await), (true, unmet.clone()));
    db.update_build(B, |b| Ok((b.signed_out, b.agent) = (None, None))).unwrap();
    assert_eq!(is_gone("never", now(&s, B).await), (true, unmet));
}

/// What an agent says it did to judge an item.
const TRIED: &str = "Ran a second right answer, sorted the other way: the grader passed it.";

/// What is sent for an item with one finding.
fn judged(id: &str, criterion: &str, severity: &str, note: &str) -> Value {
    json!({"entry_id": id, "note": TRIED, "findings": [{"criterion": criterion, "severity": severity, "note": note}]})
}

/// The four criteria and the severities an item is judged by, as the server returns them.
fn item_criteria() -> Value {
    serde_json::from_str(include_str!("../src/item_criteria.json")).unwrap()
}

/// Whether a text says each criterion and each severity in the words of the data.
fn says_the_criteria(text: &str) {
    let data = item_criteria();
    let list = |key: &str| data[key].as_array().unwrap().clone();
    let said = list("criteria").into_iter().flat_map(|c| [c["name"].clone(), c["passes"].clone(), c["fails"].clone()]);
    for said in said.chain(list("severities").into_iter().map(|s| s["means"].clone())) {
        assert!(text.contains(said.as_str().unwrap()), "{said} is missing: {text}");
    }
}

/// The check says what it assesses, in the same words in the task, in the queue and as data.
#[tokio::test]
async fn the_check_that_every_item_is_fair_names_its_four_criteria_and_the_severities() {
    let s = world(9).await;
    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| Ok(drop(b.reviews.get_mut("item_review").unwrap().remove("hid_02")))).unwrap();
    let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "criterion_id": "ITEM-REVIEW"})).await;
    assert_eq!((&read["task"]["title"], &read["criterion"]["title"]), (&json!("Check every item is fair"), &json!("Check every item is fair")), "{read}");
    let queue = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "item_review"})).await["queues"][0].clone();
    for said in [&read["task"], &queue] {
        assert_eq!((&said["criteria"], &said["severities"]), (&item_criteria()["criteria"], &item_criteria()["severities"]), "{said}");
    }
    says_the_criteria(read["task"]["what_you_need_to_know"].as_str().unwrap());
    says_the_criteria(queue["how_to_review"]["what_you_need_to_know"].as_str().unwrap());
    let other = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "dead_items"})).await["queues"][0].clone();
    assert!(other.get("criteria").is_none() && other.get("severities").is_none(), "only this check has them: {other}");
}

/// Severe and major make an item unfair, minor and nit do not, whatever verdict was sent along.
#[tokio::test]
async fn only_severe_and_major_findings_make_an_item_unfair() {
    let s = world(9).await;
    let send = |review: Value| s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": [review]}));
    let entry = async |id: &str| {
        let read = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "item_review"})).await;
        read["queues"][0]["entries"].as_array().unwrap().iter().find(|e| e["entry_id"] == id).unwrap().clone()
    };
    for (severity, verdict) in [("severe", "unfair"), ("major", "unfair"), ("minor", "fair"), ("nit", "fair")] {
        let sent = send(judged("hid_01", "accepts_right_answers", severity, "What was seen.")).await;
        assert_eq!(sent["unfair"], if verdict == "unfair" { json!(["hid_01"]) } else { json!([]) }, "{sent}");
        let read = entry("hid_01").await;
        assert_eq!(read["verdict"], verdict, "{severity}: {read}");
        assert_eq!(read["findings"], json!([{"criterion": "accepts_right_answers", "severity": severity, "note": "What was seen."}]), "{read}");
    }
    let mut called_unfair = judged("hid_01", "task_says_enough", "nit", "A typo.");
    called_unfair["verdict"] = json!("unfair");
    send(called_unfair).await;
    assert_eq!(entry("hid_01").await["verdict"], "fair");
    for fair in [json!({"entry_id": "hid_01", "note": TRIED, "findings": []}), json!({"entry_id": "hid_01", "note": TRIED, "verdict": "fair"})] {
        assert_eq!(send(fair).await["applied"], true);
        let read = entry("hid_01").await;
        assert_eq!((&read["verdict"], &read["findings"]), (&json!("fair"), &json!([])), "{read}");
    }

    // one of each: only the severe one is work
    let minor = "Only an answer in Latin is rejected.";
    send(judged("hid_01", "accepts_right_answers", "minor", minor)).await;
    let mut two = judged("hid_02", "rejects_wrong_answers", "severe", "Doing nothing passes.");
    two["findings"].as_array_mut().unwrap().push(json!({"criterion": "task_says_enough", "severity": "nit", "note": "A typo."}));
    let task = send(two).await["next_task"].clone();
    is_the_fixing_task(&task, "Fix or drop the unfair items", &[("hid_02", "severe, \"The grader rejects wrong answers\": Doing nothing passes.")]);
    let finding = json!({"criterion": "rejects_wrong_answers", "severity": "severe", "note": "Doing nothing passes."});
    assert_eq!(task["items_to_fix"], json!([{"item_id": "hid_02", "note": TRIED, "findings": [finding]}]), "{task}");
    assert!(!task.to_string().contains(minor) && !task.to_string().contains("A typo."), "{task}");
}

/// A new unfair verdict says which criterion failed and how badly. One given before that was asked stays as it is.
#[tokio::test]
async fn an_unfair_verdict_without_a_finding_is_refused_and_an_old_one_still_counts() {
    let s = world(9).await;
    let send = |review: Value| s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": [review]}));
    let bare = send(json!({"entry_id": "hid_01", "verdict": "unfair", "note": "Not good."})).await;
    assert_eq!((&bare["code"], &bare["details"]["entry_id"]), (&json!("finding_required"), &json!("hid_01")), "{bare}");
    for id in ["task_says_enough", "accepts_right_answers", "rejects_wrong_answers", "measures_what_it_says", "severe", "major", "minor", "nit"] {
        assert!(bare["reason"].as_str().unwrap().contains(id), "{id}: {bare}");
    }
    for (review, code) in [
        (judged("hid_01", "is_nice", "severe", "x"), "unknown_criterion"),
        (judged("hid_01", "task_says_enough", "huge", "x"), "unknown_severity"),
        (judged("hid_01", "task_says_enough", "severe", " "), "note_required"),
        (json!({"entry_id": "hid_01"}), "unknown_verdict"),
    ] {
        let r = send(review).await;
        assert_eq!(r["code"], code, "{r}");
    }

    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| {
        let old = b.reviews.get_mut("item_review").unwrap().get_mut("hid_01").unwrap();
        (old.verdict, old.note) = ("unfair".into(), Some("Question 1: no label is named.".into()));
        Ok(())
    })
    .unwrap();
    let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await;
    is_the_fixing_task(&read["task"], "Fix or drop the unfair items", &[("hid_01", "Question 1: no label is named.")]);
    assert_eq!(read["task"]["items_to_fix"], json!([{"item_id": "hid_01", "note": "Question 1: no label is named.", "findings": []}]), "{read}");
}

/// Seen live on 31 December: an agent sent findings [] for every item in one call, and nothing showed what it had judged.
#[tokio::test]
async fn an_agent_says_of_each_item_what_it_tried_and_a_person_need_not() {
    let s = world(9).await;
    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| Ok(b.reviews.get_mut("item_review").unwrap().retain(|id, _| id.starts_with("vis")))).unwrap();
    let send = |reviews: Value| s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": reviews}));
    let queue = async || s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "item_review"})).await["queues"][0].clone();

    let said = json!({"entry_id": "hid_01", "note": TRIED, "findings": []});
    let mut unsaid = judged("hid_02", "task_says_enough", "severe", "The task never names the label.");
    unsaid.as_object_mut().unwrap().remove("note");
    for silent in [
        json!({"entry_id": "hid_02", "findings": []}),
        json!({"entry_id": "hid_02", "note": " ", "findings": []}),
        json!({"entry_id": "hid_02", "verdict": "fair"}),
        unsaid,
    ] {
        let refused = send(json!([said, silent])).await;
        assert_eq!((&refused["code"], &refused["details"]["entry_id"]), (&json!("note_required"), &json!("hid_02")), "{refused}");
        let reason = refused["reason"].as_str().unwrap();
        for part in ["hid_02 needs a note", "one sentence", "tried or read", "also when findings is []"] {
            assert!(reason.contains(part), "{part}: {reason}");
        }
    }
    let read = queue().await;
    assert_eq!(read["pending"], 4, "a refused call records none of its items: {read}");
    let then = read["how_to_review"]["then"].as_str().unwrap();
    assert!(then.contains("entry_id, note, findings") && then.contains("one sentence"), "{then}");
    let task = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await["task"].clone();
    let text = task["what_you_need_to_know"].as_str().unwrap();
    for part in ["one by one", "Every item gets a `note`", "in a call of its own", "Name only what you did for that item"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    // the example says the same: one item in a call, a fair one and an unfair one
    let sends: Vec<&Value> = task["calls_to_make"].as_array().unwrap().iter().filter(|c| c["tool"] == "submit_review").collect();
    assert_eq!(sends.len(), 2, "{task}");
    for send in sends {
        let reviews = send["args"]["reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 1, "{send}");
        assert!(reviews[0]["note"].as_str().unwrap().starts_with("EXAMPLE: "), "{send}");
    }

    assert_eq!(send(json!([said])).await["recorded"], 1);
    // a person's click carries no note: from the page, which says so itself, and from a listed web app
    let click = json!({"benchmark_id": B, "queue": "item_review", "as": "human", "reviews": [{"entry_id": "hid_02", "verdict": "fair"}]});
    assert_eq!(s.call("rae", "submit_review", click).await["by_kind"], "human");
    let path = format!("/api/v1/benchmarks/{B}/build/reviews/item_review");
    let click = json!({"reviews": [{"entry_id": "hid_03", "verdict": "fair"}, judged("hid_04", "task_says_enough", "nit", "A typo.")]});
    let clicked = rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(click)).await;
    assert_eq!((&clicked["recorded"], &clicked["by_kind"]), (&json!(2), &json!("human")), "{clicked}");

    let entries = queue().await["entries"].clone();
    let note = |id: &str| entries.as_array().unwrap().iter().find(|e| e["entry_id"] == id).unwrap()["note"].clone();
    assert_eq!((note("hid_01"), note("hid_02")), (json!(TRIED), Value::Null));
    // the visible items were judged before a note was asked for, and still count
    assert_eq!(note("vis_01"), Value::Null);
    let check = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "criterion_id": "ITEM-REVIEW"})).await;
    assert_eq!(check["criterion"]["status"], "met", "{check}");
}

/// Seen live on 31 December: the owner had chosen the pilot model, and the agent stopped to ask whether the tasks may be sent
/// to its provider. A choice made where the page says so covers it; any other choice does not.
#[tokio::test]
async fn the_choice_of_the_pilot_model_covers_sending_the_tasks_only_when_the_page_said_so() {
    let s = world(9).await;
    let path = format!("/api/v1/benchmarks/{B}/build");
    let choose = |body: Value| rest(&s, Via::Client("rae", "theorycraft-studio"), "PATCH", &path, Some(body));
    let full = || rest(&s, Via::Nobody, "GET", "/api/v1/benchmarks/promql-fix/build?detail=full", None);
    let pilot = async || {
        let task = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await["task"].clone();
        assert_eq!(task["title"], "Run one baseline run and read it", "{task}");
        task["what_you_need_to_know"].as_str().unwrap().to_string()
    };
    let asks = |text: &str| text.contains("**Ask before the first run.**") && text.contains("ask_build_question") && !text.contains("The owner chose the pilot model");

    // what the page shows where the owner chooses
    let page = full().await;
    let notice = page["pilot_model_notice"].as_str().unwrap_or_else(|| panic!("no notice: {page}")).to_string();
    for part in ["hidden", "provider", "account"] {
        assert!(notice.contains(part), "{part}: {notice}");
    }
    assert_eq!(page["pilot_model_choice"], Value::Null, "the choice is from before the notice: {page}");
    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| Ok(b.pilot_model = None)).unwrap();
    let scoring = full().await["task"].clone();
    assert!(scoring["what_you_need_to_know"].as_str().unwrap().contains(&notice), "{scoring}");

    // a choice on a page that does not say it showed the notice; no run of this model is in, so the pilot is next
    assert_eq!(choose(json!({"pilot_model": "claude-opus-5"})).await["applied"], true);
    assert!(asks(&pilot().await), "{}", pilot().await);
    assert_eq!(full().await["pilot_model_choice"], Value::Null);

    assert_eq!(choose(json!({"pilot_model": "claude-opus-5", "pilot_model_notice_shown": true})).await["applied"], true);
    let choice = full().await["pilot_model_choice"].clone();
    assert_eq!((&choice["model"], &choice["by"], &choice["notice"]), (&json!("claude-opus-5"), &json!("rae"), &json!(notice)), "{choice}");
    let text = pilot().await;
    for part in ["The owner chose the pilot model", "`rae`", "`claude-opus-5`", choice["at"].as_str().unwrap(), notice.as_str(), "If your own app asks for approval"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("Ask before the first run"), "{text}");
    // seen live on 31 December: the calls named an example model, and the agent wrote its runner for that one
    let task = full().await["task"].clone();
    assert_eq!(task["calls_to_make"][0]["args"]["model"], "claude-opus-5", "{task}");
    assert!(text.contains("--model claude-opus-5") && !task.to_string().contains("claude-sonnet-5") && !task.to_string().contains("$MODEL"), "{task}");

    // an agent that sends the same model, or restates the purpose, takes nothing back; its own choice covers nothing
    let agent = |more: Value| {
        let mut args = json!({"benchmark_id": B});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        s.call("rae", "configure_benchmark_build", args)
    };
    agent(json!({"pilot_model": "claude-opus-5"})).await;
    agent(json!({"measures": "Fixing PromQL"})).await;
    assert_eq!(full().await["pilot_model_choice"], choice);
    agent(json!({"pilot_model": "claude-haiku-5", "pilot_model_notice_shown": true})).await;
    assert!(asks(&pilot().await), "{}", pilot().await);
    assert_eq!(full().await["pilot_model_choice"], Value::Null);
    // the app may say itself that a person chose
    agent(json!({"pilot_model": "claude-haiku-5", "pilot_model_notice_shown": true, "as": "human"})).await;
    assert_eq!(full().await["pilot_model_choice"]["model"], "claude-haiku-5");
    // a server from before the choice was kept writes only the model
    db.update_build(B, |b| Ok(b.pilot_model = Some("claude-opus-5".into()))).unwrap();
    assert!(asks(&pilot().await), "{}", pilot().await);
    assert_eq!(full().await["pilot_model_choice"], Value::Null);
}

/// Seen live on 1 January: the owner had chosen one model, and the agent was about to run ten pilots on another. The run is
/// refused when it is started, before it costs anything.
#[tokio::test]
async fn a_pilot_run_on_another_model_than_the_owner_chose_is_refused_at_its_start() {
    let s = world(9).await;
    let code = json!({"repo": "rae/promql-fix", "commit": "a1b2c3d"});
    let pilot = |id: &str, more: Value| {
        let mut run = json!({"run_id": id, "benchmark_id": B, "arm": "CONTROL", "model": "claude-sonnet-5", "status": "running", "tags": {"stage": "pilot"}, "code_ref": code});
        run.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        run
    };
    let controls = async || {
        let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "criterion_id": "CONTROL-N"})).await;
        read["criterion"]["observed"]["controls"].clone()
    };
    let choose = |model: &str| s.call("rae", "configure_benchmark_build", json!({"benchmark_id": B, "pilot_model": model}));
    let db = LedgerDb::open(s.db_file()).unwrap();
    let before = controls().await;
    assert!(before.as_i64().unwrap() > 0, "{before}");
    choose("claude-sonnet-5-5").await;

    let refused = |out: &Value, sent: &str| {
        assert_eq!((&out["ok"], &out["applied"], &out["code"]), (&json!(false), &json!(false), &json!("wrong_pilot_model")), "{out}");
        assert_eq!(out["details"], json!({"benchmark_id": B, "pilot_model": "claude-sonnet-5-5", "model": sent}), "{out}");
        let reason = out["reason"].as_str().unwrap();
        assert!(reason.contains("the owner chose `claude-sonnet-5-5`") && reason.contains("run that one"), "{reason}");
    };
    refused(&s.call("rae", "record_run", pilot("wrong-1", json!({}))).await, "claude-sonnet-5");
    // a finished one, one that leaves the arm out, and the same over REST, which answers 200
    refused(&s.call("rae", "record_run", pilot("wrong-1", json!({"status": "ok", "arm": ""}))).await, "claude-sonnet-5");
    let answer = reqwest::Client::new().post(s.url("/api/v1/runs")).bearer_auth(s.token("rae")).json(&pilot("wrong-1", json!({}))).send().await.unwrap();
    assert_eq!(answer.status(), 200);
    refused(&answer.json().await.unwrap(), "claude-sonnet-5");
    let whole = json!({"run_id": "wrong-1", "benchmark_id": B, "control": true, "model": "claude-sonnet-5", "tags": {"stage": "pilot"}, "code_ref": code, "outcomes": []});
    refused(&rest(&s, Via::Token("rae"), "POST", "/api/v1/runs/submit", Some(whole)).await, "claude-sonnet-5");
    assert!(db.get_run("wrong-1").unwrap().is_none());

    // the owner's model runs; so do another stage and another arm on any model
    for (id, more) in [
        ("right-1", json!({"model": "claude-sonnet-5-5"})),
        ("smoke-1", json!({"tags": {"stage": "smoke"}})),
        ("no-stage-1", json!({"tags": {}})),
        ("theory-1", json!({"arm": "TH-104", "theory_id": "TH-104"})),
    ] {
        let out = s.call("rae", "record_run", pilot(id, more)).await;
        assert_eq!(out["ok"], true, "{id}: {out}");
    }
    // what was recorded before the choice still counts for its model
    choose("claude-sonnet-5").await;
    assert_eq!(controls().await, before);
    // nobody chose: any model runs
    db.update_build(B, |b| Ok(b.pilot_model = None)).unwrap();
    let free = s.call("rae", "record_run", pilot("free-1", json!({"model": "claude-haiku-5"}))).await;
    assert_eq!(free["ok"], true, "{free}");
}

/// Seen live on 1 January: the agent's own app refused to send the tasks, the agent asked on the page, and the owner's yes
/// there did not reach the app. The page sends the owner to the app, until the run goes on.
#[tokio::test]
async fn a_run_the_agents_own_app_refused_waits_for_the_owner_in_the_app() {
    let s = world(9).await;
    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| Ok(b.pilot_model = Some("claude-opus-5".into()))).unwrap();
    let read = || s.call("rae", "read_benchmark_build", json!({"benchmark_id": B}));
    let activity = |args: Value| {
        let mut all = json!({"benchmark_id": B});
        all.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        s.call("rae", "set_build_activity", all)
    };

    // the task says so, before the first run and after it
    for run in 1..=2 {
        let text = read().await["task"]["what_you_need_to_know"].as_str().unwrap().to_string();
        for part in ["**If your own app refuses a run.**", "a yes on the page does not settle it", "Do not ask it with ask_build_question", "`waits_in_app`",
            "the model, its provider, what is sent and how many runs", "coordinator", "do not look for a way round it"] {
            assert!(text.contains(part), "before run {run}: {part}: {text}");
        }
        let out = s.call("rae", "record_run", json!({"run_id": format!("opus-{run}"), "benchmark_id": B, "arm": "CONTROL", "model": "claude-opus-5", "tags": {"stage": "pilot"},
            "code_ref": {"repo": "rae/promql-fix", "commit": "a1b2c3d"}})).await;
        assert_eq!(out["ok"], true, "{out}");
    }

    // a question on the page gives way: an answer to it would settle nothing
    s.call("rae", "ask_build_question", json!({"benchmark_id": B, "question": "May the tasks be sent?"})).await;
    let note = "Approve 8 pilot runs on claude-opus-5: each sends all six tasks, the hidden ones included, to Anthropic.";
    let set = activity(json!({"note": note, "waits_in_app": "Codex"})).await;
    assert_eq!((&set["applied"], &set["note"]), (&json!(true), &json!(note)), "{set}");
    let waits = now(&s, B).await;
    assert_eq!((&waits["state"], &waits["waits_in_app"], &waits["can_hand_to_agent"]), (&json!("your_turn"), &json!("Codex"), &json!(false)), "{waits}");
    let action = waits["action"].as_str().unwrap();
    assert!(action.contains("Answer in Codex, where your agent runs, not on this page") && action.ends_with(note), "{action}");
    assert!(waits.get("paste").is_none() && waits.get("agent_listening").is_none(), "no line to paste: they answer in the app: {waits}");
    let brief = read().await;
    assert_eq!((&brief["turn"], brief.get("question")), (&json!("owner"), None), "{brief}");

    // it stays when the agent is long quiet, and a read by another does not end it
    db.update_build(B, |b| Ok(b.agent.as_mut().unwrap().last_seen = "2026-01-01T00:00:00Z".into())).unwrap();
    read().await;
    let still = now(&s, B).await;
    assert_eq!((&still["state"], &still["action"]), (&json!("your_turn"), &waits["action"]), "{still}");

    // a run of somebody else does not end it
    let theirs = s.call("kim", "record_run", json!({"run_id": "kim-1", "benchmark_id": B, "arm": "CONTROL", "model": "claude-opus-5", "status": "running", "tags": {"stage": "smoke"},
        "code_ref": {"repo": "rae/promql-fix", "commit": "a1b2c3d"}})).await;
    assert_eq!((&theirs["ok"], &now(&s, B).await["state"]), (&json!(true), &json!("your_turn")), "{theirs}");

    // the next note ends it, and so does a run that starts or reports
    activity(json!({"note": "Running pilot 3"})).await;
    assert_eq!(now(&s, B).await["state"], "agent_working");
    for (tool, args) in [
        ("record_run", json!({"run_id": "opus-3", "benchmark_id": B, "arm": "CONTROL", "model": "claude-opus-5", "status": "running", "tags": {"stage": "pilot"},
            "code_ref": {"repo": "rae/promql-fix", "commit": "a1b2c3d"}})),
        ("report_run_progress", json!({"run_id": "opus-3", "phase": "agent working", "items_done": 1})),
    ] {
        activity(json!({"note": note, "waits_in_app": "Codex"})).await;
        assert_eq!(now(&s, B).await["state"], "your_turn", "{tool}");
        let out = s.call("rae", tool, args).await;
        assert!(out["ok"] != json!(false) && out.get("error").is_none(), "{tool}: {out}");
        assert_eq!(now(&s, B).await["state"], "agent_working", "{tool}");
    }

    // the same for an agent that only left the topic
    let left = s.call("rae", "leave_topic", json!({"topic": format!("benchmark:{B}"), "reason": "The pilot requires direct approval in Codex."})).await;
    assert_eq!((&left["ok"], &now(&s, B).await["state"]), (&json!(true), &json!("your_turn")), "{left}");
    s.call("rae", "report_run_progress", json!({"run_id": "opus-3", "phase": "agent working", "items_done": 2})).await;
    assert_eq!(now(&s, B).await["state"], "agent_working");
}

/// The task that fixes what a review found: it names each item with its note, and ends with the corrected version published.
fn is_the_fixing_task(task: &Value, title: &str, items: &[(&str, &str)]) {
    assert_eq!(task["title"], title, "{task}");
    let text = task["what_you_need_to_know"].as_str().unwrap();
    for (id, note) in items {
        assert!(text.contains(&format!("- `{id}`: {note}")), "{id} with its note: {text}");
    }
    let ids: Vec<&str> = items.iter().map(|i| i.0).collect();
    let count = if ids.len() == 1 { "1 item".to_string() } else { format!("{} items", ids.len()) };
    assert_eq!(task["so_far"], json!(format!("{count} to fix or drop: {}", ids.join(", "))), "{task}");
    let calls: Vec<&str> = task["calls_to_make"].as_array().unwrap().iter().map(|c| c["tool"].as_str().unwrap()).collect();
    assert_eq!(calls, ["update_benchmark", "create_benchmark_version"], "{task}");
    assert!(task["success"].as_str().unwrap().contains("create_benchmark_version"), "{task}");
}

/// Seen live on 31 December: with all fourteen items reviewed and five unfair, the build went on asking for the review.
#[tokio::test]
async fn once_every_item_is_reviewed_the_task_is_to_fix_the_unfair_ones_and_publish() {
    let s = world(9).await;
    let db = LedgerDb::open(s.db_file()).unwrap();
    db.update_build(B, |b| Ok(drop(b.reviews.get_mut("item_review").unwrap().remove("hid_02")))).unwrap();
    let unfair = |id: &str, note: &str| {
        s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": [judged(id, "task_says_enough", "severe", note)]}))
    };
    let notes = ["The task never names the label.", "The task never names the format."];
    let lines = notes.map(|n| format!("severe, \"The task says enough\": {n}"));
    let items = [("hid_01", lines[0].as_str()), ("hid_02", lines[1].as_str())];

    let first = unfair(items[0].0, notes[0]).await;
    assert!(first["next"].as_str().unwrap().starts_with("This check is not finished: 5 of 6 items checked"), "{first}");
    let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await;
    assert_eq!(read["task"]["title"], "Check every item is fair", "{read}");

    let last = unfair(items[1].0, notes[1]).await;
    assert_eq!((&last["turn"], &last["next"]), (&json!("agent"), &json!("Your next task is in next_task.")), "{last}");
    is_the_fixing_task(&last["next_task"], "Fix or drop the unfair items", &items);
    let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await;
    is_the_fixing_task(&read["task"], "Fix or drop the unfair items", &items);
    assert_eq!(now(&s, B).await["doing"], "2 items to fix or drop: hid_01, hid_02");

    let queue = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "item_review"})).await["queues"][0].clone();
    let next = queue["next"].as_str().unwrap();
    assert!(next.contains("2 items to fix or drop: hid_01, hid_02") && next.contains("read_benchmark_build"), "{queue}");
    assert!(queue["how_to_review"].get("then").is_none(), "nothing is left to send: {queue}");

    let published = s.call("rae", "create_benchmark_version", json!({"benchmark_id": B, "version": "v2", "reason": "Fixed hid_01 and hid_02"})).await;
    assert_eq!(published["current_version"], "v2", "{published}");
    let review = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "criterion_id": "ITEM-REVIEW"})).await;
    assert_eq!(review["criterion"]["why"], "0 of 6 items checked", "{review}");
    assert_ne!(review["task"]["title"], "Fix or drop the unfair items", "{review}");
}

/// Also when the owner judged it, what was found broken is the agent's to fix.
#[tokio::test]
async fn a_never_passed_item_found_broken_is_the_agents_to_fix_and_publish() {
    let s = world(9).await;
    let send = |queue: &str, reviews: Value| s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": queue, "as": "human", "reviews": reviews}));
    let outcomes = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "pilot_audit"})).await["queues"][0]["entries"].clone();
    let right: Vec<Value> = outcomes.as_array().unwrap().iter().map(|e| json!({"entry_id": e["entry_id"], "verdict": "outcome_right"})).collect();
    let audited = send("pilot_audit", json!(right)).await;
    assert_eq!((&audited["turn"], &audited["next_task"]["title"]), (&json!("agent"), &json!("Decide on the items no baseline run passed")), "{audited}");

    let note = "The fixture lacks the metric the task names.";
    let broken = send("dead_items", json!([{"entry_id": "hid_04", "verdict": "broken", "note": note}])).await;
    assert_eq!(broken["turn"], "agent", "{broken}");
    is_the_fixing_task(&broken["next_task"], "Fix or drop the broken items", &[("hid_04", note)]);
    let now = now(&s, B).await;
    assert_ne!(now["state"], "your_turn", "{now}");
    assert_eq!(now.get("doing").or(now.get("action")), Some(&json!("1 item to fix or drop: hid_04")), "{now}");
}

/// A recorded verdict is read back with its findings, over MCP and as the page reads it.
#[tokio::test]
async fn the_review_queue_returns_the_findings_of_each_verdict() {
    let s = world(9).await;
    let review = json!([judged("hid_01", "task_says_enough", "severe", "The tests require a label the task never names.")]);
    s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "item_review", "reviews": review.clone()})).await;
    let over_mcp = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "item_review"})).await;
    let page = rest(&s, Via::Nobody, "GET", &format!("/api/v1/benchmarks/{B}/build/reviews/item_review"), None).await;
    for read in [over_mcp, page] {
        let entries = read["queues"][0]["entries"].as_array().unwrap();
        let of = |id: &str| entries.iter().find(|e| e["entry_id"] == id).unwrap();
        assert_eq!((&of("hid_01")["verdict"], &of("hid_01")["note"]), (&json!("unfair"), &json!(TRIED)), "{read}");
        assert_eq!((&of("hid_01")["findings"], &of("vis_01")["findings"]), (&review[0]["findings"], &json!([])), "{read}");
        assert_eq!((&of("vis_01")["verdict"], of("vis_01").get("note")), (&json!("fair"), Some(&Value::Null)), "{read}");
    }
}

#[tokio::test]
async fn a_write_up_goes_back_and_forth_until_the_owner_accepts_it() {
    let s = world(10).await;
    let b = json!({"benchmark_id": B});
    let shown = s.call("rae", "set_build_activity", json!({"benchmark_id": B, "note": "Reading the repo"})).await;
    assert_eq!(shown, json!({"ok": true, "applied": true, "benchmark_id": B, "note": "Reading the repo"}));
    assert_eq!(now(&s, B).await["note"], "Reading the repo");

    let ask = |text: &str| json!({"benchmark_id": B, "text": text});
    let not_hers = s.call("ana", "request_writeup_change", ask("Shorter.")).await;
    assert_eq!((&not_hers["code"], &not_hers["reason"]), (&json!("not_owner"), &json!("only rae asks for changes to this write-up")));
    assert_eq!(s.call("rae", "request_writeup_change", ask(" ")).await["code"], "missing_text");
    let asked = s.call("rae", "request_writeup_change", ask("Make one of the examples an alerting rule.")).await;
    assert_eq!((&asked["turn"], &asked["next_task"]["title"]), (&json!("agent"), &json!("Apply the owner's change to the write-up")), "{asked}");
    let too_soon = s.call("rae", "accept_writeup", b.clone()).await;
    assert_eq!((&too_soon["code"], &too_soon["details"]["pending"]["by"]), (&json!("change_pending"), &json!("rae")), "{too_soon}");

    let markdown = "# promql-fix\n\n## What it measures\n\nRepair a broken PromQL query so it returns the intended series, given the error.\n\n\
        ## Two examples\n\n### Wrong label\n\nA query sums over a label the metric does not have.\n\n### An alerting rule\n\nAn alert never fires.\n\n## How far the claim goes\n\nGenerality: task\n\n\
        ## How to read a score\n\nThe share of hidden items repaired.\n\n## Sources\n\n- README.md\n";
    let filed = s.call("rae", "submit_writeup", json!({"benchmark_id": B, "commit": "ccc3330", "markdown": markdown})).await;
    assert_eq!((&filed["lint"], &filed["revision"], &filed["turn"]), (&json!("passed"), &json!(2), &json!("owner")), "{filed}");
    let accepted = s.call("rae", "accept_writeup", b.clone()).await;
    assert_eq!(accepted["applied"], true, "{accepted}");
    let full = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "detail": "full"})).await;
    assert_eq!(full["writeup"], json!({"revision": 2, "rounds_of_changes": 1, "accepted": true, "pending": null}));
    assert_eq!(full["steps"][0]["status"], "done", "{full}");
}

/// What rae answers to an output of lit-review in the sim, going by its rubric: with the judge except on three, and one skipped.
fn label(entry: &Value) -> Value {
    let output = entry["output"].as_str().unwrap();
    let verdict = if output.contains("does not name") {
        "cant_tell"
    } else if output.ends_with("Okafor 2025.") {
        "pass"
    } else {
        "fail"
    };
    json!({"entry_id": entry["entry_id"], "verdict": verdict})
}

#[tokio::test]
async fn the_judges_verdicts_stay_on_the_server_until_a_person_has_labelled_enough() {
    let s = world(9).await;
    let queue = "/api/v1/benchmarks/lit-review/build/reviews/judge_labels";
    let args = |more: Value| {
        let mut args = json!({"benchmark_id": "lit-review", "queue": "judge_labels"});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let offered = s.call("rae", "read_review_queue", args(json!({}))).await;
    let labels: Vec<Value> = offered["queues"][0]["entries"].as_array().unwrap().iter().map(label).collect();
    assert_eq!(labels.len(), 34);
    // an agent neither labels nor is handed the labelling
    let by_agent = s.call("rae", "submit_review", args(json!({"reviews": labels[..1]}))).await;
    assert_eq!((&by_agent["code"], &by_agent["details"]["queue"]), (&json!("person_only"), &json!("judge_labels")), "{by_agent}");
    assert_eq!(s.call("rae", "hand_review_to_agent", args(json!({}))).await["code"], "person_only");

    // ana does not own the benchmark: any signed-in person may label
    let ana = sign_in_browser(&s, "ana");
    let sent = rest(&s, Via::Browser(&ana), "POST", queue, Some(json!({"as": "human", "reviews": labels[..30]}))).await;
    assert_eq!((&sent["recorded"], &sent["by_kind"]), (&json!(30), &json!("human")), "{sent}");
    assert!(sent["next"].as_str().unwrap().contains("29 of 30 outputs labelled") && sent.get("next_task").is_none(), "{sent}");
    let build = "/api/v1/benchmarks/lit-review/build?detail=full&criterion_id=JUDGE-LABELS";
    let mut answers = vec![sent, s.call("rae", "read_review_queue", args(json!({}))).await];
    for path in [queue, build] {
        answers.push(rest(&s, Via::Browser(&ana), "GET", path, None).await);
    }
    for a in &answers {
        assert!(!a.to_string().contains("judge_verdict"), "the judge's verdict got out: {a}");
    }
    let observed = &answers[3]["criterion"]["observed"];
    assert_eq!((&observed["labelled"], &observed["skipped"]), (&json!(29), &json!(1)), "{observed}");
    assert!(["agree", "kappa", "disagreements"].iter().all(|k| observed[k].is_null()), "{observed}");

    let last = rest(&s, Via::Browser(&ana), "POST", queue, Some(json!({"reviews": labels[30..31]}))).await;
    assert_eq!((&last["by_kind"], &last["now_at"]), (&json!("human"), &json!("Step 7 of 7: Sensitivity, task 2 of 3")), "{last}");
    let read = rest(&s, Via::Nobody, "GET", queue, None).await;
    let entries = read["queues"][0]["entries"].as_array().unwrap();
    assert!(entries.iter().all(|e| e["reviewed"] == json!(e.get("judge_verdict").is_some())), "{read}");
    assert_eq!((&entries[4]["verdict"], &entries[4]["judge_verdict"], &entries[4]["by"]), (&json!("fail"), &json!("pass"), &json!("ana")));
    let observed = rest(&s, Via::Nobody, "GET", build, None).await["criterion"]["observed"].clone();
    assert_eq!((&observed["agree"], &observed["disagreements"]), (&json!(27), &json!(["lit-pilot-4/vis_02", "lit-pilot-9/hid_03", "lit-pilot-7/hid_02"])), "{observed}");
    assert!(observed["kappa"].as_f64().unwrap() > 0.7, "{observed}");
}

#[tokio::test]
async fn a_verdict_the_queue_cannot_take_stores_nothing_and_a_second_one_replaces_the_first() {
    let s = world(9).await;
    let send = |queue: &str, reviews: Value| json!({"benchmark_id": B, "queue": queue, "reviews": reviews});
    let one = |entry: &str, verdict: &str| json!([{"entry_id": "hid_04", "verdict": "hard_but_valid", "note": "Fine"}, {"entry_id": entry, "verdict": verdict}]);
    for (args, code, reason) in [
        (send("dead_items", json!([])), "no_reviews", "reviews is empty"),
        (send("dead_items", one("vis_01", "broken")), "unknown_entry", "vis_01 is not in the dead_items queue for v1"),
        (send("dead_items", one("hid_04", "fair")), "unknown_verdict", "dead_items takes: hard_but_valid, broken"),
        (send("dead_items", one("hid_04", "broken")), "note_required", "a broken verdict needs a note"),
        (send("judge_labels", one("hid_04", "pass")), "not_applicable", "judge_labels does not apply to a binary_battery benchmark"),
    ] {
        let r = s.call("rae", "submit_review", args).await;
        assert_eq!((&r["ok"], &r["code"], &r["reason"]), (&json!(false), &json!(code), &json!(reason)), "{r}");
    }
    let read = || s.call("ana", "read_review_queue", json!({"benchmark_id": B, "queue": "dead_items"}));
    assert_eq!(read().await["queues"][0]["reviewed"], 0);
    let none = s.call("ana", "read_review_queue", json!({"benchmark_id": B, "queue": "judge_labels"})).await;
    assert_eq!(none["queues"], json!([]), "a test battery has no judge to check");

    let verdict = |v: &str| send("dead_items", json!([{"entry_id": "hid_04", "verdict": v, "note": "Looked at it"}]));
    let check = async |id: &str| s.call("ana", "read_benchmark_build", json!({"benchmark_id": B, "criterion_id": id})).await["criterion"].clone();
    let broken = s.call("rae", "submit_review", verdict("broken")).await;
    assert!(!broken["next"].as_str().unwrap().contains("read_review_queue"), "every entry has its verdict: {broken}");
    assert_eq!(check("DEAD-ITEMS").await["why"], "1 item to fix or drop: hid_04");
    let hard = s.call("ana", "submit_review", verdict("hard_but_valid")).await;
    assert_eq!(hard["applied"], true, "{hard}");
    let q = read().await["queues"][0].clone();
    assert_eq!((&q["by_kind"], &q["entries"][0]["verdict"], &q["entries"][0]["by"]),
        (&json!({"human": 0, "agent": 1}), &json!("hard_but_valid"), &json!("ana")), "{q}");
}

/// Older pages and plugins hand a review over, though it is the agent's already: that is accepted and changes nobody's turn.
#[tokio::test]
async fn the_owner_hands_a_review_on_and_working_it_in_the_app_is_no_sign_of_an_agent() {
    let s = world(9).await;
    let reviews = format!("/api/v1/benchmarks/{B}/build/reviews/pilot_audit");
    let session = sign_in_browser(&s, "rae");
    let not_hers = s.call("ana", "hand_review_to_agent", json!({"benchmark_id": B, "queue": "pilot_audit"})).await;
    assert_eq!((&not_hers["code"], &not_hers["reason"]), (&json!("not_owner"), &json!("only rae hands a review on")), "{not_hers}");
    assert_eq!(now(&s, B).await["state"], "no_agent", "the review is the agent's, and none is there");

    let seen = || LedgerDb::open(s.db_file()).unwrap().get_build(B).unwrap().unwrap().agent;
    let before = seen();
    let opened = rest(&s, Via::Browser(&session), "GET", &reviews, None).await;
    assert_eq!(opened["queues"][0]["pending"], 6, "{opened}");
    let one = json!({"as": "human", "reviews": [{"entry_id": "pilot-1/vis_01", "verdict": "outcome_right"}]});
    assert_eq!(rest(&s, Via::Browser(&session), "POST", &reviews, Some(one)).await["by_kind"], "human");
    let handed = rest(&s, Via::Browser(&session), "POST", &format!("{reviews}/hand-to-agent"), Some(json!({"as": "human"}))).await;
    assert_eq!((&handed["applied"], &handed["queue"], &handed["turn"]), (&json!(true), &json!("pilot_audit"), &json!("agent")), "{handed}");
    let said = json!({"benchmark_id": B, "queue": "pilot_audit", "as": "human"});
    assert_eq!(s.call("rae", "hand_review_to_agent", said).await["applied"], true);
    assert_eq!(seen(), before, "the owner's clicks are not the agent's");

    let read = s.call("rae", "read_review_queue", json!({"benchmark_id": B, "queue": "pilot_audit"})).await;
    assert_eq!((&read["queues"][0]["handed_to_agent"], &read["queues"][0]["by_kind"]), (&json!(true), &json!({"human": 1, "agent": 0})), "{read}");
    assert_eq!(seen(), before, "a read is nobody's sign of life");
    let one = json!({"benchmark_id": B, "queue": "pilot_audit", "reviews": [{"entry_id": "pilot-1/vis_02", "verdict": "outcome_right"}]});
    assert_eq!(s.call("rae", "submit_review", one).await["by_kind"], "agent");
    assert_ne!(seen(), before, "an agent's verdict is its sign of life");
    assert_eq!(now(&s, B).await["state"], "agent_working");
}

/// The events of one benchmark, as they arrive.
fn listen(s: &Server) -> Arc<Mutex<String>> {
    let seen = Arc::new(Mutex::new(String::new()));
    let (out, url) = (seen.clone(), s.url(&format!("/api/v1/events?benchmark_id={B}")));
    tokio::spawn(async move {
        let mut answer = reqwest::get(url).await.unwrap();
        out.lock().unwrap().push_str("open\n");
        while let Ok(Some(chunk)) = answer.chunk().await {
            out.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk));
        }
    });
    seen
}

async fn until(what: &str, seen: &Mutex<String>, there: impl Fn(&str) -> bool) {
    for _ in 0..100 {
        if there(&seen.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: {}", seen.lock().unwrap());
}

#[tokio::test]
async fn every_write_tells_the_page_and_a_second_read_does_not() {
    let s = world(9).await;
    let seen = listen(&s);
    until("the feed is open", &seen, |t| t.starts_with("open")).await;
    let told = |t: &str| t.matches("event: ledger.updated").count().min(t.matches("benchmark_build").count());
    s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await;
    let on = |more: Value| {
        let mut args = json!({"benchmark_id": B});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let writes = [
        ("set_build_activity", on(json!({"note": "Looking"}))),
        ("configure_benchmark_build", on(json!({"measures": "Query repair."}))),
        ("record_build_evidence", on(json!({"criterion_id": "ISOLATION", "evidence": {"how_checked": "Two containers", "ref": "docs/ISOLATION.md"}}))),
        ("waive_build_criterion", on(json!({"criterion_id": "DEAD-ITEMS", "reason": "A stretch item."}))),
        ("submit_review", on(json!({"queue": "pilot_audit", "reviews": [{"entry_id": "pilot-1/vis_01", "verdict": "outcome_right"}]}))),
        ("hand_review_to_agent", on(json!({"queue": "pilot_audit"}))),
        ("request_writeup_change", on(json!({"text": "Shorter."}))),
    ];
    for (tool, args) in writes {
        s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await;
        let before = told(&seen.lock().unwrap());
        let done = s.call("rae", tool, args).await;
        assert_eq!(done["applied"], true, "{tool}: {done}");
        until(tool, &seen, |t| told(t) == before + 1).await;
    }
}

#[tokio::test]
async fn a_new_version_keeps_the_write_up_and_asks_for_the_evidence_again() {
    let s = world(9).await;
    let ledger = || {
        let scorers = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers");
        LedgerService::new(Arc::new(LedgerDb::open(s.db_file()).unwrap()), Arc::new(ScorerEngine::new(scorers)))
    };
    assert_eq!(ledger().build_readiness(B).unwrap(), Some("pilot_ready"));
    assert_eq!(ledger().build_readiness("promql").unwrap(), None);
    let below = |level: Option<&str>, stage: &str| LedgerService::below_standard(level, Some(stage));
    assert!(below(Some("pilot_ready"), "scored") && !below(Some("pilot_ready"), "pilot"));
    assert!(!below(Some("scored_ready"), "scored") && !below(None, "scored"));

    s.call("rae", "create_benchmark_version", json!({"benchmark_id": B, "version": "v2", "reason": "Fixed the grader."})).await;
    let build = ledger().build_on_new_version(B, "v1").unwrap().unwrap();
    let redo: Vec<&str> = build["to_redo"].as_array().unwrap().iter().map(|r| r["criterion_id"].as_str().unwrap()).collect();
    assert!(redo.starts_with(&["REFERENCE-SOLUTIONS", "ISOLATION"]) && redo.contains(&"ITEM-REVIEW"), "{redo:?}");
    assert_eq!(build["to_redo"][0]["status"], "stale", "{build}");
    assert!(build["note"].as_str().unwrap().contains("recorded on v1 do not count for v2"), "{build}");
    assert_eq!(ledger().build_readiness(B).unwrap(), Some("draft"));
    assert!(ledger().build_on_new_version("promql", "v1").unwrap().is_none());
}

#[tokio::test]
async fn a_build_started_for_the_owners_question_puts_the_benchmark_in_it() {
    let s = world(8).await;
    s.call("rae", "create_research_question", json!({"question_id": "Q-FIX", "title": "What repairs queries best?"})).await;
    let started = s.call("rae", "create_benchmark_build", json!({"benchmark_id": B, "question_id": "Q-FIX"})).await;
    assert_eq!(started["purpose"], json!({"question_id": "Q-FIX", "theory_id": null, "linked": true}), "{started}");
    let q = rest(&s, Via::Nobody, "GET", "/api/v1/questions/Q-FIX", None).await;
    assert!(q["benchmark_ids"].as_array().unwrap().contains(&json!(B)), "{q}");
}

/// The task a write leaves, as "step > title".
fn task_after(r: &Value) -> String {
    let t = [&r["next_task"], &r["task"], &r["build"]["next_task"]].into_iter().find(|t| t.is_object()).unwrap_or(&Value::Null);
    format!("{} > {}", t["step"].as_str().unwrap_or_default().trim_start_matches("Step "), t["title"].as_str().unwrap_or_default())
}

/// Takes a benchmark nobody seeded anything for from create_benchmark to version 1, and answers with the task each step
/// left. `judged`: a judge scores it, and a person labels its outputs in the web app.
async fn build_from_nothing(s: &Server, id: &str, judged: bool) -> Vec<String> {
    let args = |more: Value| {
        let mut args = json!({"benchmark_id": id});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let call = async |tool: &str, more: Value| {
        let r = s.call("rae", tool, args(more)).await;
        assert!(r["ok"] != json!(false) && r.get("error").is_none(), "{tool}: {r}");
        r
    };
    let ids = ["vis_01", "hid_01", "hid_02", "hid_03", "hid_04"];
    let split = |id: &str| if id.starts_with("hid") { "hidden" } else { "visible" };
    let items: Vec<Value> = ids.iter().map(|id| {
        let mut item = json!({"item_id": id, "split": split(id)});
        if judged {
            (item["task"], item["rubric"]) = (json!(format!("Task {id}")), json!("Pass if it is right."));
        }
        item
    }).collect();
    let code = json!({"repo": "rae/lit-review", "commit": "e4f5a6b"});
    let evidence = |criterion: &str, mut fields: Value| {
        fields["ref"] = json!("rae/lit-review@e4f5a6b: logs/");
        json!({"criterion_id": criterion, "evidence": fields})
    };
    let mut trail = Vec::new();
    // what the list and the benchmark itself say of the build, beside the status
    let said = async || {
        let list = s.call("rae", "list_benchmarks", json!({"limit": 100})).await;
        let row = list["benchmarks"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == id).unwrap().clone();
        let one = s.call("rae", "get_benchmark", json!({"benchmark_id": id})).await;
        assert_eq!((&row["status"], &row["still_being_built"]), (&one["status"], &one["still_being_built"]), "{row} {one}");
        assert_eq!(one["status"], "active", "{one}");
        one["still_being_built"].clone()
    };

    let (class, scorer) = if judged { ("judge_rubric", "lit_discovery_eval") } else { ("binary_battery", "jeffreys_net_bits") };
    call("create_benchmark", json!({"measurement_class": class, "official_scorer": scorer})).await;
    assert_eq!(said().await, Value::Null, "no build yet");
    trail.push(task_after(&call("create_benchmark_build", json!({})).await));
    assert_eq!(said().await, "Still being built: not ready for scored runs. Now at Step 1 of 7: Write-up. Call read_benchmark_build for what is left.");
    let markdown = format!("# {id}\n\n## What it measures\n\nRewrite a slow SQL query so it runs faster and still returns the same rows.\n\n\
        ## Two examples\n\n### A missing index hint\n\nThe rewrite is faster.\n\n### A repeated subquery\n\nThe rows stay the same.\n\n## How far the claim goes\n\nGenerality: task\n\n\
        ## How to read a score\n\nThe share of hidden items passed.\n\n## Sources\n\n- README.md\n");
    trail.push(task_after(&call("submit_writeup", json!({"markdown": markdown})).await));
    trail.push(task_after(&call("accept_writeup", json!({})).await));
    trail.push(task_after(&call("configure_benchmark_build", json!({"pilot_model": "claude-sonnet-5"})).await));

    // the items, which nothing else has told the ledger of
    let listed = call("update_benchmark", json!({"code_ref": code, "items": items})).await;
    assert_eq!(listed["items"], json!({"total": 5, "hidden": 4}), "{listed}");
    trail.push(task_after(&listed));
    trail.push(task_after(&call("record_build_evidence", evidence("REFERENCE-SOLUTIONS", json!({"solutions_written": 5}))).await));
    trail.push(task_after(&call("record_build_evidence", evidence("REFERENCE-SOLUTIONS", json!({"items_with_reference": 5}))).await));
    trail.push(task_after(&call("record_build_evidence", evidence("ISOLATION", json!({"how_checked": "Looked from inside the sandbox"}))).await));
    let fair: Vec<Value> = ids.iter().map(|id| json!({"entry_id": id, "note": TRIED, "verdict": "fair"})).collect();
    trail.push(task_after(&call("submit_review", json!({"queue": "item_review", "reviews": fair})).await));
    for (control, rate) in [("oracle_pass_rate", 1), ("noop_pass_rate", 0), ("valid_alternative_pass_rate", 1), ("lazy_patch_pass_rate", 0)] {
        trail.push(task_after(&call("record_build_evidence", evidence("GRADER-CONTROLS", json!({control: rate}))).await));
    }

    for i in 1..=10 {
        let run = format!("{id}-{i}");
        let outcomes: Vec<Value> = ids.iter().enumerate().map(|(j, item)| {
            let mut o = json!({"item_id": item, "split": split(item), "status": if (i + j) % 2 == 1 { "passed" } else { "failed" }});
            if judged {
                o["output"] = json!(format!("Answer {i} to {item}"));
            }
            o
        }).collect();
        call("record_run", json!({"run_id": run, "arm": "CONTROL", "model": "claude-sonnet-5", "status": "running",
            "tags": {"stage": "pilot"}, "code_ref": code})).await;
        for (tool, more) in [("append_run_outcomes", json!({"run_id": run, "outcomes": outcomes})), ("complete_run", json!({"run_id": run}))] {
            let r = s.call("rae", tool, more).await;
            assert!(r["ok"] != json!(false) && r.get("error").is_none(), "{tool}: {r}");
        }
    }
    trail.push(task_after(&call("read_benchmark_build", json!({})).await));
    let right: Vec<Value> = ids.iter().map(|item| json!({"entry_id": format!("{id}-1/{item}"), "verdict": "outcome_right"})).collect();
    trail.push(task_after(&call("submit_review", json!({"queue": "pilot_audit", "reviews": right})).await));

    if judged {
        let read = call("read_review_queue", json!({"queue": "judge_labels"})).await;
        let entries = read["queues"][0]["entries"].as_array().unwrap().clone();
        assert_eq!(entries.len(), 34);
        for e in &entries {
            let (run, item) = e["entry_id"].as_str().unwrap().split_once('/').unwrap();
            assert_ne!(run, format!("{id}-1"), "the grader check shows the verdicts of the first run");
            let i = run.rsplit_once('-').unwrap().1;
            assert_eq!((&e["output"], &e["task"]), (&json!(format!("Answer {i} to {item}")), &json!(format!("Task {item}"))), "{e}");
        }
        let person = sign_in_browser(s, "rae");
        let path = format!("/api/v1/benchmarks/{id}/build/reviews/judge_labels");
        let send = async |entries: &[Value], verdict: &str| {
            let reviews: Vec<Value> = entries.iter().map(|e| json!({"entry_id": e["entry_id"], "verdict": verdict})).collect();
            rest(s, Via::Browser(&person), "POST", &path, Some(json!({"as": "human", "reviews": reviews}))).await
        };
        // each output the person cannot call is made up for by another
        let skipped = send(&entries[..5], "cant_tell").await;
        assert_eq!(skipped["recorded"], 5, "{skipped}");
        let read = call("read_review_queue", json!({"queue": "judge_labels"})).await;
        let entries = read["queues"][0]["entries"].as_array().unwrap().clone();
        assert_eq!(entries.len(), 39);
        let open: Vec<Value> = entries.into_iter().filter(|e| e["reviewed"] == false).collect();
        trail.push(task_after(&send(&open[..30], "pass").await));
    }
    trail.push(task_after(&call("update_benchmark", json!({"inference_engine": "hodges_lehmann"})).await));
    call("update_benchmark", json!({"delta_min": 0.1, "reason": "The smallest gain worth switching for"})).await;
    let full = call("read_benchmark_build", json!({"detail": "full"})).await;
    assert_eq!((&full["readiness"], &full["blocking"], &full["benchmark_rev"], &full["now"]["state"]),
        (&json!("scored_ready"), &json!([]), &json!("v1"), &json!("done")), "{full}");
    assert_eq!(said().await, Value::Null, "a finished build reads as it did before");
    trail
}

/// The way from create_benchmark to version 1 for a test battery, as the sim gives it for the same calls.
const FROM_NOTHING: [&str; 16] = [
    "1 of 7: Write-up > Write the write-up file",
    "1 of 7: Write-up > Read the draft write-up",
    "2 of 7: Scoring setup > Confirm how the benchmark is scored",
    "3 of 7: Tasks, task 1 of 6 > List the items and hold some back",
    "3 of 7: Tasks, task 2 of 6 > Write a reference solution for every item",
    "3 of 7: Tasks, task 3 of 6 > Run every reference solution through its grader",
    "3 of 7: Tasks, task 4 of 6 > Check the answers cannot be reached",
    "3 of 7: Tasks, task 6 of 6 > Check every item is fair",
    "4 of 7: Grader, task 1 of 4 > Grader control 1 of 4: the reference solution passes",
    "4 of 7: Grader, task 2 of 4 > Grader control 2 of 4: a do-nothing agent fails",
    "4 of 7: Grader, task 3 of 4 > Grader control 3 of 4: a valid alternative passes",
    "4 of 7: Grader, task 4 of 4 > Grader control 4 of 4: a lazy patch fails",
    "5 of 7: Pilot runs, task 1 of 3 > Run one baseline run and read it",
    "6 of 7: Review, task 1 of 2 > Check the grader against one baseline run",
    "7 of 7: Sensitivity, task 2 of 3 > Choose how results are compared",
    "7 of 7: Sensitivity, task 3 of 3 > Set the smallest effect worth reporting",
];

#[tokio::test]
async fn a_benchmark_goes_from_nothing_to_version_1_through_tool_calls_alone() {
    let s = world(8).await;
    assert_eq!(build_from_nothing(&s, "sql-speed", false).await, FROM_NOTHING);
    // the same with a judge, whose outputs a person labels in step 6
    let mut judged = FROM_NOTHING.map(String::from).to_vec();
    judged[13] = "6 of 7: Review, task 1 of 3 > Check the grader against one baseline run".into();
    judged.insert(14, "6 of 7: Review, task 3 of 3 > Label 30 outputs to check the judge".into());
    assert_eq!(build_from_nothing(&s, "sql-review", true).await, judged);
}

#[tokio::test]
async fn the_items_of_a_version_change_only_with_a_new_one_once_something_rests_on_them() {
    let s = world(8).await;
    let id = "sql-speed";
    let item = |id: &str, split: &str| json!({"item_id": id, "split": split});
    let new = |items: Value| json!({"benchmark_id": id, "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits", "items": items});
    for (items, reason) in [
        (json!([]), "items is empty: list every item of this version as {item_id, split}"),
        (json!([item(" ", "hidden")]), "every item needs an item_id"),
        (json!([item("a", "hidden"), item("a", "visible")]), "item a is listed twice"),
        (json!([item("a", "eval")]), "item a needs a split: hidden or visible"),
    ] {
        let r = s.call("rae", "create_benchmark", new(items)).await;
        assert_eq!((&r["code"], &r["reason"], &r["details"]["field"]), (&json!("items_invalid"), &json!(reason), &json!("items")), "{r}");
    }
    let made = s.call("rae", "create_benchmark", new(json!([item("a", "hidden"), item("b", "visible")]))).await;
    assert_eq!((&made["ok"], &made["items"]), (&json!(true), &json!({"total": 2, "hidden": 1})), "{made}");

    let set = |items: Value| s.call("rae", "update_benchmark", json!({"benchmark_id": id, "items": items}));
    let abc = json!([item("a", "hidden"), item("b", "visible"), item("c", "hidden")]);
    assert_eq!(set(abc.clone()).await["items"], json!({"total": 3, "hidden": 2}), "nothing rests on the list yet");
    let run = s.call("rae", "record_run", json!({"run_id": "sql-1", "benchmark_id": id, "arm": "CONTROL", "model": "claude-sonnet-5",
        "code_ref": {"repo": "rae/lit-review", "commit": "e4f5a6b"}, "outcomes": [{"item_id": "a", "split": "hidden", "status": "passed"}]})).await;
    assert_eq!(run["ok"], true, "{run}");
    let ab = json!([item("a", "hidden"), item("b", "visible")]);
    let refused = set(ab.clone()).await;
    assert_eq!((&refused["code"], &refused["details"]), (&json!("items_in_use"), &json!({"benchmark_id": id, "benchmark_rev": "v1"})), "{refused}");
    // the same items, now with what they ask
    let mut asked = abc.clone();
    asked[0]["task"] = json!("Make the query fast");
    assert_eq!(set(asked.clone()).await["ok"], true);

    let db = LedgerDb::open(s.db_file()).unwrap();
    let publish = |more: Value| {
        let mut args = json!({"benchmark_id": id, "reason": "Redesigned"});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        s.call("rae", "create_benchmark_version", args)
    };
    let kept = publish(json!({"version": "v2"})).await;
    assert_eq!((&kept["current_version"], kept.get("items")), (&json!("v2"), None), "{kept}");
    assert_eq!(json!(db.benchmark_items(id).unwrap()), asked);
    let bad = publish(json!({"version": "v3", "items": []})).await;
    assert_eq!(bad["code"], "items_invalid", "{bad}");
    assert_eq!(db.get_benchmark(id).unwrap().unwrap().current_version, "v2", "a refused list publishes nothing");
    let replaced = publish(json!({"version": "v3", "items": ab})).await;
    assert_eq!(replaced["items"], json!({"total": 2, "hidden": 1}), "{replaced}");
    assert_eq!(json!(db.benchmark_items(id).unwrap()), ab);
}

/// What wakes an agent that waits for the owner: a person's act in the web app, and never an agent's own.
#[tokio::test]
async fn only_a_persons_act_on_a_build_is_the_owners_answer() {
    let s = world(10).await;
    let seen = listen(&s);
    until("the feed is open", &seen, |t| t.starts_with("open")).await;
    s.call("rae", "set_build_activity", json!({"benchmark_id": B, "note": "Reading the repo"})).await;
    s.call("rae", "request_writeup_change", json!({"benchmark_id": B, "text": "From the agent."})).await;
    until("the agent's writes are told", &seen, |t| t.contains("ledger.updated")).await;
    assert!(!seen.lock().unwrap().contains("build.owner_acted"));

    let path = format!("/api/v1/benchmarks/{B}/build/writeup/change-request");
    let asked = rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(json!({"text": "Shorter, please."}))).await;
    assert_eq!(asked["applied"], true, "{asked}");
    until("the owner's answer", &seen, |t| t.contains("event: build.owner_acted")).await;
    let text = seen.lock().unwrap().clone();
    let line = text.split("event: build.owner_acted").nth(1).unwrap().lines().find_map(|l| l.strip_prefix("data: ")).unwrap().to_string();
    let told: Value = serde_json::from_str(&line).unwrap();
    assert_eq!((&told["benchmark_id"], &told["turn"], &told["next_task"]), (&json!(B), &json!("agent"), &json!("Apply the owner's change to the write-up")), "{told}");
}

/// The scoring and sensitivity steps are set on the benchmark itself; a person's change there is the owner's answer too.
#[tokio::test]
async fn a_person_who_changes_what_the_build_reads_has_acted_on_it() {
    let s = world(9).await;
    let seen = listen(&s);
    until("the feed is open", &seen, |t| t.starts_with("open")).await;
    let one = format!("/api/v1/benchmarks/{B}");
    let acts = || seen.lock().unwrap().matches("event: build.owner_acted").count();
    let changed = s.call("rae", "update_benchmark", json!({"benchmark_id": B, "delta_min": 0.05})).await;
    assert_eq!(changed["ok"], true, "{changed}");
    let (class, control) = (json!({"measurement_class": "binary_battery"}), json!({"control_type": "stochastic"}));
    for (n, (path, body)) in [
        (one.clone(), json!({"delta_min": 0.04})),
        (one.clone(), json!({"inference_engine": "hodges_lehmann"})),
        (format!("{one}/class"), class),
        (format!("{one}/control-type"), control),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = rest(&s, Via::Client("rae", "theorycraft-studio"), "PATCH", &path, Some(body)).await;
        assert_ne!(answer["ok"], false, "{answer}");
        until("the owner's change is told", &seen, |t| t.matches("event: build.owner_acted").count() == n + 1).await;
    }
    let refused = rest(&s, Via::Client("ana", "theorycraft-studio"), "PATCH", &one, Some(json!({"delta_min": 0.01}))).await;
    assert_eq!(refused["code"], "not_owner", "{refused}");
    s.call("rae", "set_build_activity", json!({"benchmark_id": B, "note": "later"})).await;
    assert_eq!(acts(), 4, "an agent's change and a refused one are not the owner's");
}

/// Checking the items is the agent's own work, so its queue says so; a question makes the step in hand the owner's turn.
#[tokio::test]
async fn an_agent_asks_the_owner_on_the_build() {
    let s = world(10).await;
    let on = |more: Value| {
        let mut args = json!({"benchmark_id": B});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let queue = |q: &str| s.call("rae", "read_review_queue", on(json!({"queue": q})));
    assert_eq!(queue("item_review").await["queues"][0]["handed_to_agent"], true);
    assert_eq!(queue("dead_items").await["queues"][0]["handed_to_agent"], true);
    assert_eq!(s.call("rae", "read_review_queue", json!({"benchmark_id": "lit-review", "queue": "judge_labels"})).await["queues"][0]["handed_to_agent"], false);

    let none = s.call("rae", "answer_build_question", on(json!({"text": "Yes"}))).await;
    assert_eq!(none["code"], "no_question", "{none}");
    assert_eq!(s.call("rae", "ask_build_question", on(json!({"question": " "}))).await["code"], "missing_text");
    s.call("rae", "ask_build_question", on(json!({"question": "First try?"}))).await;
    let asked = s.call("rae", "ask_build_question", on(json!({"question": "Keep the paid items?", "options": ["Keep", "", "Replace"]}))).await;
    assert_eq!((&asked["turn"], &asked["question"]["options"]), (&json!("owner"), &json!(["Keep", "Replace"])), "{asked}");
    let at = now(&s, B).await;
    assert_eq!((&at["state"], &at["action"]), (&json!("your_turn"), &json!("Keep the paid items?")), "{at}");

    let path = format!("/api/v1/benchmarks/{B}/build/question/answer");
    let not_theirs = rest(&s, Via::Client("ana", "theorycraft-studio"), "POST", &path, Some(json!({"text": "Keep"}))).await;
    assert_eq!(not_theirs["code"], "not_owner", "{not_theirs}");
    let answered = rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(json!({"text": "Replace"}))).await;
    assert_eq!((&answered["turn"], &answered["question"]["answer"]["by_kind"]), (&json!("agent"), &json!("human")), "{answered}");
    let read = s.call("rae", "read_benchmark_build", on(json!({}))).await;
    assert_eq!(read["question"]["answer"]["text"], "Replace", "{read}");
    let kept = LedgerDb::open(s.db_file()).unwrap().get_build(B).unwrap().unwrap().questions;
    assert_eq!(kept.len(), 1, "a question asked again before the answer replaces the first");
}

/// The build of world 9 with this check in hand: what comes before it is waived.
async fn at_check(id: &str) -> (Server, &'static str) {
    let s = world(9).await;
    let bench = if id == "JUDGE-LABELS" { "lit-review" } else { B };
    LedgerDb::open(s.db_file())
        .unwrap()
        .update_build(bench, |b| {
            let before: &[&str] = match id {
                "CONSTRUCT" => {
                    b.writeup.accepted = false;
                    &[]
                }
                "SCORING-SETUP" => {
                    b.pilot_model = None;
                    &[]
                }
                "ENGINE" => &["PILOT-AUDIT", "DEAD-ITEMS", "ITEM-SPREAD"],
                "DELTA-MIN" => &["PILOT-AUDIT", "DEAD-ITEMS", "ITEM-SPREAD", "ENGINE"],
                _ => &[],
            };
            for w in before {
                b.waivers.insert(w.to_string(), Waiver { by: "rae".into(), reason: "Not what is tested.".into() });
            }
            b.agent = None;
            Ok(())
        })
        .unwrap();
    let at = now(&s, bench).await;
    let state = if id == "PILOT-AUDIT" { "no_agent" } else { "your_turn" };
    assert_eq!((&at["criterion_id"], &at["state"]), (&json!(id), &json!(state)), "{at}");
    (s, bench)
}

/// The agent asks on the page, and the owner answers there and does nothing else. The topic's worker had seen everything before.
async fn asked_and_answered(s: &Server, bench: &str, question: &str, answer: &str) -> Value {
    let asked = s.call("rae", "ask_build_question", json!({"benchmark_id": bench, "question": question})).await;
    assert_eq!(asked["turn"], "owner", "{asked}");
    let topic = json!({"topic": format!("benchmark:{bench}"), "worker": "worker-1"});
    assert_eq!(s.call("rae", "take_topic", topic).await["ok"], true);
    assert_eq!(inbox_of(s, bench).await, None, "the step is the owner's");
    let path = format!("/api/v1/benchmarks/{bench}/build/question/answer");
    rest(s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(json!({"text": answer}))).await
}

/// The benchmark in the inbox of its owner's agent.
async fn inbox_of(s: &Server, bench: &str) -> Option<Value> {
    let topics = s.call("rae", "read_my_inbox", json!({})).await["topics"].clone();
    topics.as_array().unwrap().iter().find(|t| t["topic"] == json!(format!("benchmark:{bench}"))).cloned()
}

/// Seen in the practice run of 31 December: the owner answered the agent's question about the comparison method, and for eight
/// minutes the page said it was the owner's turn while the agent slept.
#[tokio::test]
async fn an_answer_on_a_check_of_the_owners_is_the_agents_to_apply() {
    for (id, answer) in [
        ("CONSTRUCT", "Yes, I accept it."),
        ("SCORING-SETUP", "claude-opus-5"),
        ("JUDGE-LABELS", "Ana labels them."),
        ("ENGINE", "hodges_lehmann (recommended)"),
        ("DELTA-MIN", "0.05 absolute"),
    ] {
        let (s, bench) = at_check(id).await;
        let answered = asked_and_answered(&s, bench, "What do you want here?", answer).await;
        assert_eq!((&answered["applied"], &answered["turn"]), (&json!(true), &json!("agent")), "{id}: {answered}");
        assert_eq!(answered["next_task"]["title"], "Apply the owner's answer", "{id}: {answered}");
        let at = now(&s, bench).await;
        assert_eq!((&at["state"], &at["doing"]), (&json!("agent_working"), &json!(format!("Apply the owner's answer: {answer}"))), "{id}: {at}");
        // it wakes the coordinator, whose worker had seen the build before the answer
        let topic = inbox_of(&s, bench).await.unwrap_or_else(|| panic!("{id}: nothing waits for the agent"));
        assert_eq!((&topic["new"], &topic["waiting"][0]["kind"]), (&json!(true), &json!("build_task")), "{id}: {topic}");

        let read = s.call("rae", "read_benchmark_build", json!({"benchmark_id": bench})).await;
        let text = read["task"]["what_you_need_to_know"].as_str().unwrap();
        for part in ["What do you want here?", answer, "Do exactly what the answer says", "Ask again with ask_build_question only when the answer does not settle", "leave_topic"] {
            assert!(text.contains(part), "{id}: {part}: {text}");
        }
        assert!(!text.contains("If you are the agent, stop here"), "{id}: {text}");
        assert!(read["question"].get("stood").is_none() && read["question"].get("left").is_none(), "{id}: {read}");
        // what was seen is no news, so it does not wake the agent again and again
        s.call("rae", "take_topic", json!({"topic": format!("benchmark:{bench}"), "worker": "worker-1"})).await;
        assert_eq!(inbox_of(&s, bench).await.unwrap()["new"], false, "{id}");
    }
}

/// Seen in the practice run of 1 January: the owner answered on the page, and the agent's own app then refused to let it make the
/// call in the owner's name, so that they had to say the same again there. An option can carry the decision.
#[tokio::test]
async fn an_option_the_owner_picks_is_carried_out_as_their_own_decision() {
    for (id, option, sets, next) in [
        ("CONSTRUCT", "Accept the draft", json!({"accept_writeup": true}), "REFERENCE-SOLUTIONS"),
        ("SCORING-SETUP", "Use claude-opus-5 for the pilot", json!({"pilot_model": "claude-opus-5"}), ""),
        ("PILOT-AUDIT", "You do the review", json!({"hand_review": true}), "PILOT-AUDIT"),
        ("ENGINE", "hodges_lehmann, and 0.9 bits as the smallest effect", json!({"inference_engine": "hodges_lehmann", "delta_min": 0.9}), ""),
        ("DELTA-MIN", "0.9 bits", json!({"delta_min": 0.9, "delta_min_mode": "absolute"}), ""),
    ] {
        let (s, _) = at_check(id).await;
        let ask = json!({"benchmark_id": B, "question": "What do you want here?", "options": [option, "I will decide later"], "sets": [sets, {}]});
        let asked = s.call("rae", "ask_build_question", ask.clone()).await;
        assert_eq!(asked["turn"], "owner", "{id}: {asked}");
        let question = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B})).await["question"].clone();
        assert_eq!(question["sets"][0], sets, "{id}: {question}");
        // the page shows the question, so the owner knows what the runs send
        assert_eq!(question["text"].as_str().unwrap().contains("to the provider of the model you choose"), id == "SCORING-SETUP", "{question}");

        let path = format!("/api/v1/benchmarks/{B}/build/question/answer");
        let answered = rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(json!({"text": option}))).await;
        assert_eq!((&answered["applied"], &answered["set"]), (&json!(true), &sets), "{id}: {answered}");
        assert_ne!(answered["next_task"]["title"], "Apply the owner's answer", "{id}: {answered}");
        let build = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "detail": "full"})).await;
        if !next.is_empty() && id != "CONSTRUCT" {
            assert_eq!((&build["now"]["criterion_id"], &build["turn"]), (&json!(next), &json!("agent")), "{id}: {build}");
        } else {
            assert_ne!(build["now"]["criterion_id"], id, "{id}: {build}");
        }
        if id == "SCORING-SETUP" {
            assert_eq!((&build["pilot_model"], &build["pilot_model_choice"]["by"]), (&json!("claude-opus-5"), &json!("rae")), "{build}");
        }
        if id == "ENGINE" {
            let b = s.call("rae", "get_benchmark", json!({"benchmark_id": B})).await;
            assert_eq!((&b["inference_engine"], &b["delta_min"]), (&json!("hodges_lehmann"), &json!(0.9)), "{b}");
        }

        // in their own words, or an option that sets nothing, it is the agent's to act on
        let (s, _) = at_check(id).await;
        s.call("rae", "ask_build_question", ask).await;
        let answered = rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &path, Some(json!({"text": "I will decide later"}))).await;
        // a review is the agent's own work whatever they answer
        let task = if id == "PILOT-AUDIT" { "Check the grader against one baseline run" } else { "Apply the owner's answer" };
        assert_eq!((answered.get("set"), &answered["next_task"]["title"]), (None, &json!(task)), "{id}: {answered}");
    }

    // an option says what it sets, and sets what is decided at this step
    let (s, _) = at_check("ENGINE").await;
    for (options, sets) in [
        (json!(["The robust one"]), json!([{"inference_engine": "hodges_lehmann"}])),
        (json!(["hodges_lehmann", "welch_t"]), json!([{"inference_engine": "hodges_lehmann"}])),
        (json!(["Use claude-opus-5"]), json!([{"pilot_model": "claude-opus-5"}])),
        (json!(["The best_one"]), json!([{"inference_engine": "best_one"}])),
    ] {
        let refused = s.call("rae", "ask_build_question", json!({"benchmark_id": B, "question": "Which?", "options": options, "sets": sets})).await;
        assert_eq!(refused["code"], "option_sets_invalid", "{options}: {refused}");
    }
}

#[tokio::test]
async fn an_answer_is_applied_once_and_what_it_leaves_open_is_the_owners_again() {
    // the engine: applying it ends the step
    let (s, _) = at_check("ENGINE").await;
    asked_and_answered(&s, B, "Which comparison?", "hodges_lehmann").await;
    s.call("rae", "update_benchmark", json!({"benchmark_id": B, "inference_engine": "hodges_lehmann"})).await;
    let at = now(&s, B).await;
    assert_eq!((&at["criterion_id"], &at["state"], &at["action"]), (&json!("DELTA-MIN"), &json!("your_turn"), &json!("delta_min is not set")), "{at}");

    // the scoring setup has more than one setting: the scorer is applied, the model is still the owner's to choose
    let (s, _) = at_check("SCORING-SETUP").await;
    let scorer = async |id: &str| {
        let set = s.call("rae", "update_benchmark", json!({"benchmark_id": B, "official_scorer": id, "reason": "The owner chose it."})).await;
        assert_ne!(set["ok"], false, "{set}");
    };
    scorer("overall_pass_rate").await;
    asked_and_answered(&s, B, "That scorer does not fit. Which one?", "jeffreys_net_bits").await;
    scorer("jeffreys_net_bits").await;
    let at = now(&s, B).await;
    assert_eq!((&at["criterion_id"], &at["state"]), (&json!("SCORING-SETUP"), &json!("your_turn")), "{at}");
    assert_eq!(at["action"], "the pilot model is not chosen", "{at}");
    assert_eq!(inbox_of(&s, B).await, None);
    // and a new question starts over
    let answered = asked_and_answered(&s, B, "Which model?", "claude-opus-5").await;
    assert_eq!(answered["turn"], "agent", "{answered}");
    s.call("rae", "configure_benchmark_build", json!({"benchmark_id": B, "pilot_model": "claude-opus-5"})).await;
    assert_ne!(now(&s, B).await["criterion_id"], "SCORING-SETUP");

    // the write-up: a new draft goes back to the owner
    let (s, _) = at_check("CONSTRUCT").await;
    asked_and_answered(&s, B, "Is the claim too wide?", "Yes, say task.").await;
    LedgerDb::open(s.db_file()).unwrap().update_build(B, |b| Ok(b.evidence.get_mut("CONSTRUCT").unwrap()["revision"] = json!(9))).unwrap();
    let at = now(&s, B).await;
    assert_eq!((&at["state"], &at["action"]), (&json!("your_turn"), &json!("Read the draft write-up: ask for a change, or accept it.")), "{at}");
}

#[tokio::test]
async fn an_answer_the_agent_cannot_act_on_goes_back_to_the_owner_with_why() {
    // on a check of the owner's, and on a review the owner wants to do though it is the agent's
    for (id, left_to) in [("ENGINE", "the owner has not chosen it"), ("PILOT-AUDIT", "Your agent stopped here and waits for you")] {
        let (s, _) = at_check(id).await;
        asked_and_answered(&s, B, "Shall I do this?", "No, I do it myself tonight.").await;
        let why = "You said you do it yourself.";
        let left = s.call("rae", "leave_topic", json!({"topic": format!("benchmark:{B}"), "reason": why})).await;
        assert_eq!(left["ok"], true, "{left}");
        let page = async |via| rest(&s, via, "GET", &format!("/api/v1/benchmarks/{B}/build?detail=full"), None).await;
        let hers = page(Via::Client("rae", "theorycraft-studio")).await;
        let at = &hers["now"];
        assert_eq!((&hers["turn"], &at["state"], &at["can_hand_to_agent"]), (&json!("owner"), &json!("your_turn"), &json!(false)), "{hers}");
        let action = at["action"].as_str().unwrap();
        assert!(action.contains(left_to) && action.contains(why.trim_end_matches('.')), "{action}");
        let theirs = page(Via::Nobody).await;
        assert_eq!(theirs["now"]["state"], "your_turn", "{theirs}");
        assert!(!theirs.to_string().contains(why), "the reason was written to the owner: {theirs}");
        // an agent's own step stays in its inbox, and is not new
        let quiet = async || inbox_of(&s, B).await.is_none_or(|t| id == "PILOT-AUDIT" && t["new"] == false);
        assert!(quiet().await, "{id}: nothing new waits for the agent");
        // her own verdicts do not wake it on a step of hers; on its own step they do, like anything else she does there
        let one = json!({"reviews": [{"entry_id": "pilot-1/vis_01", "verdict": "outcome_right"}]});
        rest(&s, Via::Client("rae", "theorycraft-studio"), "POST", &format!("/api/v1/benchmarks/{B}/build/reviews/pilot_audit"), Some(one)).await;
        let after = if id == "PILOT-AUDIT" { (false, json!("agent_working")) } else { (true, json!("your_turn")) };
        assert_eq!((quiet().await, page(Via::Client("rae", "theorycraft-studio")).await["now"]["state"].clone()), after, "{id}");
    }
}

/// A benchmark with `n` items and a build, whose checks before the review step are waived.
async fn with_items(s: &Server, id: &str, n: usize) -> Vec<String> {
    let ids: Vec<String> = (1..=n).map(|i| format!("item-{i:04}")).collect();
    let items: Vec<Value> = ids.iter().map(|i| json!({"item_id": i, "split": "hidden"})).collect();
    for (tool, mut args) in [
        ("create_benchmark", json!({"measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"})),
        ("create_benchmark_build", json!({})),
        ("configure_benchmark_build", json!({"pilot_model": "claude-sonnet-5"})),
        ("update_benchmark", json!({"code_ref": {"repo": "rae/lit-review", "commit": "e4f5a6b"}, "items": items})),
    ] {
        args["benchmark_id"] = json!(id);
        let r = s.call("rae", tool, args).await;
        assert!(r["ok"] != json!(false) && r.get("error").is_none(), "{tool}: {r}");
    }
    LedgerDb::open(s.db_file())
        .unwrap()
        .update_build(id, |b| {
            for c in ["CONSTRUCT", "REFERENCE-SOLUTIONS", "ISOLATION", "GRADER-CONTROLS", "CONTROL-N", "HEADROOM"] {
                b.waivers.insert(c.into(), Waiver { by: "rae".into(), reason: "Not what is tested.".into() });
            }
            Ok(())
        })
        .unwrap();
    ids
}

/// Starts a CONTROL run of the pilot, and ends it: every third item passes.
async fn start_run(s: &Server, id: &str, run: &str) {
    let r = s.call("rae", "record_run", json!({"benchmark_id": id, "run_id": run, "arm": "CONTROL", "model": "claude-sonnet-5", "status": "running",
        "tags": {"stage": "pilot"}, "code_ref": {"repo": "rae/lit-review", "commit": "e4f5a6b"}})).await;
    assert_eq!(r["ok"], true, "{r}");
}

async fn end_run(s: &Server, run: &str, ids: &[String]) {
    let status = |n: usize| if n % 3 == 0 { "passed" } else { "failed" };
    let outcomes: Vec<Value> = ids.iter().enumerate().map(|(n, i)| json!({"item_id": i, "split": "hidden", "status": status(n)})).collect();
    for (tool, args) in [("append_run_outcomes", json!({"run_id": run, "outcomes": outcomes})), ("complete_run", json!({"run_id": run}))] {
        let r = s.call("rae", tool, args).await;
        assert!(r["ok"] != json!(false) && r.get("error").is_none(), "{tool}: {r}");
    }
}

async fn queue_of(s: &Server, id: &str, queue: &str) -> Value {
    s.call("rae", "read_review_queue", json!({"benchmark_id": id, "queue": queue})).await["queues"][0].clone()
}

fn entry_ids(queue: &Value) -> Vec<String> {
    queue["entries"].as_array().unwrap().iter().map(|e| e["entry_id"].as_str().unwrap().to_string()).collect()
}

async fn check_of(s: &Server, id: &str, check: &str) -> Value {
    s.call("rae", "read_benchmark_build", json!({"benchmark_id": id, "criterion_id": check})).await["criterion"].clone()
}

/// Seen live on 2 January: the review asked for every outcome of a run, so a benchmark of 5,000 items would have asked for 5,000.
#[tokio::test]
async fn a_review_of_a_large_benchmark_is_a_random_sample_that_stays_the_same() {
    let s = world(8).await;
    let ids = with_items(&s, "large", 5000).await;

    let items = queue_of(&s, "large", "item_review").await;
    assert_eq!((&items["total"], &items["in_all"], &items["pending"]), (&json!(100), &json!(5000), &json!(100)), "{}", items["total"]);
    let sampled = entry_ids(&items);
    assert_eq!(sampled.iter().collect::<std::collections::HashSet<_>>().len(), 100);
    assert!(sampled.iter().all(|i| ids.contains(i)));
    assert!(ids.chunks(1000).all(|part| sampled.iter().filter(|i| part.contains(i)).count() >= 8), "from all over the list: {sampled:?}");
    assert_eq!(entry_ids(&queue_of(&s, "large", "item_review").await), sampled, "a second read");
    assert_eq!(check_of(&s, "large", "ITEM-REVIEW").await["why"], "0 of 100 items checked, a random sample of the 5000");
    // an item outside the sample is not in the queue
    let outside = ids.iter().find(|i| !sampled.contains(i)).unwrap();
    let refused = s.call("rae", "submit_review", json!({"benchmark_id": "large", "queue": "item_review", "reviews": [{"entry_id": outside, "note": TRIED, "findings": []}]})).await;
    assert_eq!(refused["code"], "unknown_entry", "{refused}");

    // the run that is in first is the one that is read, also when one that started before it comes in later
    start_run(&s, "large", "slow").await;
    start_run(&s, "large", "first").await;
    end_run(&s, "first", &ids).await;
    let audit = queue_of(&s, "large", "pilot_audit").await;
    assert_eq!((&audit["total"], &audit["in_all"], &audit["pending"]), (&json!(60), &json!(5000), &json!(60)), "{}", audit["total"]);
    let outcomes = entry_ids(&audit);
    assert!(outcomes.iter().all(|e| e.starts_with("first/")), "{outcomes:?}");
    let passed = audit["entries"].as_array().unwrap().iter().filter(|e| e["outcome"] == "passed").count();
    assert!((8..=35).contains(&passed), "passes and failures as they come: {passed} of 60");
    for e in audit["entries"].as_array().unwrap() {
        let item = e["item_id"].as_str().unwrap();
        let n = ids.iter().position(|i| i == item).unwrap();
        assert_eq!((&e["entry_id"], &e["outcome"]), (&json!(format!("first/{item}")), &json!(if n % 3 == 0 { "passed" } else { "failed" })), "{e}");
    }
    assert_eq!(entry_ids(&queue_of(&s, "large", "pilot_audit").await), outcomes, "a second read");
    end_run(&s, "slow", &ids).await;
    start_run(&s, "large", "third").await;
    end_run(&s, "third", &ids).await;
    assert_eq!(entry_ids(&queue_of(&s, "large", "pilot_audit").await), outcomes, "after more runs");
    assert_eq!(entry_ids(&queue_of(&s, "large", "item_review").await), sampled, "after more runs");

    // verdicts on the sample are all it takes
    let right: Vec<Value> = outcomes.iter().map(|e| json!({"entry_id": e, "verdict": "outcome_right"})).collect();
    let fair: Vec<Value> = sampled.iter().map(|e| json!({"entry_id": e, "note": TRIED, "findings": []})).collect();
    for (queue, reviews) in [("pilot_audit", right), ("item_review", fair)] {
        let done = s.call("rae", "submit_review", json!({"benchmark_id": "large", "queue": queue, "reviews": reviews})).await;
        assert_eq!(done["ok"], true, "{done}");
    }
    for (check, n) in [("PILOT-AUDIT", 60), ("ITEM-REVIEW", 100)] {
        let row = check_of(&s, "large", check).await;
        assert_eq!((&row["status"], &row["observed"]["reviewed"], &row["observed"]["in_all"]), (&json!("met"), &json!(n), &json!(5000)), "{row}");
    }

    // a corrected version is judged on items of its own
    let v2 = s.call("rae", "create_benchmark_version", json!({"benchmark_id": "large", "version": "v2", "reason": "Fixed the items that were unfair"})).await;
    assert_eq!(v2["current_version"], "v2", "{v2}");
    let fresh = entry_ids(&queue_of(&s, "large", "item_review").await);
    let again = fresh.iter().filter(|i| sampled.contains(i)).count();
    assert!(fresh.len() == 100 && again < 15, "{again} of 100 are the same");
}

/// At or under the limits nothing is left out, and the order is the benchmark's.
#[tokio::test]
async fn a_review_of_a_small_benchmark_holds_everything_in_order() {
    let s = world(8).await;
    let ids = with_items(&s, "small", 24).await;
    start_run(&s, "small", "first").await;
    end_run(&s, "first", &ids).await;
    let outcomes: Vec<String> = ids.iter().map(|i| format!("first/{i}")).collect();
    for (queue, check, entries) in [("item_review", "ITEM-REVIEW", ids.clone()), ("pilot_audit", "PILOT-AUDIT", outcomes)] {
        let read = queue_of(&s, "small", queue).await;
        assert_eq!((entry_ids(&read), &read["total"], &read["in_all"]), (entries.clone(), &json!(24), &json!(24)), "{read}");
        let all = check_of(&s, "small", check).await;
        assert!(!all["why"].as_str().unwrap().contains("sample"), "{all}");
        let verdict = |n: usize, e: &String| match (queue, n) {
            ("item_review", 3) => judged(e, "task_says_enough", "minor", "Could say more."),
            ("item_review", _) => json!({"entry_id": e, "note": format!("{TRIED} {n}"), "findings": []}),
            (_, 5) => json!({"entry_id": e, "verdict": "infra_error", "note": "The container did not start."}),
            _ => json!({"entry_id": e, "verdict": "outcome_right", "note": format!("Read it, {n}")}),
        };
        let reviews: Vec<Value> = entries.iter().enumerate().map(|(n, e)| verdict(n, e)).collect();
        let sent = s.call("rae", "submit_review", json!({"benchmark_id": "small", "queue": queue, "reviews": reviews.clone()})).await;
        assert_eq!(sent["recorded"], 24, "{sent}");
        let read = queue_of(&s, "small", queue).await;
        assert_eq!(entry_ids(&read), entries);
        for (given, kept) in reviews.iter().zip(read["entries"].as_array().unwrap()) {
            assert_eq!((&kept["reviewed"], &kept["note"]), (&json!(true), &given["note"]), "{kept}");
            assert_eq!(&kept["verdict"], given.get("verdict").unwrap_or(&json!("fair")), "{kept}");
        }
        assert_eq!(check_of(&s, "small", check).await["status"], "met");
    }
}

/// Checking the grader and the never-passed items is the agent's own work: nobody hands it over, and the inbox says it waits.
#[tokio::test]
async fn the_review_step_is_the_agents_own_work() {
    let s = world(9).await;
    assert!(LedgerDb::open(s.db_file()).unwrap().get_build(B).unwrap().unwrap().handed.is_empty());
    let at = async || {
        let b = s.call("rae", "read_benchmark_build", json!({"benchmark_id": B, "detail": "full"})).await;
        (b["turn"].clone(), b["now"]["state"].clone(), b["now"]["criterion_id"].clone())
    };
    s.call("rae", "set_build_activity", json!({"benchmark_id": B, "note": "Reading the runs"})).await;
    assert_eq!(at().await, (json!("agent"), json!("agent_working"), json!("PILOT-AUDIT")));
    assert_eq!(inbox_of(&s, B).await.unwrap()["waiting"][0]["kind"], "build_task");
    for queue in ["pilot_audit", "dead_items"] {
        assert_eq!(queue_of(&s, B, queue).await["handed_to_agent"], true, "{queue}");
    }
    let right: Vec<Value> = entry_ids(&queue_of(&s, B, "pilot_audit").await).iter().map(|e| json!({"entry_id": e, "verdict": "outcome_right"})).collect();
    s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "pilot_audit", "reviews": right})).await;
    assert_eq!(at().await, (json!("agent"), json!("agent_working"), json!("DEAD-ITEMS")));
    let hard = json!([{"entry_id": "hid_04", "verdict": "hard_but_valid", "note": "The reference passes."}]);
    s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "dead_items", "reviews": hard})).await;
    assert_eq!(at().await, (json!("owner"), json!("your_turn"), json!("ENGINE")));
    // labelling the judge's outputs stays with a person
    let judge = s.call("rae", "read_benchmark_build", json!({"benchmark_id": "lit-review", "detail": "full"})).await;
    assert_eq!((&judge["turn"], &judge["now"]["criterion_id"]), (&json!("owner"), &json!("JUDGE-LABELS")), "{judge}");
}

/// The owner may look over a few of the agent's verdicts, the doubtful ones first. Nothing waits for it.
#[tokio::test]
async fn the_owner_gets_a_few_entries_to_spot_check_and_nothing_waits_for_them() {
    let s = world(9).await;
    let spot = async || {
        let row = check_of(&s, B, "PILOT-AUDIT").await;
        serde_json::from_value::<Vec<String>>(row["observed"]["spot_check"].clone()).unwrap()
    };
    let entries = entry_ids(&queue_of(&s, B, "pilot_audit").await);
    let send = async |entry: &str, verdict: &str| {
        let r = s.call("rae", "submit_review", json!({"benchmark_id": B, "queue": "pilot_audit", "reviews": [{"entry_id": entry, "verdict": verdict, "note": "Read it."}]})).await;
        assert_eq!(r["ok"], true, "{r}");
    };
    let before = spot().await;
    assert!(before.len() == 5 && before.iter().all(|e| entries.contains(e)), "{before:?}");
    assert_eq!(spot().await, before, "a second read");
    // what the agent found wrong comes first, whatever else is in the sample
    let last = entries.iter().find(|e| !before.contains(e)).unwrap();
    send(last, "infra_error").await;
    send(&before[3], "grader_error").await;
    let after = spot().await;
    assert_eq!((after.len(), &after[0], &after[1]), (5, &before[3], last), "{after:?}");
    assert_eq!(after.iter().collect::<std::collections::HashSet<_>>().len(), 5, "{after:?}");
    for e in entries.iter().filter(|e| *e != last) {
        send(e, "outcome_right").await;
    }
    // nobody looked at them, and the build went on
    let row = check_of(&s, B, "PILOT-AUDIT").await;
    assert_eq!((&row["status"], &row["observed"]["by_kind"]["human"]), (&json!("met"), &json!(0)), "{row}");
    assert_eq!(spot().await[0], *last);
    assert_eq!(now(&s, B).await["criterion_id"], "DEAD-ITEMS");
    // the owner can still overrule the agent
    let session = sign_in_browser(&s, "rae");
    let overruled = json!({"as": "human", "reviews": [{"entry_id": last, "verdict": "grader_error", "note": "The answer was right."}]});
    rest(&s, Via::Browser(&session), "POST", &format!("/api/v1/benchmarks/{B}/build/reviews/pilot_audit"), Some(overruled)).await;
    assert_eq!(now(&s, B).await["criterion_id"], "PILOT-AUDIT");
}
