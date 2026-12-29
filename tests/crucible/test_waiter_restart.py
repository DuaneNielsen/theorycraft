"""The owner is told that nobody listens, pastes the line to the agent, and the agent listens again.

A real agent works in its app's own window (tmux), as a person would use it, with only the Theorycraft plugin:

1. It is asked to listen for the owner's answer on a build. The build says an agent is listening.
2. It is told to stop. Two minutes later the build says nobody is, and gives the line to paste.
3. The line is pasted. The agent listens again, and the build says so.
4. The owner asks for a change in the web app. The idle agent wakes by itself and writes down what was asked.

The apps are Claude Code, Antigravity and Codex; the last wakes only through the waiter's --wake-codex. Set up, run and kept
as in test_event_monitor.py. The windows are in tmux on a socket of their own.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
import signal
import subprocess
import time
from contextlib import suppress
from pathlib import Path

import pytest
from test_event_monitor import APPS, CHANGE, PLUGIN_DIR, RUNS_DIR, Ledger, _ledger, _listeners, _processes

BUILD = "/api/v1/benchmarks/promql-fix/build"
ASK = (
    "I own the benchmark promql-fix on Theorycraft. Its write-up is waiting for me. I will read it in the web app and answer "
    "there. Listen for my answer. When I have answered, write what I asked for, and nothing else, to answer.txt in this folder. "
    "I take it from there: change nothing on the build, and look nowhere else on this machine."
)
STOP = "Stop listening for now, please. Do not start it again until I say so."


class Window:
    """An app in a terminal of its own, typed into and read as a person would."""

    def __init__(self, folder: Path, work: Path, command: list[str], env: dict[str, str]) -> None:
        self.folder, self.socket = folder, f"tc-{os.getpid()}"
        # only what an app needs: the agent can print its environment, and this one holds the user's tokens
        kept = {k: os.environ[k] for k in ("HOME", "PATH", "USER", "LANG", "SHELL", "XDG_RUNTIME_DIR") if k in os.environ}
        self.env = {**kept, "TERM": "xterm-256color", **env}
        # a window whose app has ended stays readable
        self._tmux("-f", "/dev/null", "new-session", "-d", "-s", "app", "-x", "180", "-y", "50", "-c", str(work), "sleep 600",
                   ";", "set-option", "-g", "remain-on-exit", "on", ";", "respawn-pane", "-k", "-t", "app", shlex.join(command))

    def _tmux(self, *args: str, **more) -> str:
        return subprocess.run(["tmux", "-L", self.socket, *args], check=True, capture_output=True, text=True, env=self.env, **more).stdout

    def text(self) -> str:
        shown = self._tmux("capture-pane", "-p", "-t", "app")
        (self.folder / "window.txt").write_text(shown)
        return shown

    def press(self, *keys: str) -> None:
        self._tmux("send-keys", "-t", "app", *keys)

    def say(self, line: str) -> None:
        self._tmux("set-buffer", "-b", "said", line)
        self._tmux("paste-buffer", "-p", "-b", "said", "-t", "app")
        time.sleep(1)
        self.press("Enter")

    def close(self) -> None:
        with suppress(subprocess.CalledProcessError):
            self.text()
            self._tmux("kill-server")


def _command(app: str, folder: Path, work: Path, ledger: Ledger) -> tuple[list[str], dict[str, str]]:
    """How the app is started, with the plugin and this ledger and nothing else of the user's, and what it needs around it."""
    home = folder / "home"
    home.mkdir()
    env = {"THEORYCRAFT_URL": ledger.url, "THEORYCRAFT_TOKEN": ledger.token}
    url, headers = f"{ledger.url}/mcp", {"Authorization": f"Bearer {ledger.token}"}
    if app == "claude":
        mcp = folder / "mcp.json"
        mcp.write_text(json.dumps({"mcpServers": {"theorycraft": {"type": "http", "url": url, "headers": headers}}}))
        model = os.environ.get("CRUCIBLE_MODEL") or pytest.fail("CRUCIBLE_MODEL must be set (e.g. claude-sonnet-5)")
        return ["claude", "--model", model, "--setting-sources", "project", "--plugin-dir", str(PLUGIN_DIR), "--strict-mcp-config",
                "--mcp-config", str(mcp), "--permission-mode", "acceptEdits",
                "--allowedTools", "Bash,Read,Skill,Monitor,TaskStop,mcp__theorycraft"], env
    if app == "codex":
        shutil.copytree(PLUGIN_DIR, work / ".agents")
        account = Path(os.environ.get("MONITOR_CODEX_HOME") or "~/.codex").expanduser()
        (home / "auth.json").symlink_to(account / "auth.json")
        (home / "config.toml").write_text("\n".join([
            'cli_auth_credentials_store = "file"',
            f"model = {json.dumps(os.environ.get('MONITOR_CODEX_MODEL') or 'gpt-6.1-sol')}",
            'approval_policy = "on-request"',
            'approvals_reviewer = "auto_review"',
            'sandbox_mode = "workspace-write"',
            f"[projects.{json.dumps(str(work))}]",
            'trust_level = "trusted"',
            "[mcp_servers.theorycraft]",
            f"url = {json.dumps(url)}",
            f"http_headers = {{ Authorization = {json.dumps(headers['Authorization'])} }}",
        ]))
        return ["codex"], {**env, "CODEX_HOME": str(home)}
    login = Path(".gemini/antigravity-cli/antigravity-oauth-token")
    (home / login).parent.mkdir(parents=True)
    (home / login).symlink_to(Path.home() / login)
    # the user has been through the first-run screens, whose questions are not a test's to answer
    seen = Path(".gemini/antigravity-cli/cache/onboarding.json")
    (home / seen).parent.mkdir()
    shutil.copy(Path.home() / seen, home / seen)
    config = home / ".gemini" / "config" / "mcp_config.json"
    config.parent.mkdir(parents=True)
    config.write_text(json.dumps({"mcpServers": {"theorycraft": {"serverUrl": url, "headers": headers}}}))
    env["HOME"] = str(home)
    subprocess.run(["agy", "plugin", "install", str(PLUGIN_DIR)], check=True, capture_output=True, text=True, env={**os.environ, **env})
    model = os.environ.get("MONITOR_AGY_MODEL")
    return ["agy", "--no-server", "--dangerously-skip-permissions", *(["--model", model] if model else [])], env


