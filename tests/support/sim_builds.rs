//! The sim state adapter (sim_world.rs) for benchmark builds: /builds, a benchmark's items, and where a run
//! is (its phase, partial, items_done, last_update and below_standard).
//!
//! The sim's build clock counts minutes since midnight (642 is 10:42); the server keeps instants. [`to_instants`] and
//! [`to_minutes`] move the times of these parts between the two, given the instant of the sim's midnight.
use chrono::{DateTime, Duration, NaiveTime, SecondsFormat, Utc};
use emcp_ledger::build_standard::criterion;
use emcp_ledger::builds::{BenchmarkItem, Build};
use emcp_ledger::db::LedgerDb;
use emcp_ledger::run_progress::RunProgress;
use emcp_ledger::service::LedgerService;
use serde_json::{Map, Value, json};

use super::{diff, from, object};

/// The midnight of a world loaded as it stands: the day of sim_plans::SIM_NOW.
pub fn midnight() -> DateTime<Utc> {
    super::sim_plans::sim_now().date_naive().and_time(NaiveTime::MIN).and_utc()
}

/// Every time in these parts of a state, each with whether the sim writes it as a clock time ("10:42") and not in minutes.
fn each_time(state: &mut Value, f: &mut dyn FnMut(&mut Value, bool)) {
    let mut at = |v: Option<&mut Value>, clock: bool| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            f(v, clock);
        }
    };
    for b in state.get_mut("builds").and_then(Value::as_object_mut).into_iter().flat_map(|m| m.values_mut()) {
        at(b.pointer_mut("/agent/since"), false);
        at(b.pointer_mut("/agent/last_seen"), false);
        at(b.pointer_mut("/signed_out/at"), false);
        at(b.pointer_mut("/writeup/pending/at"), true);
        at(b.pointer_mut("/pilot_model_choice/at"), true);
        for q in b.get_mut("questions").and_then(Value::as_array_mut).into_iter().flatten() {
            at(q.get_mut("at"), true);
            at(q.pointer_mut("/answer/at"), true);
        }
        for h in b.get_mut("history").and_then(Value::as_array_mut).into_iter().flatten() {
            at(h.get_mut("at"), false);
        }
        for queue in b.get_mut("reviews").and_then(Value::as_object_mut).into_iter().flat_map(|m| m.values_mut()) {
            for review in queue.as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
                at(review.get_mut("at"), false);
            }
        }
    }
    for r in state.get_mut("runs").and_then(Value::as_array_mut).into_iter().flatten() {
        at(r.get_mut("last_update"), false);
    }
}

/// The sim's times as instants. A time that is an instant already stays as it is.
pub fn to_instants(state: &mut Value, midnight: DateTime<Utc>) {
    each_time(state, &mut |v, _| {
        let minutes = match v {
            Value::Number(n) => n.as_i64().unwrap(),
            Value::String(s) => match s.split_once(':') {
                Some((h, m)) if s.len() == 5 => h.parse::<i64>().unwrap() * 60 + m.parse::<i64>().unwrap(),
                _ => return,
            },
            _ => panic!("not a time: {v}"),
        };
        *v = json!((midnight + Duration::minutes(minutes)).to_rfc3339_opts(SecondsFormat::Secs, true));
    });
}

/// The instants as the sim's times. What a server wrote after `now` (the sim's, in minutes) is `now`:
/// the sim's clock stands still while a scene is played.
pub fn to_minutes(state: &mut Value, midnight: DateTime<Utc>, now: Option<i64>) {
    each_time(state, &mut |v, clock| {
        let at: DateTime<Utc> = v.as_str().and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("not an instant: {v}"));
        let minutes = (at - midnight).num_minutes();
        let minutes = now.map_or(minutes, |n| minutes.min(n));
        *v = if clock { json!(format!("{:02}:{:02}", minutes / 60, minutes % 60)) } else { json!(minutes) };
    });
}

