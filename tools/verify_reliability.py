"""Native Phase 3 checks. Called only against the verifier's disposable Compose project."""
import json
import os
import signal
import subprocess
import tempfile
import time
from pathlib import Path
from uuid import UUID

from verify_worker import clean, request, service, state, submit, wait_for


def submission(path):
    return str(UUID(path.split("/")[-1]))


def history(sql, path):
    return sql("SELECT outcome FROM job_attempts a JOIN jobs j ON j.id=a.job_id "
               f"WHERE submission_id='{submission(path)}' ORDER BY attempt_number").splitlines()


def terminal(base, path, verdict="time_limit_exceeded"):
    expected = "failed" if verdict == "internal_judge_error" else "completed"
    body = wait_for(lambda: state(base, path, expected))
    assert body["result"]["verdict"] == verdict, body
    return body


def kill(worker):
    worker.kill()
    assert worker.wait(timeout=5) == -signal.SIGKILL


def check_publication(base, log, sql, command, cancelled):
    # First drain the job left queued by the graceful shutdown scenario.
    with service("worker", log):
        terminal(base, cancelled)
    assert history(sql, cancelled) == ["shutdown", "completed"]
    path = submit(base, "sum_two_accepted")
    with subprocess.Popen([*command, "exec", "-T", "db", "psql", "-XAt", "-U", "postgres",
                           "-d", "taskforge", "-v", "ON_ERROR_STOP=1"],
                          stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True) as blocker:
        # Allow the claim's SELECT. Block the result UPDATE after Isolate exits.
        blocker.stdin.write("BEGIN; SET LOCAL idle_in_transaction_session_timeout='60s'; "
                            "LOCK TABLE submissions IN SHARE MODE;\n")
        blocker.stdin.flush()
        locks = "SELECT count(*) FROM pg_locks WHERE relation='submissions'::regclass AND "
        wait_for(lambda: sql(locks + "mode='ShareLock' AND granted") == "1", 10)
        with service("worker", log) as worker:
            wait_for(lambda: sql(locks + "mode='RowExclusiveLock' AND NOT granted") == "1", 25)
            kill(worker)
            assert state(base, path, "running")["result"] is None
        blocker.stdin.write("ROLLBACK;\n")
        blocker.stdin.close()
        assert blocker.wait(timeout=10) == 0
    with service("worker", log):
        terminal(base, path, "accepted")
    assert history(sql, path) == ["lease_expired", "completed"]
    clean()
    print("Shutdown retry and SIGKILL before publication recovered with one final verdict")


def active(box):
    # check-clean-slots.py confirms that this installation reserves UID 60000 + ID.
    for process in Path("/proc").iterdir():
        if process.name.isdecimal():
            try:
                if process.stat().st_uid == 60000 + box:
                    return True
            except (FileNotFoundError, ProcessLookupError):
                pass
    return False


def parallel(base, log, sql, a, b):
    paths = [submit(base, "sleeping") for _ in range(8)]
    with service("worker", log, **a, TASKFORGE_SLOTS="2"), \
            service("worker", log, **b, TASKFORGE_SLOTS="2"):
        def at_capacity():
            counts = sql("SELECT count(*) FROM jobs WHERE state='running' GROUP BY worker_id")
            slots = [int(x) for x in counts.splitlines()]
            assert len(slots) <= 2 and all(n <= 2 for n in slots)
            return slots == [2, 2]

        wait_for(at_capacity)
        with tempfile.TemporaryFile(mode="w+") as errors:
            with service("worker", errors, **a) as overlap:
                assert overlap.wait(timeout=10) != 0
            errors.seek(0)
            assert json.loads(errors.read())["error"] == "slot_busy"
        for path in paths:
            terminal(base, path)
    # Sweep the full history, including events between samples. End before
    # start on ties. All eight verdicts must be first-attempt user outcomes.
    ids = ",".join(f"'{submission(p)}'" for p in paths)
    peaks = sql(f"""
        WITH attempts AS (
            SELECT a.* FROM job_attempts a JOIN jobs j ON j.id=a.job_id
            WHERE j.submission_id IN ({ids})
        ), events AS (
            SELECT worker_id,started_at AS t,1 AS d FROM attempts UNION ALL
            SELECT worker_id,ended_at,-1 FROM attempts
        ), counts AS (
            SELECT sum(d) OVER (PARTITION BY worker_id ORDER BY t,d) AS local_count,
                   sum(d) OVER (ORDER BY t,d) AS total FROM events
        )
        SELECT max(local_count),max(total),(SELECT count(*) FROM attempts) FROM counts""")
    assert peaks == "2|4|8", peaks
    clean()
    print("Two workers peaked at 2 slots each, 4 total across 8 jobs. Overlap rejected.")


