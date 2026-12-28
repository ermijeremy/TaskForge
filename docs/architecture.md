# TaskForge architecture

A student submits a Python solution and polls a durable ID. The API can
accept a burst while workers are busy or offline, up to the admission limit.
The deployment demonstrated here uses one Linux host.

```mermaid
flowchart LR
    Client[HTTP client] -->|POST and GET| API[Axum API]
    API -->|admission and status| DB[(PostgreSQL)]
    A[Worker A] <-->|claim, renew, publish| DB
    B[Worker B] <-->|claim, renew, publish| DB
    A --> SA[Trusted supervisor per attempt]
    B --> SB[Trusted supervisor per attempt]
    SA --> IA[Isolate boxes 0 and 1]
    SB --> IB[Isolate boxes 2 and 3]
    Probe[Local observer] -.-> API
    Probe -.-> A
    Probe -.-> B
```

The diagram illustrates the four-slot configuration. PostgreSQL and the
API can run under Compose. Benchmarks use a containerized database with
the API, workers and client as native processes. HTTP handlers never start
the runner. Supervisors receive the source and problem through a private
pipe with no database credentials. The sandbox sees one test input at a
time. The trusted runner retains the expected answers.

## Data model

```mermaid
erDiagram
    problems ||--|{ test_cases : contains
    problems ||--o{ submissions : receives
    submissions ||--|| jobs : creates
    jobs ||--o{ job_attempts : records
    problems {
        text id PK
        jsonb examples
        text runtime
    }
    test_cases {
        text problem_id FK
        int position
        text input
        text expected_output
    }
    submissions {
        uuid id PK
        text problem_id FK
        text source
        timestamptz accepted_at
        text verdict
    }
    jobs {
        uuid id PK
        uuid submission_id FK
        text state
        int attempt_count
        uuid worker_id
        uuid attempt_token
        timestamptz lease_expires_at
        timestamptz attempt_deadline
    }
    job_attempts {
        uuid token PK
        uuid job_id FK
        int attempt_number
        uuid worker_id
        text outcome
        text error_code
    }
```

The [migrations](../crates/taskforge-db/migrations) define the full schema.
Problem revisions are immutable through the seed command. One job per
submission preserves its ID and acceptance time through retries. The job
owns the current lease. Attempt rows retain bounded measurements, unique
attempt numbers per job and at most one open attempt. The public result
lives on the submission.

## Lifecycle and transactions

```mermaid
stateDiagram-v2
    [*] --> queued: committed admission
    queued --> running: available and claimed
    running --> completed: user verdict
    running --> queued: retry with backoff
    running --> failed: third infrastructure failure or expiry
    completed --> [*]
    failed --> [*]
```

1. **Admit.** The API validates source, language and problem ID. At READ
   COMMITTED it acquires an exclusive transaction advisory lock, counts
   queued and running rows in a new statement, and inserts the submission
   and job together. Only commit permits a 202. See [admission](admission.md).
2. **Claim.** Each worker reserves one free box ID before selecting an
   eligible row with FOR UPDATE SKIP LOCKED. It increments attempt count,
   assigns a token and worker, sets database deadlines and inserts history
   in one transaction. It loads the validated problem after commit.
3. **Evaluate.** The connection returns to the pool. A fresh sandbox runs
   each case. The worker renews independently of execution. A lost lease
   cancels local work. A supervisor that sees its worker pipe close attempts
   cleanup. The worker cannot reuse its slot during cancellation or cleanup.
4. **Publish.** Lock the job for its current token, attempt and worker.
   Update the result and close history in the same transaction. The last
   job update checks the live PostgreSQL clock again after lock waits.
   A failed guard rolls everything back, even if the token still matches.
5. **Recover.** Every worker scans expired rows even when busy. A scanner
   closes abandoned attempts, clears ownership and schedules the same job
   after one or two seconds. A third failed claim publishes Internal Judge
   Error. A valid user verdict always finishes the job. See
   [ownership](ownership.md) and [worker settings](worker.md).

[Metrics](metrics.md) expose counters and sampled gauges. The
[benchmark harness](workloads.md) checks observed terminal results against
persisted attempts. A restarted process can lose its counters while the
database continues to preserve the lifecycle.
