# How much does execution capacity change judging time?

On a single Fedora workstation, going from one slot to four increased
completion throughput **3.44× for short solutions** and **3.70× for
CPU-heavy solutions**. At two total slots, splitting work between two
processes had little effect. The main benefit was less time waiting for an
available slot.

![Completed submissions per second across worker and slot configurations](results/throughput.svg)

## What was measured

The [pilot](../artifacts/phase-4/pilot) ran three short and three CPU-heavy
solutions. Median runner durations were 450 and 1,509 ms respectively. Even
assuming perfect scaling, 1,000 jobs per workload and configuration on each
of three passes would take about 3.7 hours, before warmups. I chose a smaller
comparison for this workstation. Each configuration ran two warmups and 16
measured submissions per workload, repeated three times. The starting
configuration rotated by one position on each pass. Each workload started
with a drained queue. This produced **384 measured jobs** and 48 warmups.

* **Host.** Intel Core Ultra 7 155H, 22 logical CPUs available to the client,
  15.21 GiB RAM, Fedora Linux 44 x86-64, kernel 7.3.3-200.fc44.x86_64.
  Rust 1.97.1 debug builds with the demo feature compiled and the pause gate
  disabled for comparisons. Native API, workers, supervisors and Python
  client shared the host. Docker 29.9.3 ran PostgreSQL 17.12 with fsync and
  synchronous commits on, 128 MiB shared buffers and 100 maximum connections.
  See [captured environment and image digest](../artifacts/phase-4/matrix/run.json).
* **Execution.** Isolate 2.7 and CPython 3.14.10 ran the eight ordered cases
  of [sum-two-integers-v2](../fixtures/problems/sum-two-integers-v2.json).
  Each case allowed one process, 1 s CPU, 3 s wall, 128 MiB memory and 1 MiB
  combined output. The [short fixture](../fixtures/submissions/sum_two_accepted.py)
  reads two numbers and prints their sum. The [CPU workload](../tools/load.py)
  prepends `sum(i * i for i in range(1500000))` on each test.
* **Scheduling.** Each burst used four concurrent POST clients and no rate
  cap. Seeds were 41, 42 and 43. A separate four-client pool polled every
  250 ms per ID after submission. The per-burst deadline was 120 s. The
  queue cap was 1,000, each service used a five-connection pool, and workers
  used 100 ms idle polls with jitter, 15 s leases, 3 s renewals, 1 s scans
  and 60 s attempt deadlines.
* **Observations.** The client sampled every 500 ms plus boundary snapshots.
  The API cached queue state for at least 250 ms. Peaks can be missed.
  [Worker metrics](metrics.md) integrate occupied slots over time, including
  cancellation and cleanup. Slot utilization divides summed busy slot-seconds
  by configured slot-seconds across all workers.

## Throughput and resource use

Each row pools 48 measured jobs. Acceptance uses the sum of the three send
windows ending at the final POST response. Terminal throughput uses the sum
of full burst windows through observing the last terminal result. The
different denominators matter. A short burst of acknowledgements measures
admission responsiveness and cannot establish sustained judging capacity.

| Workload | Workers × slots each | Accepted/s | Terminal/s | Slot use | Host busy | Peak queued | Peak owned |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SHORT | 1 × 1 | 150.7 | 2.08 | 96.0% | 18.5% | 15 | 1 |
| CPU | 1 × 1 | 157.1 | 0.64 | 98.4% | 18.8% | 15 | 1 |
| SHORT | 1 × 2 | 166.4 | 3.95 | 91.1% | 23.6% | 14 | 2 |
| CPU | 1 × 2 | 157.6 | 1.27 | 97.8% | 23.0% | 14 | 2 |
| SHORT | 2 × 1 | 163.2 | 3.96 | 92.6% | 24.4% | 14 | 2 |
| CPU | 2 × 1 | 165.9 | 1.27 | 97.4% | 21.5% | 14 | 2 |
| SHORT | 2 × 2 | 169.4 | 7.16 | 84.3% | 28.7% | 12 | 4 |
| CPU | 2 × 2 | 166.1 | 2.36 | 94.7% | 32.5% | 12 | 4 |