/// How a check stood when the owner answered, in the server's own words: the sim keeps a text of its own. In the sim's worlds
/// an answer that was not applied left the check as it was, and one that was applied met it, so it is how the check stands now.
pub fn answers_stood(service: &LedgerService, fixture: &Value) {
    for (id, b) in object(&fixture["builds"], "/builds") {
        if !b["questions"].as_array().is_some_and(|qs| qs.iter().any(|q| q.get("stood").is_some())) {
            continue;
        }
        let state = service.build_state(service.build_bench(id, None).unwrap()).unwrap().unwrap();
        let change = |build: &mut Build| {
            for q in build.questions.iter_mut().filter(|q| q.stood.is_some()) {
                q.stood = Some(state.standing(criterion(&q.criterion_id).unwrap()));
            }
            Ok(())
        };
        service.db.update_build(id, change).unwrap();
    }
}

/// Who was last there, as the sim has it: seeding the workers of the topics counts as a sign of life on the server.
pub fn agents_as_they_were(ledger: &LedgerDb, fixture: &Value) {
    let mut fixture = fixture.clone();
    to_instants(&mut fixture, midnight());
    for (id, b) in object(&fixture["builds"], "/builds") {
        let was: Build = from(b, &format!("/builds/{id}"));
        ledger.update_build(id, |build| Ok(build.agent = was.agent.clone())).unwrap();
    }
}

/// Writes the builds, items and run progress of `fixture`; its benchmarks and runs are there already.
pub fn load(ledger: &LedgerDb, fixture: &Value) {
    let mut fixture = fixture.clone();
    to_instants(&mut fixture, midnight());
    for (id, b) in object(&fixture["builds"], "/builds") {
        let what = format!("/builds/{id}");
        let build: Build = from(b, &what);
        // a field the server has no place for must not be dropped
        let mut given = b.clone();
        without_empty_partial(&mut given);
        let lost = diff(&given, &serde_json::to_value(&build).unwrap());
        assert!(lost.is_empty(), "{what}: the server's build does not hold {lost:?}; decide in src/builds.rs");
        assert!(ledger.create_build(id, &build).unwrap(), "{what}: written twice");
    }
    for (id, b) in object(&fixture["benchmarks"], "/benchmarks") {
        if let Some(items) = b.get("items").filter(|i| !i.is_null()) {
            ledger.set_benchmark_items(id, &from::<Vec<BenchmarkItem>>(items, "/benchmarks/*/items")).unwrap();
        }
        if b["inference_engine_chosen"] == json!(true) {
            ledger.set_inference_engine_chosen(id, true).unwrap();
        }
    }
    for r in fixture["runs"].as_array().unwrap().iter().filter(|r| r.get("phase").is_some()) {
        ledger.set_run_progress(r["run_id"].as_str().unwrap(), &from::<RunProgress>(r, "/runs/*")).unwrap();
    }
}

/// Adds these parts to `state`, with their times as instants.
pub fn snapshot(ledger: &LedgerDb, state: &mut Value) {
    state["builds"] = serde_json::to_value(ledger.list_builds().unwrap()).unwrap();
    for (id, b) in state["benchmarks"].as_object_mut().unwrap() {
        let items = ledger.benchmark_items(id).unwrap();
        b["items"] = if items.is_empty() { Value::Null } else { json!(items) };
        // the sim says it only once the owner has chosen
        b["inference_engine_chosen"] = if ledger.inference_engine_chosen(id).unwrap() { json!(true) } else { Value::Null };
    }
    for r in state["runs"].as_array_mut().unwrap() {
        if let Some(p) = ledger.run_progress(r["run_id"].as_str().unwrap()).unwrap() {
            let Value::Object(p) = json!(p) else { unreachable!() };
            // a run of a build has its stage beside its tags in the sim; the server keeps it as the tag
            r["stage"] = r["tags"]["stage"].clone();
            r.as_object_mut().unwrap().extend(p);
        }
    }
}

/// A build with no part-recorded evidence may have an empty `partial` in the sim, or none.
pub fn without_empty_partial(build: &mut Value) {
    if build.get("partial").and_then(Value::as_object).is_some_and(Map::is_empty) {
        build.as_object_mut().unwrap().remove("partial");
    }
}
