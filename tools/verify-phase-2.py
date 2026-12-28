"""Exercise a new, disposable Compose project. No existing project is reused."""
import argparse
import concurrent.futures
import json
import os
import secrets
import socket
import subprocess
import tempfile
import threading
from pathlib import Path

from verify_worker import check_worker, clean, request, service, state, submit, wait_for

PROJECT = "tf-test-" + secrets.token_hex(8)
COMPOSE = ["docker", "compose", "--env-file", "/dev/null", "-f", "compose.yaml", "-p", PROJECT]
LIMIT = 3
MARKER = "private-canary-" + secrets.token_hex(16)


def compose(*args, capture=False):
    return subprocess.run([*COMPOSE, *args], check=True, text=True,
                          stdout=subprocess.PIPE if capture else None, timeout=180).stdout


def sql(query):
    return compose("exec", "-T", "db", "psql", "-U", "postgres", "-d", "taskforge",
                   "-XAt", "-v", "ON_ERROR_STOP=1", "-c", query, capture=True).strip()


def ports():
    with socket.socket() as db, socket.socket() as api, socket.socket() as second:
        for sock in (db, api, second):
            sock.bind(("127.0.0.1", 0))
        return tuple(str(s.getsockname()[1]) for s in (db, api, second))


def check_capacity(bases):
    # No worker can free a slot between observations.
    clients = 16
    barrier = threading.Barrier(clients, timeout=15)

    def post(i):
        payload = {"problem_id": "sum-two-integers-v2", "language": "python",
                   "source": f"# {MARKER}-{i}\nimport sys\nprint(sum(map(int,sys.stdin.buffer.read().split())))"}
        barrier.wait()
        code, headers, body = request(bases[i % 2], "/submissions", payload)
        assert MARKER not in json.dumps(body)
        if code == 202:
            assert headers["Location"] == body["status_url"] == "/submissions/" + body["id"]
            return body["id"]
        assert code == 503 and headers["Retry-After"] == "2"
        assert body["error"]["code"] == "capacity"
        return None

    with concurrent.futures.ThreadPoolExecutor(max_workers=clients) as executor:
        results = list(executor.map(post, range(clients)))
    accepted = [value for value in results if value]
    assert len(accepted) == len(set(accepted)) == LIMIT
    assert sql("SELECT count(*) FROM submissions") == str(LIMIT)
    assert sql("SELECT count(*) FROM jobs") == str(LIMIT)
    ids = sql("SELECT submission_id FROM jobs WHERE state='queued' AND attempt_count=0")
    assert set(ids.splitlines()) == set(accepted)
    print(f"Two APIs with worker stopped: {LIMIT} committed pairs, {clients-LIMIT} capacity rejections")
    return ["/submissions/" + value for value in accepted]


def check_restart(base, paths):
    before = [state(base, path, "queued") for path in paths]
    assert all(before)
    compose("restart", "api")
    wait_for(lambda: request(base, "/health/ready")[0] == 200)
    assert before == [state(base, path, "queued") for path in paths]
    compose("stop", "db")
    assert request(base, "/health/live")[0] == 200
    assert request(base, "/health/ready")[0] == 503
    code, _, body = request(base, "/submissions", {
        "problem_id": "sum-two-integers-v2", "language": "python", "source": MARKER,
    })
    assert code == 503 and body["error"]["code"] == "unavailable"
    # Recreate the DB container using the same project-scoped volume.
    compose("up", "-d", "--no-deps", "--force-recreate", "--wait", "db")
    wait_for(lambda: request(base, "/health/ready")[0] == 200)
    assert before == [state(base, path, "queued") for path in paths]
    assert sql("SELECT count(*) FROM submissions") == str(LIMIT)
    print("Queued IDs survived API restart and DB recreation. Outage rejected admission.")


