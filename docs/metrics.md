# JSON metrics

Use GET `/metrics` on the API listener and on each worker's loopback listener.
The worker port defaults to 9100 plus the first configured sandbox ID.
Override it per process with `TASKFORGE_METRICS_BIND=127.0.0.1:9201`.
Non-loopback addresses and port zero fail startup. For workers whose ranges
start at zero and two, respectively, the default commands are

```sh
curl -fsS http://127.0.0.1:8080/metrics
curl -fsS http://127.0.0.1:9100/metrics
curl -fsS http://127.0.0.1:9102/metrics
```

Counters and histograms reset on process restart. Take deltas within one
process lifetime. Histograms have count, sum_ms and cumulative bucket counts
at the inclusive le_ms boundaries. Count includes observations past 60 s.
Compute percentiles from individual benchmark observations.

## API

* submissions.accepted_ms measures server processing through a 202 response.
  Its count is the number of acknowledgements. Measure client latency separately
  from request start through receipt. The remaining submission counters split
  rejected POSTs into capacity, size, validation and unavailable. An unavailable
  response can coincide with a lost commit acknowledgement.
* queue is a shared database gauge. Read one API replica for these values.
  queued includes delayed retries. owned and expired partition running jobs
  by lease validity. A scrape samples only unfinished rows, at most once per
  250 ms per process. Concurrent scrapes share a refresh. A failed or timed-out
  query yields null until the next refresh. sample_age_ms measures cache age.

## Worker

* active counts occupied permits from successful claim through cleanup and
  publication. Divide the change in busy_slot_seconds by slots times the
  change in uptime_seconds. Combine workers by summing both numerators and
  denominators. This time integral measures permit occupancy independently
  of CPU usage.
* counts includes claims, retries (claims beyond the first), expired attempts
  observed by this scanner, committed infrastructure_errors, exhausted jobs
  and completed evaluations. Only a successful publication or recovery adds
  a terminal event. Process death can cause undercounting. Reconcile against
  jobs and job_attempts for the run.
* first_queue_ms and end_to_end_ms use PostgreSQL timestamps at the first
  claim and terminal transition. evaluation_ms measures a supervisor invocation
  including setup and cleanup. It excludes the claim and problem read. A live
  worker can measure a cancelled invocation. An expiry scanner never fabricates
  runner duration from a lease. test_cpu_ms and test_wall_ms aggregate the
  sandbox's executed tests per returned verdict, omitting unknown values.

The payloads contain no submission identifiers, attempt tokens, diagnostics,
problem contents or source. Access is intended for the local judge host.
