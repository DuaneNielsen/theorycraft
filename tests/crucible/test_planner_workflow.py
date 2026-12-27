"""Crucible live-agent workflow test for the Theorycraft experiment planner (theorycraft@0.3.0).

Tests skill load + intent + output contract (NO coaching) using the deterministic 1+1=2
toy research fixture against a local `emcp-ledger-v2` server:
  plan a question -> schedule calibration/smoke runs -> record results via toy runner ->
  record smoke gate -> inspect monitor status.

Run via testq with CRUCIBLE_MODEL pinned:
  CRUCIBLE_MODEL=claude-sonnet-5 testq uv run --with-editable /path/to/crucible --with pytest \
      pytest tests/crucible/test_planner_workflow.py -v -rA
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[2]
PLUGIN_DIR = REPO_ROOT / "plugins" / "theorycraft"
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_research"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"
MONITOR_SCRIPT = PLUGIN_DIR / "scripts" / "theorycraft-monitor.mjs"


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _server_bin() -> Path:
    for candidate in [
        REPO_ROOT / "target" / "debug" / "emcp-ledger-v2",
        REPO_ROOT / "target" / "release" / "emcp-ledger-v2",
    ]:
        if candidate.is_file():
            return candidate
    subprocess.run(["cargo", "build", "--bin", "emcp-ledger-v2"], cwd=REPO_ROOT, check=True)
    return REPO_ROOT / "target" / "debug" / "emcp-ledger-v2"


def _http_json(method: str, url: str, body: dict | None = None) -> dict:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _wait_ready(base_url: str, timeout_s: float = 15.0) -> None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            _http_json("GET", f"{base_url}/api/v1/whoami")
            return
        except Exception:
            time.sleep(0.15)
    raise RuntimeError(f"emcp-ledger-v2 did not become ready at {base_url}")


def test_planner_workflow_with_toy_1plus1_fixture() -> None:
    crucible_harness = pytest.importorskip("crucible.harness")
    model = os.environ.get("CRUCIBLE_MODEL")
    if not model:
        pytest.fail("CRUCIBLE_MODEL must be set (e.g. CRUCIBLE_MODEL=claude-sonnet-5)")

    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"

    with tempfile.TemporaryDirectory(prefix="tc-crucible-") as tmp:
        tmp_path = Path(tmp)
        cfg_path = tmp_path / "emcp-ledger.yaml"
        cfg_path.write_text(
            f"""server:
  rest:
    bind: "127.0.0.1:{port}"
  mcp:
    session_mode: stateless
storage:
  backend: sqlite
  path: "{tmp_path / 'emcp.sqlite3'}"
app:
  db_file: "{tmp_path / 'ledger.sqlite'}"
  scorers_dir: "{REPO_ROOT / 'scorers'}"
  ui_dir: "{REPO_ROOT / 'ui'}"
""",
            encoding="utf-8",
        )
        mcp_cfg = tmp_path / "mcp.json"
        mcp_cfg.write_text(
            json.dumps(
                {
                    "mcpServers": {
                        "theorycraft": {
                            "type": "http",
                            "url": f"{base_url}/mcp",
                        }
                    }
                }
            ),
            encoding="utf-8",
        )

        srv = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            _wait_ready(base_url)

            # Seed toy-add benchmark, Q1 question, and TH-001 theory.
            bench = json.loads((FIXTURE_DIR / "benchmark.json").read_text(encoding="utf-8"))
            _http_json("POST", f"{base_url}/api/v1/benchmarks", bench)
            _http_json("POST", f"{base_url}/api/v1/questions", {"question_id": "Q1", "title": "Does 1+1=2?"})
            _http_json("PUT", f"{base_url}/api/v1/questions/Q1/links", {"benchmark_ids": ["toy-add"]})
            _http_json(
                "POST",
                f"{base_url}/api/v1/theories/submit",
                {
                    "question_id": "Q1",
                    "theory_id": "TH-001",
                    "name": "Exact Addition",
                    "hypothesis": "Exact integer addition a+b beats 50% CONTROL.",
                },
            )

            harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
            # Non-coaching, intent-only prompt: names the skill, goal, and local endpoints/scripts.
            prompt = (
                f"/theorycraft:question We have a local Theorycraft server at {base_url} "
                f"(connected via the `theorycraft` MCP server) with question `Q1`, benchmark `toy-add`, "
                f"and theory `TH-001` already registered. "
                f"Create a `standard-research-loop-v1` experiment plan for `Q1` (wave `q1w1`, model `toy-model`, "
                f"arms `CONTROL` and `TH-001`, `n=1`, `calibration_n=1`). "
                f"Run one `CONTROL` run and one `TH-001` run using `{RUNNER_SCRIPT}` against `{base_url}`, "
                f"record a passing `smoke` gate for `toy-add` wave `q1w1`, "
                f"check status with `node {MONITOR_SCRIPT} status --question Q1 --url {base_url}`, "
                f"and report the active plan status and next ready steps."
            )

            result = harness.run(
                prompt,
                mcp_config=mcp_cfg,
                max_turns=18,
                budget_usd=1.5,
                model=model,
                exec_timeout_s=240,
            )

            assert result.returncode == 0, f"claude -p exited {result.returncode} (subtype={result.subtype}): {result.final_text}"
            assert result.subtype == "success", f"unexpected subtype={result.subtype}: {result.final_text}"

            # Verify real server state independently via REST read-back.
            plan = _http_json("GET", f"{base_url}/api/v1/questions/Q1/plan")
            assert plan["question_id"] == "Q1"
            assert plan["playbook"] == "standard-research-loop-v1"

            runs = _http_json("GET", f"{base_url}/api/v1/runs?benchmark_id=toy-add")
            arms_seen = {r["arm"] for r in runs.get("runs", []) if r.get("status") == "ok"}
            assert "CONTROL" in arms_seen, f"expected CONTROL run recorded, got {arms_seen}"
            assert "TH-001" in arms_seen, f"expected TH-001 run recorded, got {arms_seen}"

            gates = _http_json("GET", f"{base_url}/api/v1/gates")
            smoke_passed = any(
                g.get("benchmark_id") == "toy-add" and g.get("kind") == "smoke" and g.get("passed") is True
                for g in gates.get("gates", [])
            )
            assert smoke_passed, f"expected passing smoke gate on toy-add, got {gates}"

            assert "Q1" in result.final_text
        finally:
            srv.terminate()
            try:
                srv.wait(timeout=5)
            except subprocess.TimeoutExpired:
                srv.kill()
