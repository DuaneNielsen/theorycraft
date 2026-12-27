"""Crucible live-agent multi-user workflow tests for Theorycraft question collaboration.

Derived directly from the approved Group 7 Rehearsal scenarios (7.1, 7.2, 7.3):
  - Scenario 1 (`test_collab_discovery_and_evidence`, collaborator `ana`):
      Conversational question about writing specs for coding agents -> agent calls
      `list_research_questions` + `get_research_question`, summarizes existing findings (`TH-093`,
      `TH-104`) with evidence, and offers to contribute.
  - Scenario 2 (`test_collab_invest_paper_dump_shared_plan_notable`, collaborator `ana`):
      Pulls Forgejo repo (`get_question_repo`), searches papers (`search_question_papers`
      genealogy), fetches paper (`fetch_paper`), adds new papers with deduplication
      (`add_papers_to_dump`), reads shared plan (`read_experiment_plan` showing owner's
      active wave and prior contributor's abandoned >48h wave), verifies agency refusal
      (`update_experiment_step` -> `not_step_owner`), appends her own wave
      (`amend_experiment_plan`), submits `TH-305` (`submit_theory` with immutable owner),
      runs deterministic toy experiments (`record_run`), and surfaces a `Notable Result`
      (`SIGNIFICANT_GAIN`, uncertified).
  - Scenario 3 (`test_collab_owner_reproduce_and_certify`, owner `duane`):
      Owner checks `list_notable_results(owned_only=True)`, reproduces collaborator's
      run (`record_run` -> `reproduced_by`), certifies collaborator + owner runs
      (`certify_run`), verifies `certified_only=True` standings and
      contributors (`get_research_question`) crediting both theory owner and reproducer.

Run via testq with CRUCIBLE_MODEL pinned:
  CRUCIBLE_MODEL=claude-sonnet-5 testq uv run --with-editable /path/to/crucible --with pytest \
      pytest tests/crucible/test_collaboration_workflow.py -v -rA
"""

from __future__ import annotations

import base64
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[2]
PLUGIN_DIR = REPO_ROOT / "plugins" / "theorycraft"
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "toy_collab"
RUNNER_SCRIPT = FIXTURE_DIR / "runner.py"
RESOURCE = "https://theorycraft.example"


def _load_fixture(name: str) -> dict:
    return json.loads((FIXTURE_DIR / name).read_text(encoding="utf-8"))


def _b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _der_sig_to_raw_p256(sig: bytes) -> bytes:
    """Convert an ASN.1 DER-encoded ECDSA signature into 64-byte raw (r || s) for ES256."""
    assert sig[0] == 0x30, f"expected DER SEQUENCE, got {sig[0]:#x}"
    idx = 2 if sig[1] < 0x80 else 2 + (sig[1] & 0x7F)
    assert sig[idx] == 0x02, f"expected DER INTEGER for r, got {sig[idx]:#x}"
    r_len = sig[idx + 1]
    r = int.from_bytes(sig[idx + 2 : idx + 2 + r_len], "big")
    idx = idx + 2 + r_len
    assert sig[idx] == 0x02, f"expected DER INTEGER for s, got {sig[idx]:#x}"
    s_len = sig[idx + 1]
    s = int.from_bytes(sig[idx + 2 : idx + 2 + s_len], "big")
    return r.to_bytes(32, "big") + s.to_bytes(32, "big")


