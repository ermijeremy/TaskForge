//! Short ownership transactions. No connection is held during evaluation.
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use taskforge_db::{DbError, load_problem};
use taskforge_execution::{
    EvaluationOutcome, InfrastructureError, InfrastructureReason, Problem, ResourceUsage,
};
use tokio::time::timeout;
use uuid::Uuid;

const DB_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub struct Policy {
    pub worker_id: Uuid,
    pub lease: Duration,
    pub deadline: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            worker_id: Uuid::new_v4(),
            lease: Duration::from_secs(15),
            deadline: Duration::from_secs(60),
        }
    }
}

#[derive(sqlx::FromRow, Clone, Copy, Debug)]
pub struct Attempt {
    pub job_id: Uuid,
    pub submission_id: Uuid,
    pub token: Uuid,
    pub worker_id: Uuid,
    pub number: i32,
}

#[derive(sqlx::FromRow)]
pub struct Claim {
    #[sqlx(flatten)]
    pub attempt: Attempt,
    pub first_queue_ms: f64,
    problem_id: String,
    source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Completed,
    Requeued,
    Failed,
}

fn query_error(_: sqlx::Error) -> DbError {
    DbError::Query
}

impl Policy {
    pub async fn claim(&self, pool: &PgPool) -> Result<Option<Claim>, DbError> {
        timeout(DB_WAIT,async {
            let mut tx=pool.begin().await.map_err(query_error)?;
            let job=sqlx::query_as::<_,Claim>(
                "WITH candidate AS MATERIALIZED (
                    SELECT id FROM jobs WHERE state='queued' AND attempt_count<3 AND available_at<=now()
                    ORDER BY available_at,accepted_at,id LIMIT 1 FOR UPDATE SKIP LOCKED
                 ), chosen AS MATERIALIZED (
                    SELECT id,clock_timestamp() AS t FROM candidate
                 ), claimed AS (
                    UPDATE jobs j SET state='running',attempt_count=attempt_count+1,
                        worker_id=$1,attempt_token=gen_random_uuid(),
                        first_started_at=coalesce(first_started_at,c.t),
                        lease_expires_at=c.t+least($2::bigint,$3::bigint)*interval '1 millisecond',
                        attempt_deadline=c.t+$3*interval '1 millisecond'
                    FROM chosen c WHERE j.id=c.id
                    RETURNING j.id,j.submission_id,j.worker_id,j.attempt_token,j.attempt_count,j.accepted_at,j.first_started_at,c.t
                 ), history AS (
                    INSERT INTO job_attempts(job_id,worker_id,token,attempt_number,started_at)
                    SELECT id,worker_id,attempt_token,attempt_count,t FROM claimed RETURNING token
                 )
                 SELECT c.id AS job_id,c.submission_id,c.worker_id,h.token,c.attempt_count AS number,
                        (extract(epoch FROM c.first_started_at-c.accepted_at)*1000)::float8 AS first_queue_ms,
                        s.problem_id,s.source
                 FROM claimed c JOIN history h ON h.token=c.attempt_token
                 JOIN submissions s ON s.id=c.submission_id")
                .bind(self.worker_id).bind(self.lease.as_millis() as i64).bind(self.deadline.as_millis() as i64)
                .fetch_optional(&mut *tx).await.map_err(query_error)?;
            tx.commit().await.map_err(query_error)?;
            Ok(job)
        }).await.map_err(|_|DbError::Unavailable)?
    }
}

pub fn infrastructure(reason: InfrastructureReason) -> InfrastructureError {
    InfrastructureError::new(reason, "Worker could not complete the evaluation")
}

impl Claim {
    pub async fn problem(&self, pool: &PgPool) -> Result<Problem, DbError> {
        let mut conn = pool.acquire().await.map_err(|_| DbError::Unavailable)?;
        load_problem(&mut conn, &self.problem_id)
            .await?
            .ok_or(DbError::InvalidProblem)
    }
    pub fn source(&self) -> &str {
        &self.source
    }
}

type Tx = Transaction<'static, Postgres>;

