"""Deterministic API/contract tests for Theorycraft multi-user collaboration (Group 7).

Derived directly from the approved Group 7 Rehearsal scenarios (7.1, 7.2, 7.3):
  - Scenario 7.1: Discovery & existing evidence (search_questions, question_answer)
  - Scenario 7.2: Forgejo paper dump, shared experiment plan with freshness + agency,
                  and uncertified SIGNIFICANT_GAIN -> Notable Result
  - Scenario 7.3: Benchmark owner notified (list_notable_results), reproduces & certifies,
                  certified_only leaderboard + contributor_leaderboard attribution

Fixture integrity tests run and pass immediately; the live server contract tests are
marked xfail(strict=False) until Phase 3 implements the collaboration endpoints.
"""

from __future__ import annotations

import importlib.util
import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_collab"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"

PHASE3_XFAIL = pytest.mark.xfail(
    strict=False,
    reason="Phase 3 collaboration endpoints pending",
)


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
    """Invoke a stateless MCP tool on emcp-ledger-v2 and decode its JSON text result."""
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
    if "error" in resp:
        raise AssertionError(f"MCP error calling {tool_name}: {resp['error']}")
    result = resp.get("result", {})
    if result.get("isError"):
        raise AssertionError(f"MCP tool {tool_name} returned error: {result}")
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


def _boot_server(tmp_path: Path) -> tuple[subprocess.Popen[str], str]:
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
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
    try:
        _wait_ready(base_url)
    except Exception:
        srv.terminate()
        srv.wait(timeout=5)
        raise
    return srv, base_url


def _seed_base_question(base_url: str) -> dict:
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
    return qdata


# ---- Deterministic fixture integrity checks (always green) ----


def test_toy_collab_fixtures_are_valid() -> None:
    identities = _load_fixture("identities.json")
    papers = _load_fixture("papers.json")
    plan_seed = _load_fixture("plan_seed.json")
    qdata = _load_fixture("question.json")

    handles = [u["handle"] for u in identities["identities"]]
    assert handles == ["duane", "ben", "ana"]

    assert papers["question_id"] == "Q-SPEC"
    assert len(papers["initial_papers"]) == 3
    assert len(papers["incoming_batch"]) == 3
    initial_ids = {p["paper_id"] for p in papers["initial_papers"]}
    incoming_ids = {p["paper_id"] for p in papers["incoming_batch"]}
    assert initial_ids & incoming_ids == {"arxiv:2502.14409"}
    assert len(initial_ids | incoming_ids) == 5

    nodes = {n["node_id"]: n for n in plan_seed["seed_nodes"]}
    assert nodes["duane-wave-1"]["expected_freshness"] == "active"
    assert nodes["ben-wave-1"]["expected_freshness"] == "abandoned"
    assert nodes["ben-wave-1"]["age_hours"] > 48

    assert qdata["question"]["question_id"] == "Q-SPEC"
    assert len(qdata["benchmark"]["tasks"]) == 6
    assert {t["theory_id"] for t in qdata["seed_theories"]} == {"TH-093", "TH-104"}


