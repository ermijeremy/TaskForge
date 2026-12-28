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

from verify_worker import check_worker, clean, request, service, state, wait_for
from verify_reliability import check_publication, reliability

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


def verify(native, phase3):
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
                      TASKFORGE_LEASE_MS="1800", TASKFORGE_HEARTBEAT_MS="400",
                      TASKFORGE_SCAN_MS="150", TASKFORGE_SLOTS="1", TASKFORGE_ATTEMPT_MS="20000",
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
            cancelled = check_worker(base, log)
            assert sql("SELECT count(*) FROM job_attempts WHERE outcome='shutdown' AND error_code='cancelled'") == "1"
            check_publication(base, log, sql, COMPOSE, cancelled)
            if phase3:
                # Both APIs must enforce the same limit. Stop the Compose API
                # before starting the larger shared-workload scenario.
                compose("stop", "api")
                with service("api", log, TASKFORGE_BIND=other, TASKFORGE_ADMISSION_LIMIT="8"):
                    host = "http://" + other
                    wait_for(lambda: request(host, "/health/ready")[0] == 200)
                    paused = reliability(host, log, sql, compose)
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
        if phase3:
            lifecycle = {e["event"] for e in events}
            assert {"lease_renewed", "database_restored", "retry_scheduled", "expiry_requeued",
                    "worker_ready", "worker_stopped"} <= lifecycle
            assert lifecycle.intersection({"expiry_failed", "failed"})
            assert any(e["event"] == "lease_lost" and e["submission_id"] == paused
                       and e["attempt_number"] == 1 for e in events)
            for event in events:
                if event["event"] in {"claimed", "lease_renewed", "lease_lost", "expiry_requeued"}:
                    assert all(event[k] for k in ("worker_id", "job_id", "submission_id",
                                                  "attempt_token", "attempt_number"))
    print("Structured lifecycle logs and privacy checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--native", action="store_true")
    parser.add_argument("--phase-3", action="store_true", help="include native multi-worker recovery tests")
    args = parser.parse_args()
    if args.phase_3:
        args.native = True
    if not __debug__:
        raise SystemExit("Run without Python optimization so assertions execute")
    if args.native and not os.environ.get("TASKFORGE_REAL_CONFIG"):
        raise SystemExit("Set TASKFORGE_REAL_CONFIG before requesting native verification")
    os.chdir(Path(__file__).resolve().parents[1])
    subprocess.run(["cargo", "build", "--locked", "--workspace"], check=True)
    try:
        verify(args.native, args.phase_3)
    finally:
        compose("down", "--volumes", "--rmi", "local")
    print("Phase 3 verification passed" if args.phase_3 else "Phase 2 verification passed")
