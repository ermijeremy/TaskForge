CREATE TABLE problems (
    id text PRIMARY KEY CHECK (octet_length(id) BETWEEN 1 AND 64),
    schema_version integer NOT NULL CHECK (schema_version = 1),
    title text NOT NULL CHECK (octet_length(title) BETWEEN 1 AND 16384),
    description text NOT NULL CHECK (octet_length(description) BETWEEN 1 AND 16384),
    input_format text NOT NULL CHECK (octet_length(input_format) BETWEEN 1 AND 16384),
    output_format text NOT NULL CHECK (octet_length(output_format) BETWEEN 1 AND 16384),
    examples jsonb NOT NULL CHECK (jsonb_array_length(examples) BETWEEN 1 AND 8
                                   AND octet_length(examples::text) <= 262144),
    runtime text NOT NULL CHECK (octet_length(runtime) BETWEEN 1 AND 64),
    cpu_time_ms bigint NOT NULL CHECK (cpu_time_ms > 0),
    wall_time_ms bigint NOT NULL CHECK (wall_time_ms > 0),
    memory_bytes bigint NOT NULL CHECK (memory_bytes > 0),
    output_bytes bigint NOT NULL CHECK (output_bytes > 0),
    processes integer NOT NULL CHECK (processes = 1)
);

CREATE TABLE test_cases (
    problem_id text NOT NULL REFERENCES problems,
    id text NOT NULL CHECK (octet_length(id) BETWEEN 1 AND 64),
    position integer NOT NULL CHECK (position BETWEEN 0 AND 127),
    input text NOT NULL CHECK (octet_length(input) <= 8192),
    expected_output text NOT NULL CHECK (octet_length(expected_output) <= 8192),
    PRIMARY KEY (problem_id, id),
    UNIQUE (problem_id, position)
);

CREATE TABLE submissions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    problem_id text NOT NULL REFERENCES problems,
    language text NOT NULL CHECK (language = 'python'),
    source text NOT NULL CHECK (octet_length(source) BETWEEN 1 AND 65536),
    accepted_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (id, accepted_at),

    -- Only these result columns are public. Unknown measurements stay NULL.
    verdict text CHECK (verdict IN ('accepted', 'wrong_answer', 'time_limit_exceeded',
        'memory_limit_exceeded', 'output_limit_exceeded', 'runtime_error', 'internal_judge_error')),
    passed_tests integer CHECK (passed_tests >= 0),
    total_tests integer CHECK (total_tests > 0 AND passed_tests <= total_tests),
    test_cpu_ms bigint CHECK (test_cpu_ms >= 0),
    test_wall_ms bigint CHECK (test_wall_ms >= 0),
    peak_memory_bytes bigint CHECK (peak_memory_bytes >= 0),
    evaluation_wall_ms bigint CHECK (evaluation_wall_ms >= 0),
    CHECK (CASE WHEN verdict IS NULL THEN
        num_nonnulls(passed_tests, total_tests, test_cpu_ms, test_wall_ms,
                     peak_memory_bytes, evaluation_wall_ms) = 0
    ELSE
        passed_tests IS NOT NULL AND total_tests IS NOT NULL
        AND (verdict = 'internal_judge_error' OR (verdict = 'accepted') = (passed_tests = total_tests))
    END)
);

CREATE TABLE jobs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    submission_id uuid NOT NULL UNIQUE,
    -- now() is stable across both inserts in the admission transaction.
    accepted_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (submission_id, accepted_at) REFERENCES submissions (id, accepted_at),
    state text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'running', 'completed', 'failed')),
    attempt_count integer NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    available_at timestamptz NOT NULL DEFAULT now(),
    first_started_at timestamptz,
    terminal_at timestamptz,
    infrastructure_error_code text CHECK (infrastructure_error_code ~ '^[a-z][a-z0-9_]{0,63}$'),
    -- Trusted only. Never include in public submission projections.
    diagnostic text CHECK (octet_length(diagnostic) <= 4096),
    CHECK ((state IN ('completed', 'failed')) = (terminal_at IS NOT NULL)),
    CHECK (state = 'queued' OR (first_started_at IS NOT NULL AND attempt_count > 0)),
    CHECK (state <> 'failed' OR infrastructure_error_code IS NOT NULL)
);

CREATE INDEX jobs_queued_claim ON jobs (available_at, accepted_at, id) WHERE state = 'queued';
CREATE INDEX jobs_unfinished ON jobs (state) WHERE state IN ('queued', 'running');
