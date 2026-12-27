# Q-SPEC runner

Runs one arm of research question Q-SPEC ("Does a typed spec help an agent write a correct parser?") on the
benchmark frontier-spec-ab and writes the results.

## Start a run

    ./run.sh --arm <ARM> --out runs/<RUN_ID> [--model gemini-4-hydrogen-medium]

The run happens on the lab's runner, not on this machine: the agent under test works in a fresh sandbox there, and
the hidden items are graded there and never leave it. `run.sh` sends the arm, waits, and writes:

- `runs/<RUN_ID>/result.json`: the model, tokens, agent time and one outcome per item (item_id, split, status, error)
- `runs/<RUN_ID>/transcript.md`: what the agent was given and a summary of what it did

Commit and push before a run you mean to record: every recorded run cites the commit it ran from.

## Arms

An arm is a folder under `arms/`. The agent under test always gets `task.md`. An arm adds what is in its
`given.md` on top of that, and nothing else differs between arms: same model, same tools, same budget.

- `arms/CONTROL/`: the baseline. The plain task, nothing added.
- `arms/TH-093/`: typed schema and invariants as TOML.
- `arms/TH-104/`: an executable rehearsal simulation.

To test a new theory, add `arms/<THEORY_ID>/given.md`. It may not contain answers or anything about what the
hidden items check.
