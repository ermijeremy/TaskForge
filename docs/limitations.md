# Supported use and limitations

**Operate TaskForge as a local demonstration on a trusted host.** The API has
no authentication, per-user authorization, request quotas or TLS termination.
Anyone with access can enqueue work and read a submission status by ID.
Keep ports on loopback. Treat the database, host configuration, fixtures,
worker account, supervisor and Isolate installation as trusted components.
Protect the database and logs. Stored submissions contain source code.

* The verified target is [Fedora 44 with cgroup v2](setup/linux-isolate.md),
  Isolate 2.7 and CPython 3.14.10. Isolate requires a privileged installation.
  Submitted Python is untrusted. The host kernel, sandbox and interpreter
  remain dependencies. Passing fixture tests cannot establish formal security.
  A failed readiness check stops judging. Investigate quarantined boxes before reuse.
* Workers share CPU, memory, filesystem and kernel resources. Slots limit
  concurrent local work. They provide no global quota or tenant fairness.
  Two workers on one host cannot demonstrate multi-machine scaling. The load
  generator also uses that host. See [measured limits](benchmarks.md).
* PostgreSQL is the sole durable store and coordination point. Loss of the
  volume can lose accepted work. There is no replica, failover, retention
  policy or tested disaster recovery. Stop the API and workers before schema
  upgrades. Back up any database containing work that matters.
* Recovery needs a reachable database and an available worker. Expired work
  may still be running when its replacement starts. Local deadlines, the
  supervisor and per-case limits bound ordinary failure paths. A wedged
  kernel or simultaneous host and supervisor failure can require intervention.
  A lost HTTP response after commit can lead to a second submission. Client
  request deduplication is deferred. Attempt fencing only applies within a job.
* Only three fixed Python problems and their ordered tests are supported.
  There is no contest UI, student identity system, leaderboard, authoring
  service, custom checker, language selection or interactive judging.
