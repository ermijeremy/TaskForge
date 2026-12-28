# Phase 2 verification matrix

Use the [deployment and verification commands](phase-2.md) to reproduce the
checks. The database tests require a disposable PostgreSQL instance. The
native suite requires the provisioned Linux judge and idle slots.

These results describe the original single-worker release. The current
[Phase 3 suite](phase-3-verification.md) now verifies recovery after a kill.

## Recorded checks

On 2026-12-28 the workspace passed formatting, Clippy with warnings denied
and 158 active tests with PostgreSQL 17.12. The default run skipped nine
native tests. A separate [Phase 1 run](../../tools/verify-phase-1.sh) passed
all nine native checks and the clean-slot audit with CPython 3.14.10 and
Isolate 2.7. The 133 normal tests from that run overlap the 158 above.

| Exit check | Evidence |
| --- | --- |
| Reproduce the schema and three active revisions | [Migration and constraint tests](../../crates/taskforge-db/tests/postgres.rs), [seed tests](../../crates/taskforge-db/tests/seed.rs). Two seed runs produced three problems and 30 cases. Concurrent imports preserved the revision. Conflicts and a late insert failure left existing data intact. |
| Document all routes and errors | [API contract](../api.md) and [HTTP integration tests](../../crates/taskforge-api/tests/http.rs) cover all six routes, status projection, error codes, byte limits, invalid fields, unknown IDs and readiness failures. |
| Commit submission and job before 202 | [Admission tests](../../crates/taskforge-db/tests/admission.rs) and the HTTP suite read stored pairs. A rejected job insert rolled back the submission. Cancellation before insertion left no partial rows. |
| Judge independently | [Native HTTP checks](../../tools/verify_worker.py) ran the API and one worker as separate processes. Correct, wrong, crashing and sleeping fixtures produced accepted, wrong_answer, runtime_error and time_limit_exceeded. Terminal polls were stable. A separate submission was accepted and polled while slow work was still running. |
| Publish terminal state and result together | [Worker tests](../../crates/taskforge-worker/tests/worker.rs) forced the job update to fail after writing a result. The result stayed null and the job stayed running. Duplicate finalization failed. Infrastructure failure published internal_judge_error with unknown progress. |
| Bound input, unfinished jobs and diagnostics | HTTP tests exercised the exact 96 KiB body and 64 KiB UTF-8 source boundaries. Database tests checked the 4096-byte diagnostic limit. [Phase 1](phase-1-verification.md) covers combined output and native sandbox limits. |
| Verify concurrency, validation, rollback and persistence | [Compose harness](../../tools/verify-phase-2.py) synchronized 16 submissions across two API processes with the worker stopped. Three committed at limit three. The other 13 got 503 and Retry-After. All three IDs survived API restart and PostgreSQL container recreation on the original volume. During the outage readiness and admission returned 503 while liveness stayed available. |
| Reproduce the supported-host flow | The [native Compose run](../../tools/verify-phase-2.py) checked persisted rows, public responses, structured logs, graceful cancellation and clean slots. The [CI workflow](../../.github/workflows/checks.yml) runs the portable suite and reports the native skip. |
| State the crash limitation | In Phase 2, SIGKILL during evaluation setup left a running job behind. Restart processed new jobs without reassigning it. [Phase 3](phase-3-verification.md) added automatic recovery. |

The checks establish behavior for this setup. They do not establish a throughput
or latency target, recovery from volume loss, or exactly-once HTTP submission.
