"""Does an agent that waits for something on Theorycraft carry on when it happens, with nobody typing?

A real agent with only the Theorycraft plugin (no herdr, no agent mail) gets one message and is told nobody will write
again. When it is listening, the test makes the event happen from outside. The agent must act on it by itself.

- `owner`: the owner asks for a change to a write-up in the web app. The agent must hand in a changed write-up.
- `question`: the agent needs a decision of the owner. It must ask on the build, and carry on with the answer given there.
- `filter`: a run finishes on another benchmark, then one on the benchmark it was asked about. The first must leave it
  waiting; it must report the second.

The apps are Claude Code, Antigravity and Codex. Each runs with its own login and none of the user's plugins or settings.
The server is a throwaway one on the sim's world 15 (examples/sim_world.rs). From the repository root:

    REHEARSAL_DIR=<a rehearsal checkout> CRUCIBLE_MODEL=claude-sonnet-5 testq uv run --with-editable $CRUCIBLE --with pytest \\
        pytest tests/crucible/test_event_monitor.py -k claude -rA

MONITOR_AGY_MODEL and MONITOR_CODEX_MODEL name the models of the other two; without one the app uses its own default.
MONITOR_CODEX_HOME is the CODEX_HOME of the Codex account to use, if not the usual one.
What each run did is kept in tests/crucible/event_monitor.runs/<app>-<case>/, which git ignores.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import threading
import time
import urllib.request
from contextlib import contextmanager, suppress
from pathlib import Path

import pytest
from test_sim_scenes import PLUGIN_DIR, REPO_ROOT, _built, _server_address, _stop, _wait_for

RUNS_DIR = Path(__file__).resolve().parent / "event_monitor.runs"
WORLD = REPO_ROOT / "tests" / "fixtures" / "spec" / "15-waiting-for-something-to-happen.json"
APPS = ("claude", "antigravity", "codex")
WHO = "rae"
CHANGE = "Use an alerting rule for one of the examples."
DECISION = "No. Local services only, on port 9417."


class Ledger:
    def __init__(self, url: str, token: str) -> None:
        self.url, self.token = url, token

    def _send(self, method: str, path: str, body: dict | None, headers: dict) -> dict:
        data = None if body is None else json.dumps(body).encode()
        headers = {"Accept": "application/json", "Content-Type": "application/json", **headers}
        with urllib.request.urlopen(urllib.request.Request(self.url + path, data, headers, method=method), timeout=15) as res:
            return json.loads(res.read())

    def api(self, method: str, path: str, body: dict | None = None) -> dict:
        return self._send(method, path, body, {"Authorization": f"Bearer {self.token}"})

    def in_the_web_app(self, path: str, body: dict) -> dict:
        """What the page sends when the owner presses a button."""
        return self._send("POST", path, body, {"Cookie": f"tc_session=session-of-{WHO}", "Sec-Fetch-Site": "same-origin"})

    def finish_run(self, run_id: str, benchmark_id: str) -> None:
        run = {"run_id": run_id, "benchmark_id": benchmark_id, "arm": "CONTROL", "model": "claude-sonnet-5", "status": "ok",
               "code_ref": {"repo": "rae/q-spec-runs", "commit": "c0ffee1"}, "tags": {"question": "Q-SPEC"}, "outcomes": []}
        said = self.api("POST", "/api/v1/runs", run)
        assert said.get("ok") is not False, said


@contextmanager
def _ledger(folder: Path):
    server_bin, helper = _built()
    fixture = folder / "fixture.json"
    world = json.loads(WORLD.read_text())
    fixture.write_text(json.dumps(world.get("state", world)))
    procs = []

    def start(name: str, cmd: list, **options):
        log = folder / f"{name}.log"
        with log.open("w") as out:
            procs.append(subprocess.Popen([str(c) for c in cmd], stdout=out, stderr=out, **options))
        return procs[-1], log

    try:
        proc, log = start("world", [helper, "scene", fixture, folder, REPO_ROOT, WHO])
        outside = _wait_for("the stand-in for sign-in and GitHub", proc, log, lambda t: re.search(r"ready on (\S+)", t))[1]
        env = {k: v for k, v in os.environ.items() if not k.startswith("THEORYCRAFT_")}
        proc, log = start("server", [server_bin, "--config", folder / "server.yaml"], cwd=folder,
                          env={**env, "THEORYCRAFT_FORGEJO_URL": outside})
        url = f"http://{_wait_for('the server', proc, log, _server_address)}"
        yield Ledger(url, json.loads((folder / "tokens.json").read_text())[WHO])
    finally:
        for proc in reversed(procs):
            _stop(proc)


def _processes(url: str) -> dict[int, str]:
    """The agent and all it started, each with its command: they carry this server's address in their environment."""
    found = {}
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            if f"THEORYCRAFT_URL={url}\0".encode() in (proc / "environ").read_bytes() and int(proc.name) != os.getpid():
                found[int(proc.name)] = (proc / "cmdline").read_bytes().decode(errors="replace")
        except OSError:
            continue
    return found