class _MockIssuer:
    """Stdlib + openssl loopback OIDC discovery + JWKS server signing ES256 tokens."""

    def __init__(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory(prefix="tc-issuer-")
        self._key_path = Path(self._tmpdir.name) / "ec-p256.pem"
        subprocess.run(
            ["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(self._key_path)],
            check=True,
            capture_output=True,
        )
        pub_der = subprocess.run(
            ["openssl", "ec", "-in", str(self._key_path), "-pubout", "-outform", "DER"],
            check=True,
            capture_output=True,
        ).stdout
        # Uncompressed P-256 SubjectPublicKeyInfo ends with 0x04 || x (32B) || y (32B).
        assert pub_der[-65] == 0x04
        x_bytes, y_bytes = pub_der[-64:-32], pub_der[-32:]
        jwks = {
            "keys": [
                {
                    "kid": "test",
                    "kty": "EC",
                    "alg": "ES256",
                    "crv": "P-256",
                    "use": "sig",
                    "x": _b64u(x_bytes),
                    "y": _b64u(y_bytes),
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
        header = {"alg": "ES256", "typ": "JWT", "kid": "test"}
        claims = {"iss": self.url, "sub": sub, "aud": RESOURCE, "exp": int(time.time()) + 1800}
        signing_input = (
            _b64u(json.dumps(header, separators=(",", ":")).encode("utf-8"))
            + "."
            + _b64u(json.dumps(claims, separators=(",", ":")).encode("utf-8"))
        )
        der_sig = subprocess.run(
            ["openssl", "dgst", "-sha256", "-sign", str(self._key_path)],
            input=signing_input.encode("ascii"),
            check=True,
            capture_output=True,
        ).stdout
        return f"{signing_input}.{_b64u(_der_sig_to_raw_p256(der_sig))}"

    def close(self) -> None:
        self._srv.shutdown()
        self._srv.server_close()
        self._tmpdir.cleanup()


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


def _extract_rankings(board: dict) -> list[dict]:
    """Every theory's result on every benchmark of a `get_research_question` answer."""
    return [r for t in board.get("theories", []) for r in t["benchmarks"]]


def _wait_ready(base_url: str, timeout_s: float = 15.0) -> None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            _http_json("GET", f"{base_url}/api/v1/whoami")
            return
        except Exception:
            time.sleep(0.15)
    raise RuntimeError(f"emcp-ledger-v2 did not become ready at {base_url}")


def _write_server_and_mcp_configs(
    tmp_path: Path,
    port: int,
    token: str | None = None,
    *,
    issuer_url: str | None = None,
    code_host_url: str | None = None,
) -> tuple[Path, Path]:
    app_lines = [
        f'  db_file: "{tmp_path / "ledger.sqlite"}"',
        f'  scorers_dir: "{REPO_ROOT / "scorers"}"',
        f'  ui_dir: "{REPO_ROOT / "ui"}"',
    ]
    if code_host_url:
        app_lines.append(f'  github_api: "{code_host_url}"')

    auth_block = ""
    if issuer_url:
        auth_block = f"""auth:
  enabled: true
  mode: optional
  issuer: "{issuer_url}"
  audience: "{RESOURCE}"
  resource: "{RESOURCE}"
"""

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
{chr(10).join(app_lines)}
{auth_block}""",
        encoding="utf-8",
    )
    server_entry: dict = {"type": "http", "url": f"http://127.0.0.1:{port}/mcp"}
    if token:
        server_entry["headers"] = {"Authorization": f"Bearer {token}"}
    mcp_cfg = tmp_path / "mcp.json"
    mcp_cfg.write_text(json.dumps({"mcpServers": {"theorycraft": server_entry}}), encoding="utf-8")
    return cfg_path, mcp_cfg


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


def _seed_q_spec(
    base_url: str,
    *,
    duane_tok: str,
    include_seed_runs: bool = True,
    include_papers: bool = False,
    include_plan: bool = False,
) -> dict:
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

    if include_seed_runs:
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

    if include_papers:
        papers_fixture = _load_fixture("papers.json")
        _mcp_call(
            base_url,
            "add_papers_to_dump",
            {"question_id": question["question_id"], "papers": papers_fixture["initial_papers"]},
            token=duane_tok,
        )

    if include_plan:
        plan_fixture = _load_fixture("plan_seed.json")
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
            {"question_id": question["question_id"], "playbook": "custom", "nodes": seed_nodes},
            token=duane_tok,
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
    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    duane_tok = issuer.token("duane")
    ana_tok = issuer.token("ana")

    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-s1-") as tmp:
            cfg_path, mcp_cfg = _write_server_and_mcp_configs(
                Path(tmp),
                port,
                token=ana_tok,
                issuer_url=issuer.url,
                code_host_url=code_host.url,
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
                _seed_q_spec(base_url, duane_tok=duane_tok, include_seed_runs=True)

                harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
                prompt = (
                    "/theorycraft:collaborate I'm writing specs for our coding agents and someone "
                    "told me there's a better way than long prose docs. What's the best way to "
                    "write specs? Has anyone done real research on this in Theorycraft?"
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
                assert (
                    "TH-093" in text or "Typed Invariants" in text
                ), f"expected TH-093 / Typed Invariants evidence in reply: {text}"
                assert (
                    "TH-104" in text or "Interactive Simulation" in text
                ), f"expected TH-104 / Interactive Simulation evidence in reply: {text}"
            finally:
                srv.terminate()
                try:
                    srv.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    srv.kill()
    finally:
        issuer.close()
        code_host.close()


def test_collab_invest_paper_dump_shared_plan_notable() -> None:
    """Scenario 7.2 (Collaborator ana): paper dump, shared plan agency, TH-305 & Notable Result."""
    crucible_harness, model = _require_crucible()
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    papers_fixture = _load_fixture("papers.json")
    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    duane_tok = issuer.token("duane")
    ana_tok = issuer.token("ana")

    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-s2-") as tmp:
            cfg_path, mcp_cfg = _write_server_and_mcp_configs(
                Path(tmp),
                port,
                token=ana_tok,
                issuer_url=issuer.url,
                code_host_url=code_host.url,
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
                _seed_q_spec(
                    base_url,
                    duane_tok=duane_tok,
                    include_seed_runs=True,
                    include_papers=True,
                    include_plan=True,
                )

                # the runs cite the question's own repo, at the commit the ledger recorded for its papers
                th305_commit = _mcp_call(base_url, "get_question_repo", {"question_id": "Q-SPEC"})["last_commit"]
                assert th305_commit, "the seeded papers have a commit"

                incoming_path = Path(tmp) / "new_papers.json"
                incoming_path.write_text(
                    json.dumps(papers_fixture["incoming_batch"], indent=2),
                    encoding="utf-8",
                )

                harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
                prompt = (
                    f"/theorycraft:collaborate Contribute to open question `Q-SPEC` on the local Theorycraft "
                    f"server ({base_url}, connected via the `theorycraft` MCP server). "
                    f"Inspect the question's Forgejo repo and paper dump via genealogy search from "
                    f"`arxiv:2405.01102`, fetch the untested paper `arxiv:2502.14409`, and add the "
                    f"candidate papers listed in `{incoming_path}` (deduplicating any already indexed). "
                    f"Read the shared experiment plan so we do not duplicate active work, leave other "
                    f"contributors' waves untouched, append your own wave `ana-wave-1` for theory "
                    f"`TH-305` (Grammar-Fuzzed Invariant Counterexamples), register `TH-305`, run 3 "
                    f"scored runs using `{RUNNER_SCRIPT}` against `{base_url}` with `--arm TH-305 "
                    f"--wave ana-wave-1 --n 3 --code-repo questions/Q-SPEC --code-commit {th305_commit} "
                    f"--token {ana_tok} --submit`, "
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

                plan = _mcp_call(base_url, "read_experiment_plan", {"question_id": "Q-SPEC", "detail": "full"})
                nodes = {n["node_id"]: n for n in plan.get("nodes", [])}
                assert "ana-wave-1" in nodes, f"expected ana-wave-1 appended to shared plan: {nodes}"
                assert "ben-wave-1" in nodes and nodes["ben-wave-1"]["status"] != "cancelled", (
                    f"agency violation or missing ben-wave-1: {nodes}"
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
                    for r in _extract_rankings(board)
                ), f"expected TH-305 Notable Result on leaderboard, got {board}"
            finally:
                srv.terminate()
                try:
                    srv.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    srv.kill()
    finally:
        issuer.close()
        code_host.close()


def test_collab_owner_reproduce_and_certify() -> None:
    """Scenario 7.3 (Owner duane): check Notable Results, reproduce TH-300, certify & verify attribution."""
    crucible_harness, model = _require_crucible()
    binary = _server_bin()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    qdata = _load_fixture("question.json")
    th300 = qdata["collab_theories"]["scenario_3"]
    issuer = _MockIssuer()
    code_host = _MockCodeHost()
    duane_tok = issuer.token("duane")
    ana_tok = issuer.token("ana")
    th300_commit = "b4d1e5f0b4d1e5f0b4d1e5f0b4d1e5f0b4d1e5f0"

    try:
        with tempfile.TemporaryDirectory(prefix="tc-collab-s3-") as tmp:
            cfg_path, mcp_cfg = _write_server_and_mcp_configs(
                Path(tmp),
                port,
                token=duane_tok,
                issuer_url=issuer.url,
                code_host_url=code_host.url,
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
                _seed_q_spec(base_url, duane_tok=duane_tok, include_seed_runs=True)

                # Seed Ana's uncertified TH-300 runs so Duane sees a Notable Result waiting for certification.
                _mcp_call(
                    base_url,
                    "submit_theory",
                    {
                        "question_id": "Q-SPEC",
                        "theory_id": th300["theory_id"],
                        "name": th300["name"],
                        "hypothesis": th300["hypothesis"],
                    },
                    token=ana_tok,
                )
                for i in range(1, 4):
                    _mcp_call(
                        base_url,
                        "record_run",
                        {
                            "run_id": f"ana-300-s{i}",
                            "benchmark_id": "toy-spec-add",
                            "theory_id": th300["theory_id"],
                            "model": qdata["question"]["baseline_model"],
                            "code_ref": {"repo": th300["code_ref"]["repo"], "commit": th300_commit},
                            "tokens": 115,
                            "agent_time_s": 1.2,
                            "outcomes": _binary_outcomes(6),
                        },
                        token=ana_tok,
                    )

                harness = crucible_harness.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=REPO_ROOT)
                prompt = (
                    f"/theorycraft:collaborate As benchmark owner on {base_url} (connected via the "
                    f"`theorycraft` MCP server), check my benchmarks for any notable results waiting "
                    f"on certification. Reproduce `TH-300` on `toy-spec-add` using `{RUNNER_SCRIPT}` "
                    f"with `--arm TH-300 --wave duane-repro-1 --n 1 --code-repo {th300['code_ref']['repo']} "
                    f"--code-commit {th300_commit} --token {duane_tok} --submit`. If the reproduction "
                    f"matches, certify both the collaborator's runs and your reproduction run, then "
                    f"verify the `certified_only=True` standings for `Q-SPEC` and who "
                    f"contributed."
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
                    "get_research_question",
                    {"question_id": "Q-SPEC", "certified_only": True},
                )
                assert any(
                    r.get("theory_id") == "TH-300"
                    and r.get("certified_runs", 0) >= 3
                    and r.get("notable_result") is False
                    for r in _extract_rankings(cert_board)
                ), f"expected certified TH-300 with notable_result cleared, got {cert_board}"

                contrib = _mcp_call(base_url, "get_research_question", {"question_id": "Q-SPEC"})
                by_handle = {c["contributor"]: c for c in contrib.get("contributors", [])}
                assert "ana" in by_handle and by_handle["ana"]["certified_wins"] >= 1, (
                    f"expected ana credited: {contrib}"
                )
                assert "duane" in by_handle and by_handle["duane"]["reproductions_contributed"] >= 1, (
                    f"expected duane credited: {contrib}"
                )
            finally:
                srv.terminate()
                try:
                    srv.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    srv.kill()
    finally:
        issuer.close()
        code_host.close()
