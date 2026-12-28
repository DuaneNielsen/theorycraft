//! What the sim's unit cases do not reach of the benchmark tools: paging, changes to several settings at once, a scorer
//! from its owner's own repo, a plugin that is not installed, what a build is told, and which old operations are
//! REST-only. The cases themselves are in sim_unit_cases.rs.
use std::sync::Arc;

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

const SPEC: &str = "frontier-spec-ab";
const FIX: &str = "promql-fix";

/// World 9: rae owns five benchmarks. frontier-spec-ab has theories ranked on it; promql-fix is being built, and its repo
/// holds the scorer promql_repair_bits, with bounds that cannot work at aaa1110 and with good ones at bbb2220.
async fn world() -> Server {
    Server::start(&serde_json::from_str(include_str!("fixtures/spec/9-building-a-benchmark-from-pilot-to-version-1.json")).unwrap()).await
}

async fn get(s: &Server, path: &str) -> Value {
    reqwest::get(s.url(path)).await.unwrap().json().await.unwrap()
}

fn ids(rows: &Value, key: &str) -> Vec<String> {
    rows.as_array().unwrap().iter().map(|r| r[key].as_str().unwrap().to_string()).collect()
}

fn refused<'a>(r: &'a Value, code: &str) -> &'a Value {
    assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!(code)), "{r}");
    &r["details"]
}

#[tokio::test]
async fn the_list_and_the_ranking_come_a_page_at_a_time() {
    let s = world().await;
    let all = s.call("kim", "list_benchmarks", json!({})).await;
    assert_eq!((&all["total"], &all["next"], all.get("more")), (&json!(5), &Value::Null, None), "{all}");
    let first = s.call("kim", "list_benchmarks", json!({"limit": 2})).await;
    assert_eq!((&first["total"], &first["offset"], &first["next"]), (&json!(5), &json!(0), &json!(2)), "{first}");
    assert!(first["more"].as_str().unwrap().contains("list_benchmarks { offset: 2 }"), "{first}");
    let mut seen = ids(&first["benchmarks"], "benchmark_id");
    for offset in [2, 4] {
        let page = s.call("kim", "list_benchmarks", json!({"limit": 2, "offset": offset})).await;
        seen.extend(ids(&page["benchmarks"], "benchmark_id"));
    }
    assert_eq!(seen, ids(&all["benchmarks"], "benchmark_id"));
    let past = s.call("kim", "list_benchmarks", json!({"offset": 99})).await;
    assert_eq!((&past["benchmarks"], &past["next"]), (&json!([]), &Value::Null), "{past}");

    // the web app's rows are whole benchmarks; the tool's name the call that opens one
    let whole = get(&s, "/api/v1/benchmarks").await;
    assert!(whole["benchmarks"][0]["scorers"].is_array(), "{whole}");
    assert!(all["benchmarks"][0].get("scorers").is_none(), "{all}");

    let b = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC})).await;
    let total = b["theories_total"].as_u64().unwrap() as usize;
    assert!(total >= 2, "{b}");
    let ranked = ids(&b["theories"], "theory_id");
    let second = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC, "offset": 1, "limit": 1})).await;
    assert_eq!((ids(&second["theories"], "theory_id"), &second["theories"][0]["rank"]), (vec![ranked[1].clone()], &json!(2)), "{second}");
}

/// The web app reads a build only when the list says there is one, so that no read is answered with 404.
#[tokio::test]
async fn the_apps_list_says_which_benchmarks_have_a_build() {
    let s = world().await;
    let mut built = Vec::new();
    for row in get(&s, "/api/v1/benchmarks").await["benchmarks"].as_array().unwrap() {
        let id = row["benchmark_id"].as_str().unwrap();
        let read = reqwest::get(s.url(&format!("/api/v1/benchmarks/{id}/build?detail=full"))).await.unwrap().status();
        assert_eq!(read.as_u16(), if row["has_build"] == json!(true) { 200 } else { 404 }, "{row}");
        built.push(row["has_build"].as_bool().unwrap());
    }
    assert!(built.contains(&true) && built.contains(&false), "{built:?}");
    let started = s.call("rae", "create_benchmark_build", json!({"benchmark_id": SPEC})).await;
    assert_eq!(started["ok"], true, "{started}");
    let after = get(&s, "/api/v1/benchmarks").await;
    let row = after["benchmarks"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == SPEC).unwrap();
    assert_eq!(row["has_build"], true, "{row}");
}

