use sqlx::{PgPool, postgres::PgPoolOptions};
use std::time::Duration;
use taskforge_db::{
    admission::{AdmissionLimit, Submission, admit},
    seed::seed_catalog,
};
use taskforge_execution::{
    BoundedDiagnostic, EvaluationOutcome, EvaluationReason, EvaluationResultFields,
    InfrastructureReason, ResourceUsage, Verdict,
};
use taskforge_worker::{Policy, Transition, infrastructure, recover_one};
use uuid::Uuid;

async fn queue(pool: &PgPool) -> Uuid {
    seed_catalog(
        pool,
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/problems").as_ref(),
    )
    .await
    .unwrap();
    admit(
        pool,
        AdmissionLimit::default(),
        Submission::new("sum-two-integers-v2", "python", "pass").unwrap(),
    )
    .await
    .unwrap()
}
fn result(verdict: Verdict, reason_code: EvaluationReason) -> EvaluationOutcome {
    let first_failing_test = (verdict != Verdict::Accepted).then_some(1);
    Ok(EvaluationResultFields {
        verdict,
        reason_code,
        first_failing_test,
        passed_tests: first_failing_test.unwrap_or(8),
        total_tests: 8,
        resources: ResourceUsage {
            cpu_time_ms: Some(0),
            wall_time_ms: None,
            peak_memory_bytes: Some(512),
        },
        diagnostic: BoundedDiagnostic::new("private"),
    }
    .try_into()
    .unwrap())
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn skips_unavailable_locked_and_running_rows(pool: PgPool) {
    let first = queue(&pool).await;
    let delayed = queue(&pool).await;
    let ready = queue(&pool).await;
    sqlx::query("UPDATE jobs SET available_at=now()+interval '1 hour' WHERE submission_id=$1")
        .bind(delayed)
        .execute(&pool)
        .await
        .unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT FROM jobs WHERE submission_id=$1 FOR UPDATE")
        .bind(first)
        .execute(&mut *holder)
        .await
        .unwrap();
    let job = Policy::default().claim(&pool).await.unwrap().unwrap();
    assert_eq!(job.attempt.submission_id, ready);
    assert!(Policy::default().claim(&pool).await.unwrap().is_none());
    holder.rollback().await.unwrap();
    assert_eq!(
        Policy::default()
            .claim(&pool)
            .await
            .unwrap()
            .unwrap()
            .attempt
            .submission_id,
        first
    );
    let single = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(1))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let problem = job.problem(&single).await.unwrap();
    assert_eq!(problem.test_cases().len(), 8);
    // A suspended evaluation retains its inputs while another operation needs the only connection.
    let (_,running)=tokio::join!(async {tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(job.source(),"pass");assert_eq!(problem.public().id,"sum-two-integers-v2");},
        sqlx::query_scalar::<_,bool>("SELECT state='running' AND attempt_count=1 AND first_started_at IS NOT NULL FROM jobs WHERE id=$1")
        .bind(job.attempt.job_id).fetch_one(&single));
    assert!(running.unwrap());
    single.close().await;
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn terminal_results_are_atomic_and_immutable(pool: PgPool) {
    for (verdict, reason, expected) in [
        (
            Verdict::Accepted,
            EvaluationReason::AllTestsPassed,
            "accepted",
        ),
        (
            Verdict::WrongAnswer,
            EvaluationReason::OutputMismatch,
            "wrong_answer",
        ),
        (
            Verdict::RuntimeError,
            EvaluationReason::ProgramFailed,
            "runtime_error",
        ),
        (
            Verdict::TimeLimitExceeded,
            EvaluationReason::WallTimeLimitExceeded,
            "time_limit_exceeded",
        ),
        (
            Verdict::MemoryLimitExceeded,
            EvaluationReason::ConfirmedMemoryLimitKill,
            "memory_limit_exceeded",
        ),
        (
            Verdict::OutputLimitExceeded,
            EvaluationReason::CombinedOutputLimitExceeded,
            "output_limit_exceeded",
        ),
    ] {
        let id = queue(&pool).await;
        let job = Policy::default().claim(&pool).await.unwrap().unwrap();
        job.attempt
            .publish(
                &pool,
                &result(verdict, reason),
                Some(8),
                Duration::from_millis(900),
            )
            .await
            .unwrap();
        let failure = Err(infrastructure(InfrastructureReason::Cancelled));
        assert!(
            job.attempt
                .publish(&pool, &failure, Some(8), Duration::ZERO)
                .await
                .is_err()
        );
        let ok:bool=sqlx::query_scalar("SELECT state='completed' AND attempt_count=1 AND verdict=$2 AND test_cpu_ms=0
            AND test_wall_ms IS NULL AND peak_memory_bytes=512 AND evaluation_wall_ms=900
            AND terminal_at IS NOT NULL FROM submissions s JOIN jobs j ON j.submission_id=s.id WHERE s.id=$1")
            .bind(id).bind(expected).fetch_one(&pool).await.unwrap();
        assert!(ok);
    }
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn second_write_failure_rolls_back_then_failure_can_publish(pool: PgPool) {
    queue(&pool).await;
    let job = Policy::default().claim(&pool).await.unwrap().unwrap();
    sqlx::query("ALTER TABLE jobs ADD CONSTRAINT fail_publication CHECK (terminal_at IS NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let failure = Err(infrastructure(InfrastructureReason::SandboxSetupFailed));
    assert!(
        job.attempt
            .publish(
                &pool,
                &result(Verdict::Accepted, EvaluationReason::AllTestsPassed),
                Some(8),
                Duration::ZERO
            )
            .await
            .is_err()
    );
    let unchanged: bool = sqlx::query_scalar(
        "SELECT verdict IS NULL AND state='running' FROM submissions CROSS JOIN jobs",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unchanged);
    sqlx::query("ALTER TABLE jobs DROP CONSTRAINT fail_publication")
        .execute(&pool)
        .await
        .unwrap();
    let mut attempt = job.attempt;
    for n in 1..=3 {
        assert_eq!(attempt.number, n);
        let state = attempt
            .publish(&pool, &failure, Some(8), Duration::ZERO)
            .await
            .unwrap();
        if n == 3 {
            assert_eq!(state, Transition::Failed);
            break;
        }
        assert_eq!(state, Transition::Requeued);
        let valid: bool = sqlx::query_scalar(
            "SELECT verdict IS NULL AND attempt_token IS NULL
            AND state='queued' AND available_at-queued_at=attempt_count*interval '1 second'
            FROM jobs CROSS JOIN submissions",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(valid);
        make_available(&pool).await;
        attempt = Policy::default()
            .claim(&pool)
            .await
            .unwrap()
            .unwrap()
            .attempt;
    }
    let failed:bool=sqlx::query_scalar("SELECT verdict='internal_judge_error' AND state='failed' AND passed_tests IS NULL
        AND total_tests=8 AND infrastructure_error_code='sandbox_setup_failed' FROM submissions CROSS JOIN jobs").fetch_one(&pool).await.unwrap();
    assert!(failed);
    assert!(Policy::default().claim(&pool).await.unwrap().is_none());
}

async fn make_available(pool: &PgPool) {
    sqlx::query("UPDATE jobs SET available_at=now() WHERE state='queued'")
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn race_recovery_and_fence_stale_writes(pool: PgPool) {
    queue(&pool).await;
    let a = Policy::default();
    let b = Policy::default();
    let (left, right) = tokio::join!(a.claim(&pool), b.claim(&pool));
    let claims: Vec<_> = [left.unwrap(), right.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(claims.len(), 1);
    let old = claims[0].attempt;
    let success = result(Verdict::Accepted, EvaluationReason::AllTestsPassed);
    sqlx::query("UPDATE jobs SET lease_expires_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        old.publish(&pool, &success, Some(8), Duration::ZERO).await,
        Err(taskforge_db::DbError::LostOwnership)
    );
    let (one, two, beat) = tokio::join!(
        recover_one(&pool),
        recover_one(&pool),
        old.renew(&pool, a.lease)
    );
    assert_eq!(beat, Err(taskforge_db::DbError::LostOwnership));
    assert_ne!(one.unwrap().is_some(), two.unwrap().is_some());
    let (first, second) = tokio::join!(
        admit(
            &pool,
            AdmissionLimit::new(1).unwrap(),
            Submission::new("sum-two-integers-v2", "python", "pass").unwrap()
        ),
        admit(
            &pool,
            AdmissionLimit::new(1).unwrap(),
            Submission::new("sum-two-integers-v2", "python", "pass").unwrap()
        )
    );
    for decision in [first, second] {
        assert_eq!(
            decision,
            Err(taskforge_db::admission::AdmissionError::AtCapacity)
        );
    }
    make_available(&pool).await;
    let current = b.claim(&pool).await.unwrap().unwrap().attempt;
    assert_ne!(current.token, old.token);
    assert_eq!(current.number, 2);
    assert!(
        old.publish(&pool, &success, Some(8), Duration::ZERO)
            .await
            .is_err()
    );
    current
        .publish(
            &pool,
            &result(Verdict::WrongAnswer, EvaluationReason::OutputMismatch),
            Some(8),
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert!(
        old.publish(&pool, &success, Some(8), Duration::ZERO)
            .await
            .is_err()
    );
    let verdict: String = sqlx::query_scalar("SELECT verdict FROM submissions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(verdict, "wrong_answer");
    let outcomes: Vec<String> =
        sqlx::query_scalar("SELECT outcome FROM job_attempts ORDER BY attempt_number")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(outcomes, ["lease_expired", "completed"]);
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn deadline_survives_renewal_and_lock_wait(pool: PgPool) {
    queue(&pool).await;
    let policy = Policy::default();
    let attempt = policy.claim(&pool).await.unwrap().unwrap().attempt;
    attempt
        .renew(&pool, Duration::from_secs(180))
        .await
        .unwrap();
    let capped: bool = sqlx::query_scalar("SELECT lease_expires_at=attempt_deadline FROM jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(capped);
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT FROM jobs FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let api = pool.clone();
    let blocked = tokio::spawn(async move {
        attempt
            .publish(
                &api,
                &result(Verdict::Accepted, EvaluationReason::AllTestsPassed),
                Some(8),
                Duration::ZERO,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_locks WHERE NOT granted
                AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    sqlx::query(
        "UPDATE jobs SET lease_expires_at=clock_timestamp(),attempt_deadline=clock_timestamp()",
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    assert_eq!(
        blocked.await.unwrap(),
        Err(taskforge_db::DbError::LostOwnership)
    );
    assert!(attempt.renew(&pool, policy.lease).await.is_err());
    let unchanged: bool = sqlx::query_scalar(
        "SELECT verdict IS NULL AND state='running' AND ended_at IS NULL
        FROM submissions CROSS JOIN jobs CROSS JOIN job_attempts",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unchanged);
}

#[sqlx::test(migrations = false)]
async fn phase_two_upgrade_and_three_expiries(pool: PgPool) {
    sqlx::raw_sql(include_str!("../../taskforge-db/migrations/0001_judge.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../taskforge-db/migrations/0002_unknown_progress.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    queue(&pool).await;
    sqlx::query("UPDATE jobs SET state='running',attempt_count=1,first_started_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../taskforge-db/migrations/0003_attempts.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    for n in 1..=3 {
        let (attempt, state) = recover_one(&pool).await.unwrap().unwrap();
        assert_eq!(attempt.number, n);
        if n == 3 {
            assert_eq!(state, Transition::Failed);
            break;
        }
        assert_eq!(state, Transition::Requeued);
        make_available(&pool).await;
        Policy::default().claim(&pool).await.unwrap().unwrap();
        sqlx::query("UPDATE jobs SET lease_expires_at=now()")
            .execute(&pool)
            .await
            .unwrap();
    }
    assert!(Policy::default().claim(&pool).await.unwrap().is_none());
    let valid:bool=sqlx::query_scalar("SELECT verdict='internal_judge_error' AND attempt_count=3 AND
        (SELECT count(*) FROM job_attempts WHERE outcome='lease_expired')=3 FROM submissions CROSS JOIN jobs").fetch_one(&pool).await.unwrap();
    assert!(valid);
}