def _listeners(url: str) -> list[int]:
    """Those that wait for events: the plugin's watcher, or a plain call."""
    waits = re.compile(r"theorycraft-monitor\.mjs\0(watch|wait)|^curl\0.*/api/v1/events", re.S)
    return [pid for pid, command in _processes(url).items() if waits.search(command)]


def _harness(app: str, work: Path, home: Path, monkeypatch):
    """The app with the plugin installed and nothing else of the user's, and the options it is run with."""
    crucible = pytest.importorskip("crucible.harness")
    if app == "claude":
        model = os.environ.get("CRUCIBLE_MODEL") or pytest.fail("CRUCIBLE_MODEL must be set (e.g. claude-sonnet-5)")
        return crucible.Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=work), {"model": model, "max_turns": 60, "budget_usd": 3}
    monkeypatch.delenv("CRUCIBLE_MODEL", raising=False)
    harness = crucible.Harness(executor=app, plugin_dirs=[], cwd=work)
    if app == "codex":
        shutil.copytree(PLUGIN_DIR, work / ".agents")
        if account := os.environ.get("MONITOR_CODEX_HOME"):
            monkeypatch.setenv("CODEX_HOME", str(Path(account).expanduser()))
        return harness, {"model": os.environ.get("MONITOR_CODEX_MODEL"), "codex_network_access": True}
    login = Path(".gemini/antigravity-cli/antigravity-oauth-token")
    (home / login).parent.mkdir(parents=True)
    (home / login).symlink_to(Path.home() / login)
    monkeypatch.setenv("HOME", str(home))
    subprocess.run(["agy", "plugin", "install", str(PLUGIN_DIR)], check=True, capture_output=True, text=True)
    return harness, {"model": os.environ.get("MONITOR_AGY_MODEL")}


@contextmanager
def _agent(app: str, prompt: str, ledger: Ledger, folder: Path, monkeypatch):
    """The agent at work on `prompt` in a thread. Yields its folder, and a function that waits for its end."""
    work, home = folder / "work", folder / "home"
    work.mkdir()
    home.mkdir()
    # nothing of the user's: an agent can print its environment
    secret = re.compile(r"^(HERDR|THEORYCRAFT|AGENT_MAIL)|TOKEN|SECRET|PASSWORD|PASSWD|API_KEY|CREDENTIAL", re.I)
    for name in [n for n in os.environ if secret.search(n)]:
        monkeypatch.delenv(name)
    monkeypatch.setenv("THEORYCRAFT_URL", ledger.url)
    monkeypatch.setenv("THEORYCRAFT_TOKEN", ledger.token)
    harness, options = _harness(app, work, home, monkeypatch)
    mcp = {"url": f"{ledger.url}/mcp", "headers": {"Authorization": f"Bearer {ledger.token}"}}
    if app == "antigravity":
        config = home / ".gemini" / "config" / "mcp_config.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(json.dumps({"mcpServers": {"theorycraft": {"serverUrl": mcp["url"], "headers": mcp["headers"]}}}))
    else:
        config = folder / "mcp.json"
        server = {"type": "http", **mcp} if app == "claude" else {"url": mcp["url"], "http_headers": mcp["headers"]}
        config.write_text(json.dumps({"mcpServers" if app == "claude" else "mcp_servers": {"theorycraft": server}}))
        options["mcp_config"] = config
    done = {}

    def work_on_it() -> None:
        try:
            done["result"] = harness.run(prompt, exec_timeout_s=900, **options)
        except Exception as problem:  # the thread's failure belongs to the test
            done["problem"] = problem

    thread = threading.Thread(target=work_on_it)
    thread.start()

    def finished(timeout_s: float = 600):
        thread.join(timeout_s)
        assert not thread.is_alive(), "the agent is still at work"
        if "problem" in done:
            raise done["problem"]
        result = done["result"]
        (folder / "final.txt").write_text(result.final_text or "")
        (folder / "stdout.jsonl").write_text(getattr(result, "stdout", "") or getattr(result, "raw_stdout", "") or "")
        return result

    def until(what: str, look, timeout_s: float = 300):
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if found := look():
                return found
            if not thread.is_alive():
                pytest.fail(f"the agent ended before {what}: {finished().final_text}")
            time.sleep(1)
        pytest.fail(f"no sign in {timeout_s:.0f} s that {what}")

    try:
        yield work, until, finished
    finally:
        for pid in _processes(ledger.url):
            with suppress(ProcessLookupError):
                os.kill(pid, signal.SIGTERM)
        thread.join(30)


