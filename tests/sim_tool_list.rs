//! The server's MCP tools are the sim's: the ordinary server binary answers tools/list, and the answer is held against
//! the sim's 78 tools (tests/support/sim_tools.rs says what is compared). And nothing an agent or a runner reads names a
//! tool the server no longer has.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use emcp_ledger::build_standard::CRITERIA;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[path = "support/sim_tools.rs"]
mod sim_tools;
#[path = "support/sim_world.rs"]
mod sim_world;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[tokio::test]
async fn the_tool_list_is_the_sims() {
    let world = serde_json::from_str(include_str!("fixtures/spec/1-getting-in-signing-in-and-who-you-are.json")).unwrap();
    let tools = sim_process::Server::start(&world).await.tool_list().await;
    assert_eq!(tools.len(), 78);
    let differences = sim_tools::differences(&tools);
    assert!(differences.is_empty(), "{} difference(s) from the sim:\n{}", differences.len(), differences.join("\n"));
}

/// The comparison sees each kind of drift.
#[test]
fn a_changed_tool_is_a_difference() {
    let spec = sim_tools::spec();
    let as_served = |t: &serde_json::Value| json!({"name": t["name"], "description": t["doc"], "inputSchema": t["inputSchema"]});
    let tools: Vec<_> = spec["tools"].as_array().unwrap().iter().map(as_served).collect();
    assert_eq!(sim_tools::differences(&tools), Vec::<String>::new());
    let at = tools.iter().position(|t| t["name"] == "certify_run").unwrap();
    let changed = |path: &str, value: serde_json::Value| {
        let mut tools = tools.clone();
        *tools[at].pointer_mut(path).unwrap() = value;
        sim_tools::differences(&tools).len()
    };
    assert_eq!(changed("/name", json!("certify")), 2, "one tool missing, one too many");
    assert_eq!(changed("/description", json!("Certify a run.")), 1);
    assert_eq!(changed("/inputSchema/required", json!([])), 1);
    assert_eq!(changed("/inputSchema/properties/note/type", json!("integer")), 1);
    assert_eq!(changed("/inputSchema/properties/note/description", json!("A note.")), 1);
    assert_eq!(changed("/inputSchema/properties", json!({"run_id": {"type": "string"}})), 1);
    let extra = json!({"run_id": {"type": "string"}, "note": tools[at]["inputSchema"]["properties"]["note"], "by": {"type": "string"}});
    assert_eq!(changed("/inputSchema/properties", extra), 1);
}

/// The tool list was generated from the sim as it is now.
#[test]
fn the_spec_is_of_this_sim() {
    let sim = std::fs::read(root().join("emcp-results.sim.js")).unwrap();
    let sum: String = Sha256::digest(&sim).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(sim_tools::spec()["sim_sha256"], json!(sum), "generate tests/fixtures/spec again (its README.md says how)");
}

/// What the server tells an agent when it connects is the sim's text.
#[test]
fn the_instructions_are_the_sims() {
    let sim = std::fs::read_to_string(root().join("emcp-results.sim.js")).unwrap();
    let ours = std::fs::read_to_string(root().join("src/v2/instructions.md")).unwrap();
    assert!(sim.contains(&format!("    instructions: '{}',\n", ours.trim())), "src/v2/instructions.md is not the sim's mcp.instructions");
}

/// The one sentence of a text with all of `marks`. The sim says it too.
fn told(name: &str, text: &str, marks: &[&str]) -> String {
    let sim = std::fs::read_to_string(root().join("emcp-results.sim.js")).unwrap();
    let said = text.split('\n').flat_map(|line| line.split(". ")).find(|s| marks.iter().all(|m| s.contains(m)));
    let said = said.unwrap_or_else(|| panic!("{name} has no sentence with {marks:?}"));
    assert!(sim.contains(&said.replace('\'', "\\'")) || sim.contains(said), "the sim's {name} text does not say: {said}");
    said.to_string()
}

