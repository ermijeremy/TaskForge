use sqlx::{PgPool, Row};
use taskforge_db::{DatabaseConfig, DbError, load_problem, migrate};

#[sqlx::test(migrations = false)]
async fn fresh_and_repeat_migrations(pool: PgPool) {
    migrate(&pool).await.unwrap();
    migrate(&pool).await.unwrap();
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(versions, [1, 2, 3]);
}

#[sqlx::test(fixtures("sample"))]
async fn trusted_reader_revalidates_rows(pool: PgPool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    assert!(load_problem(&mut conn, "absent").await.unwrap().is_none());
    let problem = load_problem(&mut conn, "sample").await.unwrap().unwrap();
    let public = serde_json::to_value(problem.public()).unwrap();
    assert_eq!(public["examples"][0]["input"], "0");
    assert_eq!(public["runtime"], "python-3.14.10");
    assert_eq!(public["limits"]["memory_bytes"], 134217728);
    assert!(public.get("test_cases").is_none());
    for (i, case) in problem.test_cases().iter().enumerate() {
        assert_eq!(case.position, i);
        assert_eq!(case.id, format!("case-{i}"));
        assert_eq!(case.input, (100 + i).to_string());
        assert_eq!(case.expected_output, case.input);
    }
    for change in [
        "UPDATE test_cases SET position = 7 WHERE position = 4",
        "UPDATE problems SET runtime = 'unrecognized'",
        "UPDATE problems SET title = '   '",
        "UPDATE problems SET examples = '[{}]'",
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query(change).execute(&mut *tx).await?;
        assert!(matches!(
            load_problem(&mut tx, "sample").await,
            Err(DbError::InvalidProblem)
        ));
        tx.rollback().await?;
    }
    Ok(())
}

#[sqlx::test(fixtures("sample"))]
async fn lifecycle_constraints_and_results(pool: PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH s AS (
        INSERT INTO submissions (problem_id, language, source) VALUES ('sample','python','print(1)')
        RETURNING id)
        INSERT INTO jobs (submission_id) SELECT id FROM s",
    )
    .execute(&pool)
    .await?;
    let defaults: bool = sqlx::query_scalar(
        "SELECT state = 'queued' AND attempt_count = 0 AND available_at <= now()
         AND first_started_at IS NULL AND terminal_at IS NULL AND s.accepted_at = j.accepted_at
         AND verdict IS NULL AND source = 'print(1)' FROM jobs j JOIN submissions s ON s.id = j.submission_id"
    ).fetch_one(&pool).await?;
    assert!(defaults);

    for (statement, code) in [
        (
            "INSERT INTO test_cases VALUES ('missing','bad',0,'','')",
            "23503",
        ),
        (
            "INSERT INTO submissions (problem_id,language,source) VALUES ('missing','python','x')",
            "23503",
        ),
        (
            "INSERT INTO jobs (submission_id) VALUES (gen_random_uuid())",
            "23503",
        ),
        (
            "INSERT INTO test_cases VALUES ('sample','another',0,'','')",
            "23505",
        ),
        (
            "INSERT INTO jobs (submission_id, accepted_at) SELECT id, accepted_at FROM submissions",
            "23505",
        ),
        ("UPDATE jobs SET state = 'unknown'", "23514"),
        ("UPDATE jobs SET attempt_count = -1", "23514"),
        ("UPDATE jobs SET diagnostic = repeat('é',2049)", "23514"),
        (
            "UPDATE jobs SET infrastructure_error_code = repeat('x',65)",
            "23514",
        ),
        (
            "UPDATE submissions SET verdict='accepted',passed_tests=-1,total_tests=5",
            "23514",
        ),
        ("UPDATE submissions SET verdict='accepted'", "23514"),
        ("UPDATE submissions SET test_cpu_ms=0", "23514"),
        (
            "UPDATE submissions SET verdict='wrong_answer',passed_tests=6,total_tests=5",
            "23514",
        ),
        (
            "UPDATE submissions SET verdict='accepted',passed_tests=5,total_tests=5,test_wall_ms=-1",
            "23514",
        ),
        ("UPDATE problems SET cpu_time_ms=0", "23514"),
    ] {
        let err = sqlx::query(statement).execute(&pool).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some(code),
            "{statement}"
        );
    }
    sqlx::query(
        "UPDATE submissions SET verdict='wrong_answer',passed_tests=1,total_tests=5,
                 test_cpu_ms=0,test_wall_ms=24,peak_memory_bytes=NULL,evaluation_wall_ms=47",
    )
    .execute(&pool)
    .await?;
    let result = sqlx::query(
        "SELECT verdict, passed_tests, total_tests, test_cpu_ms,
                test_wall_ms, peak_memory_bytes, evaluation_wall_ms FROM submissions",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(result.get::<&str, _>("verdict"), "wrong_answer");
    assert_eq!(result.get::<i32, _>("passed_tests"), 1);
    assert_eq!(result.get::<i32, _>("total_tests"), 5);
    assert_eq!(result.get::<Option<i64>, _>("test_cpu_ms"), Some(0));
    assert_eq!(result.get::<i64, _>("test_wall_ms"), 24);
    assert_eq!(result.get::<Option<i64>, _>("peak_memory_bytes"), None);
    assert_eq!(result.get::<i64, _>("evaluation_wall_ms"), 47);
    Ok(())
}

