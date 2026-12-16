INSERT INTO problems (id, schema_version, title, description, input_format, output_format,
                      examples, runtime, cpu_time_ms, wall_time_ms, memory_bytes, output_bytes, processes)
VALUES ('sample', 1, 'Sample', 'Echo an integer', 'One number', 'One number',
        '[{"input":"0","output":"0"}]', 'python-3.14.10', 1000, 3000, 134217728, 1048576, 1);

-- Reverse insertion order to exercise the trusted reader.
INSERT INTO test_cases (problem_id, id, position, input, expected_output)
SELECT 'sample', 'case-' || i, i, (100 + i)::text, (100 + i)::text
FROM generate_series(4, 0, -1) i;