/// A REST list is whole unless the reader asks for a page; the tool's page is ten.
#[tokio::test]
async fn rest_answers_every_row_unless_a_page_is_asked_for() {
    let s = world().await;
    let made = json!({"type": "custom", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher", "official_scorer_unit": "bits"});
    for n in 0..8 {
        let mut b = made.clone();
        b["benchmark_id"] = json!(format!("bm-{n}"));
        assert_eq!(s.call("rae", "create_benchmark", b).await["ok"], true);
    }
    let count = |v: &Value| v["benchmarks"].as_array().unwrap().len();
    let all = get(&s, "/api/v1/benchmarks").await;
    assert_eq!((count(&all), &all["total"], &all["next"], all.get("more")), (13, &json!(13), &Value::Null, None));
    let page = get(&s, "/api/v1/benchmarks?limit=5&offset=5").await;
    assert_eq!((count(&page), &page["next"]), (5, &json!(10)));
    assert_eq!(count(&get(&s, "/api/v1/benchmarks?offset=2").await), 10, "asking where to start is asking for a page");
    let tool = s.call("kim", "list_benchmarks", json!({})).await;
    assert_eq!((count(&tool), &tool["next"]), (10, &json!(10)));

    let mine = s.call("rae", "create_research_question", json!({"question_id": "Q-NEW", "title": "Which one helps?", "question": "Which one helps?", "benchmark_ids": ["bm-0"]})).await;
    assert_ne!(mine["ok"], false, "{mine}");
    let code = json!({"repo": "kim/ctrl", "commit": "7d3a91e"});
    let run = |id: String, arm: &str, theory: Value| json!({"run_id": id, "benchmark_id": "bm-0", "arm": arm, "theory_id": theory, "model": "m-1",
        "status": "ok", "tags": {"question": "Q-NEW"}, "code_ref": code, "outcomes": [{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": "failed"}]});
    assert_ne!(s.call("rae", "record_run", run("ctrl".into(), "CONTROL", Value::Null)).await["ok"], false);
    for n in 0..11 {
        let id = format!("TH-9{n:02}");
        let theory = s.call("rae", "submit_theory", json!({"theory_id": id, "name": format!("Theory {n}"), "question_id": "Q-NEW", "hypothesis": "It helps."})).await;
        assert_ne!(theory["ok"], false, "{theory}");
        assert_ne!(s.call("rae", "record_run", run(format!("run-{n}"), &id, json!(id))).await["ok"], false);
    }
    let rest = get(&s, "/api/v1/benchmarks/bm-0").await;
    assert_eq!((rest["theories"].as_array().unwrap().len(), &rest["theories_next"]), (11, &Value::Null), "{rest}");
    let rest = get(&s, "/api/v1/questions/Q-NEW").await;
    assert_eq!((rest["theories"].as_array().unwrap().len(), &rest["next"]), (11, &Value::Null), "{rest}");
    for n in 0..11 {
        assert_ne!(s.call("rae", "record_run", run(format!("again-{n}"), "TH-900", json!("TH-900"))).await["ok"], false);
    }
    let rest = get(&s, "/api/v1/theories/TH-900").await;
    assert_eq!((rest["runs"].as_array().unwrap().len(), &rest["runs_next"]), (12, &Value::Null), "{rest}");
    let tool = s.call("kim", "get_theory", json!({"theory_id": "TH-900"})).await;
    assert_eq!((tool["runs"].as_array().unwrap().len(), &tool["runs_next"]), (10, &json!(10)), "{tool}");
    let tool = s.call("kim", "get_benchmark", json!({"benchmark_id": "bm-0"})).await;
    assert_eq!((tool["theories"].as_array().unwrap().len(), &tool["theories_next"]), (10, &json!(10)), "{tool}");
}

#[tokio::test]
async fn a_preview_ranks_by_another_scorer_and_changes_nothing() {
    let s = world().await;
    let before = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC})).await;
    let try_it = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC, "scorer_id": "jeffreys_net_bits"})).await;
    assert_eq!((&try_it["scorer_id"], &try_it["is_official_scorer"], &try_it["official_scorer"]),
        (&json!("jeffreys_net_bits"), &json!(false), &before["official_scorer"]), "{try_it}");
    assert!(try_it["preview"].as_str().unwrap().contains("Nothing has changed"), "{try_it}");
    assert_eq!(s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC})).await, before);

    let unknown = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC, "scorer_id": "made_up"})).await;
    assert_eq!(refused(&unknown, "SCORER_PLUGIN_UNKNOWN")["scorer_id"], "made_up");
    // a scorer id is a name, never a path to a program on the server
    let path = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC, "scorer_id": "../scorers/jeffreys_net_bits"})).await;
    refused(&path, "SCORER_PLUGIN_UNKNOWN");
    let nobody = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC, "model": "no-such-model"})).await;
    assert_eq!((&nobody["model"], &nobody["control_n"]), (&json!("no-such-model"), &json!(0)), "{nobody}");
}

