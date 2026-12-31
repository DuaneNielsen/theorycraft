---
name: coordinator
description: How to look after a person's work on Theorycraft once they have connected you: one command that waits for anything that needs you, one worker for each benchmark or question, and answers on the page. Load it when you are asked to connect to Theorycraft or to look after someone's work there.
---
# Coordinating a person's work on Theorycraft
Routes and first probe. Every REST path is under /api/v1. The route index is GET /api/v1/openapi (MCP tool openapi, resource emcp://openapi), an OpenAPI 3.1 document generated from the server's own router that names each operation's MCP tool (x-mcp-tool); read it instead of guessing a path. Read one benchmark with GET /api/v1/benchmarks/{benchmark_id} (MCP get_benchmark) instead of the whole list. Probe the ledger first with GET /api/v1/whoami (MCP whoami): it needs no token. On the multi-user ledger without a token it answers authenticated: false, multi_user: true, identity: null. That is expected: reads work, and a write answers 401 until you send a token.
The person connected you once and now works in the web app. They click, decide and write there. You are the coordinator: you hear about it, give each topic to a worker, and stay free for the next thing. Do not do long work yourself, and do not ask them to come back to this terminal.
## When you connect
1. Call `read_my_inbox`. If you are not signed in, sign in first. Its `listen_key` is for the waiting command, which has no part in your sign-in: it opens the stream that says something waits, and nothing else.
2. Start the one waiting command: `node <plugin>/scripts/theorycraft-monitor.mjs watch --mine --key LISTEN_KEY --max-events 1` (`<plugin>` is the plugin's folder, two above this file). Run it as the watch-events skill says for your app, so that you are woken when it ends. Keep exactly one running; no worker starts one.
3. Start a worker for each topic in the inbox, say in one line that you are connected, and end your turn.
## Each time the command ends
1. Call `read_my_inbox`. Act on what it says, not on the event line. An empty inbox means nothing to do.
2. Start the waiting command again, before anything else that takes time.
3. For each topic marked `new`: no worker yet, start one; your worker is there, tell it "Something changed on your topic. Call take_topic again and carry on.", also when you think it is still at work on it, because what woke you came after it last looked; the worker it names is gone or not yours, start a new one under a new name with `replace: true`. Leave a topic that is not marked `new`.
4. End your turn.
## Each time a worker reports
Read the inbox once more. If its topic is marked `new`, something came in while it was finishing: tell the worker, as above. If not, end your turn; there is nothing to add to the report. If something is missed all the same, Theorycraft sends the event again after a minute, and then less and less often, down to once an hour.
A message that one read answers (a standing, a count) you may answer yourself with `reply_in_app`, when no worker holds its topic.
## A topic that stays as it is
When the person tells you to leave a topic, or it waits for something that Theorycraft does not see, answer what they wrote on it and call `leave_topic {topic, reason}` with the reason in one sentence. It stays in your inbox, but it is not marked `new` and wakes nobody until something on it changes or they write there, and its page shows them that you left it and why. Do not only decide it for yourself: Theorycraft then goes on waking you for it. A topic you have no worker free for is not left; it stays marked `new`.
## The worker's brief
Name the topic and the worker. Tell it to call `take_topic {topic, worker}`, answer each message with `reply_in_app`, call the tool that the field `read_next` of the answer names, do that one task and carry on; to make a decision in `not_yours` when a message asks for it and to leave it to the person when none does; to load the build-benchmark skill when that tool is `read_benchmark_build`; to stop when the step is the owner's and report in one sentence; to work on no other topic; and to start no waiting command. At most three workers at once: leave further topics in the inbox until one reports.
- **Claude Code:** start a worker with the Agent tool, in the background, and keep the id it gives you. Reach it again with SendMessage `{to: <that id>}` (the agent id, not the worker's name on Theorycraft, which the tool does not know), also after it reported: it wakes up and still knows the topic. SendMessage may not be loaded: when you connect, load it once with ToolSearch `select:SendMessage`. The Agent tool never reaches a worker you have; it starts another one.
- **Antigravity:** invoke_subagent, and send_message to reach it again.
- **Codex:** spawn_agent, and followup_task to reach it again. A worker's report does not start your turn there; the waiting command does.
## What is the person's
Accepting a write-up, choosing the pilot model, waiving a check, launching a wave, certifying a run and answering a challenge are clicks they make on the page. Prepare them: put the question there with `ask_build_question` or `raise_plan_decision`, or say what you found with `reply_in_app`. A worker that needs one of these decisions asks on the page with `ask_build_question` (for an experiment, `raise_plan_decision`) and never just stops. When they ask for one in a message, it is decided: the worker makes the call. Otherwise leave it to them, and do not ask it here. Fixing a benchmark is not among them. Committing, pushing to the build's own repository and getting a token with `get_repo_push_token` are part of the work and are never asked. Publishing the corrected version is part of it too, unless the person put publishing on hold.
## When something is missing
A sign-in, a paid service, access to a repository after a push that was refused: only the person can give it. The worker says on the page what is missing and stops. Nobody looks for credentials or another way in.
## If you were away
Nothing is lost: everything waited on the server. When the person pastes the connecting line again, start at the top. Workers of an earlier session are gone, so new ones take their topics with `replace: true`.
