# TaskForge HTTP API

This is a local training service without authentication. Anyone with access
can submit code and read statuses. Keep it on a trusted host.

Follow [database setup](persistence.md), including migration and seeding, then
run `cargo run --locked -p taskforge-api`. The API can accept work while the
worker is stopped. It never starts Python or Isolate.

```bash
url=http://127.0.0.1:8080
curl "$url/health/live"
curl "$url/health/ready"
curl "$url/problems"
curl "$url/problems/sum-two-integers-v2"
curl -i -H 'Content-Type: application/json' "$url/submissions" \
  -d '{"problem_id":"sum-two-integers-v2","language":"python","source":"import sys\nprint(sum(map(int,sys.stdin.buffer.read().split())))"}'
```

Liveness returns HTTP 200 while the process serves requests. Readiness requires
a working database with matching migration versions and checksums. The catalog
lists IDs, titles and descriptions. Detail adds input/output formats, examples,
runtime and per-test limits. Only the three fields shown above are accepted on POST.

HTTP 202 follows [atomic admission](admission.md). The Location header matches
the relative status URL in the response. For example, a client might receive

```json
{"id":"2195b5cb-0872-423d-b2dc-c5753cf79b04","status_url":"/submissions/2195b5cb-0872-423d-b2dc-c5753cf79b04"}
```

Poll the returned URL with GET, for example
`curl "$url/submissions/2195b5cb-0872-423d-b2dc-c5753cf79b04"`.
A queued response looks like this.

```json
{"id":"2195b5cb-0872-423d-b2dc-c5753cf79b04","problem_id":"sum-two-integers-v2","state":"queued","accepted_at":"2026-12-16T09:00:00Z","first_started_at":null,"terminal_at":null,"result":null}
```

The job supplies state and start/terminal timestamps. The result stays null
while queued or running. Completed jobs publish user verdicts. Failed jobs
publish `internal_judge_error`. Results include `verdict`, `passed_tests`,
`total_tests`, `test_cpu_ms`, `test_wall_ms`, `peak_memory_bytes` and
`evaluation_wall_ms`. Unknown measurements are null. Infrastructure failures also return null
for unknown test counts. Private tests, source,
program output and worker diagnostics stay private.

GET `/metrics` serves [aggregate process metrics and sampled queue state](metrics.md).

## Failures and settings

Errors use a stable code and message, for example
`{"error":{"code":"capacity","message":"Submission queue full"}}`.

| HTTP | Code | Meaning |
| --- | --- | --- |
| 400 | invalid_json, invalid_id | Bad structure, extra fields or malformed ID |
| 404 | not_found | Missing problem, submission or route |
| 405 | method | Unsupported method |
| 413 | too_large | Body or decoded source exceeds byte limit |
| 415 | media_type | Expected JSON |
| 422 | language, source | Unsupported language, blank source or NUL byte |
| 503 | capacity | Backlog full, Retry-After gives seconds |
| 503 | unavailable | Database, schema or operation unavailable |

The server defaults to `TASKFORGE_BIND=127.0.0.1:8080`. Set a numeric socket
address with a nonzero port. Positive `TASKFORGE_BODY_BYTES` and
`TASKFORGE_SOURCE_BYTES` default to their maxima of 98304 and 65536 respectively.
The body budget must exceed the source budget. `TASKFORGE_RETRY_SECONDS`
accepts 1 through 60 and defaults to 2. Each request has a 12 second deadline.
A lost acknowledgement may leave committed work. Blind retries can duplicate it.
The server generates an X-Request-Id and logs only route templates and structured
metadata. Run the integration suite against a disposable PostgreSQL instance with
`cargo test --locked -p taskforge-api --features postgres-tests`.
