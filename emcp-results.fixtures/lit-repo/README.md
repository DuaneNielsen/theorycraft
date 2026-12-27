# lit-review

A small benchmark: given a research question and a fixed collection of papers, find the papers that bear on the question and say what each one found.

- This is a git checkout of `rae/lit-review`. The ledger pins it at commit `e4f5a6b`.
- To add or change a file, commit it with git and push to `origin`. Cite the commit by its id.
- 6 items: 2 visible (`vis_01`, `vis_02`) and 4 hidden (`hid_01` to `hid_04`). Each is one research question over the same collection.
- Nothing here needs executing.

| Path | What it holds |
| --- | --- |
| `tasks/` | one file per item: the research question and what a good review covers |
| `papers/INDEX.md` | the fixed collection the agent searches: 40 papers, title and abstract |
| `rubric.md` | the rubric the judge model scores a review against |

Scores: a judge model gives each review 0 to 10 against the rubric. All questions are about evaluating coding agents.