def check_crash(base, log):
    # Hold the private test read during evaluation setup. Kill after committed
    # claim, before spawning a sandbox process. Avoid leaving orphaned boxes.
    path = submit(base, "sum_two_accepted")
    with subprocess.Popen([*COMPOSE, "exec", "-T", "db", "psql", "-XAt", "-U", "postgres",
                           "-d", "taskforge", "-v", "ON_ERROR_STOP=1"],
                          stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True) as blocker:
        blocker.stdin.write("BEGIN; SET LOCAL idle_in_transaction_session_timeout='60s'; "
                            "LOCK TABLE test_cases IN ACCESS EXCLUSIVE MODE;\n")
        blocker.stdin.flush()
        wait_for(lambda: sql("SELECT count(*) FROM pg_locks WHERE relation='test_cases'::regclass "
                             "AND mode='AccessExclusiveLock' AND granted") == "1", 10)
        with tempfile.TemporaryDirectory() as tmp:
            with service("worker", log, TMPDIR=tmp) as worker:
                wait_for(lambda: state(base, path, "running"))
                worker.kill()
                assert worker.wait(timeout=5) == -9
        blocker.stdin.write("ROLLBACK;\n")
        blocker.stdin.close()
        assert blocker.wait(timeout=10) == 0
    with service("worker", log, TASKFORGE_POLL_MS="100"):
        probe = submit(base, "sum_two_accepted")
        wait_for(lambda: state(base, probe, "completed"))
        stuck = state(base, path, "running")
        assert stuck and stuck["result"] is None
        assert sql("SELECT count(*) FROM jobs WHERE state='running' AND attempt_count=1") == "1"
    clean()
    print("SIGKILL during evaluation setup left one running job after restart, as expected")


def verify(native):
    db_port, port, second = ports()
    password = secrets.token_hex(24)
    base = "http://127.0.0.1:" + port
    other = "127.0.0.1:" + second
    os.environ.update(POSTGRES_PASSWORD=password, TASKFORGE_DB_PORT=db_port,
                      TASKFORGE_API_PORT=port, TASKFORGE_ADMISSION_LIMIT=str(LIMIT),
                      TASKFORGE_DB_MAX_CONNECTIONS="5", TASKFORGE_DB_ACQUIRE_MS="3000",
                      TASKFORGE_SOURCE_BYTES="65536", TASKFORGE_BODY_BYTES="98304",
                      TASKFORGE_RETRY_SECONDS="2", TASKFORGE_POLL_MS="100",
                      TASKFORGE_DRAIN_MS="5000", COMPOSE_IGNORE_ORPHANS="true",
                      DATABASE_URL=f"postgres://postgres:{password}@127.0.0.1:{db_port}/taskforge")
    compose("up", "-d", "--wait", "db")
    for command in ("migrate", "seed", "seed"):
        subprocess.run(["target/debug/taskforge-db", command], check=True)
    assert sql("SELECT count(*) FROM problems") == "3"
    assert sql("SELECT count(*) FROM test_cases") == "30"
    subprocess.run(["cargo", "test", "--locked", "--workspace", "--features", "postgres-tests"],
                   check=True)
    compose("up", "--build", "-d", "--wait", "api")
    with tempfile.TemporaryFile(mode="w+") as log:
        with service("api", log, TASKFORGE_BIND=other):
            wait_for(lambda: request("http://" + other, "/health/ready")[0] == 200)
            paths = check_capacity((base, "http://" + other))
        check_restart(base, paths)
        if native:
            clean()
            with service("worker", log) as worker:
                for path in paths:
                    assert wait_for(lambda: state(base, path, "completed"))["result"]["verdict"] == "accepted"
            assert worker.returncode == 0
            assert sql("SELECT count(*) FROM jobs WHERE state='completed'") == str(LIMIT)
            check_worker(base, log)
            assert sql("SELECT count(*) FROM jobs WHERE state='failed' AND infrastructure_error_code='cancelled'") == "1"
            check_crash(base, log)
        else:
            print("SKIPPED native Isolate, shutdown and crash checks. Use --native on a provisioned host.")
        log.seek(0)
        logs = log.read() + "\n" + compose("logs", "--no-log-prefix", "api", capture=True)
        for private in [password, MARKER, "intentional fixture exception", "expected_output",
                        "test_cases", "import sys", "Traceback", "postgres://"]:
            assert private not in logs
        events = [json.loads(line) for line in logs.splitlines() if line.strip()]
        assert all("duration_ms" in event and "error" in event for event in events)
        assert any(e.get("error") == "capacity" and e.get("request_id") for e in events)
        if native:
            assert any(e["event"] == "completed" and e["submission_id"] and e["job_id"] for e in events)
    print("Structured lifecycle logs and privacy checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--native", action="store_true")
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit("Run without Python optimization so assertions execute")
    if args.native and not os.environ.get("TASKFORGE_REAL_CONFIG"):
        raise SystemExit("Set TASKFORGE_REAL_CONFIG before requesting native verification")
    os.chdir(Path(__file__).resolve().parents[1])
    subprocess.run(["cargo", "build", "--locked", "--workspace"], check=True)
    try:
        verify(args.native)
    finally:
        compose("down", "--volumes", "--rmi", "local")
    print("Phase 2 verification passed")
