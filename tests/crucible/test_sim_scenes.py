"""Every scene of the rehearsal sim (emcp-results.sim.js) against the real server: one test per scene.

The tests are read from the sim when pytest collects, so a scene added there is a test here. Each starts the ordinary
server on the scene's own world (examples/sim_world.rs), with stand-ins for sign-in and GitHub.

- `agent-*`: a real agent gets the scene's prompts, message by message, in a container with the scene's files. It passes
  when it made every scripted call, none was refused that the script has succeed, and the scene's checks hold on the
  ledger. Calls the script does not have are printed as wandering and fail nothing.
- `negative-*`: something that must be refused. The scripted calls are made directly: no agent, no cost.

The checks are the sim's own `expect` predicates and the pairing of calls is rehearsal's: see sim_scene.mjs.

Needs node, cargo, podman, a rehearsal checkout (`../rehearsal`, or REHEARSAL_DIR) and, for the agent scenes, crucible and
the token of `claude setup-token` (crucible's README). From the repository root, with CRUCIBLE a checkout of crucible:

    # what there is
    testq uv run --with pytest pytest tests/crucible/test_sim_scenes.py --collect-only -q
    # the refusals: free, about a minute
    testq uv run --with pytest pytest tests/crucible/test_sim_scenes.py -k negative -rA
    # one agent scene, by a piece of its id. Without -k this runs every one of them, which costs real money.
    CRUCIBLE_MODEL=claude-sonnet-5 testq uv run --with-editable $CRUCIBLE --with pytest \\
        pytest tests/crucible/test_sim_scenes.py -k agent-1-see-what-you-own -rA
    # what the server still lacks: makes the scripted calls of every scene (or those matching a word), with no agent
    testq python3 tests/crucible/test_sim_scenes.py [word]

SIM_SCENE_BUDGET (dollars, default 3) and SIM_SCENE_TIMEOUT (seconds, default 1200) bound one message to the agent. What a
run did is kept in tests/crucible/sim_scenes.runs/<id>/, which git ignores.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager
from functools import cache
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
PLAYER = HERE / "sim_scene.mjs"
PLUGIN_DIR = REPO_ROOT / "plugins" / "theorycraft"
RUNS_DIR = HERE / "sim_scenes.runs"
TARGET_DIR = Path(os.environ.get("CARGO_TARGET_DIR") or REPO_ROOT / "target") / "debug"
IMAGE = "localhost/theorycraft-sim-scenes:latest"
WORK = "/home/claude/work"

# The agent's MCP server: a pipe to the player outside the container.
BRIDGE = """const s = require('node:net').connect('/opt/scene/mcp.sock');
process.stdin.pipe(s); s.pipe(process.stdout);
s.on('error', (e) => { console.error(e.message); process.exit(1); });
s.on('close', () => process.exit(0));
"""


def _scene_id(scene: dict) -> str:
    world = scene["world"].split(".")[0]
    title = re.sub(r"[^a-z0-9]+", "-", scene["title"].lower()).strip("-")
    return f"{scene['kind']}-{world}-{title}"


def _scenes() -> dict[str, dict]:
    out = subprocess.run(["node", str(PLAYER), "list"], capture_output=True, text=True)
    if out.returncode:
        raise RuntimeError(f"cannot read the scenes of the sim:\n{out.stderr}")
    scenes = json.loads(out.stdout)
    by_id = {_scene_id(s): s for s in scenes}
    if len(by_id) != len(scenes):
        raise RuntimeError("two scenes of the sim have the same id")
    return by_id


SCENES = _scenes()


@cache
def _built() -> tuple[Path, Path]:
    """The server and the world helper, from the source as it is now."""
    cmd = ["cargo", "build", "--bin", "emcp-ledger-v2", "--example", "sim_world"]
    subprocess.run(cmd, cwd=REPO_ROOT, check=True, env={"CARGO_BUILD_JOBS": "4", **os.environ})
    return TARGET_DIR / "emcp-ledger-v2", TARGET_DIR / "examples" / "sim_world"


def _stop(proc: subprocess.Popen) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def _wait_for(what: str, proc: subprocess.Popen, log: Path, look, timeout_s: float = 60.0):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        found = look(log.read_text())
        if found:
            return found
        if proc.poll() is not None:
            break
        time.sleep(0.05)
    raise RuntimeError(f"{what} did not start:\n{log.read_text()[-4000:]}")


def _server_address(log: str) -> str | None:
    for line in log.splitlines():
        try:
            fields = json.loads(line).get("fields", {})
        except (json.JSONDecodeError, AttributeError):
            continue
        if fields.get("event") == "ready":
            return fields["addr"]
    return None


class Player:
    """sim_scene.mjs play: makes the calls, stands between the agent and the server, and judges the scene."""

    def __init__(self, proc: subprocess.Popen) -> None:
        self.proc = proc
        assert self._read() == {"ready": True}

    def _read(self) -> dict:
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("the scene player stopped; its log is player.log")
        return json.loads(line)

    def ask(self, do: str, **args: str) -> dict:
        self.proc.stdin.write(json.dumps({"do": do, **args}) + "\n")
        self.proc.stdin.flush()
        answer = self._read()
        if "error" in answer:
            raise RuntimeError(f"{do}: {answer['error']}")
        return answer


@contextmanager
def _playing(scene: dict, folder: Path):
    """The server on the scene's world, and the player on that server. `folder` holds the ledger and the logs."""
    server_bin, helper = _built()
    world = subprocess.run(["node", str(PLAYER), "world", scene["scene"]], check=True, capture_output=True, text=True)
    world = json.loads(world.stdout)
    fixture = folder / "fixture.json"
    fixture.write_text(json.dumps(world["fixture"]))
    (folder / "world.json").write_text(json.dumps({"moved": world["moved"]}))
    (folder / "share").mkdir()
    procs: list[subprocess.Popen] = []

    def start(name: str, cmd: list, **options) -> tuple[subprocess.Popen, Path]:
        log = folder / f"{name}.log"
        with log.open("w") as out:
            procs.append(subprocess.Popen([str(c) for c in cmd], **{"stdout": out, "stderr": out, **options}))
        return procs[-1], log

    try:
        proc, log = start("world", [helper, "scene", fixture, folder, REPO_ROOT, *world["subjects"]])
        outside = _wait_for("the stand-in for sign-in and GitHub", proc, log, lambda t: re.search(r"ready on (\S+)", t))[1]
        # The questions' Forgejo is the stand-in too, never the real one.
        env = {k: v for k, v in os.environ.items() if k not in ("THEORYCRAFT_FORGEJO_TOKEN", "THEORYCRAFT_FORGEJO_ADMIN_TOKEN")}
        env["THEORYCRAFT_FORGEJO_URL"] = outside
        proc, log = start("server", [server_bin, "--config", folder / "server.yaml"], cwd=folder, env=env)
        url = f"http://{_wait_for('the server', proc, log, _server_address)}"
        proc, _ = start("player", ["node", PLAYER, "play", scene["scene"], folder, url, helper],
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        yield Player(proc), url
    finally:
        for proc in reversed(procs):
            _stop(proc)


def _server_tools(url: str) -> set[str]:
    import urllib.request

    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-11-25"}
    tools: set[str] = set()
    while True:
        with urllib.request.urlopen(urllib.request.Request(f"{url}/mcp", json.dumps(body).encode(), headers), timeout=30) as r:
            text = r.read().decode()
        data = [line[5:] for line in text.splitlines() if line.startswith("data:")]
        result = json.loads(data[-1] if data else text)["result"]
        tools |= {t["name"] for t in result["tools"]}
        if not result.get("nextCursor"):
            return tools
        body["params"] = {"cursor": result["nextCursor"]}


class Container:
    """The agent's own machine, for crucible's `env=`: podman, with one conversation carried over the messages."""

    def __init__(self, share: Path) -> None:
        from crucible.claude_auth import oauth_token_auth

        auth = oauth_token_auth()
        self.execution_env_files = auth.env_files
        self.execution_redactions = auth.redactions
        self.messages = 0
        self.name = f"sim-scene-{uuid.uuid4().hex[:12]}"
        have = subprocess.run(["podman", "image", "exists", IMAGE]).returncode == 0
        if not have:
            subprocess.run(["podman", "build", "-t", IMAGE, "-f", str(HERE / "Containerfile.sim-scenes"), str(HERE)], check=True)
        subprocess.run(
            ["podman", "run", "--detach", "--rm", "--init", "--name", self.name, "--userns=keep-id:uid=1000,gid=1000",
             "--volume", f"{share}:/opt/scene", "--volume", f"{PLUGIN_DIR}:/opt/theorycraft:ro", IMAGE],
            check=True, capture_output=True)
        try:
            for file in auth.files:
                self.write_file(file)
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        subprocess.run(["podman", "rm", "--force", "--time", "1", self.name], capture_output=True)

    def write_file(self, file) -> None:
        script = 'umask 077; mkdir -p "$(dirname "$1")" && cat > "$1"'
        subprocess.run(["podman", "exec", "-i", "--user", "claude", self.name, "sh", "-c", script, "sh", file.guest],
                       input=file.data, check=True, capture_output=True)

    def translate_path(self, path: str) -> str:
        if Path(path) != PLUGIN_DIR:
            raise ValueError(f"{path} is not in the container")
        return "/opt/theorycraft"

    def execute(self, request, *, on_chunk=None, cancel=None):
        import dataclasses

        from crucible.environments.contracts import ExecResult, ExecutionTimeout

        # The harness starts a new conversation each time; the scene's later messages belong to the first one.
        if self.messages and request.argv[:2] == ("claude", "-p"):
            request = dataclasses.replace(request, argv=("claude", "-p", "--continue", *request.argv[2:]))
        self.messages += 1
        env = [part for k, v in request.env.items() for part in ("--env", f"{k}={v}")]
        timeout = None if request.deadline is None else request.deadline - time.monotonic()
        try:
            done = subprocess.run(["podman", "exec", "-i", "--user", "claude", "--workdir", WORK, *env, self.name, *request.guest_argv()],
                                  input=request.stdin_bytes() or b"", capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired as err:
            raise ExecutionTimeout("the message timed out", err.stdout or b"", err.stderr or b"") from err
        return ExecResult(done.returncode, done.stdout, done.stderr)


def _with_agent(player: Player, folder: Path) -> list[dict]:
    from crucible.executor_config import GuestMcpConfig
    from crucible.harness import Harness

    share = folder / "share"
    (share / "bridge.cjs").write_text(BRIDGE)
    server = {"command": "node", "args": ["/opt/scene/bridge.cjs"]}
    (share / "mcp.json").write_text(json.dumps({"mcpServers": {"theorycraft": server}}))
    said = []
    container = Container(share)
    try:
        player.ask("fixtures", container=container.name)
        harness = Harness(plugin_dirs=[str(PLUGIN_DIR)], cwd=folder, artifact_dir=folder / "crucible")
        while not (turn := player.ask("turn"))["done"]:
            result = harness.run(
                turn["prompt"], env=container, model=os.environ["CRUCIBLE_MODEL"], mcp_config=GuestMcpConfig("/opt/scene/mcp.json"),
                max_turns=None, persist_session=True, budget_usd=float(os.environ.get("SIM_SCENE_BUDGET", "3")),
                exec_timeout_s=int(os.environ.get("SIM_SCENE_TIMEOUT", "1200")))
            said.append({"prompt": turn["prompt"], "reply": result.final_text, "cost_usd": result.cost_usd})
            (folder / "messages.json").write_text(json.dumps(said, indent=2))
            if result.returncode != 0 or result.subtype != "success":
                raise RuntimeError(f"message {turn['turn']}: the agent did not finish (exit {result.returncode}, {result.subtype}, {result.error}): "
                                   f"{result.final_text}\n{result.stderr[-2000:]}")
    finally:
        container.close()
    return said


def play(scene_id: str, *, agent: bool) -> dict:
    """Plays a scene and returns the player's score. What it did stays in RUNS_DIR."""
    scene = SCENES[scene_id]
    kept = RUNS_DIR / scene_id / f"{time.strftime('%Y%m%dT%H%M%S')}-{'agent' if agent else 'script'}-{uuid.uuid4().hex[:6]}"
    # A socket's path must be short, so the run happens in /tmp and is moved when it is over.
    folder = Path(tempfile.mkdtemp(prefix="sim-scene-"))
    try:
        with _playing(scene, folder) as (player, url):
            said: list[dict] = []
            if agent:
                missing = sorted(set(scene["tools"]) - _server_tools(url))
                if missing:
                    raise AssertionError(f"no agent was started: the server has no {', '.join(missing)}, which the scene calls")
                said = _with_agent(player, folder)
            else:
                player.ask("script")
            score = player.ask("score")
        score["messages"] = said
        (folder / "score.json").write_text(json.dumps(score, indent=2))
        return score
    finally:
        shutil.rmtree(folder / "share", ignore_errors=True)
        (folder / "tokens.json").unlink(missing_ok=True)
        kept.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(folder, kept)
        print(f"kept in {kept}")


def _describe(score: dict) -> str:
    out = [f"{score['result']}: {score['distance']}"]
    out += [f"scripted call never made: {m}" for m in score["missed"]]
    out += [f"scripted call refused: {r[:400]}" for r in score["refused"]]
    out += [f"made beside the agent and refused: {r[:400]}" for r in score["othersRefused"]]
    out += [f"check {c['status']}: {c['req']}: {c['label']}" for c in score["failed"]]
    if score["wandering"]:
        out.append(f"wandered, which fails nothing: {', '.join(score['wandering'])}")
    if score["notJudged"]:
        out.append(f"not judged, as they need steps only the simulator can play: {'; '.join(score['notJudged'])}")
    if score["notReadBack"]:
        out.append(f"not read back from the ledger yet, so checks on them fail: {', '.join(score['notReadBack'])}")
    cost = sum(m["cost_usd"] or 0 for m in score["messages"])
    if score["messages"]:
        out.append(f"{len(score['messages'])} messages, ${cost:.2f}")
    return "\n".join(out)


def pytest_generate_tests(metafunc) -> None:
    if "scene_id" in metafunc.fixturenames:
        metafunc.parametrize("scene_id", list(SCENES))


def test_scene(scene_id: str) -> None:
    agent = SCENES[scene_id]["kind"] == "agent"
    assert not agent or os.environ.get("CRUCIBLE_MODEL"), "CRUCIBLE_MODEL must be set (e.g. CRUCIBLE_MODEL=claude-sonnet-5)"
    score = play(scene_id, agent=agent)
    print(_describe(score))
    assert score["pass"], _describe(score)


def main(word: str = "") -> int:
    """Makes the scripted calls of the scenes with no agent, to see what the server still lacks."""
    holds = 0
    chosen = [s for s in SCENES if word in s]
    for scene_id in chosen:
        try:
            score = play(scene_id, agent=False)
            holds += score["pass"]
            print(f"{'holds' if score['pass'] else 'FAILS'}  {scene_id}\n    " + _describe(score).replace("\n", "\n    "), flush=True)
        except Exception as err:  # one broken scene does not hide the others
            print(f"BROKE  {scene_id}\n    {err}", flush=True)
    print(f"{holds} of {len(chosen)} scripts hold on the server (no agent was run)")
    return 0 if holds == len(chosen) else 1


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
