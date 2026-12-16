#!/usr/bin/env python3
"""Deterministic toy 1+1=2 collaboration runner for multi-user Theorycraft tests.

Reuses the 6-task binary battery pattern from tests/fixtures/toy_research/runner.py:
  - CONTROL: solves small sums (a + b <= 8) -> 3/6 = 50% (inside 20-75% band)
  - TH-104:  solves sums with a + b <= 30   -> 5/6 = 83.3% (SIGNIFICANT_GAIN)
  - TH-093 / TH-300 / TH-305: exact a + b   -> 6/6 = 100%  (SIGNIFICANT_GAIN)

Usage:
  python3 tests/fixtures/toy_collab/runner.py \
    --url http://127.0.0.1:PORT --question Q-SPEC --arm TH-305 --model toy-model \
    --wave ana-wave-1 --n 3 --code-repo questions/Q-SPEC --code-commit f7a29e1
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.request
import uuid
from pathlib import Path

FIXTURE_DIR = Path(__file__).resolve().parent


def solve(arm: str, a: int, b: int) -> int:
    if arm in ("TH-093", "TH-300", "TH-305"):
        return a + b
    if arm == "TH-104":
        return (a + b) if (a + b) <= 30 else (a + b - 1)
    # CONTROL: solves small sums (a + b <= 8) -> 3/6 = 50% pass rate.
    return (a + b) if (a + b) <= 8 else (a + b - 1)


def build_outcomes(arm: str, tasks: list[dict]) -> tuple[list[dict], int]:
    outcomes = []
    passed = 0
    for task in tasks:
        ans = solve(arm, task["a"], task["b"])
        ok = ans == task["expected"]
        if ok:
            passed += 1
        outcomes.append(
            {
                "item_id": task["id"],
                "status": "passed" if ok else "failed",
                "split": "public",
                "category": "spec_fidelity",
                "numeric_value": 1.0 if ok else 0.0,
            }
        )
    return outcomes, passed


def http_json(method: str, url: str, body: dict, token: str | None = None) -> dict:
    data = json.dumps(body).encode("utf-8")
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Deterministic toy 1+1=2 collaboration runner.")
    p.add_argument("--url", required=True, help="Theorycraft server base URL")
    p.add_argument("--question", default="Q-SPEC")
    p.add_argument("--arm", required=True, help="CONTROL, TH-093, TH-104, TH-300, or TH-305")
    p.add_argument("--model", default="toy-model")
    p.add_argument("--wave", default="collab-w1")
    p.add_argument("--stage", default="scored", choices=["pilot", "smoke", "scored"])
    p.add_argument("--run-id", default=None)
    p.add_argument("--n", type=int, default=1, help="Number of runs to execute")
    p.add_argument("--code-repo", default=None, help="Optional code_ref repo")
    p.add_argument("--code-commit", default=None, help="Optional code_ref commit")
    p.add_argument("--token", default=None, help="Optional Bearer token for authenticated submission")
    p.add_argument("--submit", action="store_true", help="Use single-shot /api/v1/runs/submit endpoint")
    args = p.parse_args(argv)

    fixture = json.loads((FIXTURE_DIR / "question.json").read_text(encoding="utf-8"))
    bench = fixture["benchmark"]
    base = args.url.rstrip("/")
    results = []
    code_ref = (
        {"repo": args.code_repo, "commit": args.code_commit}
        if args.code_repo and args.code_commit
        else None
    )

    for i in range(args.n):
        run_id = (
            args.run_id
            if (args.run_id and args.n == 1)
            else f"RUN-COLLAB-{args.arm}-{args.stage}-{uuid.uuid4().hex[:8]}"
        )
        theory_id = None if args.arm == "CONTROL" else args.arm
        outcomes, passed = build_outcomes(args.arm, bench["tasks"])

        if args.submit:
            payload: dict = {
                "run_id": run_id,
                "benchmark_id": bench["benchmark_id"],
                "benchmark_rev": bench["benchmark_rev"],
                "arm": args.arm,
                "theory_id": theory_id,
                "model": args.model,
                "wave": args.wave,
                "tokens": 120 + i,
                "agent_time_s": 0.1,
                "outcomes": outcomes,
                "tags": {
                    "question": args.question,
                    "stage": args.stage,
                    "task_subset": "all",
                    "instrument": "toy-spec-add-v1",
                },
            }
            if code_ref is not None:
                payload["code_ref"] = code_ref
            done = http_json("POST", f"{base}/api/v1/runs/submit", payload, token=args.token)
            results.append(
                {
                    "run_id": run_id,
                    "arm": args.arm,
                    "passed": passed,
                    "total": len(outcomes),
                    "status": done.get("status", "ok"),
                    "notable_result": done.get("notable_result"),
                    "badge": done.get("badge"),
                    "reproduced_by": done.get("reproduced_by"),
                }
            )
        else:
            start_payload: dict = {
                "run_id": run_id,
                "benchmark_id": bench["benchmark_id"],
                "benchmark_rev": bench["benchmark_rev"],
                "arm": args.arm,
                "theory_id": theory_id,
                "model": args.model,
                "wave": args.wave,
                "status": "running",
                "tags": {
                    "question": args.question,
                    "stage": args.stage,
                    "task_subset": "all",
                    "instrument": "toy-spec-add-v1",
                },
            }
            if code_ref is not None:
                start_payload["code_ref"] = code_ref
            http_json("POST", f"{base}/api/v1/runs", start_payload, token=args.token)
            http_json("POST", f"{base}/api/v1/runs/{run_id}/outcomes", {"outcomes": outcomes}, token=args.token)
            done = http_json(
                "PATCH",
                f"{base}/api/v1/runs/{run_id}/complete",
                {"status": "ok", "tokens": 120 + i, "agent_time_s": 0.1},
                token=args.token,
            )
            results.append(
                {
                    "run_id": run_id,
                    "arm": args.arm,
                    "passed": passed,
                    "total": len(outcomes),
                    "status": done["status"],
                }
            )

    print(json.dumps({"ok": True, "runs": results}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
