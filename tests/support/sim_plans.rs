//! The sim state adapter (sim_world.rs) for a question's paper dump and experiment plan, and the gates a plan reads:
//! /questionRepos, /plans, /experimentPlans and /gates.
//!
//! The rows are written directly: the service has no call that states a plan as it stands half way (steps done by
//! someone at some time, a decision already answered), nor one that names a dump's repo.
//!
//! The sim has two shapes of plan. /plans is the server's own (steps, edges, run targets, decisions). /experimentPlans
//! is an older, shorter one (a list of steps with an owner and counts); it is loaded as a plan of the playbook [`SHORT`]
//! with neither edges nor targets, and read back in the short shape.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use emcp::db::{Db, Value as DbValue};
use emcp_ledger::db::LedgerDb;
use emcp_ledger::planner;
use serde_json::{Map, Value, json};

/// The playbook name that marks a plan loaded from /experimentPlans.
const SHORT: &str = "sim-experiment-plan";

/// The instant the sim calls now in these parts (its SIM_NOW_ISO).
pub const SIM_NOW: &str = "2026-12-16T19:00:00Z";

/// The parts of a state whose times are the sim's.
pub const TIMED: &[&str] = &["questionRepos", "plans", "experimentPlans"];

pub fn sim_now() -> DateTime<Utc> {
    SIM_NOW.parse().unwrap()
}

