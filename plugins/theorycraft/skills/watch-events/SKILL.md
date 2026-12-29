---
name: watch-events
description: How to wait for something on Theorycraft and carry on when it happens: the owner's answer on a benchmark build, a finished run, a change to a plan. Everything, or only one benchmark, question, experiment or kind of event. For Claude Code, Antigravity, Codex and plain HTTP.
---
# Waiting for something to happen on Theorycraft
Routes and first probe. Every REST path is under /api/v1. The route index is GET /api/v1/openapi (MCP tool openapi, resource emcp://openapi), an OpenAPI 3.1 document generated from the server's own router that names each operation's MCP tool (x-mcp-tool); read it instead of guessing a path. Read one benchmark with GET /api/v1/benchmarks/{benchmark_id} (MCP get_benchmark) instead of the whole list. Probe the ledger first with GET /api/v1/whoami (MCP whoami): it needs no token. On the multi-user ledger without a token it answers authenticated: false, multi_user: true, identity: null. That is expected: reads work, and a write answers 401 until you send a token.
The server cannot start your turn, so you leave a command running that ends, or prints a line, when something happens. It works the same for a person's answer, a finished run and a change to a plan.
## The command
`node <plugin>/scripts/theorycraft-monitor.mjs watch --max-events 1` ends at the next event of any kind and prints it as one line. `<plugin>` is the plugin's folder, two above this file. Start with everything; narrow it when lines come that are not yours:
- `--benchmark ID`, `--question ID`, `--experiment ID` (a wave or a step of an experiment plan): events about any of those named. Repeat an option for more.
- `--event TYPE`: only these types. `run.started`, `run.completed`, `run.updated`, `benchmark.notable_result`, `benchmark.challenge_raised` and `benchmark.challenge_answered` (someone says a benchmark is wrong; its owner answers), `build.owner_acted` (the owner did something on a benchmark build in the web app), `plan.updated`, `plan.target_reached`, `plan.alert`, `plan.decision_answered`, `question.deleted`, `ledger.updated`. `run.*` is all that start with `run.`.
- When several agents work side by side, give each its own filters, so that one event does not set them all to work.
To wait for the owner's answer on a benchmark build, use `node <plugin>/scripts/theorycraft-monitor.mjs wait --benchmark ID`: it also ends at once when the owner answered before you started it.
## Running it so that you hear it
- **Claude Code:** run it with the Bash tool with `run_in_background: true`, say what you are waiting for, and end your turn. You are woken when it ends.
- **Antigravity:** run it with `run_command` as a background task and end your turn. You are woken when it ends.
- **Codex:** run it in the foreground and keep waiting for that same command until it ends; do not end your turn, because nothing starts a new one. If a wait returns with nothing yet, wait again.
- **Any other app:** if it tells you when a background command ends, do as Claude Code does; if not, do as Codex does. Without a shell you cannot wait: say so.
When it ends, do what the line asks, then start it again if you still want to hear more. It prints a `--last-event-id` to add, so nothing that happened in between is missed. An event says that something changed, not what to do: read the record it names before you act. Your own writes make events too. If your session is closed nothing can wake you; tell the person so.
## Without the plugin
The same stream is GET /api/v1/events (server-sent events; it needs no token). The filters are `benchmark_id`, `question_id`, `experiment` and `event`, each a comma-separated list, and `limit=1` ends it after the next event: `curl -sN 'https://theorycraft.gigamind.io/api/v1/events?benchmark_id=ID&event=run.completed&limit=1'`. A stream that ends with `emcp.draining` or with nothing was cut off: ask again, with the last `id:` you saw as the `Last-Event-ID` header.
