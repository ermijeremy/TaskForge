# Phase 3 reliability verification

The local backend MVP runs on the [provisioned Linux judge](linux-isolate.md).
Read [the upgrade procedure](../ownership.md) before migrating an existing
database. The verification command uses a new Compose project with its own
volume, password and loopback ports. It stops and restarts that database
and sends signals only to workers it starts. Reserve the full configured
range for the run, with at least four idle Isolate IDs. Run from the
repository root as the ordinary judge user.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
bash tools/verify-phase-1.sh
python3 -Bu tools/verify-phase-2.py --phase-3
```

The second command extends the [Compose harness](../../tools/verify-phase-2.py)
with [multi-worker scenarios](../../tools/verify_reliability.py). Without
flags the harness runs the portable database and HTTP tests used by CI.
The native checks require Isolate, cgroup v2 and the documented UID mapping.
A green hosted build alone provides no evidence about sandbox cleanup.

## Evidence from the supported host

On 2026-12-28, 164 active tests passed with PostgreSQL 17.12. The separate
Phase 1 run passed nine native checks with Isolate 2.7 and CPython 3.14.10. The [worker SQL tests](../../crates/taskforge-worker/tests/worker.rs)
use independent databases. The process tests exercise the same binaries
operators run, with shorter timings set through the environment. No public
API exposes test controls.

| Scenario | Evidence |
| --- | --- |
| Competing claims | Two concurrent claims on a single job returned one attempt. A locked candidate did not prevent another claim. |
| Parallel capacity | Eight sleeping submissions completed in eight attempts. A sweep of recorded start and end times found two active slots per worker and four overall. An overlapping worker failed startup with slot_busy. |
| SIGKILL during execution | The harness observed the reserved UID running before killing the parent and its disappearance before the test wall limit. The replacement scanned while its only slot ran other work, requeued the expired job with a null result and completed both jobs. |
| SIGKILL before publication | A PostgreSQL share lock blocked the final submission update after evaluation. Killing that worker left a null result. Another worker published the only verdict after expiry and backoff. |
| Stale worker | SIGSTOP suspended the first worker during a real evaluation. After another finished, SIGCONT let the old owner observe ownership loss. Its attempt stayed expired and the complete HTTP result stayed unchanged. |
| Expiry and renewal | A late publish before reassignment failed. Concurrent scanners and a late heartbeat produced one recovery. Renewals respected the hard deadline. A transaction forced to wait for a lock rechecked expiry and left the result untouched. Forcing expiry during native execution cancelled the sandbox. |
| Retry budget | Repeated launch failures, three expired claims and a sleeping fixture with a one-second attempt deadline all ended in Internal Judge Error after three attempts. A worker can report its deadline before ownership expires. Otherwise the scanner records expiry. |
| User verdicts | All six verdict types completed on the first attempt in SQL tests. HTTP exercises accepted, wrong answer, runtime error and time limit through real Isolate. |
| Database interruption | The active submission stopped while PostgreSQL was down. The same worker resumed, completed waiting work and reclaimed the abandoned job. |
| Shutdown and cleanup | After the drain deadline, SIGTERM produced a shutdown record and a queued retry. Audits found no residual boxes, cgroups, quarantine markers or reserved-UID processes. [Readiness tests](../../crates/taskforge-execution/tests/readiness.rs) check busy, quarantined and out-of-range IDs. |
| Admission and durability | Two concurrent admissions at capacity one were rejected during retry backoff. The [Phase 2 tests](phase-2-verification.md) still check atomic writes, rollback, API restarts, database recreation, privacy and 16 concurrent admissions across two APIs. |

## Interpreting the timings

The harness uses a 1.8-second lease, 400 ms heartbeat, 150 ms maintenance
interval, 100 ms idle poll with jitter and a 20-second hard limit except in
the deadline scenario. [Normal defaults](../worker.md) are longer. The
recovery measurement starts at the last stored lease expiry after the kill
and ends at the second attempt's database start time. It excludes time
between process death and expiry and the duration of the replacement run.

In the recorded run, the second worker reclaimed the killed worker's job
**2.121 seconds after expiry**. The scanner took 0.099 s to requeue it,
the retry delay was 1.000 s and waiting for the busy slot and polling took
1.022 s. During the outage test the reserved process disappeared within
0.631 s of requesting database shutdown. In the one-second deadline test,
the first attempt recorded evaluation_deadline_exceeded. The next two
expired before the worker could publish. The third claim ended the job.

Observed timings depend on scheduling, available slots and database load.
No recovery bound applies while all workers or PostgreSQL are unavailable.
An expired execution can overlap its replacement. Ownership checks protect
the final result. They cannot prevent duplicate execution or a duplicate
submission if a client retries after losing an HTTP response. The checks
cover a single host and database. They provide no failover or throughput
guarantee. Keep the unauthenticated API on a trusted local network.
