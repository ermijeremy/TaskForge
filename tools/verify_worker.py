"""Opt-in native smoke test. Use a disposable seeded database with no running workers."""
import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import contextmanager
from pathlib import Path


def request(base, path, payload=None):
    body = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(base + path, body, {"Content-Type": "application/json"})
    try:
        response = urllib.request.urlopen(req, timeout=15)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        return response.status, response.headers, json.load(response)


def wait_for(check, seconds=45):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            value = check()
            if value:
                return value
        except urllib.error.URLError:
            pass
        time.sleep(0.05)
    raise TimeoutError("Timed out waiting for expected service state")


def submit(base, fixture):
    source = Path("fixtures/submissions", fixture + ".py").read_text()
    code, headers, body = request(base, "/submissions", {
        "language": "python", "problem_id": "sum-two-integers-v2", "source": source,
    })
    assert code == 202 and body["status_url"] == headers["Location"]
    return body["status_url"]


def state(base, path, expected):
    code, _, body = request(base, path)
    assert code == 200
    return body if body["state"] == expected else None


@contextmanager
def service(name, log, **settings):
    process = subprocess.Popen(["target/debug/taskforge-" + name],
                               env={**os.environ, **settings}, stdout=log, stderr=log)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=45)


def clean():
    subprocess.run(["python3", "tools/check-clean-slots.py", "--config",
                    os.environ["TASKFORGE_REAL_CONFIG"]], check=True)


def loopback():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return "127.0.0.1:" + str(sock.getsockname()[1])


def check_worker(base, log):
    metrics = loopback()
    cases = [
        (submit(base, "sum_two_accepted"), "accepted"),
        (submit(base, "sum_two_wrong"), "wrong_answer"),
        (submit(base, "exception"), "runtime_error"),
    ]
    assert all(state(base, path, "queued") for path, _ in cases)
    with service("worker", log, TASKFORGE_POLL_MS="75", TASKFORGE_DRAIN_MS="50",
                 TASKFORGE_DB_MAX_CONNECTIONS="1", TASKFORGE_METRICS_BIND=metrics) as worker:
        for path, verdict in cases:
            terminal = wait_for(lambda: state(base, path, "completed"))
            assert terminal["result"]["verdict"] == verdict
            assert state(base, path, "completed") == terminal
            print("Verified", verdict, terminal["id"])
        slow = submit(base, "sleeping")
        wait_for(lambda: state(base, slow, "running"))
        snapshot = request("http://" + metrics, "/metrics")[2]
        assert snapshot["active"] == snapshot["slots"] == 1
        assert snapshot["busy_slot_seconds"] > 0
        for name in ("end_to_end_ms", "evaluation_ms", "test_cpu_ms", "test_wall_ms"):
            assert snapshot["counts"][name]["count"] == 3
        assert snapshot["counts"]["first_queue_ms"]["count"] == 4
        assert "attempt_token" not in json.dumps(snapshot)
        other = submit(base, "sum_two_accepted")
        assert state(base, other, "queued") and state(base, slow, "running")
        print("Accepted and polled separate work while the first job was running")
        assert wait_for(lambda: state(base, slow, "completed"))["result"]["verdict"] == "time_limit_exceeded"
        wait_for(lambda: state(base, other, "completed"))
        cancel = submit(base, "sleeping")
        wait_for(lambda: state(base, cancel, "running"))
        time.sleep(0.2)
        worker.terminate()
        assert worker.wait(timeout=35) == 0
        retry = state(base, cancel, "queued")
        assert retry and retry["result"] is None
    clean()
    print("Native cancellation and shutdown passed")
    return cancel


def main():
    if not os.environ.get("TASKFORGE_REAL_CONFIG"):
        print("SKIPPED native worker verification, TASKFORGE_REAL_CONFIG is unset")
        return
    clean()
    bind = loopback()
    base = "http://" + bind
    with tempfile.TemporaryFile(mode="w+") as log:
        with service("api", log, TASKFORGE_BIND=bind, TASKFORGE_ADMISSION_LIMIT="10") as api:
            wait_for(lambda: request(base, "/health/ready")[0] == 200)
            assert api.poll() is None
            check_worker(base, log)
        log.seek(0)
        lines = log.read()
        for secret in ["intentional fixture exception", "import sys", "expected_output",
                       os.environ["DATABASE_URL"], "test_cases"]:
            assert secret not in lines
        assert all(json.loads(line)["event"] for line in lines.splitlines())
    print("Native HTTP, PostgreSQL, Isolate and log checks passed")


if __name__ == "__main__":
    main()
