
//! Built-in Theorycraft skills, backed by the versioned `SKILL.md` files under
//! `plugins/theorycraft/skills/<name>/SKILL.md` so the EMCP marketplace plugin,
//! SEP-2640 skills-over-MCP discovery, and the legacy `get_skill` tool stay in lockstep.

const INTEGRATE_RUNNER_MD: &str = include_str!("../plugins/theorycraft/skills/integrate-runner/SKILL.md");
const BUILD_SCORER_MD: &str = include_str!("../plugins/theorycraft/skills/build-scorer/SKILL.md");
const CONFIGURE_BENCHMARK_MD: &str = include_str!("../plugins/theorycraft/skills/configure-benchmark/SKILL.md");
const SUBMITTING_RUNS_MD: &str = include_str!("../plugins/theorycraft/skills/submitting-runs/SKILL.md");
const QUESTION_MD: &str = include_str!("../plugins/theorycraft/skills/question/SKILL.md");
const BENCHMARK_CALIBRATION_MD: &str = include_str!("../plugins/theorycraft/skills/benchmark-calibration/SKILL.md");
const COLLABORATE_MD: &str = include_str!("../plugins/theorycraft/skills/collaborate/SKILL.md");
const ISSUE_MD: &str = include_str!("../plugins/theorycraft/skills/issue/SKILL.md");

/// Parse YAML frontmatter (`--- ... ---`) from a `SKILL.md` document, returning `(description, body)`.
fn parse_skill_md(raw: &'static str) -> (&'static str, &'static str) {
    let rest = raw.strip_prefix("---\n").expect("SKILL.md must start with YAML frontmatter ---");
    let (frontmatter, body) = rest.split_once("\n---\n").expect("SKILL.md must close YAML frontmatter ---");
    let description = frontmatter
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(str::trim)
        .expect("SKILL.md frontmatter must declare description:");
    (description, body.trim_end_matches('\n'))
}

/// Every shipped skill by name (the get_skill enum and the framework's skill resources).
pub const SKILL_NAMES: [&str; 8] = [
    "integrate-runner",
    "build-scorer",
    "configure-benchmark",
    "submitting-runs",
    "question",
    "benchmark-calibration",
    "collaborate",
    "issue",
];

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
        "integrate-runner" => Some(parse_skill_md(INTEGRATE_RUNNER_MD)),
        "build-scorer" => Some(parse_skill_md(BUILD_SCORER_MD)),
        "configure-benchmark" => Some(parse_skill_md(CONFIGURE_BENCHMARK_MD)),
        "submitting-runs" => Some(parse_skill_md(SUBMITTING_RUNS_MD)),
        "question" => Some(parse_skill_md(QUESTION_MD)),
        "benchmark-calibration" => Some(parse_skill_md(BENCHMARK_CALIBRATION_MD)),
        "collaborate" => Some(parse_skill_md(COLLABORATE_MD)),
        "issue" => Some(parse_skill_md(ISSUE_MD)),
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
        let (_, s) = get_skill_body("integrate-runner").expect("shipped");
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
            "Your code can be anywhere", "<owner>/theorycraft-experiments", "theories/<id>", "a repo of its own", "plus path if",
            "https://git.theorycraft.gigamind.io/<owner>/<repo>", "theory-yield-q4",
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

    #[test]
    fn skills_use_role_words_and_surface_whoami_ownership() {
        for name in SKILL_NAMES {
            let (_, body) = get_skill_body(name).expect("shipped skill");
            assert!(!body.contains("Duane"), "skill {name} must not hardcode a person name");
            assert!(!body.contains("forge:8929"), "skill {name} must not cite stale forge:8929");
            assert!(!body.contains("frontier-spec-ab"), "skill {name} must not cite private benchmark frontier-spec-ab");
        }
        for name in ["question", "configure-benchmark"] {
            let (_, body) = get_skill_body(name).expect("shipped skill");
            for needle in [
                "You act as the signed-in principal",
                "inspect `multi_user` and `owns` first",
                "Ask the principal first",
                "Runner tokens are additive-only and are a separate case from your signed-in session; do not borrow one.",
            ] {
                assert!(body.contains(needle), "skill {name} lacks: {needle}");
            }
        }
    }

    #[test]
    fn golden_path_docs_match_measurement_class_validator() {
        let instructions = include_str!("v2/instructions.md");
        assert!(
            !instructions.contains("overall_pass_rate"),
            "src/v2/instructions.md must not recommend overall_pass_rate as an official_scorer"
        );
        let (_, cfg_skill) = get_skill_body("configure-benchmark").expect("shipped skill");
        let errors_doc = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/errors.md"),
        )
        .expect("docs/errors.md");

        // Every (measurement_class, official_scorer) allowed by the validator is documented in all three places.
        for (class, allowed) in crate::service::MEASUREMENT_CLASSES {
            assert!(instructions.contains(class), "instructions.md missing measurement_class {class}");
            assert!(cfg_skill.contains(class), "configure-benchmark SKILL.md missing measurement_class {class}");
            assert!(errors_doc.contains(class), "docs/errors.md missing measurement_class {class}");
            for scorer in *allowed {
                assert!(
                    crate::service::check_class_fit(class, scorer).is_ok(),
                    "validator rejected ({class}, {scorer})"
                );
                assert!(instructions.contains(scorer), "instructions.md missing allowed scorer {scorer} for {class}");
                assert!(cfg_skill.contains(scorer), "configure-benchmark SKILL.md missing allowed scorer {scorer} for {class}");
                assert!(errors_doc.contains(scorer), "docs/errors.md missing allowed scorer {scorer} for {class}");
            }
        }

        // Parse the create_benchmark(...) example in instructions.md and verify its (measurement_class, official_scorer) pair is valid.
        let extract = |haystack: &str, key: &str| -> String {
            let pat = format!("{key}=\"");
            let rest = haystack.split_once(&pat).unwrap_or_else(|| panic!("missing {pat} in instructions.md")).1;
            rest.split_once('"').unwrap().0.to_string()
        };
        let example_class = extract(instructions, "measurement_class");
        let example_scorer = extract(instructions, "official_scorer");
        crate::service::check_class_fit(&example_class, &example_scorer)
            .unwrap_or_else(|e| panic!("instructions.md example ({example_class}, {example_scorer}) failed validator: {e}"));
    }

    #[test]
    fn native_harness_control_rule_is_codified_across_skills_and_instructions() {
        for name in ["configure-benchmark", "benchmark-calibration", "question"] {
            let (_, body) = get_skill_body(name).expect("shipped skill");
            for needle in [
                "out of the box in its native harness",
                "default toolset",
                "naive prompt",
                "control tool",
                "ablation",
            ] {
                assert!(
                    body.contains(needle),
                    "skill {name} must codify native-harness CONTROL rule (missing: {needle})"
                );
            }
        }
        let (_, calib_body) = get_skill_body("benchmark-calibration").expect("shipped skill");
        assert!(
            calib_body.contains("strip or restrict the agent's native tools to manufacture headroom"),
            "benchmark-calibration must forbid stripping native tools to manufacture headroom"
        );

        let instructions = include_str!("v2/instructions.md");
        for needle in [
            "out of the box in its native harness",
            "default toolset",
            "naive prompt",
            "control tool",
            "ablation",
        ] {
            assert!(
                instructions.contains(needle),
                "src/v2/instructions.md must codify native-harness CONTROL rule (missing: {needle})"
            );
        }
    }
}
