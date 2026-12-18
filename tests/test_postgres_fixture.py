"""Unit tests for ci/postgres-fixture.py (timeouts and testq/pueue env isolation).

Run: python3 -m unittest tests/test_postgres_fixture.py -v
"""
from __future__ import annotations

import importlib.util
import io
import math
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

FIXTURE_PATH = Path(__file__).resolve().parent.parent / "ci" / "postgres-fixture.py"


def _load_fixture():
    spec = importlib.util.spec_from_file_location("postgres_fixture", FIXTURE_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


pg = _load_fixture()


class PostgresFixtureTests(unittest.TestCase):
    def _mock_owner_close(self, owner_fd: int):
        real_close = os.close
        closed: list[int] = []

        def fake_close(fd: int) -> None:
            if fd == owner_fd:
                closed.append(fd)
            else:
                real_close(fd)

        return closed, fake_close

    def _assert_finite_timeout(self, kwargs: dict, label: str) -> None:
        self.assertIn("timeout", kwargs, f"{label} must pass timeout=")
        timeout = kwargs["timeout"]
        self.assertIsInstance(timeout, (int, float), f"{label} timeout must be numeric")
        self.assertTrue(math.isfinite(timeout) and timeout > 0, f"{label} timeout must be finite > 0, got {timeout!r}")

    def test_watcher_env_strips_testq_and_pueue_vars(self) -> None:
        sample = {
            "PATH": "/usr/bin",
            "HOME": "/home/tester",
            "XDG_RUNTIME_DIR": "/run/user/1000",
            "TESTQ_JOB_TAG": "abc123",
            "TESTQ_ACTIVE": "1",
            "TESTQ_LANE": "tests-full",
            "PUEUE_TASK_ID": "42",
            "PUEUE_GROUP": "tests",
        }
        cleaned = pg.watcher_env(sample)
        self.assertEqual(
            cleaned,
            {
                "PATH": "/usr/bin",
                "HOME": "/home/tester",
                "XDG_RUNTIME_DIR": "/run/user/1000",
            },
        )

    def test_all_podman_calls_pass_finite_timeout_and_strip_job_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            nextest_env = Path(tmp) / "nextest.env"
            nextest_env.write_text("")
            check_output_calls: list[tuple[list[str], dict]] = []
            run_calls: list[tuple[list[str], dict]] = []
            popen_calls: list[tuple[list[str], dict]] = []

            def fake_check_output(cmd, **kwargs):
                check_output_calls.append((list(cmd), dict(kwargs)))
                if cmd[:2] == ["podman", "run"]:
                    return "cid-abc123\n"
                if cmd[:2] == ["podman", "port"]:
                    return "127.0.0.1:54321\n"
                raise AssertionError(f"unexpected check_output: {cmd}")

            def fake_run(cmd, **kwargs):
                run_calls.append((list(cmd), dict(kwargs)))
                if cmd[:2] == ["podman", "exec"]:
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"1\n", stderr=b"")
                if cmd[:3] == ["podman", "rm", "--force"]:
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
                raise AssertionError(f"unexpected run: {cmd}")

            def fake_popen(cmd, **kwargs):
                popen_calls.append((list(cmd), dict(kwargs)))
                return mock.MagicMock()

            env_patch = {
                "PATH": "/usr/bin",
                "HOME": "/home/tester",
                "NEXTEST_ENV": str(nextest_env),
                "TESTQ_JOB_TAG": "job-tag-99",
                "TESTQ_ACTIVE": "1",
                "PUEUE_TASK_ID": "77",
            }
            closed, fake_close = self._mock_owner_close(99)
            with (
                mock.patch.dict(os.environ, env_patch, clear=True),
                mock.patch.object(pg, "nextest_pid", return_value=12345),
                mock.patch.object(pg.os, "pidfd_open", return_value=99),
                mock.patch.object(pg.os, "close", side_effect=fake_close),
                mock.patch.object(pg.subprocess, "check_output", side_effect=fake_check_output),
                mock.patch.object(pg.subprocess, "run", side_effect=fake_run),
                mock.patch.object(pg.subprocess, "Popen", side_effect=fake_popen),
            ):
                pg.postgres_setup()
            self.assertEqual(closed, [99])

            self.assertEqual(len(check_output_calls), 2)
            for cmd, kwargs in check_output_calls:
                self._assert_finite_timeout(kwargs, " ".join(cmd[:2]))

            self.assertEqual(len(run_calls), 1)
            self._assert_finite_timeout(run_calls[0][1], "podman exec")

            # podman run --detach must also strip TESTQ_*/PUEUE_* so conmon helpers are not swept.
            podman_run_env = check_output_calls[0][1]["env"]
            for key in podman_run_env:
                self.assertFalse(key.startswith(("TESTQ_", "PUEUE_")), f"podman run leaked {key}")
            self.assertIn("POSTGRES_PASSWORD", podman_run_env)
            self.assertIn("POSTGRES_INITDB_ARGS", podman_run_env)

            # Detached watcher must strip TESTQ_*/PUEUE_* and keep session isolation.
            self.assertEqual(len(popen_calls), 1)
            watcher_cmd, watcher_kwargs = popen_calls[0]
            self.assertEqual(watcher_cmd[2:4], ["99", "cid-abc123"])
            self.assertTrue(watcher_kwargs["start_new_session"])
            self.assertEqual(watcher_kwargs["pass_fds"], (99,))
            self.assertEqual(watcher_kwargs["stdin"], subprocess.DEVNULL)
            self.assertEqual(watcher_kwargs["stdout"], subprocess.DEVNULL)
            self.assertEqual(watcher_kwargs["stderr"], subprocess.DEVNULL)
            watcher_env = watcher_kwargs["env"]
            for key in watcher_env:
                self.assertFalse(key.startswith(("TESTQ_", "PUEUE_")), f"watcher leaked {key}")
            self.assertEqual(watcher_env.get("HOME"), "/home/tester")

            # cleanup() must pass a finite timeout to podman rm --force.
            created_dir = Path(watcher_cmd[4])
            with mock.patch.object(pg.subprocess, "run", side_effect=fake_run):
                pg.cleanup("cid-abc123", created_dir)
            self.assertFalse(created_dir.exists())
            self.assertEqual(len(run_calls), 2)
            self.assertEqual(run_calls[1][0], ["podman", "rm", "--force", "cid-abc123"])
            self._assert_finite_timeout(run_calls[1][1], "podman rm --force")

    def test_podman_run_timeout_logs_stderr_and_cleans_tempdir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            created_dir = Path(tmp) / "pg-dir"
            created_dir.mkdir()
            stderr = io.StringIO()
            run_calls: list[list[str]] = []

            def fake_check_output(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, "podman run")
                raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

            def fake_run(cmd, **kwargs):
                run_calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")

            closed, fake_close = self._mock_owner_close(99)
            with (
                mock.patch.dict(os.environ, {"PATH": "/usr/bin"}, clear=True),
                mock.patch.object(pg, "nextest_pid", return_value=12345),
                mock.patch.object(pg.os, "pidfd_open", return_value=99),
                mock.patch.object(pg.os, "close", side_effect=fake_close),
                mock.patch.object(pg.tempfile, "mkdtemp", return_value=str(created_dir)),
                mock.patch.object(pg.subprocess, "check_output", side_effect=fake_check_output),
                mock.patch.object(pg.subprocess, "run", side_effect=fake_run),
                mock.patch.object(pg.sys, "stderr", stderr),
            ):
                with self.assertRaises(subprocess.TimeoutExpired):
                    pg.postgres_setup()
            self.assertEqual(closed, [99])

            self.assertFalse(created_dir.exists())
            self.assertEqual(run_calls, [])  # no container ID yet, so podman rm is skipped
            self.assertIn("podman run", stderr.getvalue())
            self.assertIn("timed out", stderr.getvalue())

    def test_podman_exec_timeout_logs_stderr_and_cleans_container(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            created_dir = Path(tmp) / "pg-dir"
            created_dir.mkdir()
            stderr = io.StringIO()
            rm_calls: list[tuple[list[str], dict]] = []
            # Advance monotonic clock past READY_TIMEOUT after one timed-out exec attempt.
            clock = iter([100.0, 100.0, 200.0])

            def fake_check_output(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, "podman run")
                return "cid-stuck\n"

            def fake_run(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, " ".join(cmd[:2]))
                if cmd[:2] == ["podman", "exec"]:
                    raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
                if cmd[:3] == ["podman", "rm", "--force"]:
                    rm_calls.append((list(cmd), dict(kwargs)))
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
                raise AssertionError(f"unexpected run: {cmd}")

            closed, fake_close = self._mock_owner_close(99)
            with (
                mock.patch.dict(os.environ, {"PATH": "/usr/bin"}, clear=True),
                mock.patch.object(pg, "nextest_pid", return_value=12345),
                mock.patch.object(pg.os, "pidfd_open", return_value=99),
                mock.patch.object(pg.os, "close", side_effect=fake_close),
                mock.patch.object(pg.tempfile, "mkdtemp", return_value=str(created_dir)),
                mock.patch.object(pg.time, "monotonic", side_effect=lambda: next(clock)),
                mock.patch.object(pg.subprocess, "check_output", side_effect=fake_check_output),
                mock.patch.object(pg.subprocess, "run", side_effect=fake_run),
                mock.patch.object(pg.sys, "stderr", stderr),
            ):
                with self.assertRaises(RuntimeError):
                    pg.postgres_setup()
            self.assertEqual(closed, [99])

            self.assertFalse(created_dir.exists())
            self.assertEqual(len(rm_calls), 1)
            self.assertEqual(rm_calls[0][0], ["podman", "rm", "--force", "cid-stuck"])
            self._assert_finite_timeout(rm_calls[0][1], "podman rm --force")
            err = stderr.getvalue()
            self.assertIn("podman exec readiness probe", err)
            self.assertIn("PostgreSQL readiness query timed out", err)

    def test_podman_port_timeout_logs_stderr_and_cleans_container(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            created_dir = Path(tmp) / "pg-dir"
            created_dir.mkdir()
            stderr = io.StringIO()
            rm_calls: list[tuple[list[str], dict]] = []

            def fake_check_output(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, " ".join(cmd[:2]))
                if cmd[:2] == ["podman", "run"]:
                    return "cid-port-hang\n"
                if cmd[:2] == ["podman", "port"]:
                    raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
                raise AssertionError(f"unexpected check_output: {cmd}")

            def fake_run(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, " ".join(cmd[:2]))
                if cmd[:2] == ["podman", "exec"]:
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"1\n", stderr=b"")
                if cmd[:3] == ["podman", "rm", "--force"]:
                    rm_calls.append((list(cmd), dict(kwargs)))
                    return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")
                raise AssertionError(f"unexpected run: {cmd}")

            closed, fake_close = self._mock_owner_close(99)
            with (
                mock.patch.dict(os.environ, {"PATH": "/usr/bin"}, clear=True),
                mock.patch.object(pg, "nextest_pid", return_value=12345),
                mock.patch.object(pg.os, "pidfd_open", return_value=99),
                mock.patch.object(pg.os, "close", side_effect=fake_close),
                mock.patch.object(pg.tempfile, "mkdtemp", return_value=str(created_dir)),
                mock.patch.object(pg.subprocess, "check_output", side_effect=fake_check_output),
                mock.patch.object(pg.subprocess, "run", side_effect=fake_run),
                mock.patch.object(pg.sys, "stderr", stderr),
            ):
                with self.assertRaises(subprocess.TimeoutExpired):
                    pg.postgres_setup()
            self.assertEqual(closed, [99])

            self.assertFalse(created_dir.exists())
            self.assertEqual(len(rm_calls), 1)
            self.assertEqual(rm_calls[0][0], ["podman", "rm", "--force", "cid-port-hang"])
            self.assertIn("podman port", stderr.getvalue())
            self.assertIn("timed out", stderr.getvalue())

    def test_cleanup_timeout_logs_stderr_and_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            created_dir = Path(tmp) / "pg-dir"
            created_dir.mkdir()
            stderr = io.StringIO()

            def fake_run(cmd, **kwargs):
                self._assert_finite_timeout(kwargs, "podman rm --force")
                raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

            with (
                mock.patch.object(pg.subprocess, "run", side_effect=fake_run),
                mock.patch.object(pg.sys, "stderr", stderr),
            ):
                with self.assertRaises(subprocess.TimeoutExpired):
                    pg.cleanup("cid-rm-hang", created_dir)

            self.assertFalse(created_dir.exists())
            err = stderr.getvalue()
            self.assertIn("podman rm --force cid-rm-hang", err)
            self.assertIn("timed out", err)


if __name__ == "__main__":
    unittest.main()
