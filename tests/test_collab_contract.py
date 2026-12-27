"""Deterministic API/contract tests for Theorycraft multi-user collaboration (Group 7).

Derived directly from the approved Group 7 Rehearsal scenarios (7.1, 7.2, 7.3):
  - Scenario 7.1: Discovery & existing evidence (list_research_questions, get_research_question)
  - Scenario 7.2: Forgejo paper dump, shared experiment plan with freshness + agency,
                  and uncertified SIGNIFICANT_GAIN -> Notable Result
  - Scenario 7.3: Benchmark owner notified (list_notable_results), reproduces & certifies,
                  certified_only standings + contributor attribution
"""

from __future__ import annotations

import base64
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric import ec
import jwt
import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_collab"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"
RESOURCE = "https://theorycraft.example"


def _load_fixture(name: str) -> dict:
    return json.loads((FIXTURE_DIR / name).read_text(encoding="utf-8"))


def _b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


class _MockIssuer:
    """Loopback OIDC discovery + JWKS server signing ES256 tokens (mirrors tests/support/issuer.rs)."""

    def __init__(self) -> None:
        self._key = ec.generate_private_key(ec.SECP256R1())
        pub = self._key.public_key().public_numbers()
        jwks = {
            "keys": [
                {
                    "kid": "test",
                    "kty": "EC",
                    "alg": "ES256",
                    "crv": "P-256",
                    "use": "sig",
                    "x": _b64u(pub.x.to_bytes(32, "big")),
                    "y": _b64u(pub.y.to_bytes(32, "big")),
                }
            ]
        }

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self_h) -> None:  # noqa: N802
                if self_h.path == "/.well-known/openid-configuration":
                    body = json.dumps({"issuer": issuer_url, "jwks_uri": f"{issuer_url}/jwks.json"}).encode()
                elif self_h.path == "/jwks.json":
                    body = json.dumps(jwks).encode()
                else:
                    self_h.send_response(404)
                    self_h.end_headers()
                    return
                self_h.send_response(200)
                self_h.send_header("Content-Type", "application/json")
                self_h.send_header("Content-Length", str(len(body)))
                self_h.end_headers()
                self_h.wfile.write(body)

            def log_message(self_h, format: str, *args: object) -> None:  # noqa: A002
                pass

        self._srv = HTTPServer(("127.0.0.1", 0), Handler)
        issuer_url = f"http://127.0.0.1:{self._srv.server_port}"
        self.url = issuer_url
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()

    def token(self, sub: str) -> str:
        claims = {"iss": self.url, "sub": sub, "aud": RESOURCE, "exp": int(time.time()) + 600}
        return jwt.encode(claims, self._key, algorithm="ES256", headers={"kid": "test"})

    def close(self) -> None:
        self._srv.shutdown()
        self._srv.server_close()


class _MockCodeHost:
    """Loopback GitHub API mock accepting all repos/commits."""

    def __init__(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self_h) -> None:  # noqa: N802
                self_h.send_response(200 if self_h.path.startswith("/repos/") else 404)
                self_h.send_header("Content-Type", "application/json")
                self_h.end_headers()
                self_h.wfile.write(b"{}")

            def log_message(self_h, format: str, *args: object) -> None:  # noqa: A002
                pass

        self._srv = HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._srv.server_port}"
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._srv.shutdown()
        self._srv.server_close()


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


def _boot_server(
    tmp_path: Path,
    issuer: _MockIssuer,
    code_host: _MockCodeHost,
) -> tuple[subprocess.Popen[str], str]:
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
  github_api: "{code_host.url}"
auth:
  enabled: true
  mode: optional
  issuer: "{issuer.url}"
  audience: "{RESOURCE}"
  resource: "{RESOURCE}"
