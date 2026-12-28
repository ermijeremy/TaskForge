# Reproduce the one-host workloads

Use the [supported Linux host](setup/linux-isolate.md) with four idle IDs,
Docker, Python 3.14 and the pinned Rust toolchain. Run as the judge user at
the repository root. The runner reads the trusted local JSON file. All
fixture sources go through HTTP and Isolate. Each action starts a fresh
PostgreSQL 17.12 container on loopback, migrates, seeds the fixed catalog,
starts native debug binaries, checks the results, and stops its own services.
The generated database password stays out of the artifacts. Use a new output
directory for each action.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
cargo build --workspace --locked --features taskforge-worker/demo
out=$(mktemp -d)
python3 -Bu tools/bench.py pilot --output "$out/pilot"
python3 -Bu tools/bench.py matrix --warmup 2 --batch 16 --deadline 120 --output "$out/matrix"
python3 -Bu tools/bench.py examples --output "$out/examples"
python3 -Bu tools/bench.py capacity --output "$out/capacity"
python3 -Bu tools/bench.py faults --output "$out/faults"
```

* Pilot runs three jobs of each correct mix on one slot. Matrix rotates the
  starting configuration on each of three passes. It drains before each
  burst, warms up separately and uses four concurrent submitters with no
  artificial rate limit. The hard deadline is per batch. CPU adds a sum of
  squares over 1,500,000 integers before the normal correct answer on each
  of eight cases. Every run records fixture hashes.
* Examples runs one of each mixed verdict, then schedules three submissions
  per second for four seconds. New arrivals are independent of completion.
  Capacity sends 12 submissions with a limit of three and no workers for two
  seconds. Only then does a worker start. Late results count toward drain.
* Faults finds the current owner among two workers, sends SIGKILL to that
  child during execution and records replacement ownership. The next pair
  uses a temporary file to pause one first attempt between evaluation and
  publication for at most 15 seconds. Only the demo build recognizes this
  private gate. The second worker completes after expiry, then the old
  worker resumes and its guarded write must fail. The last test compares
  a normal Runtime Error with three invalid-configuration failures caused
  by changing case order in the throwaway database. Inspect history.json.
  Rebuild without the demo feature for ordinary use.

## Standalone client

For an already running local stack, the client only calls HTTP endpoints.
It does not change service capacity or start workers. Repeat --worker for
additional metrics listeners. Adjust service settings separately. Use
`python3 tools/load.py --help` for all options.

```bash
python3 -B tools/load.py --url http://127.0.0.1:8080 --worker http://127.0.0.1:9100 \
  --slots 1 --mode steady --mix short --seed 41 --concurrency 4 --duration 4 \
  --rate 3 --poll 0.25 --sample 0.5 --deadline 90 --output "$out/standalone.json.gz"
```

Burst submits the batch before polling. Steady skips missed arrival slots
and counts them as throttled. Capacity uses a fixed observation window.
Each request has a four-second socket timeout capped by remaining run time.
Submission and poll pools each have the configured concurrency limit.
Ambiguous POST responses, including unavailable responses, are never
resubmitted. Inspect ambiguous outcomes before drawing conclusions.

## Artifacts

Each gzip JSON contains config, posts, polls, terminal, snapshots and summary.
Managed runs add PostgreSQL attempt rows and check public timestamps, verdicts,
runner measurements, ID sets, slot limits and admission. The first and last
worker snapshots delimit counter deltas. Linux process observations cover
the API, client and worker parents. Sandbox CPU and wall times come from
Isolate. See [metric definitions](metrics.md). Use `gzip -dc` and
`python3 -m json.tool` to inspect the raw data.

Reconcile scheduled arrivals as sent plus throttled plus unsent. Sent requests
split into acknowledged, rejected and ambiguous. Acknowledged IDs split into
terminal observations within the window, later drain observations and
unfinished work. Failed jobs are a subset of terminals. Percentiles use
nearest rank on raw samples. p99 below 1,000 samples is exploratory.
