# Single native worker

Use the [verified Linux setup](setup/linux-isolate.md) and the pinned CPython
3.14.10 and Isolate 2.7 installation. Run as the ordinary judge user with a
private lock directory and idle sandbox IDs. Only Isolate needs the documented
privileges. Startup checks readiness and builds a runtime image. There is no
fallback to running submissions directly on the host.

Start [PostgreSQL](persistence.md), apply migrations and seed the problems.
From the root with DATABASE_URL set for this host, run

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
cargo run --locked -p taskforge-worker
```

The worker polls one slot. TASKFORGE_POLL_MS defaults to 500 and accepts
50–60000. An empty queue or failed claim adds up to 10% jitter. The worker
uses FOR UPDATE SKIP LOCKED in order of availability, acceptance and job
UUID. Locked rows can be skipped, so this is best effort. The transaction
increments the attempt count, sets the first start time and commits running
state before loading the problem. It releases the connection before judging.

A user verdict completes the job, including wrong answers, resource limits and
runtime errors. An infrastructure failure publishes internal_judge_error and
marks the job failed. Unknown progress and resource measurements are null.
The worker locks the running row, stores the result and updates the job in
one transaction. A late duplicate cannot replace a terminal result. Logs carry
IDs and categories. The public API excludes diagnostics and program output.

SIGINT or SIGTERM stops new claims. TASKFORGE_DRAIN_MS defaults to 5000
and accepts 1–120000. After the drain deadline the worker drops the evaluation
future to request cancellation, waits for runner shutdown and records a failure
if PostgreSQL is available. Cleanup and publication have their own budgets.
A publication failure stops the worker with a nonzero exit code. A lost commit
acknowledgement has an uncertain outcome. Check the stored job before drawing
conclusions. SIGKILL, a crash or a failed publication can leave work running
indefinitely. Startup never resets running jobs. Recovery belongs to Phase 3.

## Verification

Run the SQL checks against a disposable database. The native command starts
its own API and worker. Use a fresh seeded database with no other workers.
It submits only the repository fixtures through HTTP, exercises verdicts,
concurrent acceptance during slow work and shutdown, then audits sandbox slots.

```bash
cargo test --locked -p taskforge-worker --features postgres-tests
cargo build --workspace --locked
TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json" python3 tools/verify_worker.py
```
