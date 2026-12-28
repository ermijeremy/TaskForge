# Engineering decisions

## Use PostgreSQL as the queue

A submission and its job must survive or roll back together. Keeping both
rows in PostgreSQL makes that one transaction. A separate broker would
require an outbox or another handoff protocol and another service to operate.
SKIP LOCKED lets workers bypass a busy row. The tradeoffs are polling,
best-effort ordering and a shared database availability dependency.

## Run Isolate on the judge host

The runner needs namespaces, resource accounting, a controlled filesystem
and reliable cleanup for each test. Isolate provides these primitives on
the pinned Linux installation. Per-process timeouts alone leave other
resources exposed. Containerizing the worker would still require verifying
privileges and cgroup delegation on that host. Fresh per-case setup has
measurable cost. Never fall back to unsandboxed execution.

## Fence publication by both token and time

A worker can finish after its replacement. A unique token prevents writes
from earlier owners, but an expired token can still match before recovery.
A final conditional update uses live database time after acquiring locks.
Failure rolls back the entire result. This permits duplicate execution and
protects the single terminal result without requiring synchronized host clocks.

## Spend at most three claims per job

Retrying every failure would penalize correct infrastructure for a user's
wrong answer or timeout. Only infrastructure errors, abandonment and shutdown
consume retry opportunities. Backoff of one then two seconds gives transient
failures a chance to clear. Permanent faults become visible to the student as
Internal Judge Error and to the operator through attempt history. Three is a
development policy. It has not been statistically tuned.

## Serialize admission

Two API processes can both observe spare capacity and overfill the queue.
An exclusive transaction advisory lock serializes the count and insert. The
count runs in a new statement after acquiring the lock so it sees the previous
commit. This avoids maintaining a separate counter across crash recovery.
Every admission contends for that lock. Measure it independently before
changing this design. All replicas must use the same limit.

## Keep telemetry local

JSON snapshots allow a plain HTTP client to collect observations without
installing a monitoring stack. Bounded labels and fixed buckets limit the
process cost. A cached queue gauge can miss short peaks, and a process
restart resets counters. Persisted attempts and raw client timings supply
the evidence used in the [report](benchmarks.md).