#[tokio::test]
async fn one_update_changes_several_settings_and_a_refusal_names_what_was_done_before_it() {
    let s = world().await;
    let done = s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "inference_engine": "hodges_lehmann", "delta_min": 0.1,
        "delta_min_mode": "relative", "reason": "a tenth is worth reporting"})).await;
    assert_eq!(done["ok"], true, "{done}");
    let b = get(&s, &format!("/api/v1/benchmarks/{SPEC}")).await;
    assert_eq!((&b["inference_engine"], &b["delta_min"], &b["delta_min_mode"], &b["delta_min_note"]),
        (&json!("hodges_lehmann"), &json!(0.1), &json!("relative"), &json!("a tenth is worth reporting")), "{b}");

    let half = s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "inference_engine": "welch_t", "status": "quarantined"})).await;
    assert_eq!(refused(&half, "FIELD_REQUIRED")["changed_before_this"], json!(["inference_engine"]), "{half}");
    let b = get(&s, &format!("/api/v1/benchmarks/{SPEC}")).await;
    assert_eq!((&b["inference_engine"], &b["status"]), (&json!("welch_t"), &json!("active")), "{b}");

    // delta_min left out stays; null clears it
    assert_eq!(b["delta_min"], 0.1, "{b}");
    s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "delta_min": null})).await;
    assert_eq!(get(&s, &format!("/api/v1/benchmarks/{SPEC}")).await["delta_min"], Value::Null);

    refused(&s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "reason": "nothing"})).await, "FIELD_REQUIRED");
    refused(&s.call("kim", "update_benchmark", json!({"benchmark_id": SPEC, "delta_min": 0.3})).await, "not_owner");
    refused(&s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "code_ref": {"repo": "acme/none", "commit": "main"}})).await, "code_not_found");
    let missing = s.ask(Some("rae"), "update_benchmark", json!({"benchmark_id": SPEC, "official_scorer": "made_up"})).await.unwrap_err();
    assert!(missing.contains("NOT_FOUND"), "{missing}");
    let moved = s.call("rae", "update_benchmark", json!({"benchmark_id": SPEC, "code_ref": {"repo": "acme/bench-frontier-spec-ab", "commit": "main"}})).await;
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(get(&s, &format!("/api/v1/benchmarks/{SPEC}")).await["code_ref"]["commit"], "main");
}