All 384 measured IDs reconciled to one completed attempt each. There were
8,001 status polls and no rejected, ambiguous, failed or unfinished
submissions in these bursts. Polling adds detection delay to client-observed
throughput. Database latencies below exclude that delay.

## Latency

![First queue wait and evaluation duration by workload and capacity](results/latency.svg)

Entries show **p50 / p95 / p99 in milliseconds**, computed by nearest rank
from all 48 individual observations per row. p99 is the maximum at this
sample size and is exploratory. The medians of individual stages do not add
up to the median overall.

| Workload | Workers × slots each | HTTP 202 | First queue | Evaluation | End-to-end |
| --- | --- | ---: | ---: | ---: | ---: |
| SHORT | 1 × 1 | 17.8 / 32.1 / 138.3 | 3,427 / 6,741 / 7,151 | 444 / 471 / 565 | 3,896 / 7,195 / 7,614 |
| CPU | 1 × 1 | 21.0 / 31.5 / 39.6 | 11,115 / 23,096 / 23,484 | 1,525 / 1,601 / 1,654 | 12,678 / 24,591 / 25,017 |
| SHORT | 1 × 2 | 19.7 / 27.4 / 33.2 | 1,489 / 3,302 / 3,350 | 446 / 473 / 501 | 1,952 / 3,746 / 3,825 |
| CPU | 1 × 2 | 20.4 / 32.9 / 36.7 | 4,807 / 10,831 / 10,941 | 1,524 / 1,604 / 1,639 | 6,332 / 12,371 / 12,499 |
| SHORT | 2 × 1 | 20.6 / 35.0 / 37.7 | 1,563 / 3,390 / 3,457 | 444 / 510 / 534 | 2,027 / 3,860 / 3,903 |
| CPU | 2 × 1 | 20.2 / 32.6 / 34.7 | 4,744 / 10,863 / 10,910 | 1,526 / 1,581 / 1,608 | 6,286 / 12,373 / 12,453 |
| SHORT | 2 × 2 | 19.9 / 26.5 / 28.8 | 646 / 1,527 / 1,534 | 450 / 494 / 505 | 1,135 / 1,981 / 1,996 |
| CPU | 2 × 2 | 19.3 / 28.6 / 35.1 | 1,766 / 4,933 / 4,982 | 1,578 / 1,706 / 1,778 | 3,420 / 6,544 / 6,643 |

Acceptance is a client round trip through a 202. Queue time runs from
database acceptance to the first claim. Evaluation covers one supervisor
invocation from launch through cleanup. End-to-end runs from acceptance to
the database terminal timestamp. The [pooled CSV](results/summary.csv)
also reports sandbox CPU and wall percentiles. The [individual run CSV](results/runs.csv)
retains sample counts, durations, polling, process observations and rates
before pooling.

## What limited throughput

The constraint in these bursts was the number of occupied runner slots.
A single slot spent 96% of the short runs and 98% of the CPU-heavy runs
occupied. Moving to four slots reduced median first queue wait from
3.43 s to 0.65 s for short submissions and from 11.11 s to 1.77 s for
CPU-heavy submissions. Median evaluation time changed much less, from
444 to 450 ms and from 1,525 to 1,578 ms respectively. Two processes with
one slot each delivered nearly the same rate as one process with two slots.
That comparison points to concurrent evaluations as the main source of
the improvement.

For the short fixture, most evaluation time fell outside the summed test
wall measurements. For the CPU workload, test execution dominated. The
four-slot short bursts spent 84% of their available slot time occupied.
Polling for arrivals, the partially filled end of each burst and waiting
to observe terminal responses can all reduce that figure. A 250 ms polling
interval is substantial relative to a roughly two-second four-slot burst.