#[tokio::test]
async fn bounded_pool_and_timeouts() -> sqlx::Result<()> {
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = DatabaseConfig::new(&url, 1)
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut conn = pool.acquire().await?;
    assert!(matches!(
        pool.acquire().await,
        Err(sqlx::Error::PoolTimedOut)
    ));
    let limits: (String, String) = sqlx::query_as(
        "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
    )
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(limits, ("5s".to_owned(), "2s".to_owned()));
    let error = sqlx::query("SELECT pg_sleep(10)")
        .execute(&mut *conn)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
    Ok(())
}

#[sqlx::test(fixtures("sample"))]
async fn explain_queue_queries(pool: PgPool) -> sqlx::Result<()> {
    let version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(&pool)
        .await?;
    println!("PostgreSQL {version}");
    sqlx::raw_sql("
        INSERT INTO submissions (problem_id, language, source, accepted_at)
        SELECT 'sample', 'python', 'pass', now() - i * interval '1 second'
        FROM generate_series(1, 20000) i;
        INSERT INTO jobs (submission_id, accepted_at, available_at, state, attempt_count,
                          first_started_at, terminal_at, worker_id, attempt_token, lease_expires_at, attempt_deadline)
        SELECT id, accepted_at, accepted_at,
               CASE WHEN n <= 100 THEN 'queued' WHEN n <= 200 THEN 'running' ELSE 'completed' END,
               (n > 100)::int, CASE WHEN n > 100 THEN now() END, CASE WHEN n > 200 THEN now() END,
               CASE WHEN n BETWEEN 101 AND 200 THEN gen_random_uuid() END,
               CASE WHEN n BETWEEN 101 AND 200 THEN gen_random_uuid() END,
               CASE WHEN n BETWEEN 101 AND 200 THEN now() END,
               CASE WHEN n BETWEEN 101 AND 200 THEN now() END
        FROM (SELECT id, accepted_at, row_number() OVER (ORDER BY accepted_at DESC) n FROM submissions) s;
        ANALYZE jobs;
    ").execute(&pool).await?;
    for query in [
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT id FROM jobs WHERE state = 'queued' AND available_at <= now()
         ORDER BY available_at, accepted_at, id LIMIT 1 FOR UPDATE SKIP LOCKED",
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT count(*) FROM jobs WHERE state IN ('queued','running')",
    ] {
        let plan: Vec<String> = sqlx::query_scalar(query).fetch_all(&pool).await?;
        println!("{}", plan.join("\n"));
    }
    Ok(())
}

#[tokio::test]
async fn stalled_connection_fails_with_a_sanitized_error() {
    // Accept TCP handshakes but never speak the PostgreSQL protocol.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "postgres://user:redact-me@{}/db",
        listener.local_addr().unwrap()
    );
    let config = DatabaseConfig::new(&url, 1).unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), config.connect())
        .await
        .expect("connection exceeded the acquisition budget");
    assert!(matches!(result, Err(DbError::Unavailable)));
}
