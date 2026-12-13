# Using UK AISI Inspect AI with Theorycraft

`inspect_theorycraft.py` bridges UK AISI [Inspect AI](https://inspect.aisi.org.uk/) `.eval` logs into the Theorycraft ledger via `emcp_ledger_client.py`.

## Design contract

1. **Inspect is an instrument, not a new benchmark revision.** Every exported run carries `tags.instrument = inspect-<version>+tm:<hash8>` and an `inspect-` run ID prefix, keeping Inspect cells cleanly separated from legacy runner cells in `rule_advice` and `score_runs`.
2. **`.eval` logs are the immutable evidence archive.** `evidence_path` points to the `.eval` file on disk so any run can be inspected in `inspect view` or re-scored later without re-running the model.
3. **Existing official scorers stay authoritative.** Wrap your benchmark's official deterministic scorer in an Inspect `@scorer` (or export raw outcomes and let the ledger's official scorer evaluate them).

## Quickstart

### 1. Export a finished `.eval` log from the CLI

```bash
EMCP_LEDGER_URL=http://127.0.0.1:4190 \
python3 inspect_theorycraft.py export path/to/run.eval \
  --benchmark-id my-bench \
  --arm CONTROL \
  --wave inspect-w1 \
  --question Q4 \
  --task-module path/to/my_task.py \
  --code-repo owner/repo \
  --code-commit <40-char-sha>
```

For a treatment arm paired with a control run:

```bash
python3 inspect_theorycraft.py export path/to/treatment.eval \
  --benchmark-id my-bench \
  --arm TH-101 \
  --theory-id TH-101 \
  --paired-control-run-id inspect-my-bench-CONTROL-... \
  --wave inspect-w1 \
  --question Q4 \
  --task-module path/to/my_task.py
```

### 2. Export from Python (or automatically via `TheorycraftLedgerHook`)

```python
from emcp_ledger_client import LedgerClient
from inspect_theorycraft import export_eval_log, compute_instrument_tag

client = LedgerClient(fail_open=False)
export_eval_log(
    "path/to/run.eval",
    client,
    benchmark_id="my-bench",
    arm="TH-101",
    theory_id="TH-101",
    wave="inspect-w1",
    question="Q4",
    instrument=compute_instrument_tag(task_module_path="my_task.py"),
)
```

### 3. Re-score an existing `.eval` archive in place

When an answer key or rubric evolves, re-score the saved `.eval` log with Inspect and submit the updated outcomes in place (preserving prior scores in `rescore_history`):

```bash
python3 inspect_theorycraft.py rescore path/to/rescored.eval \
  --run-id inspect-my-bench-TH-101-... \
  --scorer-revision pool-v4 \
  --reason "Re-scored against updated answer key"
```