Across the 24 measured runs, mean per-job time outside the test wall
measurements ranged from 255 to 278 ms. Host CPU busy time ranged from
16.3% to 33.1% across all logical processors, including unrelated activity.
The lowest sampled available memory was 4.06 GiB. The client averaged
0.11–0.18 logical cores per run and the API 0.08–0.14. Peak sampled resident
memory reached 32.2 MiB for the client, 10.1 MiB for the API and 9.8 MiB
for a worker parent. Process counters exclude supervisor children.
These observations give little indication of host-wide CPU or memory
exhaustion. The client still bounds how quickly requests can arrive with
four senders, so the acceptance rates are specific to this driver.

No code optimization was applied. Adding slots addressed the observed queue
pressure. The residual outside measured test wall time combines runtime
preparation, sandbox setup, supervision, I/O and cleanup. These observations
do not isolate one of those operations well enough to justify reusing
sandboxes or changing the ownership protocol. Four slots are the largest
configuration tested. The host saturation point remains unknown.

## Separate workload and failure checks

* [Mixed outcomes](../artifacts/phase-4/examples) produced one Accepted,
  one Wrong Answer, one Runtime Error, one Time Limit Exceeded, one
  Memory Limit Exceeded and one Output Limit Exceeded. All six completed
  on the first claim.
* [Steady arrivals](../artifacts/phase-4/examples) achieved the scheduled
  3 requests/s for 4 s. All 12 were accepted with no skipped arrivals.
  Eight finished inside the window, or 2 jobs/s. Four finished during
  drain. The highest sampled queue contained three jobs.
* [Overload](../artifacts/phase-4/capacity) sent 12 submissions to a
  three-job queue with workers stopped. Three were accepted, nine returned
  HTTP 503 capacity and the sampled backlog peaked at three. No job
  completed within the two-second window. All three completed during
  drain when one worker started. No request remained ambiguous.

The [persisted failure history](../artifacts/phase-4/faults/history.json)
shows different worker IDs across the two attempts after a crash. The
replacement claimed the job 1.200 s after the recorded lease expired and
published a time-limit verdict for the sleeping fixture. In the stale-write
case a private gate held the original successful evaluation until its
replacement published. The original worker then lost the publication guard
and the accepted result remained unchanged. Recovery times are specific to
the shortened 1.8 s lease, 400 ms heartbeat and 150 ms scan.

A real Python exception completed after one claim with Runtime Error.
Breaking case order in a disposable database produced three infrastructure
errors and a terminal Internal Judge Error. An expired attempt has unknown
execution duration. Its observed lifetime is excluded from runner timings.

## Reproduce and inspect

Follow the [native setup](setup/linux-isolate.md). Use the repository root
and four idle sandbox IDs. The benchmark harness creates and seeds a fresh
database per action. It records the Git revision in each run.json. The
[raw directory](../artifacts/phase-4) contains gzip JSON per batch, including
source hashes, request and poll timings, terminal results, sampled counters,
host observations and attempt history. No database password is needed.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
cargo build --locked --workspace --features taskforge-worker/demo
out=$(mktemp -d)
python3 -Bu tools/bench.py pilot --output "$out/pilot"
python3 -Bu tools/bench.py matrix --batch 16 --warmup 2 --deadline 120 --output "$out/matrix"
python3 -Bu tools/bench.py examples --output "$out/examples"
python3 -Bu tools/bench.py capacity --output "$out/capacity"
python3 -Bu tools/bench.py faults --output "$out/faults"
python3 -B tools/report.py "$out" "$out/results"
```

To audit the checked-in observations without running submissions, use
`python3 -B tools/report.py artifacts/phase-4 "$(mktemp -d)"`.
CI regenerates the figures and compares them with the committed files.
See the [workload guide](workloads.md) for standalone client commands
and [limitations](limitations.md) for deployment boundaries.
