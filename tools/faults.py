"""Faults scoped to a fresh bench.py database and its own child processes."""
import json
from contextlib import ExitStack

from verify_reliability import active, kill, submission, terminal
from verify_worker import state, submit, wait_for


def event(log, name, key=None):
    for line in log.read_text().splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue  # A logging thread may still be writing the final line.
        if row["event"] == name and (key is None or row["submission_id"] == key):
            return row
    return None


def running(stack, key):
    return json.loads(stack.sql(f"""SELECT row_to_json(t) FROM (
        SELECT worker_id,attempt_count,lease_expires_at,attempt_deadline
        FROM jobs WHERE submission_id='{key}' AND state='running') t"""))


def demonstrate(stack, services, out):
    timing = dict(TASKFORGE_LEASE_MS="1800", TASKFORGE_HEARTBEAT_MS="400",
                  TASKFORGE_SCAN_MS="150")
    records = {}

    def record(name, path, **extra):
        rows = stack.history([submission(path)])
        records[name] = {"attempts": rows, **extra}
        print(name, json.dumps(records[name]), flush=True)
        return rows

    with ExitStack() as pair:
        for _ in range(2):
            stack.worker(pair, 1, **timing)
        path = submit(stack.base, "sleeping")
        key = submission(path)
        wait_for(lambda: state(stack.base, path, "running"))
        owner = running(stack, key)["worker_id"]
        index = next(i for i, (_, log) in enumerate(stack.workers)
                     if event(log, "worker_ready")["worker_id"] == owner)
        wait_for(lambda: active(stack.first+index), 5)
        kill(stack.workers[index][0])
        lease = running(stack, key)
        result = terminal(stack.base, path)
        rows = record("crash", path, lease=lease, final=result)
        assert [r["outcome"] for r in rows] == ["lease_expired", "completed"]
        assert rows[0]["worker_id"] == owner != rows[1]["worker_id"]

    stack.reset_workers()
    gate = stack.directory/"hold-publication"
    gate.touch()
    _, log = stack.worker(services, 1, **timing, TASKFORGE_DEMO_GATE=str(gate))
    path = submit(stack.base, "sum_two_accepted")
    key = submission(path)
    try:
        paused = wait_for(lambda: event(log, "publication_paused", key), 8)
        lease = running(stack, key)
        stack.worker(services, 1, **timing)
        result = terminal(stack.base, path, "accepted")
    finally:
        gate.unlink(missing_ok=True)
    rejected = wait_for(lambda: event(log, "lease_lost", key), 6)
    assert rejected["attempt_number"] == 1 and rejected["error"] == "ownership"
    assert result == state(stack.base, path, "completed")
    rows = record("stale", path, lease=lease, final=result, paused_ms=paused["duration_ms"],
                  rejection_ms=rejected["duration_ms"], rejection=rejected["error"])
    assert [r["outcome"] for r in rows] == ["lease_expired", "completed"]
    assert rows[0]["worker_id"] != rows[1]["worker_id"]

    path = submit(stack.base, "exception")
    rows = record("runtime", path, final=terminal(stack.base, path, "runtime_error"))
    assert len(rows) == 1 and rows[0]["outcome"] == "completed"

    # Break case ordering in the throwaway database only. The trusted reader
    # rejects the definition before sandbox execution.
    stack.sql("UPDATE test_cases SET position=99 WHERE problem_id='sum-two-integers-v2' AND position=0")
    path = submit(stack.base, "sum_two_accepted")
    rows = record("exhausted", path, final=terminal(stack.base, path, "internal_judge_error"))
    assert [r["error_code"] for r in rows] == ["invalid_configuration"]*3
    assert all(r["outcome"] == "infrastructure_error" and r["evaluation_wall_ms"] is None for r in rows)
    (out/"history.json").write_text(json.dumps(records, indent=2)+"\n")
