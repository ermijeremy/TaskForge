# Native workers

Use the [verified Linux setup](setup/linux-isolate.md) with CPython 3.14.10
and Isolate 2.7. Start [PostgreSQL and the API](setup/phase-2.md). Apply the
[offline upgrade](ownership.md) before using a Phase 2 database. Run as the
ordinary judge user with DATABASE_URL set. There is no direct host fallback.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
cargo run --locked -p taskforge-worker
```

For two workers, make two copies of the example configuration in the same
directory and set the inclusive sandbox ranges to 0–1 and 2–3 respectively.
Reserve the IDs exclusively for TaskForge. Keep the private lock directory
at /run/lock/taskforge and use absolute runtime paths. Run one command in
each terminal after building the workspace.

```bash
TASKFORGE_REAL_CONFIG=examples/a.local.json TASKFORGE_SLOTS=2 target/debug/taskforge-worker
TASKFORGE_REAL_CONFIG=examples/b.local.json TASKFORGE_SLOTS=2 target/debug/taskforge-worker
```

| Environment | Default | Inclusive range |
| --- | ---: | ---: |
| TASKFORGE_SLOTS | 1 | 1–32, at most the number of IDs |
| TASKFORGE_POLL_MS | 500 | 50–60000 |
| TASKFORGE_DRAIN_MS | 5000 | 1–120000 |
| TASKFORGE_LEASE_MS | 15000 | 600–120000 |
| TASKFORGE_HEARTBEAT_MS | 3000 | 100–40000, at most one third of the lease |
| TASKFORGE_ATTEMPT_MS | 60000 | 500–300000 |
| TASKFORGE_SCAN_MS | 1000 | 50–60000 |

Each process generates a UUID, checks the schema, locks **its entire range**
and verifies readiness before emitting `worker_ready`. A second worker
overlapping even one ID fails startup. Each active supervisor also holds a
per-ID lock, so restart during cleanup can require a later retry. Preflight
takes all runner locks before reconciling stale resources in that range.
Quarantined IDs require operator attention. Never delete live lock files.

## Execution and recovery

A free box ID acts as a permit before a claim. Idle polls add up to 10%
jitter. Selection prefers availability, acceptance time and job UUID, skipping
locked rows. The worker loads private cases and returns the connection before
evaluation. Allow enough pool connections for concurrent heartbeat and
maintenance traffic. Each supervisor builds its own runtime image. Include
that overhead when sizing the attempt deadline.

The worker starts a trusted subprocess per attempt with a cleared environment
plus the config path. Source and cases travel over a private pipe. Only the
Isolate runner executes the submission. The parent keeps the pipe open during
evaluation. Closing it, including on parent SIGKILL, requests cancellation.
The supervisor runs in a separate process group and waits for runner shutdown.
The parent recycles the ID only after the supervisor exits. Individual test
limits and a local monotonic deadline also bound evaluation. Cleanup can
outlast the drain and execution budgets.

While work runs, each slot renews independently. A worker scans for expiry
even with all slots occupied. [Ownership transactions](ownership.md) use the
database clock. A lost lease cancels the evaluation and discards its result.
Database uncertainty pauses claims and cancels active work. After the slots
return and schema checks pass, polling resumes. A lost commit acknowledgement
can mean the write committed. Check stored state before drawing conclusions.

SIGINT or SIGTERM stops polling and starts the drain timer. At the deadline
unfinished work is cancelled and the worker tries to record an owned shutdown.
Expired or unreachable attempts rely on later recovery. User verdicts are
terminal. Infrastructure errors and expiry consume the same three-claim
budget. Execution can overlap after failures. Only the current unexpired
attempt can publish. There is no recovery while all workers or PostgreSQL
are down.

Logs include worker, submission, job and attempt identifiers, attempt number,
duration and error category. For a recovery event, worker_id identifies the
scanner and attempt_worker_id identifies the previous owner. Tokens, private
cases, diagnostics and source stay out of the public HTTP response.

## Verification

Run the SQL checks against a disposable database. The native smoke command
starts its own API and worker. Use a fresh seeded database with idle slots.

```bash
cargo test --locked -p taskforge-worker --features postgres-tests
cargo build --workspace --locked
TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json" python3 tools/verify_worker.py
```