/// The task that fixes unfair items and the two skills its worker and coordinator read.
fn fixing_texts() -> [(&'static str, String); 3] {
    let read = |file: &str| std::fs::read_to_string(root().join(file)).unwrap();
    let tasks: Value = serde_json::from_str(&read("src/build_tasks.json")).unwrap();
    [
        ("FIX-ITEMS", tasks["FIX-ITEMS"]["instructions"].as_str().unwrap_or_default().to_string()),
        ("coordinator", read("plugins/theorycraft/skills/coordinator/SKILL.md")),
        ("build-benchmark", read("plugins/theorycraft/skills/build-benchmark/SKILL.md")),
    ]
}

/// Seen live on 31 December: the task said push, a skill said only the person can give a right to push, and the agent asked.
#[test]
fn an_agent_is_told_to_fix_push_and_publish_without_asking() {
    for (name, text) in fixing_texts() {
        told(name, &text, &["ommitting, pushing to", "get_repo_push_token", "never ask"]);
        told(name, &text, &["push that was refused"]);
        told(name, &text, &["ublishing", "corrected version", "on hold"]);
    }
    let read = |file: &str| std::fs::read_to_string(root().join(file)).unwrap();
    let everything = ["src/build_tasks.json", "src/inbox.rs", "emcp-results.sim.js", "plugins/theorycraft/skills/coordinator/SKILL.md", "plugins/theorycraft/skills/build-benchmark/SKILL.md"];
    for file in everything {
        for gone in ["right to push", "approval for anything", "publishing included", "for these fixes"] {
            assert!(!read(file).contains(gone), "{file} still says {gone:?}");
        }
    }
}

/// The criteria are said in the same words in the data the server returns, in the skill and in the simulator.
#[test]
fn the_criteria_of_a_fair_item_are_the_same_words_everywhere() {
    let read = |file: &str| std::fs::read_to_string(root().join(file)).unwrap();
    let data: Value = serde_json::from_str(&read("src/item_criteria.json")).unwrap();
    let (skill, sim) = (read("plugins/theorycraft/skills/build-benchmark/SKILL.md"), read("emcp-results.sim.js"));
    let entries = ["criteria", "severities"].into_iter().flat_map(|k| data[k].as_array().unwrap());
    for said in entries.flat_map(|e| ["id", "name", "passes", "fails", "means"].into_iter().filter_map(|k| e[k].as_str())) {
        assert!(skill.contains(said), "the skill does not say: {said}");
        assert!(sim.contains(said), "the sim does not say: {said}");
    }
    for file in ["src/build_tasks.json", "src/build_standard.rs", "src/v2/review.rs", "emcp-results.sim.js", "plugins/theorycraft/skills/build-benchmark/SKILL.md"] {
        for gone in ["Review every item", "items reviewed", "item review"] {
            assert!(!read(file).contains(gone), "{file} still says {gone:?}");
        }
    }
}

/// What only the person can decide is asked on the page.
#[test]
fn a_decision_of_the_persons_is_asked_on_the_page() {
    for (name, text) in &fixing_texts()[1..] {
        told(name, text, &["`ask_build_question", "never just stop"]);
    }
}

/// Seen live on 1 January: an approval that the agent's own app wanted was asked on the page, where the app does not hear it.
#[test]
fn an_approval_the_app_wants_is_asked_in_the_app() {
    for (name, text) in &fixing_texts()[1..] {
        told(name, text, &["a yes on the page does not settle it"]);
        told(name, text, &["the model, its provider, what is sent and how many runs"]);
        told(name, text, &["way round"]);
    }
}

/// The words of a text that could be a field, a tool or a value.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty())
}

