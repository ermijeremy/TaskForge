# Phase 2 submission admission

[Issue #21](https://github.com/ermijeremy/TaskForge/issues/21) prepares a
durable way for independent API instances to share one backlog limit.
The transaction exercise is open. Calling `admit` currently returns
`AdmissionError::Pending` after transaction setup and persists nothing.

## What is ready

* `AdmissionLimit::from_env()` reads `TASKFORGE_ADMISSION_LIMIT`. It defaults to
  1,000 and accepts positive values that fit in a u32. Configure all instances
  with the same limit. This bounds queued plus running jobs. Execution slots
  independently determine how many jobs run at once.
* `Submission::new` accepts a valid problem identifier, the language `python`
  and up to 65,536 UTF-8 bytes of nonblank source. It preserves whitespace.
  PostgreSQL text cannot represent a NUL byte, so validation rejects it.
* `admit` owns the SQLx transaction and gives the operation eight seconds,
  including pool acquisition. The [shared pool](persistence.md) allows three
  seconds for acquisition. PostgreSQL 17 enforces local limits of two seconds
  per lock wait, five seconds per statement and seven seconds per transaction.
  SQLx errors map to `Unavailable` without leaking database details.

## Exercise

Implement [admit_in_transaction](../crates/taskforge-db/src/admission.rs).
It receives a transaction already using READ COMMITTED, the limit, and a
validated submission. The result is a committed submission UUID or an
`AdmissionError`. Remove the `Pending` variant when done.

* Use the same exclusive transaction-scoped advisory lock for every admission.
  Bind `ADMISSION_LOCK_KEY` to `pg_advisory_xact_lock`. PostgreSQL releases
  ownership on commit or rollback. A shared-mode lock would allow two writers
  to make the same admission decision.
* READ COMMITTED takes a snapshot per statement. A statement that waits for
  the lock can have a snapshot from before the previous holder committed.
  Count unfinished jobs in a **separate statement after acquiring the lock**.
  Compare the i64 count to `limit.get()`. Reject at or above the limit with
  `AtCapacity`. This serializes a short section of all admissions to keep the
  cap exact. Keep runner work outside it.
* Distinguish `UnknownProblem` from database failures. One option is to
  insert from a matching problem row and check the optional returned ID.
  Bind the validated source, use the fixed language and let PostgreSQL supply
  UUIDs and timestamps. The job references the returned submission ID.
* Use the same transaction throughout. Return the UUID only after successful
  commit. Errors before commit must roll back both inserts. SQLx queues a
  rollback when an open transaction drops, including on cancellation.
  Keep ownership in this future and avoid spawning detached database work.

After commit, durability depends on PostgreSQL and its storage. If the
connection fails during commit or the response is lost, the caller may be
unsure whether acceptance succeeded. Retrying can create a duplicate.
Request deduplication is deferred.

## Verification

Use the [disposable PostgreSQL setup](persistence.md#run-locally). The first
command runs all active database checks. The second runs the six exercise
tests that require the transaction implementation.

```bash
cargo test --locked -p taskforge-db --features postgres-tests
cargo test --locked -p taskforge-db --features postgres-tests --test admission -- --ignored
```

[The tests](../crates/taskforge-db/tests/admission.rs) check committed rows,
forced job-insert failure, running and terminal capacity, two competing pools,
a waiter behind an uncommitted admission, lock timeout and cancellation.
The cancellation test holds a table lock compatible with counting and
incompatible with inserting a job. Remove the six ignore attributes when
the exercise passes, then rerun the first command.