impl Attempt {
    // Lock first. The subsequent statements must see time *after* any lock wait.
    async fn lock(&self, pool: &PgPool) -> Result<Tx, DbError> {
        let mut tx = pool.begin().await.map_err(query_error)?;
        sqlx::query(
            "SELECT FROM jobs WHERE id=$1 AND state='running' AND attempt_token=$2
                    AND worker_id=$3 AND submission_id=$4 AND attempt_count=$5 FOR UPDATE",
        )
        .bind(self.job_id)
        .bind(self.token)
        .bind(self.worker_id)
        .bind(self.submission_id)
        .bind(self.number)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_error)?
        .ok_or(DbError::LostOwnership)?;
        Ok(tx)
    }

    pub async fn renew(&self, pool: &PgPool, lease: Duration) -> Result<(), DbError> {
        timeout(DB_WAIT, async {
            let mut tx = self.lock(pool).await?;
            sqlx::query(
                "UPDATE jobs SET lease_expires_at=least(attempt_deadline,
                clock_timestamp()+$3::bigint*interval '1 millisecond')
                WHERE id=$1 AND state='running' AND attempt_token=$2
                  AND lease_expires_at>clock_timestamp() AND attempt_deadline>clock_timestamp()
                RETURNING id",
            )
            .bind(self.job_id)
            .bind(self.token)
            .bind(lease.as_millis() as i64)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_error)?
            .ok_or(DbError::LostOwnership)?;
            tx.commit().await.map_err(query_error)
        })
        .await
        .map_err(|_| DbError::Unavailable)?
    }

    pub async fn publish(
        &self,
        pool: &PgPool,
        outcome: &EvaluationOutcome,
        total: Option<i32>,
        elapsed: Duration,
    ) -> Result<Transition, DbError> {
        Ok(self
            .publish_observed(pool, outcome, total, Some(elapsed))
            .await?
            .0)
    }

    pub async fn publish_observed(
        &self,
        pool: &PgPool,
        outcome: &EvaluationOutcome,
        total: Option<i32>,
        elapsed: Option<Duration>,
    ) -> Result<(Transition, Option<f64>), DbError> {
        let result = Record::new(outcome, total, elapsed)?;
        timeout(DB_WAIT, async {
            let tx = self.lock(pool).await?;
            self.finish(tx, result).await
        })
        .await
        .map_err(|_| DbError::Unavailable)?
    }

    async fn finish(
        &self,
        mut tx: Tx,
        r: Record<'_>,
    ) -> Result<(Transition, Option<f64>), DbError> {
        let (state, transition) = if r.reason.is_none() {
            ("completed", Transition::Completed)
        } else if self.number < 3 {
            ("queued", Transition::Requeued)
        } else {
            ("failed", Transition::Failed)
        };
        let ms = r
            .elapsed
            .map(|d| i64::try_from(d.as_millis()))
            .transpose()
            .map_err(|_| DbError::Query)?;
        let measured =
            |n: Option<u64>| n.map(i64::try_from).transpose().map_err(|_| DbError::Query);
        let cpu = measured(r.usage.cpu_time_ms)?;
        let wall = measured(r.usage.wall_time_ms)?;
        let memory = measured(r.usage.peak_memory_bytes)?;
        let reason = r.reason.as_ref().and_then(|v| v.as_str());
        if transition != Transition::Requeued {
            sqlx::query(
                "UPDATE submissions SET verdict=$2,passed_tests=$3,total_tests=$4,
                test_cpu_ms=$5,test_wall_ms=$6,peak_memory_bytes=$7,evaluation_wall_ms=$8
                WHERE id=$1 AND verdict IS NULL RETURNING id",
            )
            .bind(self.submission_id)
            .bind(r.verdict.as_str())
            .bind(r.passed)
            .bind(r.total)
            .bind(cpu)
            .bind(wall)
            .bind(memory)
            .bind(ms)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_error)?
            .ok_or(DbError::LostOwnership)?;
        }
        sqlx::query(
            "UPDATE job_attempts SET ended_at=clock_timestamp(),outcome=$2,error_code=$3,
            test_cpu_ms=$4,test_wall_ms=$5,peak_memory_bytes=$6,evaluation_wall_ms=$7
            WHERE token=$1 AND ended_at IS NULL RETURNING token",
        )
        .bind(self.token)
        .bind(r.outcome)
        .bind(reason)
        .bind(cpu)
        .bind(wall)
        .bind(memory)
        .bind(ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(query_error)?
        .ok_or(DbError::LostOwnership)?;
        // Fence last, even if another table was locked during the writes above.
        // A missed guard drops the transaction including result and history.
        let latency=sqlx::query_scalar::<_,Option<f64>>("WITH stamp AS MATERIALIZED (SELECT clock_timestamp() AS t)
            UPDATE jobs SET state=$3,worker_id=NULL,attempt_token=NULL,lease_expires_at=NULL,
              attempt_deadline=NULL,infrastructure_error_code=$4,diagnostic=$5,
              queued_at=CASE WHEN $3='queued' THEN t ELSE queued_at END,
              available_at=CASE WHEN $3='queued' THEN t+attempt_count*interval '1 second' ELSE available_at END,
              terminal_at=CASE WHEN $3='queued' THEN NULL ELSE t END
            FROM stamp WHERE id=$1 AND attempt_token=$2 AND state='running'
              AND (lease_expires_at<=t OR attempt_deadline<=t)=$6 RETURNING (extract(epoch FROM terminal_at-accepted_at)*1000)::float8")
            .bind(self.job_id).bind(self.token).bind(state).bind(reason).bind(r.diagnostic)
            .bind(r.outcome=="lease_expired").fetch_optional(&mut *tx).await.map_err(query_error)?
            .ok_or(DbError::LostOwnership)?;
        tx.commit().await.map_err(query_error)?;
        Ok((transition, latency))
    }
}