def test_toy_collab_runner_deterministic_scoring() -> None:
    spec = importlib.util.spec_from_file_location("toy_collab_runner", RUNNER_SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    tasks = _load_fixture("question.json")["benchmark"]["tasks"]
    _, ctrl_pass = mod.build_outcomes("CONTROL", tasks)
    _, th104_pass = mod.build_outcomes("TH-104", tasks)
    _, th093_pass = mod.build_outcomes("TH-093", tasks)
    _, th300_pass = mod.build_outcomes("TH-300", tasks)
    _, th305_pass = mod.build_outcomes("TH-305", tasks)

    assert ctrl_pass == 3  # 50% baseline inside 20-75% band
    assert th104_pass == 5  # 83.3% gain
    assert th093_pass == 6  # 100% gain
    assert th300_pass == 6  # 100% gain
    assert th305_pass == 6  # 100% gain


# ---- Phase 3 red-first collaboration contract tests ----


@PHASE3_XFAIL
def test_contract_discovery_and_evidence() -> None:
    """Scenario 7.1 contract: search_questions + question_answer surface Q-SPEC, TH-093, TH-104."""
    with tempfile.TemporaryDirectory(prefix="tc-collab-c1-") as tmp:
        srv, base_url = _boot_server(Path(tmp))
        try:
            _seed_base_question(base_url)

            found = _mcp_call(
                base_url,
                "search_questions",
                {"query": "best way to write specs for coding agents"},
            )
            matches = found.get("matches", [])
            assert matches and matches[0]["question_id"] == "Q-SPEC"
            assert "toy-spec-add" in matches[0].get("benchmark_ids", [])

            ans = _mcp_call(base_url, "question_answer", {"question_id": "Q-SPEC"})
            assert ans["question_id"] == "Q-SPEC"
            evidence_ids = {e["theory_id"] for e in ans.get("supporting_evidence", [])}
            assert {"TH-093", "TH-104"}.issubset(evidence_ids)
            assert ans.get("repo_url")
            assert "duane" in ans.get("contributors", [])
        finally:
            srv.terminate()
            srv.wait(timeout=5)


@PHASE3_XFAIL
def test_contract_paper_dump_shared_plan_and_notable_result() -> None:
    """Scenario 7.2 contract: Forgejo paper dump, shared plan freshness+agency, and Notable Result."""
    papers_fixture = _load_fixture("papers.json")
    plan_fixture = _load_fixture("plan_seed.json")
    qdata = _load_fixture("question.json")
    th305 = qdata["collab_theories"]["scenario_2"]

    with tempfile.TemporaryDirectory(prefix="tc-collab-c2-") as tmp:
        srv, base_url = _boot_server(Path(tmp))
        try:
            _seed_base_question(base_url)

            repo = _mcp_call(base_url, "get_question_repo", {"question_id": "Q-SPEC"})
            assert repo["question_id"] == "Q-SPEC"
            assert repo["paper_count"] == 3
            assert "main" in repo.get("branches", [])

            gen = _mcp_call(
                base_url,
                "search_question_papers",
                {
                    "question_id": "Q-SPEC",
                    "mode": "genealogy",
                    "seed_paper_ids": ["arxiv:2405.01102"],
                },
            )
            assert gen["mode"] == "genealogy"
            by_id = {p["paper_id"]: p for p in gen.get("papers", [])}
            assert by_id["arxiv:2405.01102"]["citation_hops"] == 0
            assert by_id["arxiv:2405.01102"]["linked_theory_id"] == "TH-093"
            assert by_id["arxiv:2502.14409"]["citation_hops"] == 1
            assert by_id["arxiv:2502.14409"]["linked_theory_id"] is None

            paper = _mcp_call(
                base_url,
                "fetch_paper",
                {"question_id": "Q-SPEC", "paper_id": "arxiv:2502.14409"},
            )
            assert "arxiv:2405.01102" in paper.get("cites", [])
            assert paper.get("methods")

            added = _mcp_call(
                base_url,
                "add_papers_to_dump",
                {"question_id": "Q-SPEC", "papers": papers_fixture["incoming_batch"]},
            )
            assert added["added_count"] == 2
            assert added["skipped_duplicates"] == ["arxiv:2502.14409"]
            assert added["total_papers"] == 5
            assert added.get("commit_sha")

            plan = _mcp_call(base_url, "read_experiment_plan", {"question_id": "Q-SPEC"})
            plan_nodes = {n["node_id"]: n for n in plan.get("nodes", [])}
            assert plan_nodes["duane-wave-1"]["freshness"] == "active"
            assert plan_nodes["ben-wave-1"]["freshness"] == "abandoned"

            refusal = _mcp_call(
                base_url,
                "update_experiment_step",
                {"question_id": "Q-SPEC", "node_id": "ben-wave-1", "status": "cancelled"},
            )
            assert refusal.get("code") == "not_step_owner"

            amended = _mcp_call(
                base_url,
                "amend_experiment_plan",
                {"question_id": "Q-SPEC", "nodes": [plan_fixture["ana_amendment"]]},
            )
            assert amended.get("ok") is True
            assert amended["added_nodes"][0]["node_id"] == "ana-wave-1"

            submitted = _mcp_call(
                base_url,
                "submit_theory",
                {
                    "theory_id": th305["theory_id"],
                    "name": th305["name"],
                    "question_id": "Q-SPEC",
                },
            )
            assert submitted.get("owner")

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
            )
        finally:
            srv.terminate()
            srv.wait(timeout=5)


@PHASE3_XFAIL
def test_contract_owner_reproduce_and_certify() -> None:
    """Scenario 7.3 contract: list_notable_results(owned_only=True), reproduce, certify, contributor_leaderboard."""
    with tempfile.TemporaryDirectory(prefix="tc-collab-c3-") as tmp:
        srv, base_url = _boot_server(Path(tmp))
        try:
            _seed_base_question(base_url)

            notable = _mcp_call(base_url, "list_notable_results", {"owned_only": True})
            assert notable.get("owned_only") is True
            assert any(
                n.get("theory_id") == "TH-300"
                and n.get("badge") == "Notable Result"
                for n in notable.get("notable_results", [])
            )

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
            )

            contrib = _mcp_call(base_url, "contributor_leaderboard", {"question_id": "Q-SPEC"})
            by_handle = {c["contributor"]: c for c in contrib.get("contributors", [])}
            assert by_handle["ana"]["winning_theories_owned"] >= 1
            assert by_handle["ana"]["certified_wins"] >= 1
            assert by_handle["duane"]["reproductions_contributed"] >= 1
        finally:
            srv.terminate()
            srv.wait(timeout=5)
