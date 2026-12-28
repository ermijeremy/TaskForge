-- The runner returns no progress on infrastructure failure. A known zero
-- remains distinct from a count the judge could not measure.
ALTER TABLE submissions DROP CONSTRAINT submissions_check, DROP CONSTRAINT submissions_check1,
    ADD CONSTRAINT submission_counts CHECK (total_tests > 0 AND passed_tests <= total_tests),
    ADD CONSTRAINT submission_result_shape CHECK (
        CASE
          WHEN verdict IS NULL THEN
            num_nonnulls(passed_tests, total_tests, test_cpu_ms, test_wall_ms,
                         peak_memory_bytes, evaluation_wall_ms) = 0
          WHEN verdict = 'internal_judge_error' THEN
            passed_tests IS NULL AND num_nonnulls(test_cpu_ms, test_wall_ms, peak_memory_bytes) = 0
            OR (passed_tests IS NOT NULL AND total_tests IS NOT NULL)
          ELSE
            passed_tests IS NOT NULL AND total_tests IS NOT NULL
            AND (verdict = 'accepted') = (passed_tests = total_tests)
        END
    );
