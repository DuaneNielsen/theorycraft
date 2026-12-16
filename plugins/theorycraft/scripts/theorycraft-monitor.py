#!/usr/bin/env python3
"""Theorycraft experiment plan monitor (stdlib-only Python 3).

Subcommands:
  watch   Subscribe to GET /api/v1/events?question_id=<Q> with Last-Event-ID
          reconnect and emit wake lines on plan.target_reached, plan.alert,
          plan.decision_answered, and plan.updated.
  status  One-shot check of GET /api/v1/questions/<Q>/plan/next and /plan.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any


def resolve_token(explicit: str | None) -> str | None:
    if explicit and explicit.strip():
        return explicit.strip()
    env_tok = os.environ.get("THEORYCRAFT_TOKEN", "").strip()
    if env_tok:
        return env_tok
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg) if xdg else Path.home() / ".config"
    tok_file = base / "theorycraft" / "token"
    try:
        if tok_file.is_file():
            raw = tok_file.read_text(encoding="utf-8").strip()
            if raw:
                return raw
    except OSError:
        pass
    return None


def make_headers(token: str | None, accept: str, last_event_id: str | None = None) -> dict[str, str]:
    headers = {"Accept": accept, "User-Agent": "theorycraft-monitor/0.3.0"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if last_event_id:
        headers["Last-Event-ID"] = last_event_id
    return headers


def http_get_json(url: str, token: str | None, timeout: float = 15.0) -> Any:
    req = urllib.request.Request(url, headers=make_headers(token, "application/json"))
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def format_event_line(event_type: str, data: dict[str, Any]) -> str:
    if event_type == "plan.target_reached":
        nid = data.get("node_id", "?")
        arm = data.get("arm", "?")
        bench = data.get("benchmark_id", "?")
        ok = data.get("ok", 0)
        target_n = data.get("target_n", 0)
        if data.get("all_targets_complete"):
            return f"READY_TO_COMPLETE: {nid} — {arm} {bench} {ok}/{target_n} ok (all targets complete)"
        return f"[{nid}] {arm} {bench} {ok}/{target_n} ok"
    if event_type == "plan.alert":
        nid = data.get("node_id", "?")
        kind = data.get("alert_kind", "alert")
        run_id = data.get("run_id", "")
        arm = data.get("arm", "")
        bench = data.get("benchmark_id", "")
        extra = " ".join(x for x in [f"run={run_id}" if run_id else "", arm, bench] if x)
        return f"ALERT: {nid} {kind}" + (f" ({extra})" if extra else "")
    if event_type == "plan.decision_answered":
        did = data.get("decision_id", "?")
        nid = data.get("node_id", "?")
        ans = data.get("answer_key", "?")
        note = data.get("answer_note") or ""
        suffix = f" — {note}" if note else ""
        return f"DECISION_ANSWERED: {did} ({nid}) -> {ans}{suffix}"
    if event_type == "plan.updated":
        qid = data.get("question_id", "?")
        action = data.get("action", "updated")
        nid = data.get("node_id")
        ready = data.get("ready_nodes")
        parts = [f"PLAN_UPDATED: {qid} {action}"]
        if nid:
            parts.append(f"node={nid}")
        if ready is not None:
            parts.append(f"ready={','.join(ready) if ready else 'none'}")
        return " ".join(parts)
    return f"{event_type}: {json.dumps(data, separators=(',', ':'))}"


def cmd_status(args: argparse.Namespace) -> int:
    token = resolve_token(args.token)
    base = args.url.rstrip("/")
    qid = urllib.parse.quote(args.question, safe="")
    try:
        next_data = http_get_json(f"{base}/api/v1/questions/{qid}/plan/next", token)
        plan_data = http_get_json(f"{base}/api/v1/questions/{qid}/plan", token)
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        print(f"error: HTTP {exc.code} fetching plan for {args.question}: {body}", file=sys.stderr)
        return 1
    except urllib.error.URLError as exc:
        print(f"error: could not reach {base}: {exc}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps({"plan": plan_data, "next": next_data}, indent=2))
        return 0

    summary = plan_data.get("summary", {})
    print(
        f"Question {plan_data.get('question_id', args.question)} "
        f"(playbook={plan_data.get('playbook', '?')}, rev={plan_data.get('revision', '?')}, "
        f"done={summary.get('done', 0)}/{summary.get('total_nodes', 0)})"
    )
    in_prog = next_data.get("in_progress", [])
    ready_complete = [n for n in in_prog if n.get("ready_to_complete")]
    if ready_complete:
        print("Ready to complete:")
        for n in ready_complete:
            print(f"  - {n['node_id']} ({n['kind']}): {n['title']}")
    ready_start = next_data.get("ready", [])
    if ready_start:
        print("Ready to start:")
        for n in ready_start:
            print(f"  - {n['node_id']} ({n['kind']}): {n['title']}")
    if in_prog:
        print("In progress:")
        for n in in_prog:
            targets = n.get("run_targets", [])
            t_str = ", ".join(
                f"{t['arm']}@{t['benchmark_id']} {t['observed']['ok']}/{t['target_n']}"
                for t in targets
            )
            print(f"  - {n['node_id']} ({n['kind']}): {t_str or n['title']}")
    open_dec = next_data.get("open_decisions", [])
    if open_dec:
        print("Open decisions (blocking):")
        for d in open_dec:
            print(f"  - {d['decision_id']} on {d['node_id']}: {d['question_text']}")
    return 0


def cmd_watch(args: argparse.Namespace) -> int:
    token = resolve_token(args.token)
    base = args.url.rstrip("/")
    qid = urllib.parse.quote(args.question, safe="")
    sse_url = f"{base}/api/v1/events?question_id={qid}"
    last_event_id: str | None = args.last_event_id
    emitted = 0
    backoff = 1.0

    while True:
        req = urllib.request.Request(
            sse_url,
            headers=make_headers(token, "text/event-stream", last_event_id),
        )
        try:
            with urllib.request.urlopen(req, timeout=args.timeout) as resp:
                backoff = 1.0
                event_type = "message"
                event_id: str | None = None
                data_lines: list[str] = []
                for raw_line in resp:
                    line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                    if line == "":
                        if data_lines:
                            raw_payload = "\n".join(data_lines)
                            if event_id:
                                last_event_id = event_id
                            try:
                                payload = json.loads(raw_payload)
                            except json.JSONDecodeError:
                                payload = {"raw": raw_payload}
                            if args.json:
                                print(
                                    json.dumps(
                                        {
                                            "id": event_id,
                                            "event": event_type,
                                            "data": payload,
                                        },
                                        separators=(",", ":"),
                                    ),
                                    flush=True,
                                )
                            else:
                                print(format_event_line(event_type, payload), flush=True)
                            emitted += 1
                            if args.max_events and emitted >= args.max_events:
                                return 0
                        event_type = "message"
                        event_id = None
                        data_lines = []
                        continue
                    if line.startswith(":"):
                        continue
                    if line.startswith("event:"):
                        event_type = line[6:].strip()
                    elif line.startswith("id:"):
                        event_id = line[3:].strip()
                    elif line.startswith("data:"):
                        data_lines.append(line[5:].lstrip(" "))
        except KeyboardInterrupt:
            return 0
        except Exception as exc:
            print(f"warn: SSE stream disconnected ({exc}); reconnecting in {backoff:.0f}s", file=sys.stderr, flush=True)
            time.sleep(backoff)
            backoff = min(backoff * 2.0, 30.0)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="theorycraft-monitor", description="Watch or inspect a Theorycraft experiment plan.")
    sub = p.add_subparsers(dest="command", required=True)

    for name, fn in [("watch", cmd_watch), ("status", cmd_status)]:
        sp = sub.add_parser(name)
        sp.add_argument("--question", "-q", required=True, help="Question ID (e.g. Q5)")
        sp.add_argument(
            "--url",
            default=os.environ.get("THEORYCRAFT_URL", "https://theorycraft.gigamind.io"),
            help="Theorycraft server base URL",
        )
        sp.add_argument("--token", default=None, help="Bearer token (defaults to THEORYCRAFT_TOKEN or ~/.config/theorycraft/token)")
        sp.add_argument("--json", action="store_true", help="Emit JSON / JSONL output")
        if name == "watch":
            sp.add_argument("--last-event-id", default=None, help="Resume SSE stream from Last-Event-ID")
            sp.add_argument("--max-events", type=int, default=0, help="Exit after N events (0 = stream forever)")
            sp.add_argument("--timeout", type=float, default=90.0, help="Socket read timeout before reconnect")
        sp.set_defaults(func=fn)
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