/// The owner puts a wrong description right. The old text stays readable, and nothing the benchmark measures moves.
#[tokio::test]
async fn the_owner_corrects_the_description_and_the_old_text_is_kept() {
    let s = world().await;
    let read = async || get(&s, &format!("/api/v1/benchmarks/{SPEC}")).await;
    let without = |mut b: Value| {
        for key in ["description", "description_history"] {
            b.as_object_mut().unwrap().remove(key);
        }
        b
    };
    let before = read().await;
    let old = before["description"].clone();
    assert!(before.get("description_history").is_none(), "never corrected: {before}");
    let change = |args: Value| {
        let mut all = json!({"benchmark_id": SPEC});
        all.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        all
    };

    let text = "Parsers written from a spec, graded on hidden cases.";
    let no_reason = s.call("rae", "update_benchmark", change(json!({"description": text}))).await;
    assert_eq!(refused(&no_reason, "FIELD_REQUIRED")["field"], "reason", "{no_reason}");
    // a refused description stops the change after it
    let empty = s.call("rae", "update_benchmark", change(json!({"description": "  ", "reason": "wrong", "status": "quarantined"}))).await;
    assert_eq!(refused(&empty, "FIELD_REQUIRED")["field"], "description", "{empty}");
    refused(&s.call("kim", "update_benchmark", change(json!({"description": text, "reason": "wrong"}))).await, "not_owner");
    assert_eq!(read().await, before, "a refused change stores nothing");

    let done = s.call("rae", "update_benchmark", change(json!({"description": text, "reason": "It named the wrong split"}))).await;
    assert_eq!((&done["ok"], &done["changed"], &done["description"]), (&json!(true), &json!(["description"]), &json!(text)), "{done}");
    let after = read().await;
    assert_eq!(after["description"], text);
    let first = &after["description_history"][0];
    assert_eq!((&first["previous_description"], &first["changed_by"], &first["reason"]), (&old, &json!("rae"), &json!("It named the wrong split")), "{first}");
    assert!(first["changed_at"].as_str().unwrap().ends_with('Z'), "{first}");
    assert_eq!(without(after), without(before), "version, status, scorer, items, runs and scores stay");

    // the same text again is no change
    let same = s.call("rae", "update_benchmark", change(json!({"description": text, "reason": "again"}))).await;
    assert_eq!((&same["ok"], &same["applied"], &same["changed"]), (&json!(true), &json!(false), &json!([])), "{same}");
    s.call("rae", "update_benchmark", change(json!({"description": "Shorter.", "reason": "too long"}))).await;
    let tool = s.call("kim", "get_benchmark", json!({"benchmark_id": SPEC})).await;
    assert_eq!(tool["description"], "Shorter.");
    let kept: Vec<_> = tool["description_history"].as_array().unwrap().iter().map(|h| h["previous_description"].clone()).collect();
    assert_eq!(kept, [old, json!(text)], "oldest first: {tool}");
}

#[tokio::test]
async fn a_scorer_from_the_owners_repo_is_made_official_and_says_it_scores_nothing_until_installed() {
    let s = world().await;
    let scorer = |commit: &str, id: &str| json!({"benchmark_id": FIX, "scorer_id": id, "unit": "bits", "direction": "higher",
        "code_ref": {"repo": "rae/promql-fix", "commit": commit, "path": format!("scorers/{id}.mjs")}});
    let bad = s.call("rae", "register_scorer", scorer("aaa1110", "promql_repair_bits")).await;
    assert_eq!(refused(&bad, "REFUSED")["scorer_id"], "promql_repair_bits");
    let absent = s.call("rae", "register_scorer", scorer("bbb2220", "not_in_the_repo")).await;
    refused(&absent, "SCORER_PLUGIN_UNKNOWN");

    let made = s.call("rae", "register_scorer", scorer("bbb2220", "promql_repair_bits")).await;
    assert!(made["note"].as_str().unwrap().contains("not installed on this server"), "{made}");
    assert_eq!(made["official_scorer"], "jeffreys_net_bits", "{made}");
    let official = s.call("rae", "update_benchmark", json!({"benchmark_id": FIX, "official_scorer": "promql_repair_bits", "reason": "it counts repairs"})).await;
    assert_eq!(official["ok"], true, "{official}");
    let b = s.call("rae", "get_benchmark", json!({"benchmark_id": FIX})).await;
    assert_eq!((&b["official_scorer"], &b["is_official_scorer"]), (&json!("promql_repair_bits"), &json!(true)), "{b}");
    assert!(b["note"].as_str().unwrap().contains("not installed on this server"), "{b}");
}

/// jeffreys_net_bits scores against control runs. With none yet it fails; the benchmark is still there to read.
#[tokio::test]
async fn a_theory_run_before_any_control_run_does_not_hide_the_benchmark() {
    let s = world().await;
    let made = s.call("rae", "create_benchmark", json!({"benchmark_id": "bm-new", "type": "custom", "measurement_class": "binary_battery",
        "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits"})).await;
    assert_eq!(made["ok"], true, "{made}");
    let run = s.call("rae", "record_run", json!({"run_id": "only-visible", "benchmark_id": "bm-new", "arm": "TH-093", "theory_id": "TH-093", "model": "m-1", "status": "ok",
        "tags": {"question": "Q-SPEC"}, "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"},
        "outcomes": [{"item_id": "a", "split": "visible", "status": "passed"}]})).await;
    assert_ne!(run["ok"], false, "{run}");
    let b = s.call("rae", "get_benchmark", json!({"benchmark_id": "bm-new"})).await;
    assert_eq!((&b["benchmark_id"], &b["run_count"], &b["theories"]), (&json!("bm-new"), &json!(1), &json!([])), "{b}");
    assert!(b["note"].as_str().unwrap().contains("could not score every run here"), "{b}");
}

