# promql-fix

A small benchmark: repair a broken PromQL query so it returns the intended series.

- This is a git checkout of `rae/promql-fix`. The benchmark was piloted at commit `a1b2c3d`, which the logs and run files cite: `rae/promql-fix@a1b2c3d: <path>`.
- To add or change a file, commit it with git and push to `origin`. Cite the commit by its id.
- 6 items: 2 visible (`vis_01`, `vis_02`) and 4 hidden (`hid_01` to `hid_04`). Each is one query with one or two faults.
- Everything has already been run. Nothing here needs executing: read the logs.

| Path | What it holds |
| --- | --- |
| `tasks/` | one file per item: the broken query, the error, what the query is for |
| `grader/check.py` | the grader: runs the answer against a fixed dataset and compares the series it returns |
| `solutions/` | a reference answer per item (sealed: never mounted for the agent under test) |
| `alternatives/`, `lazy/` | answers used for the grader controls |
| `logs/reference-check.txt` | every reference answer run through the grader |
| `logs/isolation-check.txt` | what the agent under test can and cannot reach |
| `logs/grader-controls/` | the four grader controls |
| `logs/pilot/pilot-N/` | once the pilot has run: per-item transcripts of the baseline runs, the agent's answer and the grader's verdict |
| `runs/` | once a scored run is in: finished runs as JSON, in the shape `record_run` takes |

Scores: one pass or fail per item. All items come from one team's dashboards.
