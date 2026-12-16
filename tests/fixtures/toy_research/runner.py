#!/usr/bin/env python3
"""Deterministic toy 1+1=2 runner for Theorycraft experiment-planner tests.

Usage:
  python3 tests/fixtures/toy_research/runner.py \
    --url http://127.0.0.1:PORT --question Q1 --arm CONTROL --model toy-model --wave q1w1 --stage scored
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
    if arm == "TH-001":
        return a + b
    if arm == "TH-002":
        return a + b + 1
    # CONTROL: solves small sums (a + b <= 8) so pass rate is 3/6 = 50% (inside 20-75% band).
    return (a + b) if (a + b) <= 8 else (a + b - 1)


def http_json(method: str, url: str, body: dict) -> dict:
    data = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        method=method,
        headers={"Content-Type": "application/json", "Accept": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Deterministic toy 1+1=2 runner.")
    p.add_argument("--url", required=True, help="Theorycraft server base URL")
    p.add_argument("--question", default="Q1")
    p.add_argument("--arm", required=True, help="CONTROL, TH-001, or TH-002")
    p.add_argument("--model", default="toy-model")
    p.add_argument("--wave", default="q1w1")
    p.add_argument("--stage", default="scored", choices=["pilot", "smoke", "scored"])
    p.add_argument("--run-id", default=None)
    p.add_argument("--n", type=int, default=1, help="Number of runs to execute")
    args = p.parse_args(argv)

    bench = json.loads((FIXTURE_DIR / "benchmark.json").read_text(encoding="utf-8"))
    base = args.url.rstrip("/")
    results = []

    for i in range(args.n):
        run_id = args.run_id if (args.run_id and args.n == 1) else f"RUN-TOY-{args.arm}-{args.stage}-{uuid.uuid4().hex[:8]}"
        theory_id = None if args.arm == "CONTROL" else args.arm
        http_json(
            "POST",
            f"{base}/api/v1/runs",
            {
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
                    "instrument": "toy-add-v1",
                },
            },
        )
        outcomes = []
        passed = 0
        for task in bench["tasks"]:
            ans = solve(args.arm, task["a"], task["b"])
            ok = ans == task["expected"]
            if ok:
                passed += 1
            outcomes.append(
                {
                    "item_id": task["id"],
                    "status": "pass" if ok else "fail",
                    "split": "public",
                    "category": "arithmetic",
                    "numeric_value": 1.0 if ok else 0.0,
                }
            )
        http_json("POST", f"{base}/api/v1/runs/{run_id}/outcomes", {"outcomes": outcomes})
        done = http_json(
            "PATCH",
            f"{base}/api/v1/runs/{run_id}/complete",
            {"status": "ok", "tokens": 120 + i, "agent_time_s": 0.1},
        )
        results.append({"run_id": run_id, "arm": args.arm, "passed": passed, "total": len(outcomes), "status": done["status"]})

    print(json.dumps({"ok": True, "runs": results}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
