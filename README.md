# TaskForge

A Rust backend for programming practice. A student submits Python through
HTTP, gets a durable submission ID, and polls for a verdict. A burst of
submissions can queue while busy workers finish their current tests.

The interesting failure is a worker disappearing after it claims a job.
TaskForge can run that submission again. If the original worker returns,
PostgreSQL rejects its stale result. [See the transaction boundaries](docs/architecture.md)
or [reproduce the failure](docs/workloads.md).

**All four backend phases are complete.** This is a local demonstration on
one Linux host. The API is unauthenticated. Keep it on loopback and review
[the supported use and limitations](docs/limitations.md) before running it.

| Explore | What to look for |
| --- | --- |
| [Measurements](docs/benchmarks.md) · [Raw observations](artifacts/phase-4) | How much extra execution capacity helps short and CPU-heavy jobs |
| [Architecture](docs/architecture.md) · [Decisions](docs/decisions.md) | PostgreSQL admission, leases, retries, Isolate and result publication |
| [API](docs/api.md) · [Metrics](docs/metrics.md) | Public request and result fields, aggregate queue and worker observations |
| [Native worker](docs/worker.md) · [Recovery checks](docs/setup/phase-3-verification.md) | Box ownership, cancellation, graceful shutdown and restart |
| [Project plan](project.md) · [Developer reference](docs/development.md) | Phase goals, workspace layout, CLI and completed exercises |

![Measured completion rates for four worker and slot configurations](docs/results/throughput.svg)

## Run a demonstration

The supported host uses Fedora 44 x86-64, cgroup v2, Isolate 2.7, CPython
3.14.10, Rust 1.97.1 and Docker. Follow [native host setup](docs/setup/linux-isolate.md)
first. Run as the ordinary judge user from the repository root. Reserve four
or more idle sandbox IDs and confirm the runtime paths in the JSON file.
The scripts use a fresh PostgreSQL container per action and stop their own
services. No frontend or permanent database is needed.

```bash
test -e examples/judge.local.json || cp examples/judge.example.json examples/judge.local.json
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
cargo build --locked --workspace --features taskforge-worker/demo
target/debug/judge-local check-ready --json --config "$TASKFORGE_REAL_CONFIG"
out=$(mktemp -d)
python3 -Bu tools/bench.py faults --output "$out/faults"
python3 -Bu tools/bench.py capacity --output "$out/capacity"
```

The first action records crash recovery, a rejected late result, a user
exception and three infrastructure failures. The second submits 12 jobs
against a three-job cap before starting a worker. Follow [the workload guide](docs/workloads.md)
for the comparison matrix and the standalone load generator. The private
pause mechanism is compiled only with the demo feature.

## Submit a solution

For an interactive session, use [the local stack guide](docs/setup/phase-2.md)
to create a local .env, build the regular binaries, migrate and seed the
database, start the Compose API and run a native worker. The [.env template](.env.example)
covers admission, polling and worker settings. The default API port is 8080.

```bash
base=http://127.0.0.1:8080
curl -fsS "$base/problems"
path=$(curl -fsS "$base/submissions" -H 'Content-Type: application/json' \
  -d '{"problem_id":"sum-two-integers-v2","language":"python","source":"import sys\nprint(sum(map(int,sys.stdin.buffer.read().split())))"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["status_url"])')
curl -fsS "$base$path"
```

Repeat the last command to see the result. The API returns 202 only after
the submission and job commit. A queued or running submission has a null
result. A valid wrong answer or runtime error completes the job. Exhausting
three infrastructure attempts produces Internal Judge Error.

## Verify

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
python3 -B tools/test_load.py
python3 -B tools/verify-phase-2.py
python3 -B tools/report.py artifacts/phase-4 "$(mktemp -d)"
```

The portable checks use a disposable Compose project for PostgreSQL and
HTTP. On the provisioned host with idle slots, run the native suites separately.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
bash tools/verify-phase-1.sh
python3 -Bu tools/verify-phase-2.py --phase-3
```

See the verification records for [sandbox behavior](docs/setup/phase-1-verification.md),
[durability](docs/setup/phase-2-verification.md), [multi-worker recovery](docs/setup/phase-3-verification.md)
and [performance](docs/benchmarks.md).
