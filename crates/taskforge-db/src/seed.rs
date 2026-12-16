//! Trusted catalog import. Each problem revision owns one transaction.
use crate::{DbError, load_problem};
use sqlx::PgPool;
use std::path::Path;
use std::time::Duration;
use taskforge_execution::{Problem, load_problems};
use tokio::time::timeout;

pub async fn seed_catalog(pool: &PgPool, directory: &Path) -> Result<(), DbError> {
    let problems = load_problems(directory).map_err(|_| DbError::InvalidFixtures)?;
    for problem in &problems {
        seed_problem(pool, problem).await?;
    }
    Ok(())
}

/// Commit a complete revision or verify the existing one without rewriting rows.
pub async fn seed_problem(pool: &PgPool, problem: &Problem) -> Result<(), DbError> {
    timeout(Duration::from_secs(15), insert_or_verify(pool, problem))
        .await
        .map_err(|_| DbError::Query)?
}

async fn insert_or_verify(pool: &PgPool, problem: &Problem) -> Result<(), DbError> {
    let public = problem.public();
    let limits = public.limits;
    let runtime = serde_json::to_value(public.runtime).map_err(|_| DbError::InvalidFixtures)?;
    let invalid = |_| DbError::InvalidFixtures;
    let mut tx = pool.begin().await.map_err(|_| DbError::Query)?;
    let inserted = sqlx::query(
        "INSERT INTO problems (id, schema_version, title, description, input_format,
            output_format, examples, runtime, cpu_time_ms, wall_time_ms, memory_bytes,
            output_bytes, processes)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&public.id)
    .bind(i32::try_from(public.schema_version).map_err(invalid)?)
    .bind(&public.title)
    .bind(&public.description)
    .bind(&public.input_format)
    .bind(&public.output_format)
    .bind(sqlx::types::Json(&public.examples))
    .bind(runtime.as_str().ok_or(DbError::InvalidFixtures)?)
    .bind(i64::try_from(limits.cpu_time_ms).map_err(invalid)?)
    .bind(i64::try_from(limits.wall_time_ms).map_err(invalid)?)
    .bind(i64::try_from(limits.memory_bytes).map_err(invalid)?)
    .bind(i64::try_from(limits.output_bytes).map_err(invalid)?)
    .bind(i32::try_from(limits.processes).map_err(invalid)?)
    .execute(&mut *tx)
    .await
    .map_err(|_| DbError::Query)?
    .rows_affected();

    if inserted == 0 {
        // A concurrent insert can win. Read its complete revision in a new snapshot.
        let stored = load_problem(&mut tx, &public.id).await?;
        if !stored.is_some_and(|p| p.public() == public && p.test_cases() == problem.test_cases()) {
            return Err(DbError::Conflict(public.id.clone()));
        }
    } else {
        for case in problem.test_cases() {
            sqlx::query(
                "INSERT INTO test_cases (problem_id, id, position, input, expected_output)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&public.id)
            .bind(&case.id)
            .bind(i32::try_from(case.position).map_err(invalid)?)
            .bind(&case.input)
            .bind(&case.expected_output)
            .execute(&mut *tx)
            .await
            .map_err(|_| DbError::Query)?;
        }
    }
    tx.commit().await.map_err(|_| DbError::Query)
}