/// Every field a schema takes, at any depth, with the values its descriptions and lists name.
fn fields(schema: &Value, out: &mut BTreeSet<String>) {
    for (name, field) in schema["properties"].as_object().into_iter().flatten() {
        out.insert(name.clone());
        out.extend(words(field["description"].as_str().unwrap_or_default()).map(str::to_string));
        out.extend(field["enum"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        fields(field, out);
    }
    if schema["items"].is_object() {
        fields(&schema["items"], out);
    }
}

/// The arguments of an example call that the schema does not take, at any depth it describes.
fn unknown_arguments(at: &str, args: &Value, schema: &Value, out: &mut Vec<String>) {
    for (name, value) in args.as_object().into_iter().flatten() {
        match schema["properties"].as_object().map(|p| p.get(name)) {
            Some(Some(field)) => unknown_arguments(&format!("{at}.{name}"), value, field, out),
            Some(None) => out.push(format!("{at}.{name}")),
            None => {} // an object of any shape
        }
    }
    for value in args.as_array().into_iter().flatten() {
        unknown_arguments(at, value, &schema["items"], out);
    }
}

/// Every task in a file of texts, with the name it is under: anything with calls to make.
fn tasks_in<'a>(name: &str, v: &'a Value, out: &mut Vec<(String, &'a Value)>) {
    if v["calls"].is_array() {
        out.push((name.to_string(), v));
    }
    for (key, x) in v.as_object().into_iter().flatten() {
        tasks_in(&format!("{name}/{key}"), x, out);
    }
    for (i, x) in v.as_array().into_iter().flatten().enumerate() {
        tasks_in(&format!("{name}/{i}"), x, out);
    }
}

/// In the task texts, a `name` or `name: value` in code marks is a field the task's tools take (or a value they name), a
/// field of the evidence it asks for, or one of these words of the ledger's own answers and benchmark settings.
const OTHER_WORDS: &[&str] = &["so_far", "transcript", "binary_battery", "continuous", "judge_rubric", "stochastic", "deterministic", "pass", "fail", "cant_tell"];

#[test]
fn the_task_texts_name_only_fields_their_tools_take() {
    let spec = sim_tools::spec();
    let tools: BTreeMap<&str, &Value> = spec["tools"].as_array().unwrap().iter().map(|t| (t["name"].as_str().unwrap(), t)).collect();
    let texts = ["build_tasks", "plan_tasks"].map(|f| (f, serde_json::from_str::<Value>(&std::fs::read_to_string(root().join(format!("src/{f}.json"))).unwrap()).unwrap()));
    let mut tasks = Vec::new();
    texts.iter().for_each(|(file, v)| tasks_in(file, v, &mut tasks));
    assert!(tasks.len() > 40, "{} tasks", tasks.len());
    let mut wrong = Vec::new();
    for (name, task) in tasks {
        let text = task["instructions"].as_str().or(task["know"].as_str()).unwrap_or_default();
        let mut known: BTreeSet<String> = OTHER_WORDS.iter().map(|w| w.to_string()).collect();
        let calls = task["calls"].as_array().unwrap();
        for call in calls {
            let tool = call["tool"].as_str().unwrap();
            let Some(spec) = tools.get(tool) else {
                wrong.push(format!("{name}: no tool {tool}"));
                continue;
            };
            unknown_arguments(&format!("{name}: {tool}"), &call["args"], &spec["inputSchema"], &mut wrong);
        }
        for tool in words(text).chain(calls.iter().filter_map(|c| c["tool"].as_str())).filter(|w| tools.contains_key(w)) {
            known.insert(tool.to_string());
            known.extend(words(tools[tool]["doc"].as_str().unwrap()).map(str::to_string));
            fields(&tools[tool]["inputSchema"], &mut known);
        }
        let criterion = CRITERIA.iter().find(|c| name.split('/').any(|part| part == c.id));
        known.extend(criterion.into_iter().flat_map(|c| c.fields).map(|f| f.to_string()));
        for code in text.split('`').skip(1).step_by(2) {
            let word = code.split(':').next().unwrap();
            let is_name = word.starts_with(|c: char| c.is_ascii_lowercase()) && words(word).eq([word]);
            if is_name && !known.contains(word) {
                wrong.push(format!("{name}: `{code}`"));
            }
        }
    }
    assert!(wrong.is_empty(), "not a field of the task's tools:\n{}", wrong.join("\n"));
}

/// The tools the server had and the sim does not.
const REMOVED: &[&str] = &[
    "check_theory_confidence", "configure_question", "contributor_leaderboard", "create_api_token", "create_question",
    "delete_question", "forgejo_push_token", "get_controls_by_model", "get_controls_summary", "get_question",
    "get_theory_results", "list_api_tokens", "list_gates", "list_questions", "list_rerun_candidates",
    "next_experiment_steps", "query_run_outcomes", "question_answer", "question_leaderboard", "question_pooled_lift",
    "revoke_api_token", "score_runs", "search_questions", "set_benchmark_status", "set_delta_min",
    "set_inference_engine", "set_official_scorer", "set_question_links", "status_guard", "submit_run",
    "theory_rule_advice", "top_theories", "update_question",
];

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, out);
        } else if path.extension().is_some_and(|e| ["md", "py", "json", "yaml", "tmpl", "html"].iter().any(|x| e == *x)) {
            out.push(path);
        }
    }
}

/// Not a tool's name: the REST route of a runner token (`POST /v1/create_api_token`), which the framework names.
#[test]
fn nothing_an_agent_reads_names_a_removed_tool() {
    let mut files: Vec<PathBuf> =
        ["src/v2/instructions.md", "README.md", "emcp_ledger_client.py", "inspect_theorycraft.py"].iter().map(|f| root().join(f)).collect();
    ["docs", "plugins", "templates", "scripts", "examples", "config"].iter().for_each(|d| files_under(&root().join(d), &mut files));
    let mut named = Vec::new();
    for file in &files {
        for (n, line) in std::fs::read_to_string(file).unwrap().lines().enumerate() {
            let words = line.replace("/v1/create_api_token", "").replace("/v1/list_api_tokens", "").replace("/v1/revoke_api_token", "");
            for word in words.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| REMOVED.contains(w)) {
                named.push(format!("{}:{}: {word}", file.strip_prefix(root()).unwrap().display(), n + 1));
            }
        }
    }
    assert!(named.is_empty(), "removed tools still named:\n{}", named.join("\n"));
}