""",
        encoding="utf-8",
    )
    srv = subprocess.Popen(
        [str(binary), "--config", str(cfg_path)],
        cwd=REPO_ROOT,
        # the questions' Forgejo is a stand-in too, never the real one
        env={**os.environ, "THEORYCRAFT_FORGEJO_URL": code_host.url},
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


def _binary_outcomes(pass_count: int) -> list[dict]:
    return [
        {
            "item_id": f"spec-{i + 1}",
            "status": "passed" if i < pass_count else "failed",
            "split": "public",
            "category": "spec_fidelity",
            "numeric_value": 1.0 if i < pass_count else 0.0,
        }
        for i in range(6)
    ]


def _seed_base_question(base_url: str, duane_tok: str) -> dict:
    qdata = _load_fixture("question.json")
    bench = dict(qdata["benchmark"])
    bench["official_scorer_unit"] = "net_bits"
    bench["github_repo"] = "duane/toy-spec-add"
    question = qdata["question"]

    cb = _mcp_call(base_url, "create_benchmark", bench, token=duane_tok)
    assert cb.get("ok") is not False, f"create_benchmark refused: {cb}"
    _mcp_call(
        base_url,
        "create_research_question",
        {"question_id": question["question_id"], "title": question["title"]},
        token=duane_tok,
    )
    _mcp_call(
        base_url,
        "update_research_question",
        {
            "question_id": question["question_id"],
            "benchmark_ids": [bench["benchmark_id"]],
            "scoring": {bench["benchmark_id"]: "jeffreys_net_bits"},
            "baseline": {"arm": "CONTROL", "model": question["baseline_model"]},
        },
        token=duane_tok,
    )
    for th in qdata["seed_theories"]:
        _mcp_call(
            base_url,
            "submit_theory",
            {
                "question_id": question["question_id"],
                "theory_id": th["theory_id"],
                "name": th["name"],
                "hypothesis": th["hypothesis"],
            },
            token=duane_tok,
        )

    # Seed certified CONTROL (3/6), TH-093 (6/6), and TH-104 (5/6) runs owned by duane.
    commit = "1111222233334444555566667777888899990000"
    for i in range(1, 4):
        rid = f"ctrl-{i}"
        _mcp_call(
            base_url,
            "record_run",
            {
                "run_id": rid,
                "benchmark_id": bench["benchmark_id"],
                "question": "Q-SPEC",
                "model": question["baseline_model"],
                "code_ref": {"repo": "duane/toy-spec-add", "commit": commit},
                "tokens": 100,
                "agent_time_s": 1.0,
                "outcomes": _binary_outcomes(3),
            },
            token=duane_tok,
        )
        _mcp_call(base_url, "certify_run", {"run_id": rid}, token=duane_tok)

    for tid, passes in (("TH-093", 6), ("TH-104", 5)):
        for i in range(1, 4):
            rid = f"{tid}-r{i}"
            _mcp_call(
                base_url,
                "record_run",
                {
                    "run_id": rid,
                    "benchmark_id": bench["benchmark_id"],
                    "question": "Q-SPEC",
                    "theory_id": tid,
                    "model": question["baseline_model"],
                    "code_ref": {"repo": "duane/toy-spec-add", "commit": commit},
                    "tokens": 110,
                    "agent_time_s": 1.1,
                    "outcomes": _binary_outcomes(passes),
                },
                token=duane_tok,
            )
            _mcp_call(base_url, "certify_run", {"run_id": rid}, token=duane_tok)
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


# ---- Phase 3 live collaboration contract tests ----


def test_contract_discovery_and_evidence() -> None:
    """Scenario 7.1 contract: list_research_questions + get_research_question surface Q-SPEC, TH-093, TH-104."""
    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-c1-") as tmp:
            srv, base_url = _boot_server(Path(tmp), issuer, code_host)
            try:
                _seed_base_question(base_url, issuer.token("duane"))

                found = _mcp_call(
                    base_url,
                    "list_research_questions",
                    {"query": "best way to write specs for coding agents"},
                )
                matches = found.get("questions", [])
                assert matches and matches[0]["question_id"] == "Q-SPEC"
                assert "toy-spec-add" in matches[0].get("benchmark_ids", [])

                ans = _mcp_call(base_url, "get_research_question", {"question_id": "Q-SPEC"})
                assert ans["question_id"] == "Q-SPEC"
                evidence_ids = {e["theory_id"] for e in ans.get("theories", [])}
                assert {"TH-093", "TH-104"}.issubset(evidence_ids)
                assert ans.get("repo_url")
                assert "duane" in {c["contributor"] for c in ans.get("contributors", [])}
            finally:
                srv.terminate()
                srv.wait(timeout=5)
    finally:
        issuer.close()
        code_host.close()


def test_contract_paper_dump_shared_plan_and_notable_result() -> None:
    """Scenario 7.2 contract: Forgejo paper dump, shared plan freshness+agency, and Notable Result."""
    papers_fixture = _load_fixture("papers.json")
    plan_fixture = _load_fixture("plan_seed.json")
    qdata = _load_fixture("question.json")
    th305 = qdata["collab_theories"]["scenario_2"]

    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    duane_tok = issuer.token("duane")
    ana_tok = issuer.token("ana")
    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-c2-") as tmp:
            srv, base_url = _boot_server(Path(tmp), issuer, code_host)
            try:
                _seed_base_question(base_url, duane_tok)

                # Seed initial 3 papers and shared plan with Duane (active) + Ben (abandoned >48h).
                _mcp_call(
                    base_url,
                    "add_papers_to_dump",
                    {"question_id": "Q-SPEC", "papers": papers_fixture["initial_papers"]},
                    token=duane_tok,
                )
                now = datetime.now(timezone.utc)
                seed_nodes = [
                    {
                        "node_id": n["node_id"],
                        "kind": "scored_wave",
                        "title": n["title"],
                        "contributor": n["contributor"],
                        "status": n["status"],
                        "last_activity_at": (now - timedelta(hours=n["age_hours"])).isoformat(),
                    }
                    for n in plan_fixture["seed_nodes"]
                ]
                _mcp_call(
                    base_url,
                    "create_experiment_plan",
                    {"question_id": "Q-SPEC", "playbook": "custom", "nodes": seed_nodes},
                    token=duane_tok,
                )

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
                    token=ana_tok,
                )
                assert added["added_count"] == 2
                assert added["skipped_duplicates"] == ["arxiv:2502.14409"]
                assert added["total_papers"] == 5
                assert added.get("commit_sha")

                plan = _mcp_call(base_url, "read_experiment_plan", {"question_id": "Q-SPEC", "detail": "full"})
                plan_nodes = {n["node_id"]: n for n in plan.get("nodes", [])}
                assert plan_nodes["duane-wave-1"]["freshness"] == "active"
                assert plan_nodes["ben-wave-1"]["freshness"] == "abandoned"

                refusal = _mcp_call(
                    base_url,
                    "update_experiment_step",
                    {"question_id": "Q-SPEC", "node_id": "ben-wave-1", "status": "cancelled"},
                    token=ana_tok,
                )
                assert refusal.get("code") == "not_step_owner"

                amended = _mcp_call(
                    base_url,
                    "amend_experiment_plan",
                    {"question_id": "Q-SPEC", "nodes": [plan_fixture["ana_amendment"]]},
                    token=ana_tok,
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
                    token=ana_tok,
                )
                assert submitted.get("owner") == "ana"

                for i in range(1, 4):
                    _mcp_call(
                        base_url,
                        "record_run",
                        {
                            "run_id": f"ana-305-s{i}",
                            "benchmark_id": "toy-spec-add",
                            "theory_id": th305["theory_id"],
                            "model": qdata["question"]["baseline_model"],
                            # the question's own repo, at the commit the ledger recorded there
                            "code_ref": {
                                "repo": th305["code_ref"]["repo"],
                                "commit": added["commit_sha"],
                            },
                            "tokens": 115,
                            "agent_time_s": 1.2,
                            "outcomes": _binary_outcomes(6),
                        },
                        token=ana_tok,
                    )

                board = _mcp_call(
                    base_url,
                    "get_research_question",
                    {"question_id": "Q-SPEC"},
                )
                assert any(
                    r.get("theory_id") == "TH-305"
                    and r.get("notable_result") is True
                    and r.get("badge") == "Notable Result"
                    for t in board["theories"] for r in t["benchmarks"]
                )
            finally:
                srv.terminate()
                srv.wait(timeout=5)
    finally:
        issuer.close()
        code_host.close()


def test_contract_owner_reproduce_and_certify() -> None:
    """Scenario 7.3 contract: list_notable_results(owned_only=True), reproduce, certify, contributors of the question."""
    qdata = _load_fixture("question.json")
    th300 = qdata["collab_theories"]["scenario_3"]
    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    duane_tok = issuer.token("duane")
    ana_tok = issuer.token("ana")
    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-c3-") as tmp:
            srv, base_url = _boot_server(Path(tmp), issuer, code_host)
            try:
                _seed_base_question(base_url, duane_tok)

                # Ana submits TH-300 + 3 winning uncertified runs.
                _mcp_call(
                    base_url,
                    "submit_theory",
                    {
                        "theory_id": th300["theory_id"],
                        "name": th300["name"],
                        "question_id": "Q-SPEC",
                    },
                    token=ana_tok,
                )
                commit = "b4d1e5f0b4d1e5f0b4d1e5f0b4d1e5f0b4d1e5f0"
                for i in range(1, 4):
                    _mcp_call(
                        base_url,
                        "record_run",
                        {
                            "run_id": f"ana-300-s{i}",
                            "benchmark_id": "toy-spec-add",
                            "theory_id": th300["theory_id"],
                            "model": qdata["question"]["baseline_model"],
                            "code_ref": {"repo": th300["code_ref"]["repo"], "commit": commit},
                            "tokens": 115,
                            "agent_time_s": 1.2,
                            "outcomes": _binary_outcomes(6),
                        },
                        token=ana_tok,
                    )

                notable = _mcp_call(
                    base_url,
                    "list_notable_results",
                    {"owned_only": True},
                    token=duane_tok,
                )
                assert notable.get("owned_only") is True
                assert any(
                    n.get("theory_id") == "TH-300"
                    and n.get("badge") == "Notable Result"
                    for n in notable.get("notable_results", [])
                )

                # Duane reproduces TH-300 and certifies all runs.
                repro = _mcp_call(
                    base_url,
                    "record_run",
                    {
                        "run_id": "duane-300-r1",
                        "benchmark_id": "toy-spec-add",
                        "theory_id": th300["theory_id"],
                        "model": qdata["question"]["baseline_model"],
                        "code_ref": {"repo": th300["code_ref"]["repo"], "commit": commit},
                        "tokens": 112,
                        "agent_time_s": 1.1,
                        "outcomes": _binary_outcomes(6),
                    },
                    token=duane_tok,
                )
                assert repro.get("reproduced_by") == "duane"
                for rid in ("ana-300-s1", "ana-300-s2", "ana-300-s3", "duane-300-r1"):
                    _mcp_call(base_url, "certify_run", {"run_id": rid, "note": "reproduced"}, token=duane_tok)

                cert_board = _mcp_call(
                    base_url,
                    "get_research_question",
                    {"question_id": "Q-SPEC", "certified_only": True},
                )
                assert any(
                    r.get("theory_id") == "TH-300"
                    and r.get("certified_runs", 0) >= 3
                    and r.get("notable_result") is False
                    for t in cert_board["theories"] for r in t["benchmarks"]
                )

                contrib = _mcp_call(base_url, "get_research_question", {"question_id": "Q-SPEC"})
                by_handle = {c["contributor"]: c for c in contrib.get("contributors", [])}
                assert by_handle["ana"]["winning_theories_owned"] >= 1
                assert by_handle["ana"]["certified_wins"] >= 1
                assert by_handle["duane"]["reproductions_contributed"] >= 1
            finally:
                srv.terminate()
                srv.wait(timeout=5)
    finally:
        issuer.close()
        code_host.close()
