-- Offline upgrade. Stop old API and workers before applying this migration.
ALTER TABLE jobs
    ADD COLUMN worker_id uuid,
    ADD COLUMN attempt_token uuid UNIQUE,
    ADD COLUMN lease_expires_at timestamptz,
    ADD COLUMN attempt_deadline timestamptz,
    ADD COLUMN queued_at timestamptz;
UPDATE jobs SET queued_at = accepted_at;
ALTER TABLE jobs ALTER COLUMN queued_at SET NOT NULL,
                 ALTER COLUMN queued_at SET DEFAULT now();

CREATE TABLE job_attempts (
    token uuid PRIMARY KEY,
    job_id uuid NOT NULL REFERENCES jobs,
    attempt_number integer NOT NULL CHECK (attempt_number BETWEEN 1 AND 3),
    worker_id uuid NOT NULL,
    started_at timestamptz NOT NULL,
    ended_at timestamptz,
    outcome text CHECK (outcome IN ('completed','infrastructure_error','lease_expired','shutdown')),
    error_code text CHECK (error_code ~ '^[a-z][a-z0-9_]{0,63}$'),
    test_cpu_ms bigint CHECK (test_cpu_ms >= 0),
    test_wall_ms bigint CHECK (test_wall_ms >= 0),
    peak_memory_bytes bigint CHECK (peak_memory_bytes >= 0),
    evaluation_wall_ms bigint CHECK (evaluation_wall_ms >= 0),
    UNIQUE (job_id, attempt_number),
    CHECK ((ended_at IS NULL) = (outcome IS NULL))
);
CREATE UNIQUE INDEX one_open_attempt ON job_attempts(job_id) WHERE ended_at IS NULL;

-- The nil worker denotes imported Phase 2 work. No old process can renew it.
UPDATE jobs SET worker_id = '00000000-0000-0000-0000-000000000000',
    attempt_token = gen_random_uuid(), lease_expires_at = now() - interval '1 second',
    attempt_deadline = now() WHERE state = 'running';
INSERT INTO job_attempts (token,job_id,attempt_number,worker_id,started_at)
SELECT attempt_token,id,attempt_count,worker_id,first_started_at FROM jobs WHERE state='running';

ALTER TABLE jobs
    ADD CONSTRAINT claim_budget CHECK (attempt_count <= 3 AND (state <> 'queued' OR attempt_count < 3)),
    ADD CONSTRAINT running_ownership CHECK (
        CASE WHEN state = 'running' THEN
            num_nonnulls(worker_id,attempt_token,lease_expires_at,attempt_deadline) = 4
            AND lease_expires_at <= attempt_deadline
        ELSE num_nonnulls(worker_id,attempt_token,lease_expires_at,attempt_deadline) = 0 END
    );
CREATE INDEX jobs_expired ON jobs(lease_expires_at,id) WHERE state='running';