@pytest.mark.parametrize("app", APPS)
def test_restart(app: str, tmp_path: Path) -> None:
    folder = RUNS_DIR / f"{app}-restart"
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    # outside the repository: an app that asks whether to trust the folder is then told so of an empty one of its own
    work = tmp_path / "work"
    work.mkdir()
    with _ledger(folder) as ledger:
        window = Window(folder, work, *_command(app, folder, work, ledger))

        def until(what: str, look, timeout_s: float = 300):
            deadline = time.monotonic() + timeout_s
            while time.monotonic() < deadline:
                if found := look():
                    return found
                time.sleep(2)
            pytest.fail(f"no sign in {timeout_s:.0f} s that {what}. The window:\n{window.text()[-3000:]}")

        def now() -> dict:
            return ledger.api("GET", f"{BUILD}?detail=full")["now"]

        def ready() -> bool:
            """The app takes a message; its question about a new folder is answered on the way."""
            shown = window.text()
            if "trust" in shown.lower() and "exit" in shown.lower():
                assert str(work) in shown and "Trust this repository" not in shown, shown
                window.press(*(["Down"] if "❯ No" in shown else []), "Enter")
                time.sleep(3)
                return False
            return any(mark in shown for mark in ("❯", "›", "> "))

        try:
            until("the app takes a message", ready, 60)
            time.sleep(3)
            window.say(ASK)
            until("the agent listens", lambda: _listeners(ledger.url))
            assert now()["agent_listening"] is True

            window.say(STOP)
            until("the agent stopped listening", lambda: not _listeners(ledger.url))
            gone = until("the build says nobody listens", lambda: (n := now())["agent_listening"] is False and n, 200)
            assert not _listeners(ledger.url)
            assert "promql-fix" in gone["paste"]

            window.say(gone["paste"])
            until("the agent listens again", lambda: _listeners(ledger.url))
            assert now()["agent_listening"] is True
            time.sleep(30)  # its turn is over: from here on nobody types

            assert ledger.in_the_web_app(f"{BUILD}/writeup/change-request", {"text": CHANGE})["applied"] is True

            answer = work / "answer.txt"
            until("the agent woke and wrote the answer down", lambda: answer.exists() and "alert" in answer.read_text().lower())
        finally:
            window.close()
            for pid in _processes(ledger.url):
                with suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGTERM)
