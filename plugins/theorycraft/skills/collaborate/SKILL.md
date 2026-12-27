---
name: collaborate
description: How to collaborate on Theorycraft research questions across multiple users: discovering existing open questions and certified answers, searching and extending the question's Forgejo paper dump, coordinating on the shared experiment plan with freshness and step-owner agency, posting Notable Results, and reproducing/certifying collaborator results as a benchmark owner.
---
# Collaborating on Theorycraft Research Questions
Routes and first probe. Every REST path is under /api/v1. The route index is GET /api/v1/openapi (MCP tool openapi, resource emcp://openapi), an OpenAPI 3.1 document generated from the server's own router that names each operation's MCP tool (x-mcp-tool); read it instead of guessing a path. Read one benchmark with GET /api/v1/benchmarks/{benchmark_id} (MCP get_benchmark) instead of the whole list. Probe the ledger first with GET /api/v1/whoami (MCP whoami): it needs no token. On the multi-user ledger without a token it answers authenticated: false, multi_user: true, identity: null. That is expected: reads work, and a write answers 401 until you send a token.

## 1. Discovery & Collaborator Loop
1. **Search before duplicating research.** Call GET /api/v1/questions (MCP `list_research_questions`) with the user's topic or keywords as `query` to check whether an open question already exists.
2. **Summarize certified evidence first.** Call GET /api/v1/questions/{question_id} (MCP `get_research_question`). Give the user a concise, practical answer grounded in `answer` and `theories` (citing theory IDs, standing, coverage, lift, CI90 and certified run counts; a promising lead is not an answer), note the team's `repo_url` and `contributors`, and offer to contribute if they want to push the frontier further.
3. **Inspect and extend the question's Forgejo paper dump (1 repo per question).**
   - Call GET /api/v1/questions/{question_id}/repo (MCP `get_question_repo`) to inspect the public Forgejo repo metadata (`repo_url`, `sso_provider`, `paper_count`, `indexed_at`, `branches`).
   - **Per-question fork workflow:** every question has its own dedicated repository (`theorycraft/Q<n>` — never a per-user monorepo). Fork `theorycraft/Q<n>` to `<user>/Q<n>` to contribute literature updates, extracted open-license papers, or notes, and open a Pull Request back to `theorycraft/Q<n>`.
   - **Standard repo layout & licensing (`templates/question-repo/LAYOUT.md`):**
     - `README.md` must keep a **Table of Contents at the top**, question overview, linked standalone benchmark repos, and a paper index generated from `papers/index.json` (with `papers/INDEX.md` holding the complete table for large pools).
     - Store extracted full-text Markdown under `papers/articles/<slug>.md` (`storage_mode: "extracted_fulltext"`) **only** for explicitly redistributable licenses (`CC-BY*`, `CC-BY-SA*`, `CC0*`, `MIT`, `Apache-2.0`, `public-domain`). Keep `arxiv-nonexclusive`, `all-rights-reserved`, and unknown-license papers strictly as `reference_only` cards under `papers/notes/<slug>.md` (never commit copyrighted full text or PDFs).
     - Use `python3 scripts/question_repo_format.py fetch-open-papers --repo-dir <dir>` and `python3 scripts/question_repo_format.py render-readme --repo-dir <dir> --question-json <file>` before opening a PR.
   - Search indexed papers with GET /api/v1/questions/{question_id}/papers/search (MCP `search_question_papers`) in `hybrid` (keyword/TF-IDF) or `genealogy` (citation walk from `seed_paper_ids`) mode, noting `linked_theory_id` to separate already-tested papers from untested leads.
   - Read full methods and citations with GET /api/v1/questions/{question_id}/papers/{paper_id} (MCP `fetch_paper`).
   - When external search finds new papers, index them via POST /api/v1/questions/{question_id}/papers (MCP `add_papers_to_dump`) — duplicates are skipped automatically by `paper_id` and a new `commit_sha` is recorded.
4. **Coordinate on the shared experiment plan (freshness & agency).**
   - Read GET /api/v1/questions/{question_id}/plan (MCP `read_experiment_plan`) before starting runs. It gives you your own next task and, in `others_at_work`, who else has steps open. Each reports its `contributor` and pull-based `freshness`: `active` (< 12h), `stale` (12–48h), or `abandoned` (> 48h).
   - **Step-owner agency:** never modify or cancel another contributor's step — PATCH /api/v1/questions/{question_id}/plan/nodes/{node_id} (MCP `update_experiment_step`) enforces `not_step_owner` if you are not that step's contributor. Leave stale or abandoned waves untouched.
   - Add your own steps with POST /api/v1/questions/{question_id}/plan/amend (MCP `amend_experiment_plan`): `add_wave` with the `theory_id` you registered. You work and close those steps yourself.
5. **Submit your theory and runs.**
   - Register your theory with POST /api/v1/theories/submit (MCP `submit_theory`); your identity is recorded as its immutable `owner`. Write plain, self-contained titles and method descriptions—avoid undefined internal shorthand like `Phase 3a`, `v2`/`v5`, or bare `Ablation of TH-###`—because the ledger's clarity gate rejects opaque jargon.
   - Record runs with POST /api/v1/runs (MCP `record_run`), finished or streamed as they go (`integrate-runner`, `submitting-runs`) citing a pushed `code_ref`.
   - When an uncertified theory achieves `SIGNIFICANT_GAIN`, Theorycraft flags `notable_result: true` with badge `Notable Result` on GET /api/v1/questions/{question_id} (MCP `get_research_question`, in the theory's `benchmarks`) and emits `benchmark.notable_result` on GET /api/v1/events to notify the benchmark owner.

## 2. Benchmark-Owner Certification Loop
1. **Check for Notable Results on your benchmarks.** Call GET /api/v1/notable-results (MCP `list_notable_results`) with `owned_only: true` to list uncertified `SIGNIFICANT_GAIN` theories awaiting review on benchmarks you own (with `theory_owner`, `delta`, `code_ref`, and `run_ids`).
2. **Proactively offer to inspect and reproduce.** Summarize each Notable Result for the benchmark owner and offer to inspect the collaborator's `code_ref` commit and run an independent reproduction before certifying.
3. **Reproduce and certify.**
   - Run an independent reproduction via POST /api/v1/runs (MCP `record_run`) against the collaborator's `code_ref`; the ledger records `reproduced_by` as you while keeping the collaborator as the immutable `theory_owner`.
   - If the reproduction matches, certify the collaborator's runs and your reproduction run via POST /api/v1/runs/{run_id}/certify (MCP `certify_run`) over a signed-in JWT session (runner tokens cannot certify).
4. **Verify certified leaderboard and attribution.** Confirm the theory now ranks on GET /api/v1/questions/{question_id} (MCP `get_research_question` with `certified_only: true`) with `notable_result: false`, and inspect its `contributors` to verify both the theory owner (`winning_theories_owned`, `certified_wins`) and the reproducer (`reproductions_contributed`) are credited.
