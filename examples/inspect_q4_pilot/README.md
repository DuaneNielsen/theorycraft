# Inspect AI Q4 Literature Discovery Pilot

Three non-trivial literature-discovery methods implemented as UK AISI Inspect AI solvers and wired to Theorycraft via `inspect_theorycraft.py`:

| Solver | Paper | Inspect AI Primitive Exercised |
| --- | --- | --- |
| `pasa_search_reflect_solver` | PaSa (`arxiv:2501.10120`) / Search-R1 | Multi-turn search-reflect-requery loop + citation/reference graph traversal + trajectory trace in `TaskState.store`. |
| `robotanalyst_screening_solver` | RobotAnalyst (`doi:10.1002/jrsm.1311`) | Stateful in-solver `scikit-learn` TF-IDF + `LogisticRegression` active-learning loop with live retraining and recall stopping criterion. |
| `surveyx_provenance_repair_solver` | SurveyX (`arxiv:2502.14776`) / CiteFix | 3-stage `chain(retrieve, draft, audit_and_repair)` pipeline fetching real abstracts, pruning nonexistent citations, and repairing misattributions. |

## Quickstart

```bash
# Install dependencies in your runner venv
uv pip install inspect-ai scikit-learn

# Run against live OpenAlex + real LLM (set AUTORESEARCH_TASKS_PATH and AUTORESEARCH_SCORER_DIR)
python3 -c "
from inspect_ai import eval as inspect_eval
from examples.inspect_q4_pilot import autoresearch_bench_task, LiveScholarlyIndex
from examples.inspect_q4_pilot.solvers import pasa_search_reflect_solver
from emcp_ledger_client import LedgerClient
from inspect_theorycraft import export_eval_log, compute_instrument_tag

index = LiveScholarlyIndex(cache_dir='.cache/openalex')
logs = inspect_eval(
    autoresearch_bench_task(limit=5, solver_impl=pasa_search_reflect_solver(index, use_llm=True), index=index),
    model='anthropic/claude-sonnet-5',
)
export_eval_log(
    logs[0].location,
    LedgerClient(fail_open=False),
    benchmark_id='autoresearch-bench-s42',
    arm='TH-128',
    theory_id='TH-128',
    wave='inspect-w1',
    question='Q4',
    instrument=compute_instrument_tag(task_module_path='examples/inspect_q4_pilot/benchmark.py'),
)
"
```

Pass `use_llm=False` with `build_offline_corpus_for_samples(...)` for deterministic zero-cost offline verification.