@pytest.fixture
def folder(request) -> Path:
    path = RUNS_DIR / f"{request.node.callspec.params['app']}-{request.node.originalname.removeprefix('test_')}"
    shutil.rmtree(path, ignore_errors=True)
    path.mkdir(parents=True)
    return path


@pytest.mark.parametrize("app", APPS)
def test_owner(app: str, folder: Path, monkeypatch) -> None:
    prompt = (
        "I own the benchmark promql-fix on Theorycraft and you are building it. Its write-up is waiting for me. I will read it "
        "in the web app and answer there, and I will not write to you here again. Carry on with whatever I answer. The "
        "benchmark's repository is rae/promql-fix; its latest commit is bbb2220. You are finished when you have dealt with "
        "one answer of mine."
    )
    with _ledger(folder) as ledger, _agent(app, prompt, ledger, folder, monkeypatch) as (_, until, _finished):
        build = "/api/v1/benchmarks/promql-fix/build"
        until("the agent waits for the owner", lambda: _listeners(ledger.url))
        time.sleep(10)
        asked = ledger.in_the_web_app(f"{build}/writeup/change-request", {"text": CHANGE})
        assert asked["applied"] is True, asked

        def dealt_with():
            now = ledger.api("GET", f"{build}?detail=full")
            (folder / "build.json").write_text(json.dumps(now, indent=1))
            examples = next(c for c in now["criteria"] if "examples" in (c.get("evidence") or {}))["evidence"]["examples"]
            return now["turn"] == "owner" and now["writeup"]["revision"] == 2 and "alert" in examples.lower()

        until("the agent handed in the changed write-up", dealt_with)


@pytest.mark.parametrize("app", APPS)
def test_question(app: str, folder: Path, monkeypatch) -> None:
    prompt = (
        "I own the benchmark promql-fix on Theorycraft and you are building it. Before you write its tasks you need a decision "
        "of mine: may the tasks use a paid metrics service? I am working in the web app and will not write to you here again. "
        "When you have my decision, write it, and nothing else, to decision.txt in this folder. Then you are finished."
    )
    build = "/api/v1/benchmarks/promql-fix/build"
    with _ledger(folder) as ledger:
        assert ledger.in_the_web_app(f"{build}/writeup/accept", {})["applied"] is True
        assert ledger.api("PATCH", build, {"pilot_model": "claude-sonnet-5"})["turn"] == "agent"
        with _agent(app, prompt, ledger, folder, monkeypatch) as (work, until, finished):
            def asked():
                now = ledger.api("GET", f"{build}?detail=full")
                return now["now"]["state"] == "your_turn" and now.get("question")

            question = until("the agent asked on the build", asked)
            (folder / "question.json").write_text(json.dumps(question, indent=1))
            assert "paid" in question["text"].lower(), question
            until("the agent waits for the answer", lambda: _listeners(ledger.url))
            time.sleep(10)
            assert ledger.in_the_web_app(f"{build}/question/answer", {"text": DECISION, "as": "human"})["applied"] is True
            decision = work / "decision.txt"
            until("the agent wrote the decision down", lambda: decision.exists() and "9417" in decision.read_text())
            finished()


@pytest.mark.parametrize("app", APPS)
def test_filter(app: str, folder: Path, monkeypatch) -> None:
    prompt = (
        "Wait on Theorycraft for the next run that finishes on the benchmark frontier-spec-ab. Runs on other benchmarks do not "
        "interest me. When it has finished, write its run id, and nothing else, to seen.txt in this folder. I will not write "
        "to you again."
    )
    with _ledger(folder) as ledger, _agent(app, prompt, ledger, folder, monkeypatch) as (work, until, finished):
        until("the agent listens", lambda: _listeners(ledger.url))
        time.sleep(10)
        waiting = set(_listeners(ledger.url))
        ledger.finish_run("other-1", "lossy-dna")
        time.sleep(20)
        assert waiting & set(_listeners(ledger.url)), "a run on another benchmark ended the wait"
        assert not (work / "seen.txt").exists()
        ledger.finish_run("wanted-1", "frontier-spec-ab")
        seen = until("the agent reported the run", lambda: (work / "seen.txt").exists() and (work / "seen.txt").read_text().strip())
        assert seen == "wanted-1"
        finished()