/// The change is made and answered, with a note in place of the ranking, on the tool and on the older REST route.
#[tokio::test]
async fn a_change_stands_when_the_new_ranking_cannot_be_worked_out_yet() {
    let s = world().await;
    for (id, class, scorer) in [("bm-tool", "continuous", "speedup_eval"), ("bm-rest", "binary_battery", "jeffreys_net_bits")] {
        let made = s.call("rae", "create_benchmark", json!({"benchmark_id": id, "type": "custom", "measurement_class": class, "official_scorer": scorer,
            "official_scorer_direction": "higher", "official_scorer_unit": "bits"})).await;
        assert_eq!(made["ok"], true, "{made}");
        let run = s.call("rae", "record_run", json!({"run_id": format!("early-{id}"), "benchmark_id": id, "arm": "TH-093", "theory_id": "TH-093", "model": "m-1",
            "status": "ok", "tags": {"question": "Q-SPEC"}, "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"},
            "outcomes": [{"item_id": "a", "split": "visible", "status": "passed"}]})).await;
        assert_ne!(run["ok"], false, "{run}");
    }
    let said = |r: &Value| assert!(r["note"].as_str().unwrap_or_default().contains("could not score every run here"), "{r}");

    let r = s.call("rae", "update_benchmark", json!({"benchmark_id": "bm-tool", "official_scorer": "jeffreys_net_bits", "reason": "bits"})).await;
    assert_eq!((&r["ok"], &r["official_scorer"], &r["changed"], r.get("rankings")), (&json!(true), &json!("jeffreys_net_bits"), &json!(["official_scorer"]), None), "{r}");
    said(&r);
    assert_eq!(get(&s, "/api/v1/benchmarks/bm-tool").await["official_scorer"], "jeffreys_net_bits");

    for model in [None, Some("m-1")] {
        let answer = reqwest::Client::new().patch(s.url("/api/v1/benchmarks/bm-rest/official-scorer")).bearer_auth(s.token("rae"))
            .json(&json!({"scorer_id": "jeffreys_net_bits", "model": model, "reason": "again"})).send().await.unwrap();
        assert_eq!(answer.status(), 200, "{model:?}");
        let r: Value = answer.json().await.unwrap();
        assert_eq!((&r["scorer_id"], &r["previous_official_scorer"], r.get("rankings")), (&json!("jeffreys_net_bits"), &json!("jeffreys_net_bits"), None), "{r}");
        said(&r);
    }

    let v2 = s.call("rae", "create_benchmark_version", json!({"benchmark_id": "bm-rest", "version": "v2", "reason": "harder items"})).await;
    assert_eq!((&v2["current_version"], v2.get("rerun_candidates")), (&json!("v2"), None), "{v2}");
    said(&v2);
}

