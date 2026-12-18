"""Start one throwaway PostgreSQL 16 server for this nextest run; remove it when the run's nextest process exits.

nextest setup script (profile `pg`, .config/nextest.toml). It starts a podman container on a random loopback port, waits
until it answers, and hands the URL to the tests through NEXTEST_ENV: EMCP_TEST_PG_FILE (a 0600 file holding the admin
URL, what emcp-testkit reads) and THEORYCRAFT_TEST_BACKEND=postgres (what tests/support/backend.rs reads). Never a
shared or live database: the container is private to the run and removed with it.

The database cluster is initialised with the C locale so text sorts by byte, as SQLite's BINARY collation does (the
ledger's ORDER BY on ids and ISO-8601 timestamps relies on it; see docs/postgres.md).
THEORYCRAFT_PG_IMAGE and THEORYCRAFT_PG_LOCALE override the image and the locale.

THEORYCRAFT_TEST_PG_URL, when set, is the admin URL of a PostgreSQL server that already runs for this run alone (a CI
service container, initialised with the C locale): the script then starts no container and only hands that URL to the
tests. Never point it at a shared or live database: the suites create and drop databases and schemas on it.
"""
import os
from pathlib import Path
import secrets
import select
import shutil
import subprocess
import sys
import tempfile
import time

IMAGE = os.environ.get("THEORYCRAFT_PG_IMAGE", "docker.io/library/postgres:16")
LOCALE = os.environ.get("THEORYCRAFT_PG_LOCALE", "C")

RUN_TIMEOUT = 120
READY_TIMEOUT = 60
EXEC_TIMEOUT = 10
PORT_TIMEOUT = 30
RM_TIMEOUT = 30

DETACHED_ENV_PREFIXES = ("TESTQ_", "PUEUE_")


def _log_timeout(label, exc):
    """Emit an immediate diagnostic line to stderr when a podman call times out."""
    cmd = exc.cmd if isinstance(exc.cmd, str) else " ".join(str(part) for part in exc.cmd)
    print(
        f"postgres-fixture: {label} timed out after {exc.timeout}s ({cmd})",
        file=sys.stderr,
        flush=True,
    )


def watcher_env(environ=None):
    """Return a copy of the environment without testq/pueue job-tracking variables.

    Stripping TESTQ_* and PUEUE_* (notably TESTQ_JOB_TAG) prevents testq's post-job
    process sweep from killing the detached cleanup watcher or container helpers while
    they tear down the PostgreSQL container after nextest exits.
    """
    source = os.environ if environ is None else environ
    return {
        key: value
        for key, value in source.items()
        if not key.startswith(DETACHED_ENV_PREFIXES)
    }


def nextest_pid():
    """The nextest runner this script belongs to (its exit ends the container)."""
    pid = os.getppid()
    while pid > 1 and "nextest" not in Path(f"/proc/{pid}/comm").read_text():
        status = Path(f"/proc/{pid}/status").read_text().splitlines()
        pid = int(next(line.split()[1] for line in status if line.startswith("PPid:")))
    if pid <= 1:
        raise RuntimeError("PostgreSQL setup must run under nextest")
    return pid


def hand_over(url, directory):
    """Write the admin URL to a 0600 file and point the tests at it through NEXTEST_ENV."""
    config = directory / "url"
    config.write_text(url)
    config.chmod(0o600)
    with open(os.environ["NEXTEST_ENV"], "a") as out:
        out.write(f"EMCP_TEST_PG_FILE={config}\n")
        out.write("THEORYCRAFT_TEST_BACKEND=postgres\n")
        out.flush()


def postgres_setup():
    external = os.environ.get("THEORYCRAFT_TEST_PG_URL")
    if external:
        hand_over(external, Path(tempfile.mkdtemp(prefix="theorycraft-nextest-pg-")))
        return
    owner = os.pidfd_open(nextest_pid())
    directory = Path(tempfile.mkdtemp(prefix="theorycraft-nextest-pg-"))
    password = secrets.token_hex(24)
    command = ["podman", "run", "--detach", "--rm", "--publish", "127.0.0.1::5432",
               "--env", "POSTGRES_PASSWORD", "--env", "POSTGRES_INITDB_ARGS",
               IMAGE, "-c", "max_connections=500"]
    detached = watcher_env()
    env = {**detached, "POSTGRES_PASSWORD": password,
           "POSTGRES_INITDB_ARGS": f"--locale={LOCALE} --encoding=UTF8"}
    container = None
    try:
        try:
            container = subprocess.check_output(
                command, env=env, text=True, timeout=RUN_TIMEOUT
            ).strip()
        except subprocess.TimeoutExpired as exc:
            _log_timeout("podman run", exc)
            raise
        deadline = time.monotonic() + READY_TIMEOUT
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                print(
                    f"postgres-fixture: PostgreSQL readiness query timed out after {READY_TIMEOUT}s "
                    f"for container {container}",
                    file=sys.stderr,
                    flush=True,
                )
                raise RuntimeError(f"PostgreSQL readiness query timed out after {READY_TIMEOUT}s")
            probe_timeout = min(EXEC_TIMEOUT, remaining)
            try:
                ready = subprocess.run(
                    ["podman", "exec", "-e", "PGPASSWORD", container, "psql", "-h", "127.0.0.1",
                     "-U", "postgres", "-Atc", "SELECT 1"],
                    capture_output=True,
                    env={**os.environ, "PGPASSWORD": password},
                    timeout=probe_timeout,
                )
            except subprocess.TimeoutExpired as exc:
                _log_timeout("podman exec readiness probe", exc)
                continue
            if ready.returncode == 0 and ready.stdout.strip() == b"1":
                break
            time.sleep(0.2)
        try:
            addr = subprocess.check_output(
                ["podman", "port", container, "5432/tcp"],
                text=True,
                timeout=PORT_TIMEOUT,
            ).strip()
        except subprocess.TimeoutExpired as exc:
            _log_timeout("podman port", exc)
            raise
        hand_over(f"postgresql://postgres:{password}@{addr}/postgres", directory)
        subprocess.Popen([sys.executable, __file__, str(owner), container, str(directory)], pass_fds=(owner,),
                         start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, env=detached)
    except BaseException:
        cleanup(container, directory)
        raise
    finally:
        os.close(owner)


def cleanup(container, directory):
    shutil.rmtree(directory, ignore_errors=True)
    if not container:
        return
    try:
        subprocess.run(
            ["podman", "rm", "--force", container],
            check=True,
            capture_output=True,
            timeout=RM_TIMEOUT,
        )
    except subprocess.TimeoutExpired as exc:
        _log_timeout(f"podman rm --force {container}", exc)
        raise


def watch_and_cleanup(owner_fd, container, directory):
    """Wait for the nextest process to exit, then remove the container."""
    poll = select.poll()
    poll.register(owner_fd, select.POLLIN)
    poll.poll()
    cleanup(container, directory)


if __name__ == "__main__":
    if len(sys.argv) == 1:
        postgres_setup()
    else:
        watch_and_cleanup(int(sys.argv[1]), sys.argv[2], sys.argv[3])
