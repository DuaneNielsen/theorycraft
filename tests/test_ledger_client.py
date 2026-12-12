"""emcp_ledger_client.py's bearer token (multi-user step C), against a stub ledger and a stub token endpoint.

Run: python3 -m unittest tests/test_ledger_client.py
"""
from __future__ import annotations

import base64
import json
import os
import sys
import threading
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import emcp_ledger_client as elc  # noqa: E402

CODE = {"repo": "kim/bench-bm", "commit": "0123456789abcdef0123456789abcdef01234567"}

ENV_KEYS = ("EMCP_LEDGER_TOKEN", "EMCP_LEDGER_CLIENT_ID", "EMCP_LEDGER_CLIENT_SECRET", "EMCP_LEDGER_TOKEN_URL",
            "EMCP_LEDGER_SCOPE", "EMCP_LEDGER_RESOURCE")


class Stub:
    """A ledger at /api/v1/* that records each request's Authorization and answers 401 to tokens in `reject`, and a
    token endpoint at /oauth2/token that issues tok-1, tok-2, ... for the client credentials it expects."""

    def __init__(self) -> None:
        self.seen: list[tuple[str, str, str | None]] = []
        self.grants: list[tuple[dict[str, list[str]], str | None]] = []
        self.reject: set[str] = set()
        stub = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *_a) -> None:
                pass

            def _reply(self, code: int, body: dict) -> None:
                raw = json.dumps(body).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _ledger(self) -> None:
                n = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(n) if n else b""
                auth = self.headers.get("Authorization")
                stub.seen.append((self.command, self.path, auth))
                if auth and auth.removeprefix("Bearer ") in stub.reject:
                    self.send_response(401)
                    self.send_header("WWW-Authenticate", 'Bearer error="invalid_token"')
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if self.command == "GET" and self.path.startswith("/api/v1/runs"):
                    q = {k: v[0] for k, v in urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query).items()}
                    runs = [{"run_id": f"r{i}", "arm": "CONTROL"} for i in range(5)]
                    limit, offset = int(q.get("limit", 50)), int(q.get("offset", 0))
                    page = runs[offset:offset + limit]
                    nxt = offset + len(page) if offset + len(page) < len(runs) else None
                    return self._reply(200, {"runs": page, "total": len(runs), "limit": limit, "offset": offset, "next": nxt})
                if self.path == "/api/v1/whoami":
                    who = auth.removeprefix("Bearer ") if auth else None
                    return self._reply(200, {"identity": who, "multi_user": True, "owns": {"questions": [], "benchmarks": []}})
                self._reply(201, {"ok": True, "echo": json.loads(body or b"{}")})

            def do_GET(self) -> None:
                self._ledger()

            def do_PATCH(self) -> None:
                self._ledger()

            def do_POST(self) -> None:
                if self.path != "/oauth2/token":
                    return self._ledger()
                n = int(self.headers.get("Content-Length") or 0)
                form = urllib.parse.parse_qs(self.rfile.read(n).decode())
                basic = self.headers.get("Authorization")
                stub.grants.append((form, basic))
                want = "Basic " + base64.b64encode(b"runner-1:s3cret").decode()
                if form.get("grant_type") != ["client_credentials"] or basic != want:
                    return self._reply(401, {"error": "invalid_client"})
                self._reply(200, {"access_token": f"tok-{len(stub.grants)}", "token_type": "Bearer", "expires_in": 300})

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class BearerTokenTest(unittest.TestCase):
    def setUp(self) -> None:
        self.stub = Stub()
        self.addCleanup(self.stub.close)
        env = mock.patch.dict(os.environ, {k: v for k, v in os.environ.items() if k not in ENV_KEYS}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def test_no_token_sends_no_authorization(self) -> None:
        c = elc.LedgerClient(self.stub.url)
        c.start_run(run_id="r1", benchmark_id="bm", arm="CONTROL", model="m")
        self.assertEqual(c.whoami()["identity"], None)
        self.assertTrue(self.stub.seen)
        self.assertTrue(all(auth is None for _, _, auth in self.stub.seen), self.stub.seen)

    def test_env_token_is_sent_as_bearer_on_every_request(self) -> None:
        os.environ["EMCP_LEDGER_TOKEN"] = "abc.def.ghi"
        c = elc.LedgerClient(self.stub.url)
        c.start_run(run_id="r1", benchmark_id="bm", arm="CONTROL", model="m", code_ref=CODE)
        c.complete_run("r1", status="ok")
        self.assertEqual(c.whoami()["identity"], "abc.def.ghi")
        self.assertEqual({auth for _, _, auth in self.stub.seen}, {"Bearer abc.def.ghi"})

    def test_explicit_token_wins_over_env(self) -> None:
        os.environ["EMCP_LEDGER_TOKEN"] = "from-env"
        c = elc.LedgerClient(self.stub.url, token="explicit")
        c.whoami()
        self.assertEqual(self.stub.seen[-1][2], "Bearer explicit")

    def test_client_credentials_from_env_fetch_once_and_cache(self) -> None:
        os.environ.update({"EMCP_LEDGER_CLIENT_ID": "runner-1", "EMCP_LEDGER_CLIENT_SECRET": "s3cret",
                           "EMCP_LEDGER_TOKEN_URL": f"{self.stub.url}/oauth2/token",
                           "EMCP_LEDGER_RESOURCE": "https://ledger.example/mcp", "EMCP_LEDGER_SCOPE": "ledger:write"})
        c = elc.LedgerClient(self.stub.url)
        self.assertIsInstance(c.token_provider, elc.ClientCredentials)
        c.start_run(run_id="r1", benchmark_id="bm", arm="CONTROL", model="m", code_ref=CODE)
        c.complete_run("r1", status="ok")
        self.assertEqual(len(self.stub.grants), 1, "the token is cached between requests")
        form, _ = self.stub.grants[0]
        self.assertEqual(form, {"grant_type": ["client_credentials"], "client_id": ["runner-1"],
                                "scope": ["ledger:write"], "resource": ["https://ledger.example/mcp"]})
        self.assertEqual({auth for _, _, auth in self.stub.seen}, {"Bearer tok-1"})

    def test_a_rejected_machine_token_is_refetched_once(self) -> None:
        creds = elc.ClientCredentials(f"{self.stub.url}/oauth2/token", "runner-1", "s3cret")
        c = elc.LedgerClient(self.stub.url, token_provider=creds)
        c.whoami()
        self.stub.reject.add("tok-1")
        self.assertEqual(c.whoami()["identity"], "tok-2")
        self.assertEqual([auth for _, _, auth in self.stub.seen], ["Bearer tok-1", "Bearer tok-1", "Bearer tok-2"])

    def test_a_static_token_that_is_rejected_raises(self) -> None:
        self.stub.reject.add("stale")
        c = elc.LedgerClient(self.stub.url, token="stale")
        with self.assertRaisesRegex(RuntimeError, "HTTP 401"):
            c.whoami()
        self.assertEqual(len(self.stub.seen), 1, "a static token is not retried")

    def test_fetch_helper_reports_a_refused_grant(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "HTTP 401"):
            elc.fetch_client_credentials_token(f"{self.stub.url}/oauth2/token", "runner-1", "wrong")
        out = elc.fetch_client_credentials_token(f"{self.stub.url}/oauth2/token", "runner-1", "s3cret")
        self.assertEqual((out["access_token"], out["expires_in"]), ("tok-2", 300))


class CodeRefTest(unittest.TestCase):
    """A signed-in ledger requires every run to cite its code (docs/submitting-runs.md): start_run and record_run send
    code_ref, and with a token and none the client raises CodeRefRequired, with the how-to, before sending anything."""

    def setUp(self) -> None:
        self.stub = Stub()
        self.addCleanup(self.stub.close)
        env = mock.patch.dict(os.environ, {k: v for k, v in os.environ.items() if k not in ENV_KEYS}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def test_signed_in_start_run_without_code_ref_is_refused_before_sending(self) -> None:
        c = elc.LedgerClient(self.stub.url, token="tok")
        self.assertTrue(c.signed_in)
        for bad in (None, {"repo": "kim/th-201"}, {"commit": "abc1234"}, {"repo": " ", "commit": "abc1234"}):
            with self.assertRaises(elc.CodeRefRequired) as cm:
                c.start_run(run_id="r1", benchmark_id="bm", arm="TH-201", theory_id="TH-201", model="m", code_ref=bad)
            msg = str(cm.exception)
            self.assertIn("start_run", msg)
            self.assertIn('code_ref {"repo": "<owner>/<repo>", "commit": "<sha>", "path": "theories/<theory id>"}', msg)
            self.assertIn("one monorepo with a path per theory, or a repo of its own", msg)
            self.assertIn('get_skill("submitting-runs")', msg)
            self.assertIn("docs/submitting-runs.md", msg)
        with self.assertRaises(elc.CodeRefRequired):
            c.record_run(benchmark_id="bm", arm="CONTROL", model="m")
        self.assertIsInstance(elc.CodeRefRequired("x"), ValueError)
        self.assertEqual(self.stub.seen, [], "nothing was sent")

    def test_signed_in_runs_send_their_code_ref(self) -> None:
        c = elc.LedgerClient(self.stub.url, token="tok")
        out = c.start_run(run_id="r1", benchmark_id="bm", arm="TH-201", theory_id="TH-201", model="m", question="Q4",
                          code_ref={**CODE, "host": None})
        self.assertEqual(out["echo"]["code_ref"], CODE, "a None host is dropped")
        self.assertEqual((out["echo"]["status"], out["echo"]["outcomes"], out["echo"]["tags"]), ("running", [], {"question": "Q4"}))
        done = c.record_run(run_id="r2", benchmark_id="bm", arm="CONTROL", model="m", outcomes=[{"item_id": "a", "status": "passed"}],
                            tokens=10, agent_time_s=1.5, code_ref={"repo": "jdoe/research", "commit": "abc1234", "host": "forge"})
        self.assertEqual(done["echo"]["code_ref"], {"repo": "jdoe/research", "commit": "abc1234", "host": "forge"})
        self.assertEqual((done["echo"]["status"], done["echo"]["tokens"], done["echo"]["agent_time_s"]), ("ok", 10, 1.5))
        self.assertEqual([(m, p) for m, p, _ in self.stub.seen], [("POST", "/api/v1/runs"), ("POST", "/api/v1/runs")])

    def test_code_ref_helper_carries_the_path(self) -> None:
        self.assertEqual(elc.code_ref("kim/th-201", "abc1234"), {"repo": "kim/th-201", "commit": "abc1234"})
        mono = elc.code_ref("DuaneNielsen/theorycraft-experiments", "abc1234", path="theories/TH-201")
        self.assertEqual(mono, {"repo": "DuaneNielsen/theorycraft-experiments", "commit": "abc1234", "path": "theories/TH-201"})
        self.assertEqual(elc.code_ref("jdoe/research", "abc1234", path=" ", host="forge"),
                         {"repo": "jdoe/research", "commit": "abc1234", "host": "forge"}, "an empty path is the root")
        c = elc.LedgerClient(self.stub.url, token="tok")
        out = c.start_run(run_id="r1", benchmark_id="bm", arm="TH-201", theory_id="TH-201", model="m", question="Q4", code_ref=mono)
        self.assertEqual(out["echo"]["code_ref"], mono, "the path is sent")
        out = c.start_run(run_id="r2", benchmark_id="bm", arm="TH-201", theory_id="TH-201", model="m", question="Q4",
                          code_ref={**CODE, "path": "", "host": None})
        self.assertEqual(out["echo"]["code_ref"], CODE, "an empty path and a None host are dropped")

    def test_auth_off_needs_no_code_ref(self) -> None:
        c = elc.LedgerClient(self.stub.url)
        self.assertFalse(c.signed_in)
        out = c.start_run(run_id="r1", benchmark_id="bm", arm="CONTROL", model="m")
        self.assertNotIn("code_ref", out["echo"])
        out = c.start_run(run_id="r2", benchmark_id="bm", arm="CONTROL", model="m", code_ref=CODE)
        self.assertEqual(out["echo"]["code_ref"], CODE, "a given code_ref is sent with auth off too")
        with self.assertRaises(TypeError):
            c.start_run(run_id="r3", benchmark_id="bm", arm="CONTROL", model="m", code_ref="kim/th-1@abc")

    def test_machine_credentials_count_as_signed_in(self) -> None:
        creds = elc.ClientCredentials(f"{self.stub.url}/oauth2/token", "runner-1", "s3cret")
        c = elc.LedgerClient(self.stub.url, token_provider=creds)
        with self.assertRaises(elc.CodeRefRequired):
            c.start_run(benchmark_id="bm", arm="CONTROL", model="m")
        self.assertEqual(self.stub.grants, [], "no token was fetched for a run that would be refused")


class ListRunsTest(unittest.TestCase):
    """GET /api/v1/runs pages; list_runs sends the paging query and iter_runs follows next to the end."""

    def setUp(self) -> None:
        self.stub = Stub()
        self.addCleanup(self.stub.close)

    def test_list_runs_sends_filters_and_paging(self) -> None:
        c = elc.LedgerClient(self.stub.url)
        page = c.list_runs(benchmark_id="bm", arm="CONTROL", limit=2, offset=1, fields="status")
        self.assertEqual([r["run_id"] for r in page["runs"]], ["r1", "r2"])
        self.assertEqual(page["next"], 3)
        path = self.stub.seen[-1][1]
        q = urllib.parse.parse_qs(urllib.parse.urlparse(path).query)
        self.assertEqual(q, {"benchmark_id": ["bm"], "arm": ["CONTROL"], "limit": ["2"], "offset": ["1"], "fields": ["status"]})
        with self.assertRaises(TypeError):
            c.list_runs(benchmark="bm")

    def test_iter_runs_walks_every_page(self) -> None:
        c = elc.LedgerClient(self.stub.url)
        self.assertEqual([r["run_id"] for r in c.iter_runs(page_size=2, arm="CONTROL")], [f"r{i}" for i in range(5)])
        offsets = [urllib.parse.parse_qs(urllib.parse.urlparse(p).query)["offset"][0] for _, p, _ in self.stub.seen]
        self.assertEqual(offsets, ["0", "2", "4"])
        self.assertTrue(all("fields=all" in p for _, p, _ in self.stub.seen))


class RescoreRunTest(unittest.TestCase):
    """POST /api/v1/runs/{run_id}/rescore sends outcomes, scorer_revision, reason and opt-in flags."""

    def setUp(self) -> None:
        self.stub = Stub()
        self.addCleanup(self.stub.close)

    def test_rescore_run_sends_payload_and_flags(self) -> None:
        c = elc.LedgerClient(self.stub.url, token="tok")
        outcomes = [{"item_id": "th-1", "status": "passed"}, {"item_id": "th-2", "status": "failed"}]
        out = c.rescore_run(
            "run/1@pool-v3",
            outcomes,
            scorer_revision="pool-v4",
            reason="pool grew",
            restore_valid=True,
            align_benchmark_rev=True,
        )
        self.assertEqual(out["echo"]["outcomes"], outcomes)
        self.assertEqual(out["echo"]["scorer_revision"], "pool-v4")
        self.assertEqual(out["echo"]["reason"], "pool grew")
        self.assertEqual(out["echo"]["restore_valid"], True)
        self.assertEqual(out["echo"]["align_benchmark_rev"], True)
        method, path, _ = self.stub.seen[-1]
        self.assertEqual(method, "POST")
        self.assertEqual(path, "/api/v1/runs/run%2F1%40pool-v3/rescore")


if __name__ == "__main__":
    unittest.main()
