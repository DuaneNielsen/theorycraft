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
    env = {**os.environ, "POSTGRES_PASSWORD": password,
           "POSTGRES_INITDB_ARGS": f"--locale={LOCALE} --encoding=UTF8"}
    container = subprocess.check_output(command, env=env, text=True).strip()
    try:
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            ready = subprocess.run(["podman", "exec", "-e", "PGPASSWORD", container, "psql", "-h", "127.0.0.1",
                                    "-U", "postgres", "-Atc", "SELECT 1"], capture_output=True,
                                   env={**os.environ, "PGPASSWORD": password})
            if ready.returncode == 0 and ready.stdout.strip() == b"1":
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("PostgreSQL readiness query timed out")
        addr = subprocess.check_output(["podman", "port", container, "5432/tcp"], text=True).strip()
        hand_over(f"postgresql://postgres:{password}@{addr}/postgres", directory)
        subprocess.Popen([sys.executable, __file__, str(owner), container, str(directory)], pass_fds=(owner,),
                         start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL)
    except BaseException:
        cleanup(container, directory)
        raise
    finally:
        os.close(owner)


def cleanup(container, directory):
    shutil.rmtree(directory, ignore_errors=True)
    subprocess.run(["podman", "rm", "--force", container], check=True, capture_output=True)


if __name__ == "__main__":
    if len(sys.argv) == 1:
        postgres_setup()
    else:
        # The watcher: wait for the nextest process to exit, then remove the container.
        poll = select.poll()
        poll.register(int(sys.argv[1]), select.POLLIN)
        poll.poll()
        cleanup(sys.argv[2], sys.argv[3])
