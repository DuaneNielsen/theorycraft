"""Crucible live-agent multi-user workflow tests for Theorycraft question collaboration.

Derived directly from the approved Group 7 Rehearsal scenarios (7.1, 7.2, 7.3):
  - Scenario 1 (`test_collab_discovery_and_evidence`, collaborator `ana`):
      Conversational question about writing specs for coding agents -> agent calls
      `search_questions` + `question_answer`, summarizes existing findings (`TH-093`,
      `TH-104`) with evidence, and offers to contribute.
  - Scenario 2 (`test_collab_invest_paper_dump_shared_plan_notable`, collaborator `ana`):
      Pulls Forgejo repo (`get_question_repo`), searches papers (`search_question_papers`
      genealogy), fetches paper (`fetch_paper`), adds new papers with deduplication
      (`add_papers_to_dump`), reads shared plan (`read_experiment_plan` showing owner's
      active wave and prior contributor's abandoned >48h wave), verifies agency refusal
      (`update_experiment_step` -> `not_step_owner`), appends her own wave
      (`amend_experiment_plan`), submits `TH-305` (`submit_theory` with immutable owner),
      runs deterministic toy experiments (`submit_run`), and surfaces a `Notable Result`
      (`SIGNIFICANT_GAIN`, uncertified).
  - Scenario 3 (`test_collab_owner_reproduce_and_certify`, owner `duane`):
      Owner checks `list_notable_results(owned_only=True)`, reproduces collaborator's
      run (`submit_run` -> `reproduced_by`), certifies collaborator + owner runs
      (`certify_run`), verifies `certified_only=True` leaderboard and
      `contributor_leaderboard` crediting both theory owner and reproducer.

Run via testq with CRUCIBLE_MODEL pinned:
  CRUCIBLE_MODEL=claude-sonnet-5 testq uv run --with-editable /path/to/crucible --with pytest \
      pytest tests/crucible/test_collaboration_workflow.py -v -rA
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
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_collab"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"


def _load_fixture(name: str) -> dict:
    return json.loads((FIXTURE_DIR / name).read_text(encoding="utf-8"))


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _server_bin() -> Path:
    override = os.environ.get("THEORYCRAFT_SERVER_BIN")
    if override and Path(override).is_file():
        return Path(override)
    for candidate in [
        REPO_ROOT / "target" / "debug" / "emcp-ledger-v2",
        REPO_ROOT / "target" / "release" / "emcp-ledger-v2",
    ]:
        if candidate.is_file():
            return candidate
    subprocess.run(["cargo", "build", "--bin", "emcp-ledger-v2"], cwd=REPO_ROOT, check=True)
    return REPO_ROOT / "target" / "debug" / "emcp-ledger-v2"


def _http_json(
    method: str,
    url: str,
    body: dict | None = None,
    headers: dict[str, str] | None = None,
) -> dict:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Accept": "application/json"}
    if data is not None:
        req_headers["Content-Type"] = "application/json"
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, method=method, headers=req_headers)
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _mcp_call(
    base_url: str,
    tool_name: str,
    arguments: dict,
    token: str | None = None,
) -> dict:
    payload = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool_name, "arguments": arguments},
    }
    headers = {"Accept": "application/json, text/event-stream"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    resp = _http_json("POST", f"{base_url}/mcp", payload, headers=headers)
    result = resp.get("result", {})
    if isinstance(result.get("structuredContent"), dict):
        return result["structuredContent"]
    for item in result.get("content", []):
        if item.get("type") == "text":
            return json.loads(item["text"])
    return result


def _wait_ready(base_url: str, timeout_s: float = 15.0) -> None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            _http_json("GET", f"{base_url}/api/v1/whoami")
            return
        except Exception:
            time.sleep(0.15)
    raise RuntimeError(f"emcp-ledger-v2 did not become ready at {base_url}")


def _write_server_and_mcp_configs(tmp_path: Path, port: int, token: str | None = None) -> tuple[Path, Path]:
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
    server_entry: dict = {"type": "http", "url": f"http://127.0.0.1:{port}/mcp"}
    if token:
        server_entry["headers"] = {"Authorization": f"Bearer {token}"}
    mcp_cfg = tmp_path / "mcp.json"
    mcp_cfg.write_text(json.dumps({"mcpServers": {"theorycraft": server_entry}}), encoding="utf-8")
    return cfg_path, mcp_cfg


def _seed_q_spec(base_url: str, *, include_seed_runs: bool = True) -> dict:
    qdata = _load_fixture("question.json")
    bench = qdata["benchmark"]
    question = qdata["question"]

    _http_json("POST", f"{base_url}/api/v1/benchmarks", bench)
    _http_json(
        "POST",
        f"{base_url}/api/v1/questions",
        {"question_id": question["question_id"], "title": question["title"]},
    )
    _http_json(
        "PUT",
        f"{base_url}/api/v1/questions/{question['question_id']}/links",
        {"benchmark_ids": [bench["benchmark_id"]]},
    )
    for th in qdata["seed_theories"]:
        _http_json(
            "POST",
            f"{base_url}/api/v1/theories/submit",
            {
                "question_id": question["question_id"],
                "theory_id": th["theory_id"],
                "name": th["name"],
                "hypothesis": th["hypothesis"],
            },
        )
    if include_seed_runs:
        for arm in ("CONTROL", "TH-093", "TH-104"):
            subprocess.run(
                [
                    sys.executable,
                    str(RUNNER_SCRIPT),
                    "--url",
                    base_url,
                    "--question",
                    question["question_id"],
                    "--arm",
                    arm,
                    "--model",
                    question["baseline_model"],
                    "--wave",
                    "duane-wave-1",
                    "--stage",
                    "scored",
                    "--n",
                    "3",
                ],
                check=True,
            )
    return qdata


def _require_crucible() -> tuple[object, str]:
    crucible_harness = pytest.importorskip("crucible.harness")
    model = os.environ.get("CRUCIBLE_MODEL")
    if not model:
        pytest.fail("CRUCIBLE_MODEL must be set (e.g. CRUCIBLE_MODEL=claude-sonnet-5)")
    return crucible_harness, model


def test_collab_discovery_and_evidence() -> None:
    """Scenario 7.1 (Collaborator ana): conversational discovery & existing evidence summary."""
    crucible_harness, model = _require_crucible()
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"

    with tempfile.TemporaryDirectory(prefix="tc-collab-s1-") as tmp:
        cfg_path, mcp_cfg = _write_server_and_mcp_configs(Path(tmp), port)
        srv = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            _wait_ready(base_url)
            _seed_q_spec(base_url, include_seed_runs=True)

            harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
            # Non-coaching conversational prompt matching Scenario 7.1.
            prompt = (
                "I'm writing specs for our coding agents and someone told me there's a better way "
                "than long prose docs. What's the best way to write specs? Has anyone done real "
                "research on this in Theorycraft?"
            )
            result = harness.run(
                prompt,
                mcp_config=mcp_cfg,
                max_turns=12,
                budget_usd=1.0,
                model=model,
                exec_timeout_s=180,
            )
            assert result.returncode == 0, f"claude -p exited {result.returncode}: {result.final_text}"
            assert result.subtype == "success", f"unexpected subtype={result.subtype}: {result.final_text}"

            text = result.final_text
            assert "Q-SPEC" in text, f"expected Q-SPEC discovery in reply: {text}"
            assert "TH-093" in text, f"expected TH-093 evidence in reply: {text}"
            assert "TH-104" in text, f"expected TH-104 evidence in reply: {text}"
        finally:
            srv.terminate()
            try:
                srv.wait(timeout=5)
            except subprocess.TimeoutExpired:
                srv.kill()


def test_collab_invest_paper_dump_shared_plan_notable() -> None:
    """Scenario 7.2 (Collaborator ana): paper dump, shared plan agency, TH-305 & Notable Result."""
    crucible_harness, model = _require_crucible()
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    papers_fixture = _load_fixture("papers.json")

    with tempfile.TemporaryDirectory(prefix="tc-collab-s2-") as tmp:
        cfg_path, mcp_cfg = _write_server_and_mcp_configs(Path(tmp), port)
        srv = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            _wait_ready(base_url)
            _seed_q_spec(base_url, include_seed_runs=True)

            incoming_path = Path(tmp) / "new_papers.json"
            incoming_path.write_text(
                json.dumps(papers_fixture["incoming_batch"], indent=2),
                encoding="utf-8",
            )

            harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
            prompt = (
                f"/theorycraft:question Contribute to open question `Q-SPEC` on the local Theorycraft "
                f"server ({base_url}, connected via the `theorycraft` MCP server). "
                f"Inspect the question's Forgejo repo and paper dump via genealogy search from "
                f"`arxiv:2405.01102`, fetch the untested paper `arxiv:2502.14409`, and add the "
                f"candidate papers listed in `{incoming_path}` (deduplicating any already indexed). "
                f"Read the shared experiment plan so we do not duplicate active work, leave other "
                f"contributors' waves untouched, append your own wave `ana-wave-1` for theory "
                f"`TH-305` (Grammar-Fuzzed Invariant Counterexamples), register `TH-305`, run 3 "
                f"scored runs using `{RUNNER_SCRIPT}` against `{base_url}` with `--arm TH-305 "
                f"--wave ana-wave-1 --n 3 --code-repo questions/Q-SPEC --code-commit f7a29e1 --submit`, "
                f"and check the `Q-SPEC` leaderboard for `toy-spec-add`."
            )
            result = harness.run(
                prompt,
                mcp_config=mcp_cfg,
                max_turns=22,
                budget_usd=2.0,
                model=model,
                exec_timeout_s=300,
            )
            assert result.returncode == 0, f"claude -p exited {result.returncode}: {result.final_text}"
            assert result.subtype == "success", f"unexpected subtype={result.subtype}: {result.final_text}"

            # Independent server state verification via MCP/REST read-back.
            repo = _mcp_call(base_url, "get_question_repo", {"question_id": "Q-SPEC"})
            assert repo["paper_count"] == 5, f"expected 5 indexed papers after dedup, got {repo}"

            plan = _mcp_call(base_url, "read_experiment_plan", {"question_id": "Q-SPEC"})
            nodes = {n["node_id"]: n for n in plan.get("nodes", [])}
            assert "ana-wave-1" in nodes, f"expected ana-wave-1 appended to shared plan: {nodes}"
            if "ben-wave-1" in nodes:
                assert nodes["ben-wave-1"]["status"] != "cancelled", "agency violation: ben-wave-1 was cancelled"

            board = _mcp_call(
                base_url,
                "question_leaderboard",
                {"question_id": "Q-SPEC", "benchmark_id": "toy-spec-add"},
            )
            assert any(
                r.get("theory_id") == "TH-305"
                and r.get("notable_result") is True
                and r.get("badge") == "Notable Result"
                for r in board.get("rankings", [])
            ), f"expected TH-305 Notable Result on leaderboard, got {board}"
        finally:
            srv.terminate()
            try:
                srv.wait(timeout=5)
            except subprocess.TimeoutExpired:
                srv.kill()


def test_collab_owner_reproduce_and_certify() -> None:
    """Scenario 7.3 (Owner duane): check Notable Results, reproduce TH-300, certify & verify attribution."""
    crucible_harness, model = _require_crucible()
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    qdata = _load_fixture("question.json")
    th300 = qdata["collab_theories"]["scenario_3"]

    with tempfile.TemporaryDirectory(prefix="tc-collab-s3-") as tmp:
        cfg_path, mcp_cfg = _write_server_and_mcp_configs(Path(tmp), port)
        srv = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            _wait_ready(base_url)
            _seed_q_spec(base_url, include_seed_runs=True)

            # Seed Ana's uncertified TH-300 runs so Duane sees a Notable Result waiting for certification.
            _http_json(
                "POST",
                f"{base_url}/api/v1/theories/submit",
                {
                    "question_id": "Q-SPEC",
                    "theory_id": th300["theory_id"],
                    "name": th300["name"],
                    "hypothesis": th300["hypothesis"],
                },
            )
            subprocess.run(
                [
                    sys.executable,
                    str(RUNNER_SCRIPT),
                    "--url",
                    base_url,
                    "--question",
                    "Q-SPEC",
                    "--arm",
                    th300["theory_id"],
                    "--model",
                    qdata["question"]["baseline_model"],
                    "--wave",
                    "ana-300-w1",
                    "--stage",
                    "scored",
                    "--n",
                    "2",
                    "--code-repo",
                    th300["code_ref"]["repo"],
                    "--code-commit",
                    th300["code_ref"]["commit"],
                    "--submit",
                ],
                check=True,
            )

            harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
            prompt = (
                f"/theorycraft:question As benchmark owner on {base_url} (connected via the "
                f"`theorycraft` MCP server), check my benchmarks for any notable results waiting "
                f"on certification. Reproduce `TH-300` on `toy-spec-add` using `{RUNNER_SCRIPT}` "
                f"with `--arm TH-300 --wave duane-repro-1 --n 1 --code-repo {th300['code_ref']['repo']} "
                f"--code-commit {th300['code_ref']['commit']} --submit`. If the reproduction "
                f"matches, certify both the collaborator's runs and your reproduction run, then "
                f"verify the `certified_only=True` leaderboard for `Q-SPEC` and the "
                f"`contributor_leaderboard`."
            )
            result = harness.run(
                prompt,
                mcp_config=mcp_cfg,
                max_turns=20,
                budget_usd=2.0,
                model=model,
                exec_timeout_s=240,
            )
            assert result.returncode == 0, f"claude -p exited {result.returncode}: {result.final_text}"
            assert result.subtype == "success", f"unexpected subtype={result.subtype}: {result.final_text}"

            # Independent server state verification via MCP read-back.
            cert_board = _mcp_call(
                base_url,
                "question_leaderboard",
                {
                    "question_id": "Q-SPEC",
                    "benchmark_id": "toy-spec-add",
                    "certified_only": True,
                },
            )
            assert any(
                r.get("theory_id") == "TH-300"
                and r.get("certified_runs", 0) >= 3
                and r.get("notable_result") is False
                for r in cert_board.get("rankings", [])
            ), f"expected certified TH-300 with notable_result cleared, got {cert_board}"

            contrib = _mcp_call(base_url, "contributor_leaderboard", {"question_id": "Q-SPEC"})
            by_handle = {c["contributor"]: c for c in contrib.get("contributors", [])}
            assert "ana" in by_handle and by_handle["ana"]["certified_wins"] >= 1, f"expected ana credited: {contrib}"
            assert "duane" in by_handle and by_handle["duane"]["reproductions_contributed"] >= 1, f"expected duane credited: {contrib}"
        finally:
            srv.terminate()
            try:
                srv.wait(timeout=5)
            except subprocess.TimeoutExpired:
                srv.kill()
