# Attempt ownership

Stop the API and workers before upgrading a Phase 2 database. Back up the
volume and apply `target/debug/taskforge-db migrate`. Migration 0003 keeps
existing submission IDs, results and attempt counts. It imports each running
job as an expired attempt with a nil worker UUID. The original start time is
the best available historical timestamp. Prior terminal jobs have no synthetic
attempt history. Do not restart an old worker against the upgraded schema.

## State transitions

* Claim locks one eligible queued row with SKIP LOCKED, increments its count,
  creates a random token and records the worker and attempt together. A
  rollback consumes no attempt. Execution begins only after commit.
* Heartbeats lock the running row for this job, token, worker and attempt
  number. A fresh statement uses the live database clock after lock waits.
  Renewal can never extend the fixed deadline.
* A user verdict completes the job even when the answer is wrong. The worker
  writes the result, closes history and changes state in one transaction.
  The last guarded UPDATE checks expiry again. Losing the guard rolls back
  every write, including when a different table held up publication.
* An owned infrastructure error or shutdown consumes the attempt. Recovery
  scanners skip locked rows and close abandoned attempts as lease_expired.
  They cannot infer a verdict or prove that the old process has stopped.
* Attempts one and two requeue the same job with one and two seconds of delay
  respectively. The third infrastructure failure or expiry atomically
  publishes internal_judge_error. Unknown counts and measurements remain null.
  Leaving running state clears all ownership columns. Each retry still takes
  one unfinished admission slot, even during backoff.

The public submission ID remains stable. Attempt tokens, worker identifiers,
error metadata and history stay internal. Run [the worker tests](../crates/taskforge-worker/tests/worker.rs)
against disposable PostgreSQL with
`cargo test --locked -p taskforge-worker --features postgres-tests`.