struct Record<'a> {
    verdict: serde_json::Value,
    passed: Option<i32>,
    total: Option<i32>,
    usage: ResourceUsage,
    elapsed: Option<Duration>,
    outcome: &'static str,
    reason: Option<serde_json::Value>,
    diagnostic: Option<&'a str>,
}
impl<'a> Record<'a> {
    fn expired() -> Self {
        Self {
            verdict: serde_json::json!("internal_judge_error"),
            passed: None,
            total: None,
            usage: ResourceUsage::default(),
            elapsed: None,
            outcome: "lease_expired",
            reason: Some(serde_json::json!("lease_expired")),
            diagnostic: None,
        }
    }
    fn new(
        outcome: &'a EvaluationOutcome,
        total: Option<i32>,
        elapsed: Option<Duration>,
    ) -> Result<Self, DbError> {
        match outcome {
            Ok(result) => {
                let f = result.fields();
                if Some(i32::try_from(f.total_tests).map_err(|_| DbError::InvalidProblem)?) != total
                {
                    return Err(DbError::InvalidProblem);
                }
                Ok(Self {
                    verdict: serde_json::json!(f.verdict),
                    passed: Some(f.passed_tests as i32),
                    total,
                    usage: f.resources,
                    elapsed,
                    outcome: "completed",
                    reason: None,
                    diagnostic: Some(f.diagnostic.as_str()),
                })
            }
            Err(failure) => Ok(Self {
                total,
                elapsed,
                outcome: if failure.reason_code() == InfrastructureReason::Cancelled {
                    "shutdown"
                } else {
                    "infrastructure_error"
                },
                reason: Some(serde_json::json!(failure.reason_code())),
                diagnostic: Some(failure.diagnostic().as_str()),
                ..Self::expired()
            }),
        }
    }
}

/// Competing scanners skip rows being renewed or finalized. The final UPDATE
/// repeats the expiry test under the lock, using the live database clock.
pub async fn recover_one(pool: &PgPool) -> Result<Option<(Attempt, Transition)>, DbError> {
    Ok(recover_observed(pool)
        .await?
        .map(|(attempt, state, _)| (attempt, state)))
}

pub async fn recover_observed(
    pool: &PgPool,
) -> Result<Option<(Attempt, Transition, Option<f64>)>, DbError> {
    timeout(DB_WAIT,async{
        let mut tx=pool.begin().await.map_err(query_error)?;
        let attempt:Option<Attempt>=sqlx::query_as(
            "SELECT id AS job_id,submission_id,worker_id,attempt_token AS token,attempt_count AS number
             FROM jobs WHERE state='running' AND lease_expires_at<=statement_timestamp()
             ORDER BY lease_expires_at,id LIMIT 1 FOR UPDATE SKIP LOCKED")
            .fetch_optional(&mut *tx).await.map_err(query_error)?;
        let Some(attempt)=attempt else{return Ok(None)};
        let (state,latency)=attempt.finish(tx,Record::expired()).await?;
        Ok(Some((attempt,state,latency)))
    }).await.map_err(|_|DbError::Unavailable)?
}
