# Phase 2.1 PostgreSQL persistence

[Issue #20](https://github.com/ermijeremy/TaskForge/issues/20) covers the first
part of [Phase 2](../phase_2.md). The shared Rust crate uses SQLx 0.9.1 with
PostgreSQL 17. See the [full deployment guide](setup/phase-2.md) for the
API and native worker. The standalone database below is for development
and uses the same default port as the Compose database.

## Run locally

Use a dedicated disposable instance. SQLx tests create databases and clean up
their test databases using the configured role. The following commands run
from the repository root with Docker, Bash, OpenSSL and the pinned Rust toolchain.
The password is generated for this shell. Keep it and DATABASE_URL out of Git
and logs. This local build uses loopback without TLS.

```bash
export POSTGRES_PASSWORD="$(openssl rand -hex 24)"
docker run --rm -d --name taskforge-db-dev -p 127.0.0.1:55432:5432 \
  -e POSTGRES_PASSWORD -e POSTGRES_DB=taskforge postgres:17.12-alpine
export DATABASE_URL="postgres://postgres:${POSTGRES_PASSWORD}@127.0.0.1:55432/taskforge"
docker exec taskforge-db-dev pg_isready -U postgres -d taskforge
```

Once PostgreSQL is accepting connections, run the migration twice to check
that a second run is harmless. SQLx embeds the files in
[the migrations directory](../crates/taskforge-db/migrations) and records
versions and checksums. Add a new numbered migration for later changes.

```bash
cargo run --locked -p taskforge-db -- migrate
cargo run --locked -p taskforge-db -- migrate
cargo test --locked -p taskforge-db --features postgres-tests --test postgres
cargo test --locked -p taskforge-db --features postgres-tests --test postgres \
  explain_queue_queries -- --nocapture
```

DATABASE_URL must use postgres:// or postgresql:// with a database name.
Omit query parameters and fragments. TASKFORGE_DB_MAX_CONNECTIONS defaults
to 5 per process and accepts 1–32. Pool acquisition including connection
establishment defaults to 3000 ms (TASKFORGE_DB_ACQUIRE_MS, 1–3000). PostgreSQL limits lock waits to 2 seconds,
statements to 5 seconds, and idle transactions to 10 seconds. Client deadlines
bound the trusted read to 6 seconds and the migration run to 30 seconds after
acquisition. The CLI reports errors by category and disables SQL statement logs.

## Storage contract

* The problems table stores public fields, examples, a runtime ID and explicit
  limits. Test cases are private and keyed by problem and case ID. The trusted
  reader fetches one snapshot ordered by position and passes it through
  `Problem::from_json`. Missing rows return `None`. Invalid stored definitions
  fail validation. Only `problem.public()` belongs in public problem responses.
* Submissions store source and nullable result columns. A null verdict requires
  all result fields to be null. Zero is a measurement. Unknown measurements
  remain null. Sum CPU and wall milliseconds over executed tests, take the
  maximum peak memory in bytes, and include setup and cleanup in evaluation wall
  milliseconds. Diagnostics are trusted job data limited to 4,096 UTF-8 bytes.
* Jobs alone carry state. Insert both rows in one transaction. PostgreSQL
  `now()` gives both rows the same transaction timestamp. A composite foreign
  key guarantees that the indexed job acceptance time matches the submission.
  Each submission can have at most one job. Admission and terminal publication
  each commit their two changes together.

## Immutable problem revisions

Run the seed command after migration. The optional argument defaults to
`fixtures/problems` when run from the repository root.

```bash
cargo run --locked -p taskforge-db -- seed
cargo run --locked -p taskforge-db -- seed fixtures/problems
cargo test --locked -p taskforge-db --features postgres-tests --test seed
```

[The importer](../crates/taskforge-db/src/seed.rs) validates all three active
fixtures with Phase 1's `load_problems` before writing any data. Each problem
and its ordered cases share one transaction with a 15 second deadline. If a
case insert fails, PostgreSQL rolls back that revision. Earlier complete
revisions remain committed.

The unique problem ID arbitrates concurrent imports. If another transaction
inserted the ID, a subsequent statement reads its committed definition.
The importer compares every public field and every ordered private case,
including whitespace. An identical revision succeeds without rewriting rows.
Changed content returns a conflict identifying the problem. Use a new ID for
a changed definition. A malformed stored definition fails validation.

The integration tests cover the three active revisions and 30 ordered cases,
unchanged row versions after a repeat import, concurrent imports, public and
private conflicts, and rollback on a forced case failure.

When finished, `docker stop taskforge-db-dev` discards this disposable database.
Run `unset DATABASE_URL POSTGRES_PASSWORD` to clear the shell variables.

## Query plan evidence

The [PostgreSQL tests](../crates/taskforge-db/tests/postgres.rs) populate
20,000 jobs, including 100 queued and 100 running, then run ANALYZE and
EXPLAIN ANALYZE without forcing planner settings. PostgreSQL 17.12 produced
the following plans for the ordered claim with locking and the unfinished count.

```text
Limit (actual rows=1 loops=1)
  ->  LockRows (actual rows=1 loops=1)
        ->  Index Scan using jobs_queued_claim on jobs (actual rows=1 loops=1)
              Index Cond: (available_at <= now())
              Filter: (state = 'queued'::text)
Aggregate (actual rows=1 loops=1)
  ->  Index Only Scan using jobs_unfinished on jobs (actual rows=200 loops=1)
        Heap Fetches: 200
```

The count still checked heap visibility for 200 entries. Table size, visibility
and statistics can change the plan. A sequential scan on a tiny table is normal.