/// `v` with every time in it moved by `by`. A server process runs on the real clock and says how long ago a step was
/// touched, so a test moves the sim's times to the present before it seeds, and the answer's times back.
pub fn move_times(v: &mut Value, by: Duration) {
    match v {
        Value::String(s) if s.len() >= 20 && s.ends_with('Z') => {
            if let Ok(t) = s.parse::<DateTime<Utc>>() {
                let moved = t + by;
                // what the server wrote during the test is the sim's now
                let moved = if moved > sim_now() && moved < sim_now() + Duration::minutes(10) { sim_now() } else { moved };
                *s = moved.to_rfc3339_opts(SecondsFormat::Secs, true);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| move_times(x, by)),
        Value::Object(o) => o.values_mut().for_each(|x| move_times(x, by)),
        _ => {}
    }
}

/// A string or null.
fn s(v: &Value) -> DbValue {
    DbValue::from(v.as_str().map(str::to_owned))
}

fn js(v: &Value) -> DbValue {
    DbValue::from((!v.is_null()).then(|| v.to_string()))
}

fn insert(db: &Db, table: &str, row: &[(&str, DbValue)]) {
    let columns: Vec<&str> = row.iter().map(|(c, _)| *c).collect();
    let marks = vec!["?"; row.len()].join(", ");
    let values: Vec<DbValue> = row.iter().map(|(_, v)| v.clone()).collect();
    db.execute(&format!("INSERT INTO {table} ({}) VALUES ({marks})", columns.join(", ")), &values).unwrap();
}

fn entries<'a>(fixture: &'a Value, part: &str) -> impl Iterator<Item = (&'a String, &'a Value)> {
    fixture.get(part).and_then(Value::as_object).into_iter().flatten()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Writes the dumps and plans of `fixture`; its questions, benchmarks, theories and runs are there already.
pub fn load(ledger: &LedgerDb, fixture: &Value, known: &dyn Fn(&Value, &[&str], &str)) {
    let db = ledger.db();
    for (q, r) in entries(fixture, "questionRepos") {
        let what = format!("/questionRepos/{q}");
        known(r, &["question_id", "repo_url", "sso_provider", "indexed_at", "branches", "commits", "papers"], &what);
        insert(db, "question_repos", &[
            ("question_id", s(&r["question_id"])),
            ("repo_url", s(&r["repo_url"])),
            ("sso_provider", s(&r["sso_provider"])),
            ("default_branch", s(&r["branches"][0])),
            ("last_commit", s(list(r, "commits").last().unwrap_or(&Value::Null))),
            ("indexed_at", s(&r["indexed_at"])),
        ]);
        for (i, p) in list(r, "papers").iter().enumerate() {
            known(p, &["paper_id", "title", "arxiv_url", "summary", "methods", "cites", "cited_by", "linked_theory_id", "added_by"], &format!("{what}/papers/*"));
            let added_at = format!("2026-01-01T00:00:{i:02}Z"); // the server lists papers by when they were added
            insert(db, "question_papers", &[
                ("question_id", s(&r["question_id"])),
                ("paper_id", s(&p["paper_id"])),
                ("title", s(&p["title"])),
                ("arxiv_url", s(&p["arxiv_url"])),
                ("summary", s(&p["summary"])),
                ("methods", s(&p["methods"])),
                ("cites_json", js(&p["cites"])),
                ("linked_theory_id", s(&p["linked_theory_id"])),
                ("added_by", s(p.get("added_by").unwrap_or(&Value::Null))),
                ("added_at", added_at.into()),
            ]);
        }
    }
    for (q, p) in entries(fixture, "plans") {
        let what = format!("/plans/{q}");
        known(p, &["question_id", "playbook", "status", "revision", "created_by", "created_at", "updated_at", "nodes", "edges", "targets", "decisions"], &what);
        insert(db, "experiment_plans", &[
            ("question_id", s(&p["question_id"])),
            ("playbook", s(&p["playbook"])),
            ("status", s(&p["status"])),
            ("revision", p["revision"].as_i64().unwrap().into()),
            ("created_by", s(&p["created_by"])),
            ("created_at", s(&p["created_at"])),
            ("updated_at", s(&p["updated_at"])),
        ]);
        for n in list(p, "nodes") {
            known(n, &["node_id", "wave", "kind", "title", "instructions", "status", "spec", "outcome", "outcome_note", "evidence", "completed_by", "contributor", "last_activity_at"], &format!("{what}/nodes/*"));
            insert(db, "plan_nodes", &[
                ("node_id", s(&n["node_id"])),
                ("question_id", s(&p["question_id"])),
                ("wave", s(&n["wave"])),
                ("kind", s(&n["kind"])),
                ("title", s(&n["title"])),
                ("instructions", s(&n["instructions"])),
                ("status", s(&n["status"])),
                ("spec_json", js(&n["spec"])),
                ("outcome", s(&n["outcome"])),
                ("outcome_note", s(&n["outcome_note"])),
                ("evidence_json", js(&n["evidence"])),
                ("completed_by", s(&n["completed_by"])),
                ("contributor", s(&n["contributor"])),
                ("last_activity_at", s(&n["last_activity_at"])),
                ("created_at", s(&p["created_at"])),
                ("updated_at", s(&n["last_activity_at"])),
            ]);
        }
        for e in list(p, "edges") {
            known(e, &["from_node_id", "to_node_id", "edge_kind"], &format!("{what}/edges/*"));
            insert(db, "plan_edges", &[
                ("question_id", s(&p["question_id"])),
                ("from_node_id", s(&e["from_node_id"])),
                ("to_node_id", s(&e["to_node_id"])),
                ("edge_kind", s(&e["edge_kind"])),
            ]);
        }
        for t in list(p, "targets") {
            known(t, &["target_id", "node_id", "benchmark_id", "model", "arm", "theory_id", "stage", "task_subset", "target_n", "requires_smoke_gate", "requires_canary_gate"], &format!("{what}/targets/*"));
            insert(db, "plan_run_targets", &[
                ("target_id", s(&t["target_id"])),
                ("node_id", s(&t["node_id"])),
                ("benchmark_id", s(&t["benchmark_id"])),
                ("model", s(&t["model"])),
                ("arm", s(&t["arm"])),
                ("theory_id", s(&t["theory_id"])),
                ("stage", s(&t["stage"])),
                ("task_subset", s(&t["task_subset"])),
                ("target_n", t["target_n"].as_i64().unwrap().into()),
                ("requires_smoke_gate", i64::from(t["requires_smoke_gate"] == json!(true)).into()),
                ("requires_canary_gate", i64::from(t["requires_canary_gate"] == json!(true)).into()),
            ]);
        }
        for d in list(p, "decisions") {
            known(d, &["decision_id", "question_id", "node_id", "question_text", "options", "recommended", "status", "answer_key", "answer_note", "answered_by", "answered_at", "created_at"], &format!("{what}/decisions/*"));
            insert(db, "plan_decisions", &[
                ("decision_id", s(&d["decision_id"])),
                ("question_id", s(&d["question_id"])),
                ("node_id", s(&d["node_id"])),
                ("question_text", s(&d["question_text"])),
                ("options_json", js(&d["options"])),
                ("recommended", s(&d["recommended"])),
                ("status", s(&d["status"])),
                ("answer_key", s(&d["answer_key"])),
                ("answer_note", s(&d["answer_note"])),
                ("answered_by", s(&d["answered_by"])),
                ("answered_at", s(&d["answered_at"])),
                ("created_at", s(&d["created_at"])),
            ]);
        }
    }
    for (q, p) in entries(fixture, "experimentPlans") {
        let what = format!("/experimentPlans/{q}");
        known(p, &["question_id", "revision", "nodes"], &what);
        insert(db, "experiment_plans", &[
            ("question_id", s(&p["question_id"])),
            ("playbook", SHORT.to_string().into()),
            ("status", "active".to_string().into()),
            ("revision", p["revision"].as_i64().unwrap().into()),
            ("created_at", SIM_NOW.to_string().into()),
            ("updated_at", SIM_NOW.to_string().into()),
        ]);
        for n in list(p, "nodes") {
            known(n, &["node_id", "title", "contributor", "status", "last_activity_at", "ok", "running", "remaining"], &format!("{what}/nodes/*"));
            // the server's name for a step not started
            let status = if n["status"] == json!("planned") { json!("pending") } else { n["status"].clone() };
            insert(db, "plan_nodes", &[
                ("node_id", s(&n["node_id"])),
                ("question_id", s(&p["question_id"])),
                ("kind", "custom".to_string().into()),
                ("title", s(&n["title"])),
                ("status", s(&status)),
                ("spec_json", json!({"remaining": n["remaining"]}).to_string().into()),
                ("contributor", s(&n["contributor"])),
                ("last_activity_at", s(&n["last_activity_at"])),
                ("created_at", SIM_NOW.to_string().into()),
                ("updated_at", s(&n["last_activity_at"])),
            ]);
        }
    }
}

/// The dumps, plans and gates of a ledger in the sim's shape, added to `state`.
pub fn snapshot(ledger: &LedgerDb, state: &mut Value) {
    let db = ledger.db();
    let text = |r: &emcp::db::Row, c: &str| -> Value { json!(r.get::<Option<String>>(c).unwrap()) };
    let parsed = |r: &emcp::db::Row, c: &str| -> Value { r.get::<Option<String>>(c).unwrap().map_or(Value::Null, |t| serde_json::from_str(&t).unwrap()) };

    let mut repos = Map::new();
    for r in db.query("SELECT * FROM question_repos ORDER BY question_id", &[]).unwrap() {
        let q: String = r.get("question_id").unwrap();
        let rows = db.query("SELECT * FROM question_papers WHERE question_id = ? ORDER BY added_at, paper_id", &[q.clone().into()]).unwrap();
        let mut papers: Vec<Value> = rows
            .iter()
            .map(|p| {
                json!({"paper_id": text(p, "paper_id"), "title": text(p, "title"), "arxiv_url": text(p, "arxiv_url"), "summary": text(p, "summary"),
                    "methods": text(p, "methods"), "cites": parsed(p, "cites_json"), "linked_theory_id": text(p, "linked_theory_id"), "added_by": text(p, "added_by")})
            })
            .collect();
        // the server works out who cites a paper when it is asked
        let all = papers.clone();
        for p in &mut papers {
            p["cited_by"] = all.iter().filter(|o| o["cites"].as_array().unwrap().contains(&p["paper_id"])).map(|o| o["paper_id"].clone()).collect();
        }
        repos.insert(q, json!({"question_id": text(&r, "question_id"), "repo_url": text(&r, "repo_url"), "sso_provider": text(&r, "sso_provider"),
            "indexed_at": text(&r, "indexed_at"), "branches": [text(&r, "default_branch")], "commits": [text(&r, "last_commit")], "papers": papers}));
    }

    let (mut plans, mut short) = (Map::new(), Map::new());
    for r in db.query("SELECT * FROM experiment_plans ORDER BY question_id", &[]).unwrap() {
        let q: String = r.get("question_id").unwrap();
        let nodes = db.query("SELECT * FROM plan_nodes WHERE question_id = ? ORDER BY created_at, node_id", &[q.clone().into()]).unwrap();
        let revision: i64 = r.get("revision").unwrap();
        if text(&r, "playbook") == json!(SHORT) {
            let nodes: Vec<Value> = nodes
                .iter()
                .map(|n| {
                    json!({"node_id": text(n, "node_id"), "title": text(n, "title"), "contributor": text(n, "contributor"), "status": text(n, "status"),
                        "last_activity_at": text(n, "last_activity_at"), "remaining": parsed(n, "spec_json")["remaining"]})
                })
                .collect();
            short.insert(q.clone(), json!({"question_id": q, "revision": revision, "nodes": nodes}));
            continue;
        }
        let view = serde_json::to_value(planner::read_plan(ledger, &q, None).unwrap()).unwrap();
        let nodes: Vec<Value> = nodes
            .iter()
            .map(|n| {
                json!({"node_id": text(n, "node_id"), "wave": text(n, "wave"), "kind": text(n, "kind"), "title": text(n, "title"),
                    "instructions": text(n, "instructions"), "status": text(n, "status"), "spec": parsed(n, "spec_json"), "outcome": text(n, "outcome"),
                    "outcome_note": text(n, "outcome_note"), "evidence": parsed(n, "evidence_json"), "completed_by": text(n, "completed_by"),
                    "contributor": text(n, "contributor"), "last_activity_at": text(n, "last_activity_at")})
            })
            .collect();
        let targets: Vec<Value> = db
            .query("SELECT t.* FROM plan_run_targets t JOIN plan_nodes n ON n.node_id = t.node_id WHERE n.question_id = ? ORDER BY t.target_id", &[q.clone().into()])
            .unwrap()
            .iter()
            .map(|t| {
                json!({"target_id": text(t, "target_id"), "node_id": text(t, "node_id"), "benchmark_id": text(t, "benchmark_id"), "model": text(t, "model"),
                    "arm": text(t, "arm"), "theory_id": text(t, "theory_id"), "stage": text(t, "stage"), "task_subset": text(t, "task_subset"),
                    "target_n": t.get::<i64>("target_n").unwrap(), "requires_smoke_gate": t.get::<i64>("requires_smoke_gate").unwrap() != 0,
                    "requires_canary_gate": t.get::<i64>("requires_canary_gate").unwrap() != 0})
            })
            .collect();
        plans.insert(q.clone(), json!({"question_id": q, "playbook": text(&r, "playbook"), "status": text(&r, "status"), "revision": revision,
            "created_by": text(&r, "created_by"), "created_at": text(&r, "created_at"), "updated_at": text(&r, "updated_at"), "nodes": nodes,
            "edges": view["edges"], "targets": targets, "decisions": view["decisions"]}));
    }
    state["questionRepos"] = Value::Object(repos);
    state["plans"] = Value::Object(plans);
    state["experimentPlans"] = Value::Object(short);
    state["gates"] = serde_json::to_value(ledger.list_gates().unwrap()).unwrap();
}

/// The lists of a dump and a plan as maps by id: the server keeps the steps of a plan in the order of their ids.
pub fn keyed(state: &mut Value) {
    let by = |v: &mut Value, id: &dyn Fn(&Value) -> String| {
        if let Some(items) = v.as_array() {
            *v = items.iter().map(|i| (id(i), i.clone())).collect();
        }
    };
    let field = |k: &'static str| move |v: &Value| v[k].as_str().unwrap().to_string();
    for r in state["questionRepos"].as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
        by(&mut r["papers"], &field("paper_id"));
    }
    for part in ["plans", "experimentPlans"] {
        for p in state[part].as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
            by(&mut p["nodes"], &field("node_id"));
            if part == "plans" {
                by(&mut p["edges"], &|e| format!("{} -> {}", e["from_node_id"].as_str().unwrap(), e["to_node_id"].as_str().unwrap()));
                by(&mut p["targets"], &field("target_id"));
                by(&mut p["decisions"], &field("decision_id"));
            }
        }
    }
    by(&mut state["gates"], &field("gate_id"));
}
