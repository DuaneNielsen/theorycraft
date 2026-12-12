
/// The lines every shipped skill starts with: where the routes are, the route index and the whoami probe.
macro_rules! route_preamble {
    () => {
        "Routes and first probe. Every REST path is under /api/v1: there is no bare /controls or /health/status-guard. The route index is GET /api/v1/openapi (MCP tool openapi, resource emcp://openapi), an OpenAPI 3.1 document generated from the server's own router that names each operation's MCP tool (x-mcp-tool); read it instead of guessing a path. Read one benchmark with GET /api/v1/benchmarks/{benchmark_id} (MCP get_benchmark) instead of the whole list. List runs with GET /api/v1/runs (MCP list_runs): it answers one page, {runs, total, limit, offset, next}, of 50 runs in compact fields by default (limit at most 500); start filtered (benchmark_id, theory_id, model, arm, status, wave), page by passing next back as offset until it is null, and ask fields=all (or fields=a,b,c) only for the fields you need beyond the compact set. Probe the ledger first with GET /api/v1/whoami (MCP whoami): it needs no token. On the multi-user ledger without a token it answers authenticated: false, multi_user: true, identity: null. That is expected: reads work, and a write answers 401 until you send a token.\n"
    };
}

pub const INTEGRATE_RUNNER_SKILL: &str = concat!("# Integrating a Benchmark Runner with Theorycraft (REST + SSE)\n", route_preamble!(), r#"0. Auth and which write (multi-user ledger). The runner token is per person, not per agent session: ONE signed-in MCP session mints it once (create_api_token {label: "research runners <host>"}) and stores it in the token file, $XDG_CONFIG_HOME/theorycraft/token (else ~/.config/theorycraft/token; %APPDATA%\theorycraft\token on Windows). Create the file empty with mode 600 (umask 077), then write the token into it with your file tool; never echo the token or put it in a command, chat, commit or log. Check the mode is 600 and that GET /api/v1/whoami with the token names the user (authenticated: true). Every runner on that machine, and every later agent session, uses the file: the research LedgerClient (emcp_ledger_client.py) reads it by itself, so a new session needs no browser sign-in of its own. An agent can also reach the ledger's MCP for run-only work by sending the token as a bearer header (Claude Code: claude mcp add --transport http --header "Authorization: Bearer $(cat ~/.config/theorycraft/token)" theorycraft https://<host>/mcp). A signed-in MCP session is needed only for the writes a token cannot make. A token reads everything and writes runs: record_run, submit_run, append_run_outcomes, complete_run, set_run_evidence, update_run_status; it may also record_gate (step 5), rescore_run (POST /api/v1/runs/{run_id}/rescore), attach_theory_log (POST /api/v1/theories/{theory_id}/logs) and submit_theory (POST /api/v1/theories/submit, testing-only) on work its minter owns (the benchmark, theory, or question). Every other write, including certify_run, invalidation (step 4), a gate on anyone else's benchmark and every question or benchmark create or edit, answers 403 RUNNER_TOKEN_FORBIDDEN. Revoke a token with revoke_api_token {id} (signed in); a revoked token gets 401.
   Recommended runner path: steps 1-3 (record_run, then append_run_outcomes, then complete_run), which the research LedgerClient does with start_run, append_outcomes and complete_run. It is the only path that streams outcomes, records failed and timed-out runs, and sets wave, so a wave gate can cover the run. The run ranks as soon as it completes ok, uncertified; ranking never waits for certification or a gate. Only the benchmark's owner certifies it, signed in, with certify_run (POST /api/v1/runs/{run_id}/certify), once; a token cannot certify, even the owner's. Certification is a badge and a certified_only filter, never a gate. Signed in (a runner token included), record_run requires code_ref {repo, commit, path?}, the pushed commit of the experiment code (path: its folder or file in the repo when that is not the root), checked exactly like submit_run's; it records the token's minter as submitter and the code with the run (refusals carry details.how_to; the standard is the submitting-runs skill, get_skill("submitting-runs"), and docs/submitting-runs.md). Also put the runner commit in tags.instrument. Use submit_run (POST /api/v1/runs/submit) only for a finished run that must carry its submitter and code: it needs code_ref {repo, commit, path?} like record_run, is stored complete (status ok) with no wave, and a run of someone else's theory is labelled reproduced_by you. Worked example and details: docs/runner-tokens.md.
1. On run start: POST /api/v1/runs with { run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status: "running", outcomes: [] }. Server emits SSE event `run.started`.
2. Stream high-res outcomes: POST /api/v1/runs/{run_id}/outcomes in chunks (e.g. 200 items/batch for 600+ test suites) with { item_id, split, category, status, numeric_value?, weight?, duration_ms, error? }.
3. On run finish: PATCH /api/v1/runs/{run_id}/complete with { status: "ok"|"failed"|"timeout", tokens, agent_time_s, failure_reason?, cause?, analysis_ref?, timed_out? }. A timeout status sets timed_out=true and counts as ok. With no outcomes its official score is zero. You can also set timed_out=true explicitly. Keep misuse of a working tool and empty or broken builds ok (no output scores zero). Server emits SSE event `run.completed`.
4. Void a bad experiment via POST /api/v1/runs/invalidate with run_ids or wave, reason and cause. Use instrument_defect with analysis_ref for a tool/harness/scorer/sandbox bug, infra_failure for external failures (rerun the same sample id), leak for protected material, or protocol_violation for a preregistration breach including a forbidden budget timeout. Completing as failed defaults to infra_failure.
5. On v2, record a smoke gate with record_gate or POST /api/v1/gates. Supply gate_id, benchmark_id, wave, kind, passed, run_ids, evidence_path and reason. To cover individual runs, omit wave and supply theory_id, instrument and the covered run_ids. A tool_mediated theory also requires a passed canary. Gates decide which cells count toward a theory's status (rule advice), not ranking. Pre-2026-12-08 UTC waves and runs count as legacy-ungated. An ungated cell reports n_control 0 and n_treatment 0 (nothing counted) and also n_control_ungated and n_treatment_ungated (its ok, stage-eligible runs before control selection and gating), ungated_reason (a sentence naming the missing gate: smoke, or the canary of a tool_mediated theory, for which wave or runs, benchmark, revision, family, instrument and subset) and needed_gates (each a record_gate scope {kind, wave or run_ids with theory_id, benchmark_id, benchmark_rev, model_family, instrument, task_subset}). To make it count, record each needed gate as given, adding gate_id, passed (true only if the smoke or canary run really passed), evidence_path and reason; a smoke run in another wave is not a gate and covers nothing by itself. A wave gate can be posted before its runs exist. A gate that cites run_ids needs those runs on the ledger (record_gate answers 404 "unknown run" otherwise). A wave-scoped gate with NO run_ids and an explicit scope (wave, benchmark_id, benchmark_rev, model_family, instrument, task_subset, theory_id, kind, evidence_path naming the passing run, reason) is accepted today, and covers() matches each run of that wave and cell as it arrives (needed_gates prints exactly that scope). When the smoke or canary run reaches the ledger only after batch scoring (pooled scoring), post the wave-scoped gate at smoke time, name the passing run in evidence_path or reason, and leave run_ids empty. Trade-off: a wave gate covers the whole wave cell and does not pin which run passed; cite run_ids instead once the run is on the ledger if you need that. Whether to gate a wave after the fact is a research decision. Cite cell run_ids in a theory log of kind mechanism to explain significant harm.
   Who records the gate: the runner's token records it when the gate's benchmark is the minter's own or is linked by a question the minter owns (allow-owned); on any other benchmark the token gets 403 RUNNER_TOKEN_FORBIDDEN and a signed-in session of an owner records it.
6. Send tags.stage on either arm: screener, pilot, smoke or scored (default). V2 removes screeners and pilots before grouping or selecting controls. Clean smoke counts unless the theory preregisters scope.smoke_counts=false. See excluded_stage for counts and run IDs. Send tags.instrument (runner commit + tool-model settings hash, e.g. a1b2c3d+tm:9f1e) and tags.task_subset (all for the full suite, otherwise a subset ID and selection rule documented in the benchmark README) on both arms. v2 groups by benchmark, revision, model family, instrument and subset. Missing values default to unversioned and all. Declare scope.instrument or scope.task_subset on the theory to narrow advice. Each wave gate covers the cell of its cited runs. For a tagged wave before runs exist, send model_family, instrument and task_subset explicitly.
7. Live subscription: connect to GET /api/v1/events (SSE) to receive `run.started` and `run.completed` in real time (dashboards, CLI watchers, or Antigravity background watchers)."#);

pub const BUILD_SCORER_SKILL: &str = concat!("# Building a Pluggable Scorer Plugin (Language-Agnostic JSON Stdio Protocol)\n", route_preamble!(), r#"1. Drop an executable script or binary into `scorers/<scorer_id>` (e.g. `.mjs`, `.py`, or compiled Rust binary).
2. `--describe` prints JSON metadata: `{ id, direction: "higher"|"lower", unit, applies_to, description, explanation, floor_kind, floor?, ceiling? }`. **`doc` is the structured page the viewer draws for the scorer** (`tagline`, `inputs[{field,type,meaning}]`, `steps[{title,text,formula?}]`, `outputs[{field,type,meaning}]`, `edge_cases[]`, and an editable `example` `{cell:'status'|'numeric', attrs:['split','weight','category'], items:[{id,...}], control:[...], runs:[...]}` that the Scorers tab runs through the plugin via POST /api/v1/scorers/{scorer_id}/try); tests/scorer_explanations.cjs fails a plugin without it. **`explanation` says in plain prose how the score is calculated** (what is counted, how it is weighted, what the floor and ceiling mean, edge cases such as a run with no outcomes); the viewer's Scorers tab shows it and GET /api/v1/scorers serves it. **The scorer owns its meaningful zero**, so it must say what a score of nothing is: `floor_kind: "fixed"` with `floor` and `ceiling` (e.g. 0 and 1 for a pass rate; 2.0 and 0.0 for bits per base, where lower is better, so the ceiling is the smaller number), or `"data_dependent"` when the floor and ceiling depend on the items scored (a bits scorer: every test failing .. every test passing), or `"none"` (the default) when the score has no meaningful zero or no ceiling (an unbounded speedup). The ledger draws progress bars only from what the scorer declares.
3. Batch scoring via stdin/stdout (1 subprocess spawn per benchmark):
   - stdin:  `{ benchmark, priors, control_runs, runs }` (each run carries full raw `outcomes[]`)
   - stdout: `{ scores: { "<run_id>": { value: <number>, floor?: <number>, ceiling?: <number>, details?: <object> } } }`. A `data_dependent` scorer MUST return a finite `floor` and a different `ceiling` with every score, measured on one item set for all runs of a comparison (the control runs fix it); the ledger refuses the batch otherwise. Progress = (value - floor) / (ceiling - floor): 0 is the floor, 1 the ceiling.
4. Register & cache: call `register_scorer` (POST /api/v1/benchmarks/{benchmark_id}/scorers). Scores are cached in SQLite keyed by `(run_id, scorer_id, plugin_sha256)` so editing a plugin auto-invalidates only its cached scores.
5. Preview safely with `score_runs` (POST /api/v1/benchmarks/{benchmark_id}/score) for one model: pass `model`, or the answer is a `model_required` refusal whose `details.models` lists the models with data on the benchmark (the ledger never picks a default model). Then promote with `set_official_scorer` (PATCH /api/v1/benchmarks/{benchmark_id}/official-scorer) to re-rank all tested theories (for `model`, or for every model with runs under `by_model` when it is omitted)."#);

pub const CONFIGURE_BENCHMARK_SKILL: &str = concat!("# Configuring a Benchmark: class, control, scorer, engine, delta_min, N_req\n", route_preamble!(), r#"Work through these steps in order. Every change is a PATCH on a route under /api/v1/benchmarks/{benchmark_id}/ (REST; each step names it); the ledger refuses a misfit with HTTP 200 {ok:false, applied:false, code, reason}.

1. **Onboard.** POST /api/v1/benchmarks with benchmark_id, type (the domain), official_scorer and measurement_class. A runner posts runs with tags.question and per-item outcomes[] (see integrate-runner); a suite with a hidden split labels those items split=hidden and is scored on them only.
2. **Pick the measurement class** (PATCH /api/v1/benchmarks/{benchmark_id}/class). binary_battery = a deterministic pass/fail test battery with per-item outcomes -> jeffreys_net_bits (bits against the CONTROL pass probability of each test). continuous = numeric optimisation or a bounded deterministic score -> speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval or theories_extracted (a count of pool theories). judge_rubric = judge or rubric scored -> lit_discovery_eval. The official scorer must fit the class (class_scorer_mismatch otherwise). If the class is unclear, ask the benchmark's owner; GET /api/v1/health/status-guard lists active benchmarks with no class under unclassified.
3. **Run the baseline controls** (10-20 CONTROL runs for a stochastic control; one for a deterministic one) and read GET /api/v1/controls?benchmark_id=... (MCP get_controls_summary is GET /api/v1/benchmarks/{benchmark_id}/controls, every model at once; GET /api/v1/controls with no model answers per model under by_model, never for a default model): mean, SD, cv, and control_profile: iqr, crash_tail_rate (controls below Q1 - 1.5 IQR), multimodal_hint, headroom. A high crash tail or a multimodal hint means the mean hides collapse risk: prefer the cluster bootstrap and plan on exhaustive proof.
4. **Set control_type** (PATCH /api/v1/benchmarks/{benchmark_id}/control-type): stochastic (an LLM baseline across seeds, the default) or deterministic (a fixed reference program with one value c0).
5. **Choose the inference engine** (PATCH /api/v1/benchmarks/{benchmark_id}/inference-engine). welch_t (default, parametric). hodges_lehmann: exact, no normality assumption, valid at 3-5 runs, robust to a single fluke. cluster_bootstrap: resamples whole runs, use from about 5 runs a side, shows crash risk a median masks. For a deterministic control use hodges_lehmann_1sample (exact sign interval) or cluster_bootstrap_1sample. Cells report inference_engine, ci90, p_value and cliffs_delta; the verdict is the interval against delta_min. Changing the engine can change verdicts: send owners the per-theory verdict diff first and never switch mid-wave.
6. **Pre-register delta_min** (set_delta_min, PATCH /api/v1/benchmarks/{benchmark_id}/delta-min; benchmark owner only), in the scorer's own unit (bits for a binary battery: old pass-rate delta x scored items x mean bits per flipped item; or relative mode, a fraction of the CONTROL median, for multiplicative scorers). Set it before the scored wave.
7. **Read N_req** in control_profile.n_req: the estimated treatment runs for a CI90 to clear delta_min at about 80% power (effect assumed 2 x delta_min). quick_screening (5 runs or fewer): use for fast screening of many theories. standard (up to 12). exhaustive_proof (more, no number suffices with this many controls, or a crash-prone control): run more controls first, then spend the trials on a few theories. Re-read after every new batch of controls.
8. **Changing the official scorer later** (set_official_scorer, PATCH /api/v1/benchmarks/{benchmark_id}/official-scorer) re-ranks everything and needs delta_min re-stated in the new unit: do both together, with the owners' verdict diff sent and no wave in flight."#);

/// The standard for citing code on a run, a benchmark and a scorer (docs/submitting-runs.md says the same at length).
pub const SUBMITTING_RUNS_SKILL: &str = concat!("# Submitting Runs: cite the exact code (code_ref)\n", route_preamble!(), r#"Every run a signed-in caller writes cites the commit of the code it ran, and the ledger checks it exists before it records anything. This holds for both run writes: record_run (POST /api/v1/runs, the runner path; a runner token included, since it acts as its minter) and submit_run (POST /api/v1/runs/submit). With auth off nothing is required.

1. Push first, then cite. Commit and push the experiment code, then send code_ref {"repo": "<owner>/<name>", "commit": "<sha>", "path": "<folder or file, if not the repo root>"} with the run. Send the full 40-character sha (a short sha or a tag also resolves, but only a full sha cannot move or collide). An unpushed commit is refused with code_not_found.
2. Your code can be anywhere. Every code reference (a run's, a benchmark's, a scorer's) is the same {repo, commit, path?, host?}, and any repo name is accepted:
   - one monorepo with paths, e.g. repo DuaneNielsen/theorycraft-experiments with path theories/<id> for a theory's experiment code, benchmarks/<id> for a benchmark (its harness, its control runs), scorers/<file> for a scorer plugin;
   - or a repo of its own (a theory's or a benchmark's own repo, for the credit), with no path when the code is the whole repo.
   Give repo + commit, plus path if the code is not at the root. The path is a folder or file relative to the repo root and is checked to exist at that commit. The same shape goes on create_benchmark (POST /api/v1/benchmarks; code_ref, or the older github_repo naming the repo alone) and register_scorer (POST /api/v1/benchmarks/{benchmark_id}/scorers).
3. Hosts. owner/name is GitHub. A configured code host (a self-hosted GitLab) is named by URL (git@forge:group/name, http://forge:8929/group/name) or by code_ref.host ("forge") with a bare group/name. A repo on any other host is refused. The ledger's app.run_code_hosts may narrow runs to GitHub only; then a run citing the GitLab is refused too.
4. Refusals (each answers ok: false with details.how_to: a message saying what to send, an example body, the allowed hosts, this skill and docs/submitting-runs.md):
   - FIELD_REQUIRED (details.field code_ref): no code was cited. Push and cite the commit.
   - code_not_found: the repo or commit is not on its host, or the path is not in the repo at that commit (details.path). Push the commit, check the repo name, its host and the path (relative to the repo root).
   - code_host_unsupported: the repo is on a host that is neither GitHub nor a configured code host (details.supported).
   - code_host_not_allowed: the host is configured but this ledger takes run code only from details.allowed (GitHub once experiment code is published there).
5. Example (record_run, the runner path): POST /api/v1/runs with {"benchmark_id": "frontier-spec-ab", "arm": "TH-201", "theory_id": "TH-201", "model": "...", "status": "running", "tags": {"question": "Q4"}, "code_ref": {"repo": "DuaneNielsen/theorycraft-experiments", "commit": "<full sha>", "path": "theories/TH-201"}, "outcomes": []}, then stream outcomes and complete it (integrate-runner). The research LedgerClient takes code_ref= on start_run (build it with code_ref(repo, commit, path=...)) and refuses to start a signed-in run without one. The run then lists code_ref {repo, commit, path, url}, the url opening that folder at that commit, so the benchmark owner can inspect or rerun it before certifying."#);

/// Every shipped skill by name (the get_skill enum and the framework's skill resources).
pub const SKILL_NAMES: [&str; 4] = ["integrate-runner", "build-scorer", "configure-benchmark", "submitting-runs"];

const HTTP_METHODS: [&str; 5] = ["GET", "POST", "PATCH", "PUT", "DELETE"];

/// Each REST route a skill body names, as (method if the text gives one, path). A path is a token that starts with
/// "/api/v1/", or any "/..." token right after an HTTP method (so a bare "GET /controls" is caught too). The query string
/// is dropped and ":x" / "<x>" segments become "{x}". A "..." placeholder is kept, so it matches no route.
pub fn skill_routes(body: &str) -> Vec<(Option<String>, String)> {
    let trim = |t: &str| {
        let t = t.trim_matches(|c: char| "`\"'(),;*".contains(c));
        // one sentence-ending '.' or ':' goes; a "..." placeholder stays
        let t = if t.ends_with("...") { t } else { t.strip_suffix(['.', ':']).unwrap_or(t) };
        t.trim_matches(|c: char| "`\"'(),;*".contains(c)).to_string()
    };
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    let mut prev = String::new();
    for raw in body.split_whitespace() {
        let tok = trim(raw);
        let method = HTTP_METHODS.contains(&prev.as_str()).then(|| prev.clone());
        if tok.starts_with('/') && (method.is_some() || tok.starts_with("/api/v1/")) {
            let path = tok.split('?').next().unwrap_or_default();
            let path: Vec<String> = path
                .split('/')
                .map(|seg| match seg.strip_prefix(':').or_else(|| seg.strip_prefix('<').and_then(|s| s.strip_suffix('>'))) {
                    Some(name) => format!("{{{name}}}"),
                    None => seg.to_string(),
                })
                .collect();
            let route = (method, path.join("/"));
            if !out.contains(&route) {
                out.push(route);
            }
        }
        prev = tok;
    }
    out
}

pub fn get_skill_body(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "integrate-runner" => Some((
            "How to integrate a benchmark runner or CLI directly with the Theorycraft HTTP REST API and SSE lifecycle events.",
            INTEGRATE_RUNNER_SKILL,
        )),
        "build-scorer" => Some((
            "How to implement, register, preview, and promote a language-agnostic scorer plugin (JS/Python/Rust) for the Theorycraft server.",
            BUILD_SCORER_SKILL,
        )),
        "configure-benchmark" => Some((
            "How to onboard a benchmark and choose its measurement class, control type, scorer, inference engine, delta_min and N_req tier.",
            CONFIGURE_BENCHMARK_SKILL,
        )),
        "submitting-runs" => Some((
            "How to cite the exact code a run ran (code_ref {repo, commit, path?}): code in any repo (a monorepo with paths or a repo of its own), pushing first, and what each code refusal means.",
            SUBMITTING_RUNS_SKILL,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::routes::route_matches;

    // every route a shipped skill names is a route the server's router serves (its generated
    // route index), with the method the skill gives. tests/v2_protocol.rs requests each one on a running server.
    #[test]
    fn every_route_a_skill_names_is_in_the_route_index() {
        let doc = crate::v2::openapi_document();
        let paths = doc["paths"].as_object().expect("route index has paths");
        let mut checked = 0;
        for name in SKILL_NAMES {
            let (_, body) = get_skill_body(name).expect("shipped skill");
            for (method, path) in skill_routes(body) {
                let served = paths.iter().any(|(pattern, ops)| {
                    route_matches(pattern, &path)
                        && method.as_ref().is_none_or(|m| ops.get(m.to_ascii_lowercase()).is_some())
                });
                assert!(served, "skill {name} names {} {path}, which the router does not serve", method.as_deref().unwrap_or("(any)"));
                checked += 1;
            }
        }
        assert!(checked >= 30, "the extractor found only {checked} routes");
    }

    #[test]
    fn the_extractor_catches_a_bare_path_after_a_method_and_dots() {
        let r = skill_routes("read GET /controls?benchmark_id=... then (PATCH /api/v1/benchmarks/:id/class). and /api/v1/benchmarks/{benchmark_id}/... next.");
        assert_eq!(r, vec![
            (Some("GET".into()), "/controls".into()),
            (Some("PATCH".into()), "/api/v1/benchmarks/{id}/class".into()),
            (None, "/api/v1/benchmarks/{benchmark_id}/...".into()),
        ]);
    }

    // every skill names the route index and the unauthenticated whoami probe.
    #[test]
    fn every_skill_names_the_route_index_and_the_whoami_probe() {
        for name in SKILL_NAMES {
            let (_, body) = get_skill_body(name).unwrap();
            for needle in ["GET /api/v1/openapi", "MCP tool openapi", "GET /api/v1/whoami", "authenticated: false, multi_user: true", "GET /api/v1/benchmarks/{benchmark_id}"] {
                assert!(body.contains(needle), "skill {name} lacks: {needle}");
            }
        }
    }

    // the integrate-runner skill names one runner path, says it ranks uncertified, who certifies,
    // that the token is per person, and keeps the smoke-gate ownership on one line.
    #[test]
    fn integrate_runner_names_one_runner_path() {
        let s = INTEGRATE_RUNNER_SKILL;
        for needle in [
            "Recommended runner path: steps 1-3 (record_run",
            "The run ranks as soon as it completes ok, uncertified",
            "Only the benchmark's owner certifies it, signed in, with certify_run",
            "a token cannot certify",
            "The runner token is per person, not per agent session",
            "--header \"Authorization: Bearer $(cat ~/.config/theorycraft/token)\"",
            "Use submit_run (POST /api/v1/runs/submit) only for",
            "Who records the gate: the runner's token records it when the gate's benchmark is the minter's own",
        ] {
            assert!(s.contains(needle), "integrate-runner skill lacks: {needle}");
        }
        // record_run needs code like submit_run, and the runner skill points at the standard
        for needle in ["record_run requires code_ref {repo, commit, path?}", "get_skill(\"submitting-runs\")", "docs/submitting-runs.md"] {
            assert!(s.contains(needle), "integrate-runner skill lacks: {needle}");
        }
        let gate_lines: Vec<&str> = s.lines().filter(|l| l.contains("Who records the gate:")).collect();
        assert_eq!(gate_lines.len(), 1, "the smoke-gate owner must stay one line: {gate_lines:?}");
    }

    // the submitting-runs skill states the standard and names every code refusal,
    // and the doc it shares with every refusal's how-to exists.
    #[test]
    fn submitting_runs_states_the_standard_and_every_code_refusal() {
        let (_, s) = get_skill_body("submitting-runs").expect("shipped");
        for needle in ["record_run (POST /api/v1/runs", "submit_run (POST /api/v1/runs/submit)", "a runner token included",
            "Your code can be anywhere", "DuaneNielsen/theorycraft-experiments", "theories/<id>", "a repo of its own", "plus path if",
            "Push first, then cite", "full 40-character sha",
            "FIELD_REQUIRED", "code_not_found", "code_host_unsupported", "code_host_not_allowed", "details.how_to", "app.run_code_hosts"] {
            assert!(s.contains(needle), "submitting-runs skill lacks: {needle}");
        }
        let doc = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(crate::service::SUBMITTING_RUNS_DOC);
        let doc = std::fs::read_to_string(&doc).unwrap_or_else(|e| panic!("{}: {e}", doc.display()));
        for needle in ["code_host_unsupported", "code_host_not_allowed", "Your code can be anywhere", "`theories/<id>`", "run_code_hosts", "submitting-runs"] {
            assert!(doc.contains(needle), "docs/submitting-runs.md lacks: {needle}");
        }
        let runner = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/runner-tokens.md")).unwrap();
        assert!(runner.contains("(submitting-runs.md)"), "docs/runner-tokens.md links the standard");
    }
}
