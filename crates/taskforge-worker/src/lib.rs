//! Single-slot database operations. No transaction survives a runner call.
use sqlx::PgPool;
use std::time::Duration;
use taskforge_db::{DbError, load_problem};
use taskforge_execution::{EvaluationOutcome, InfrastructureError, InfrastructureReason, Problem};
use tokio::time::timeout;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub struct Claim {
    pub job_id: Uuid,
    pub submission_id: Uuid,
    problem_id: String,
    source: String,
}

const DB_WAIT: Duration = Duration::from_secs(10);

/// The UPDATE and eligibility check share the row lock through commit.
pub async fn claim(pool: &PgPool) -> Result<Option<Claim>, DbError> {
    timeout(DB_WAIT, async {
        let mut tx = pool.begin().await?;
        let job = sqlx::query_as::<_, Claim>(
            "WITH candidate AS (
                SELECT id FROM jobs WHERE state='queued' AND available_at <= now()
                ORDER BY available_at, accepted_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE jobs j SET state='running', attempt_count=attempt_count+1,
                first_started_at=COALESCE(first_started_at,clock_timestamp())
             FROM candidate c, submissions s
             WHERE j.id=c.id AND s.id=j.submission_id
             RETURNING j.id AS job_id,j.submission_id,s.problem_id,s.source",
        )
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(job)
    })
    .await
    .map_err(|_| DbError::Unavailable)?
    .map_err(|_| DbError::Query)
}

pub fn infrastructure(reason: InfrastructureReason) -> InfrastructureError {
    InfrastructureError::new(reason, "Worker could not complete the evaluation")
}

impl Claim {
    /// Scope the pooled connection to the read, even for a one-connection pool.
    pub async fn problem(&self, pool: &PgPool) -> Result<Problem, InfrastructureError> {
        let failed = || infrastructure(InfrastructureReason::InternalFailure);
        let mut conn = pool.acquire().await.map_err(|_| failed())?;
        load_problem(&mut conn, &self.problem_id)
            .await
            .map_err(|_| failed())?
            .ok_or_else(failed)
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Commit both writes or neither. Holding the running row lock serializes
    /// competing finalizers and a late publish cannot overwrite a result.
    pub async fn publish(
        &self,
        pool: &PgPool,
        outcome: &EvaluationOutcome,
        total: Option<i32>,
        elapsed: Duration,
    ) -> Result<(), DbError> {
        timeout(DB_WAIT, self.write_result(pool, outcome, total, elapsed))
            .await
            .map_err(|_| DbError::Unavailable)?
    }

    async fn write_result(
        &self,
        pool: &PgPool,
        outcome: &EvaluationOutcome,
        total: Option<i32>,
        elapsed: Duration,
    ) -> Result<(), DbError> {
        let query_error = |_: sqlx::Error| DbError::Query;
        let mut tx = pool.begin().await.map_err(query_error)?;
        let locked = sqlx::query(
            "SELECT id FROM jobs WHERE id=$1 AND submission_id=$2 AND state='running' FOR UPDATE",
        )
        .bind(self.job_id)
        .bind(self.submission_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_error)?;
        if locked.is_none() {
            return Err(DbError::Query);
        }
        let (verdict, passed, tests, usage, state, error, diagnostic) = match outcome {
            Ok(result) => {
                let f = result.fields();
                let count = i32::try_from(f.total_tests).map_err(|_| DbError::Query)?;
                if Some(count) != total {
                    return Err(DbError::InvalidProblem);
                }
                (
                    serde_json::json!(f.verdict),
                    Some(f.passed_tests as i32),
                    Some(count),
                    f.resources,
                    "completed",
                    None,
                    f.diagnostic.as_str(),
                )
            }
            Err(failure) => (
                serde_json::json!("internal_judge_error"),
                None,
                total,
                Default::default(),
                "failed",
                Some(serde_json::json!(failure.reason_code())),
                failure.diagnostic().as_str(),
            ),
        };
        let measured =
            |n: Option<u64>| n.map(i64::try_from).transpose().map_err(|_| DbError::Query);
        let written = sqlx::query(
            "UPDATE submissions SET verdict=$2, passed_tests=$3,total_tests=$4,test_cpu_ms=$5,
             test_wall_ms=$6,peak_memory_bytes=$7,evaluation_wall_ms=$8
             WHERE id=$1 AND verdict IS NULL",
        )
        .bind(self.submission_id)
        .bind(verdict.as_str())
        .bind(passed)
        .bind(tests)
        .bind(measured(usage.cpu_time_ms)?)
        .bind(measured(usage.wall_time_ms)?)
        .bind(measured(usage.peak_memory_bytes)?)
        .bind(i64::try_from(elapsed.as_millis()).map_err(|_| DbError::Query)?)
        .execute(&mut *tx)
        .await
        .map_err(query_error)?;
        if written.rows_affected() != 1 {
            return Err(DbError::Query);
        }
        let transitioned=sqlx::query(
            "UPDATE jobs SET state=$2,terminal_at=clock_timestamp(),infrastructure_error_code=$3,diagnostic=$4
             WHERE id=$1 AND state='running'")
            .bind(self.job_id).bind(state).bind(error.as_ref().and_then(|v|v.as_str())).bind(diagnostic)
            .execute(&mut *tx).await.map_err(query_error)?;
        if transitioned.rows_affected() != 1 {
            return Err(DbError::Query);
        }
        tx.commit().await.map_err(query_error)
    }
}
