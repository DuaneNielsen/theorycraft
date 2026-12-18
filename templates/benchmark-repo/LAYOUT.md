# Canonical Per-Benchmark Repository Layout

Every per-benchmark Forgejo repository (`theorycraft/<benchmark-id>`, and contributor forks `<user>/<benchmark-id>`) follows this standardized layout so contributors and agents can understand, run, and extend any benchmark without guesswork.

## Directory Structure

```text
<benchmark-id>/
├── README.md                    # Rendered from README.md.tmpl; validated by benchmark_repo_format.py
├── benchmark.json               # Machine-readable metadata: ID, scorer, calibration, runner commands, questions
├── control/                     # Native-harness CONTROL runner (default tools + simple naive prompt)
├── dataset/                     # Public evaluation cases/items (hidden splits stay outside public forks if applicable)
└── theories/
    └── <theory-slug>/
        ├── README.md            # Plain-English description of the theory implementation and invocation
        ├── theory.json          # Optional metadata (theory_id, title, summary, status, owner)
        └── ...                  # Implementation files
```

## Required `README.md` Sections

Every benchmark repository `README.md` must include:

1. **Table of Contents** at the very top of the document (first `##` section) linking to all five required sections.
2. **What This Benchmark Tests** — plain-English explanation of the benchmark, capability evaluated, task/dataset structure, and links to its parent research question repository (`https://git.theorycraft.gigamind.io/theorycraft/<Q#>`).
3. **Scoring & Calibration** — metric definition, official scorer, baseline model, control operating band, inference engine, `delta_min`, `N_req`, and validity gates.
4. **How to Run** — copy-pasteable commands for prerequisites/setup, running the control baseline, running a theory implementation, and recording/submitting runs to Theorycraft.
5. **Theory Implementations** — directory convention (`theories/<theory-slug>/`) and a Markdown index table of implementations tested against the benchmark.
6. **Contributing (Fork & Pull Request)** — workflow to fork `<benchmark-id>`, add a theory implementation, run control + theory, and open a Pull Request back to upstream.

## Generating and Validating `README.md`

Use `scripts/benchmark_repo_format.py` from the Theorycraft repository:

```bash
# Render a complete README.md from benchmark.json and a theories/ directory
python3 scripts/benchmark_repo_format.py render-readme \
  --benchmark-json benchmark.json \
  --theories-dir theories \
  --output README.md

# Validate an existing benchmark README.md
python3 scripts/benchmark_repo_format.py validate-readme README.md
```

## Control Baseline Design

`control/` must evaluate the agent **out of the box in its native harness** — using its full default toolset and capabilities with only a simple, naive prompt stating the goal with minimal steering. Do **not** artificially restrict default tools or build a custom "control tool" as `CONTROL` (beating a crippled or bespoke baseline confounds lift over out-of-the-box usage). If you want to compare against a restricted toolset or custom baseline tool, place it under `theories/<theory-slug>/` and run it as a separate ablation / competing treatment arm, never as `CONTROL`. If out-of-the-box `CONTROL` is near ceiling or floor, adjust the task pool, hidden split, or grading rubric — never strip native tools to manufacture headroom.

## Git Pull Requests vs. Ledger Certification

- **Git PRs** share code, documentation, and reproducibility artifacts in `theorycraft/<benchmark-id>`.
- **Theorycraft Certification** is a separate benchmark-owner ledger flag (`POST /api/v1/runs/{run_id}/certify` / MCP `certify_run`) granted after independent reproduction. Merging a Git PR does not certify runs on the Theorycraft leaderboard.
