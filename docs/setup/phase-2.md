# Run TaskForge locally

The local stack uses PostgreSQL 17.12 and an Axum API in Docker Compose.
This guide starts one native Linux worker using Isolate 2.7 and the
verified CPython 3.14.10 runtime. Docker manages the services. Isolate
provides the submission sandbox. Keep this unauthenticated deployment on a
trusted host. Anyone who can reach the API can submit code and read status.

Before upgrading a Phase 2 database, stop old workers and the API and
follow the [migration procedure](../ownership.md). New installations can
start with the steps below.

## Start the stack

Use the repository root and the [Linux host prerequisites](linux-isolate.md).
The supported build uses x86-64 Linux with glibc, Rust 1.97.1 via rustup,
Docker with Compose v2 or later, Bash, Python 3 and OpenSSL. Build the binary
on this host. The Dockerfile copies only the built API executable into a
pinned Debian image. The database tooling and worker run on the host.

On first setup, create the local environment file once. The generated hex
password is safe to embed in a PostgreSQL URL. Keep this file private and
retain it while using the same volume.

```bash
if [ ! -e .env ]; then
  (umask 077 && sed "s/^POSTGRES_PASSWORD=$/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env.example > .env)
fi
```

In each host shell load the trusted local file and construct the host URL.

```bash
set -a
source .env
set +a
export DATABASE_URL="postgres://postgres:${POSTGRES_PASSWORD}@127.0.0.1:${TASKFORGE_DB_PORT}/taskforge"
```

Start the database, prepare the schema and catalog, then start the API.

```bash
cargo build --locked --workspace
docker compose up -d --wait db
target/debug/taskforge-db migrate
target/debug/taskforge-db seed
docker compose up -d --build --wait api
curl -fsS "http://127.0.0.1:${TASKFORGE_API_PORT}/health/ready"
```

The container uses `db:5432` over the Compose network. Only loopback ports
55432 and 8080 are published by default. PostgreSQL checks TCP readiness.
The API health check requests the schema-aware readiness route. A rebuild
requires repeating both the Cargo build and Compose build. Database readiness
does not imply that a worker is available.

Follow the [API examples](../api.md) to queue work. Start the worker in a
shell with the same host environment. Use an ordinary judge account, verified
Isolate privileges and a private lock directory. Review the paths and box
range in the config on this host first.

```bash
test -e examples/judge.local.json || cp examples/judge.example.json examples/judge.local.json
target/debug/judge-local check-ready --json --config "$TASKFORGE_REAL_CONFIG"
target/debug/taskforge-worker
```

Poll the returned Location to see the verdict. Use Ctrl-C or SIGTERM to stop
the worker and wait for the worker_stopped event. Run the clean-slot audit
only when all workers have stopped. Use `docker compose down` to stop local
services while keeping the named judge-data volume. API restart, database
container recreation and another seed leave committed data in that volume.
Deleting the volume permanently destroys submissions, jobs and problems.
Changing the initial password in .env does not change an existing database
role. Avoid printing the environment or the expanded Compose configuration.

## Configuration

[The example environment](../../.env.example) lists the host and service
settings. Compose passes the admission, body, retry and pool settings through.
It binds the API to port 8080 inside the container. TASKFORGE_BIND controls
a standalone API. TASKFORGE_DB_ACQUIRE_MS accepts 1–3000 and defaults to 3000.
Database statement and lock waits are capped at five and two seconds.
See [pool and schema](../persistence.md), [API limits](../api.md),
[admission](../admission.md) and [worker settings](../worker.md) for the
remaining ranges and behavior. The worker reads sandbox paths from the JSON
selected by TASKFORGE_REAL_CONFIG. For multiple workers, assign [disjoint ranges](../worker.md).

## Reproduce the checks

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
python3 -B tools/verify-phase-2.py
```

The verifier creates a unique Compose project, uses random loopback ports
and a fresh password, runs the database and HTTP suites and removes its own
test volume on exit. It never points failures at the configured development
database. The default run explicitly skips native checks. On a provisioned
host with idle slots, run the following for full verification.

```bash
export TASKFORGE_REAL_CONFIG="$PWD/examples/judge.local.json"
bash tools/verify-phase-1.sh
python3 -B tools/verify-phase-2.py --native
```

The native run judges real fixtures and deliberately terminates a test worker.
The current verifier blocks publication after evaluation, kills the worker,
and checks that another worker recovers the job after expiry. There is no
blanket reset on startup. See the [Phase 3 verification](phase-3-verification.md)
for additional multi-worker scenarios.
