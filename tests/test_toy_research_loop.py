"""Deterministic end-to-end test of the toy 1+1=2 research loop + theorycraft-monitor.mjs.

Starts a real `emcp-ledger-v2` server against a temporary SQLite DB, runs
`theorycraft-monitor.mjs watch` in the background, walks the full experiment plan
lifecycle (frame -> calibrate -> smoke + gate -> decision -> scored wave -> verdicts),
and verifies live monitor notifications and one-shot `status` output.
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

REPO_ROOT = Path(__file__).resolve().parent.parent
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_research"
MONITOR_SCRIPT = REPO_ROOT / "plugins" / "theorycraft" / "scripts" / "theorycraft-monitor.mjs"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"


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


def test_toy_research_loop_and_monitor_e2e() -> None:
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"

    with tempfile.TemporaryDirectory(prefix="tc-toy-") as tmp:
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

        srv = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        monitor: subprocess.Popen[str] | None = None
        try:
            _wait_ready(base_url)

            # 1. Seed toy-add benchmark, Q1 question, and TH-001 / TH-002 theories.
            bench = json.loads((FIXTURE_DIR / "benchmark.json").read_text(encoding="utf-8"))
            theories = json.loads((FIXTURE_DIR / "theories.json").read_text(encoding="utf-8"))
            _http_json("POST", f"{base_url}/api/v1/benchmarks", bench)
            _http_json("POST", f"{base_url}/api/v1/questions", {"question_id": "Q1", "title": "Does 1+1=2?"})
            _http_json("PUT", f"{base_url}/api/v1/questions/Q1/links", {"benchmark_ids": ["toy-add"]})
            for th in theories:
                _http_json(
                    "POST",
                    f"{base_url}/api/v1/theories/submit",
                    {
                        "question_id": "Q1",
                        "theory_id": th["theory_id"],
                        "name": th["name"],
                        "hypothesis": th["hypothesis"],
                    },
                )

            # 2. Start theorycraft-monitor.mjs watch on Q1 (collects first 4 events).
            monitor = subprocess.Popen(
                [
                    "node",
                    str(MONITOR_SCRIPT),
                    "watch",
                    "--question",
                    "Q1",
                    "--url",
                    base_url,
                    "--max-events",
                    "4",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            time.sleep(0.4)

            # 3. Create experiment plan (standard-research-loop-v1).
            plan = _http_json(
                "POST",
                f"{base_url}/api/v1/questions/Q1/plan",
                {
                    "playbook": "standard-research-loop-v1",
                    "wave": "q1w1",
                    "benchmarks": ["toy-add"],
                    "model": "toy-model",
                    "arms": ["CONTROL", "TH-001", "TH-002"],
                    "n": 2,
                    "calibration_n": 1,
                },
            )
            assert plan["question_id"] == "Q1"
            assert plan["task"]["step"] == "Step 1 of 11: Frame the question"

            # 4. Complete FRAME -> run calibration CONTROL via deterministic runner.py.
            _http_json(
                "POST",
                f"{base_url}/api/v1/questions/Q1/plan/nodes/Q1-FRAME/complete",
                {"outcome_note": "Framed Q1 on toy-add with toy-model"},
            )
            subprocess.run(
                [
                    sys.executable,
                    str(RUNNER_SCRIPT),
                    "--url",
                    base_url,
                    "--question",
                    "Q1",
                    "--arm",
                    "CONTROL",
                    "--model",
                    "toy-model",
                    "--wave",
                    "q1w1",
                    "--stage",
                    "scored",
                    "--n",
                    "1",
                ],
                check=True,
            )
            _http_json(
                "POST",
                f"{base_url}/api/v1/questions/Q1/plan/nodes/Q1-CALIB/complete",
                {"outcome_note": "CONTROL at 50% (3/6), inside 20-75% band"},
            )

            # 5. Raise and answer a launch decision -> emits plan.decision_answered.
            _http_json(
                "POST",
                f"{base_url}/api/v1/questions/Q1/plan/decisions",
                {
                    "decision_id": "Q1W1-APPROVE",
                    "node_id": "Q1W1-PILOT-GATE",
                    "question_text": "Approve scored wave q1w1?",
                    "options": [{"key": "approve", "label": "Approve", "text": "Run 2/arm"}],
                    "recommended": "approve",
                },
            )
            _http_json(
                "POST",
                f"{base_url}/api/v1/questions/Q1/plan/decisions/Q1W1-APPROVE/answer",
                {"answer_key": "approve", "answer_note": "clean toy smoke"},
            )

            # 6. Run smoke + scored arms and record passing smoke gate.
            for arm in ["CONTROL", "TH-001", "TH-002"]:
                subprocess.run(
                    [
                        sys.executable,
                        str(RUNNER_SCRIPT),
                        "--url",
                        base_url,
                        "--question",
                        "Q1",
                        "--arm",
                        arm,
                        "--model",
                        "toy-model",
                        "--wave",
                        "q1w1",
                        "--stage",
                        "scored",
                        "--n",
                        "2",
                    ],
                    check=True,
                )
            _http_json(
                "POST",
                f"{base_url}/api/v1/gates",
                {
                    "gate_id": "GATE-Q1W1-SMOKE",
                    "benchmark_id": "toy-add",
                    "benchmark_rev": "v1",
                    "wave": "q1w1",
                    "kind": "smoke",
                    "passed": True,
                    "run_ids": [],
                    "task_subset": "all",
                    "evidence_path": "toy_smoke.log",
                    "reason": "all arms executed cleanly",
                },
            )

            # 7. Verify one-shot theorycraft-monitor.mjs status output.
            st = subprocess.run(
                ["node", str(MONITOR_SCRIPT), "status", "--question", "Q1", "--url", base_url],
                capture_output=True,
                text=True,
                check=True,
            )
            assert "Question Q1" in st.stdout
            assert "standard-research-loop-v1" in st.stdout
            assert "done=0/" not in st.stdout, f"FRAME and CALIB are done: {st.stdout}"

            # 8. Verify theorycraft-monitor.mjs watch received live SSE notifications.
            out, err = monitor.communicate(timeout=10)
            assert monitor.returncode == 0, f"monitor failed: {err}"
            assert "PLAN_UPDATED:" in out, f"expected PLAN_UPDATED in monitor output: {out}"
            assert ("READY_TO_COMPLETE:" in out or "Q1-CALIB" in out), f"expected target event in monitor output: {out}"
        finally:
            if monitor is not None and monitor.poll() is None:
                monitor.terminate()
            srv.terminate()
            try:
                srv.wait(timeout=5)
            except subprocess.TimeoutExpired:
                srv.kill()
