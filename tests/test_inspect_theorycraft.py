"""Unit tests for inspect_theorycraft.py (zero external dependencies).

Run: python3 -m unittest tests/test_inspect_theorycraft.py
"""
from __future__ import annotations

import asyncio
import json
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import emcp_ledger_client as elc  # noqa: E402
import inspect_theorycraft as itc  # noqa: E402


class _StubLedger:
    def __init__(self) -> None:
        self.calls: list[tuple[str, str, dict]] = []
        stub = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *_a) -> None:
                pass

            def do_POST(self) -> None:
                n = int(self.headers.get("Content-Length") or 0)
                body = json.loads((self.rfile.read(n) if n else b"{}").decode("utf-8"))
                stub.calls.append(("POST", self.path, body))
                raw = json.dumps({"ok": True, "path": self.path, "run_id": body.get("run_id")}).encode("utf-8")
                self.send_response(201)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def _fake_log(
    *,
    status: str = "success",
    samples: list | None = None,
    metadata: dict | None = None,
    location: str = "/tmp/sample.eval",
) -> SimpleNamespace:
    if samples is None:
        samples = [
            SimpleNamespace(
                id="item-1",
                epoch=1,
                working_time=1.25,
                total_time=1.5,
                error=None,
                scores={
                    "official": SimpleNamespace(
                        value=1.0,
                        explanation="exact hit",
                        metadata={"passed": True},
                    )
                },
            ),
            SimpleNamespace(
                id="item-2",
                epoch=1,
                working_time=0.5,
                total_time=0.6,
                error=None,
                scores={
                    "official": SimpleNamespace(
                        value="I",
                        explanation="missed target",
                        metadata={},
                    )
                },
            ),
        ]
    return SimpleNamespace(
        status=status,
        location=location,
        eval=SimpleNamespace(
            eval_id="eval123",
            task="demo_bench",
            model="demo-model",
            packages={"inspect_ai": "0.3.297"},
            metadata=metadata or {},
        ),
        stats=SimpleNamespace(
            model_usage={"demo-model": SimpleNamespace(total_tokens=4200)},
            started_at="2026-12-12T00:00:00+00:00",
            completed_at="2026-12-12T00:00:05+00:00",
        ),
        samples=samples,
    )


class InspectTheorycraftTests(unittest.TestCase):
    def setUp(self) -> None:
        self.stub = _StubLedger()
        self.client = elc.LedgerClient(base_url=self.stub.base_url, fail_open=False)

    def tearDown(self) -> None:
        self.stub.close()

    def test_compute_instrument_tag_hashes_task_module(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "task.py"
            p.write_text("print('v1')\n", encoding="utf-8")
            t1 = itc.compute_instrument_tag(inspect_version="0.3.297", task_module_path=p)
            p.write_text("print('v2')\n", encoding="utf-8")
            t2 = itc.compute_instrument_tag(inspect_version="0.3.297", task_module_path=p)
        self.assertTrue(t1.startswith("inspect-0.3.297+tm:"))
        self.assertNotEqual(t1, t2)

    def test_payload_mapping_and_multi_epoch_and_error(self) -> None:
        log = _fake_log(
            samples=[
                SimpleNamespace(
                    id="q1",
                    epoch=1,
                    working_time=0.4,
                    total_time=0.4,
                    error=None,
                    scores={"s": SimpleNamespace(value={"task_score": 0.75}, explanation="", metadata={"passed": True})},
                ),
                SimpleNamespace(
                    id="q1",
                    epoch=2,
                    working_time=0.6,
                    total_time=0.6,
                    error=SimpleNamespace(message="boom", traceback=""),
                    scores={},
                ),
            ]
        )
        payload = itc.eval_log_to_run_payload(
            log,
            benchmark_id="demo-bench",
            arm="TH-100",
            theory_id="TH-100",
            wave="w1",
            paired_control_run_id="inspect-ctrl-1",
            question="Q4",
        )
        self.assertTrue(payload["run_id"].startswith("inspect-"))
        self.assertEqual(payload["status"], "ok")
        self.assertEqual(payload["tokens"], 4200)
        self.assertAlmostEqual(payload["agent_time_s"], 1.0)
        self.assertEqual(payload["paired_control_run_id"], "inspect-ctrl-1")
        self.assertEqual(payload["evidence_path"], "/tmp/sample.eval")
        self.assertEqual(payload["tags"]["instrument"], "inspect-0.3.297")
        self.assertEqual(payload["outcomes"][0]["item_id"], "q1#e1")
        self.assertEqual(payload["outcomes"][0]["status"], "passed")
        self.assertAlmostEqual(payload["outcomes"][0]["numeric_value"], 0.75)
        self.assertEqual(payload["outcomes"][1]["item_id"], "q1#e2")
        self.assertEqual(payload["outcomes"][1]["status"], "error")
        self.assertEqual(payload["outcomes"][1]["error"], "boom")

    def test_export_and_rescore_roundtrip(self) -> None:
        log = _fake_log()
        out = itc.export_eval_log(
            log,
            self.client,
            benchmark_id="demo-bench",
            arm="CONTROL",
            wave="w1",
            question="Q4",
            run_id="demo-1",
        )
        self.assertEqual(out["payload"]["run_id"], "inspect-demo-1")
        self.assertEqual(len(self.stub.calls), 1)
        method, path, body = self.stub.calls[0]
        self.assertEqual((method, path), ("POST", "/api/v1/runs"))
        self.assertEqual(body["run_id"], "inspect-demo-1")
        self.assertEqual(len(body["outcomes"]), 2)
        self.assertEqual(body["outcomes"][0]["status"], "passed")
        self.assertEqual(body["outcomes"][1]["status"], "failed")

        itc.rescore_eval_log(
            log,
            self.client,
            run_id="inspect-demo-1",
            scorer_revision="pool-v4",
            reason="expanded answer key",
            restore_valid=True,
        )
        self.assertEqual(len(self.stub.calls), 2)
        method2, path2, body2 = self.stub.calls[1]
        self.assertEqual((method2, path2), ("POST", "/api/v1/runs/inspect-demo-1/rescore"))
        self.assertEqual(body2["scorer_revision"], "pool-v4")
        self.assertTrue(body2["restore_valid"])

    def test_hook_exports_when_metadata_present(self) -> None:
        log = _fake_log(
            metadata={
                "theorycraft": {
                    "benchmark_id": "demo-bench",
                    "arm": "TH-200",
                    "theory_id": "TH-200",
                    "wave": "hook-w1",
                    "question": "Q4",
                    "run_id": "inspect-hook-200",
                }
            }
        )
        hook = itc.TheorycraftLedgerHook(client=self.client)
        asyncio.run(hook.on_task_end(SimpleNamespace(log=log)))
        self.assertEqual(len(hook.exported), 1)
        self.assertEqual(self.stub.calls[0][1], "/api/v1/runs")
        self.assertEqual(self.stub.calls[0][2]["run_id"], "inspect-hook-200")


if __name__ == "__main__":
    unittest.main()