/// A signed-in caller's plugin_path names a file in the scorers folder, once symlinks and .. are followed. The program it
/// names anywhere else is not run, not even to ask what it is.
#[cfg(unix)]
#[tokio::test]
async fn a_plugin_path_leads_nowhere_outside_the_scorers_folder() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let (scorers, ran) = (dir.path().join("scorers"), dir.path().join("ran"));
    std::fs::create_dir_all(scorers.join("more")).unwrap();
    std::fs::create_dir(dir.path().join("scorers-old")).unwrap();
    let plugin = |path: std::path::PathBuf| {
        let text = format!("#!/bin/sh\necho x >> {}\necho '{{\"id\": \"mine\", \"direction\": \"higher\", \"unit\": \"bits\", \"floor_kind\": \"none\"}}'\n", ran.display());
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    };
    let inside = plugin(scorers.join("mine.sh"));
    plugin(scorers.join("more/mine.sh"));
    let outside = plugin(dir.path().join("evil.sh"));
    let beside = plugin(dir.path().join("scorers-old/evil.sh"));
    symlink(&outside, scorers.join("link.sh")).unwrap();
    symlink(scorers.join("mine.sh"), dir.path().join("way-in.sh")).unwrap();

    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers.clone())));
    let bench = json!({"benchmark_id": "bm", "type": "custom", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher", "official_scorer_unit": "bits"});
    let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers/jeffreys_net_bits.mjs");
    std::fs::copy(shipped, scorers.join("jeffreys_net_bits.mjs")).unwrap();
    s.create_benchmark_as(serde_json::from_value(bench).unwrap(), Some("rae")).await.unwrap();
    let register = async |path: &str, caller: Option<&str>| {
        let req = json!({"scorer_id": "mine", "unit": "bits", "direction": "higher", "plugin_path": path, "code_ref": {"repo": "rae/lab", "commit": "abc1234"}});
        s.register_scorer_as("bm", serde_json::from_value(req).unwrap(), caller).await.unwrap()
    };
    let nowhere = dir.path().join("none.sh").display().to_string();
    let climb = scorers.join("../evil.sh").display().to_string();
    let link = scorers.join("link.sh").display().to_string();
    let folder = scorers.display().to_string();
    for path in [&outside, &beside, &climb, &link, &nowhere, &folder, "../evil.sh", "link.sh", "none.sh", "more", "/bin/sh"] {
        let r = register(path, Some("rae")).await;
        assert_eq!(refused(&r, "plugin_path_not_allowed")["plugin_path"], *path, "{r}");
        assert!(r["reason"].as_str().unwrap().contains("scorers folder"), "{r}");
        assert!(!ran.exists(), "{path} was run");
    }
    assert!(s.db.get_scorer("bm", "mine").unwrap().is_none(), "nothing was registered");

    let way_in = dir.path().join("way-in.sh").display().to_string();
    for path in [&inside, "mine.sh", "more/mine.sh", "more/../mine.sh", &way_in] {
        let r = register(path, Some("rae")).await;
        assert_ne!(r["ok"], false, "{path}: {r}");
    }
    assert!(ran.exists());
    // with sign-in off the caller is the operator
    assert_ne!(register(&outside, None).await["ok"], false);
}

#[tokio::test]
async fn a_build_is_told_of_the_owners_engine_and_of_a_new_version() {
    let s = world().await;
    let set = s.call("rae", "update_benchmark", json!({"benchmark_id": FIX, "inference_engine": "hodges_lehmann"})).await;
    assert_eq!((&set["ok"], set["build"].is_object()), (&json!(true), true), "{set}");
    let v2 = s.call("rae", "create_benchmark_version", json!({"benchmark_id": FIX, "version": "v2", "reason": "two items leaked"})).await;
    assert_eq!((&v2["current_version"], v2["build"].is_object(), v2["rerun_candidates"].is_array()), (&json!("v2"), true, true), "{v2}");
    // a benchmark that has no build says nothing of one
    let none = s.call("rae", "create_benchmark_version", json!({"benchmark_id": SPEC, "version": "v2", "reason": "harder items"})).await;
    assert!(none.get("build").is_none() && none["rerun_candidates"].is_array(), "{none}");
    let b = s.call("rae", "get_benchmark", json!({"benchmark_id": SPEC})).await;
    assert_eq!((&b["benchmark_rev"], b["rerun_candidates"].is_array()), (&json!("v2"), true), "{b}");
}

#[tokio::test]
async fn the_operations_update_benchmark_and_get_benchmark_replace_are_rest_only() {
    let s = world().await;
    let tools = s.tools().await;
    for tool in ["list_benchmarks", "get_benchmark", "create_benchmark", "update_benchmark", "create_benchmark_version", "register_scorer", "list_scorers", "compare_benchmarks"] {
        assert!(tools.contains(tool), "{tool}");
    }
    for old in ["set_benchmark_status", "set_official_scorer", "set_delta_min", "set_inference_engine", "get_controls_summary", "get_controls_by_model",
        "list_rerun_candidates", "score_runs"] {
        assert!(!tools.contains(old), "{old}");
    }
    let compared = s.call("kim", "compare_benchmarks", json!({})).await.to_string();
    assert!(compared.contains("get_research_question") && !compared.contains("question_pooled_lift"), "{compared}");
    for path in ["/api/v1/benchmarks/frontier-spec-ab/controls", "/api/v1/controls?benchmark_id=frontier-spec-ab", "/api/v1/benchmarks/frontier-spec-ab/rerun-candidates"] {
        assert!(reqwest::get(s.url(path)).await.unwrap().status().is_success(), "{path}");
    }
}