def crash(base, log, sql, a, b, box):
    with service("worker", log, **a) as worker:
        path = submit(base, "sleeping")
        wait_for(lambda: state(base, path, "running"))
        wait_for(lambda: active(box), 10)
        kill(worker)
        wait_for(lambda: not active(box), 2)
    job = f"submission_id='{submission(path)}'"
    expiry = sql(f"SELECT extract(epoch FROM lease_expires_at) FROM jobs WHERE {job}")
    assert state(base, path, "running")["result"] is None
    with service("worker", log, **b):
        # Fill the only available slot during recovery. The scanner must still
        # move the crashed job to the queue while this slot is occupied.
        other = submit(base, "sleeping")
        wait_for(lambda: state(base, other, "running"))
        retry = wait_for(lambda: state(base, path, "queued"))
        assert retry["result"] is None and state(base, other, "running")
        terminal(base, other)
        terminal(base, path)
    assert history(sql, path) == ["lease_expired", "completed"]
    times = sql(f"""SELECT extract(epoch FROM queued_at)-{expiry},
                   extract(epoch FROM available_at-queued_at),
                   extract(epoch FROM started_at-available_at)
            FROM job_attempts a JOIN jobs j ON j.id=a.job_id WHERE {job} AND attempt_number=2""")
    scan, backoff, wait = map(float, times.split("|"))
    assert scan >= 0 and backoff == 1 and wait >= 0
    print(f"SIGKILL during Isolate execution. Expiry to reclaim {scan+backoff+wait:.3f}s "
          f"(scan {scan:.3f}s, retry {backoff:.3f}s, slot and polling {wait:.3f}s)")
    clean()


def stale(base, log, sql, a, b, box):
    with service("worker", log, **a) as old:
        path = submit(base, "sleeping")
        wait_for(lambda: state(base, path, "running"))
        wait_for(lambda: active(box), 10)
        old.send_signal(signal.SIGSTOP)
        try:
            with service("worker", log, **b):
                result = terminal(base, path)
        finally:
            old.send_signal(signal.SIGCONT)
    assert old.returncode == 0 and state(base, path, "completed") == result
    assert history(sql, path) == ["lease_expired", "completed"]
    print("Paused owner resumed after replacement completed. Terminal result unchanged.")
    clean()
    return submission(path)


def outage(base, log, sql, compose, a, box):
    with service("worker", log, **a) as worker:
        path = submit(base, "sleeping")
        wait_for(lambda: state(base, path, "running"))
        other = submit(base, "sum_two_accepted")
        wait_for(lambda: active(box), 10)
        start = time.monotonic()
        compose("stop", "-t", "2", "db")
        wait_for(lambda: not active(box), 2)
        elapsed = time.monotonic() - start
        assert elapsed < 3 and worker.poll() is None
        assert request(base, "/health/ready")[0] == 503
        compose("up", "-d", "--wait", "db")
        wait_for(lambda: request(base, "/health/ready")[0] == 200)
        terminal(base, other, "accepted")
        terminal(base, path)
    assert history(sql, path) == ["lease_expired", "completed"]
    assert history(sql, other) == ["completed"]
    print(f"Database outage stopped local execution in {elapsed:.3f}s. Worker resumed and recovered.")
    clean()


def reliability(base, log, sql, compose):
    original = Path(os.environ["TASKFORGE_REAL_CONFIG"]).resolve()
    config = json.loads(original.read_text())
    sandbox = config["sandbox"]
    # Preserve paths relative to the original file in the temporary copies.
    for section, key in [(sandbox, "lock_directory"), (config["runtime"], "python_path"),
                         (config["runtime"], "isolate_path")]:
        if key in section:
            section[key] = str(original.parent / section[key])
    first = sandbox["box_id_start"]
    assert sandbox["box_id_end"] >= first + 3, "Phase 3 requires four idle sandbox IDs"
    with tempfile.TemporaryDirectory() as directory:
        def settings(start):
            path = Path(directory, f"worker-{start}.json")
            sandbox.update(box_id_start=start, box_id_end=start + 1)
            path.write_text(json.dumps(config))
            return {"TASKFORGE_REAL_CONFIG": str(path)}

        a, b = settings(first), settings(first + 2)
        parallel(base, log, sql, a, b)
        crash(base, log, sql, a, b, first)
        paused = stale(base, log, sql, a, b, first)
        # Expire a live lease while the worker is still connected. Leave the
        # second slot range alone, and require cancellation before the test limit.
        with service("worker", log, **a):
            path = submit(base, "sleeping")
            wait_for(lambda: state(base, path, "running"))
            wait_for(lambda: active(first), 10)
            sql("UPDATE jobs SET lease_expires_at=clock_timestamp() "
                f"WHERE submission_id='{submission(path)}' AND state='running'")
            wait_for(lambda: not active(first), 1)
            terminal(base, path)
        assert history(sql, path) == ["lease_expired", "completed"]
        print("Live lease loss cancelled the sandbox and the retry completed")
        clean()
        outage(base, log, sql, compose, a, first)
        with service("worker", log, **a, TASKFORGE_ATTEMPT_MS="1000"):
            path = submit(base, "sleeping")
            terminal(base, path, "internal_judge_error")
        # The monotonic guard starts before claim commit. A worker may still
        # own the row when it reports its deadline, or the scanner may close it.
        reasons = sql("SELECT outcome,error_code FROM job_attempts a JOIN jobs j ON j.id=a.job_id "
                      f"WHERE submission_id='{submission(path)}' ORDER BY attempt_number").splitlines()
        assert len(reasons) == 3 and set(reasons) <= {
            "lease_expired|lease_expired", "infrastructure_error|evaluation_deadline_exceeded"
        }, reasons
        clean()
        print("Hard deadline exhausted the budget at three attempts", reasons)
        return paused
