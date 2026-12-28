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
use taskforge_worker::{claim, infrastructure};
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
    let job = claim(&pool).await.unwrap().unwrap();
    assert_eq!(job.submission_id, ready);
    assert!(claim(&pool).await.unwrap().is_none());
    holder.rollback().await.unwrap();
    assert_eq!(claim(&pool).await.unwrap().unwrap().submission_id, first);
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
        .bind(job.job_id).fetch_one(&single));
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
    ] {
        let id = queue(&pool).await;
        let job = claim(&pool).await.unwrap().unwrap();
        job.publish(
            &pool,
            &result(verdict, reason),
            Some(8),
            Duration::from_millis(900),
        )
        .await
        .unwrap();
        let failure = Err(infrastructure(InfrastructureReason::Cancelled));
        assert!(
            job.publish(&pool, &failure, Some(8), Duration::ZERO)
                .await
                .is_err()
        );
        let ok:bool=sqlx::query_scalar("SELECT state='completed' AND verdict=$2 AND test_cpu_ms=0
            AND test_wall_ms IS NULL AND peak_memory_bytes=512 AND evaluation_wall_ms=900
            AND terminal_at IS NOT NULL FROM submissions s JOIN jobs j ON j.submission_id=s.id WHERE s.id=$1")
            .bind(id).bind(expected).fetch_one(&pool).await.unwrap();
        assert!(ok);
    }
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn second_write_failure_rolls_back_then_failure_can_publish(pool: PgPool) {
    queue(&pool).await;
    let job = claim(&pool).await.unwrap().unwrap();
    sqlx::query("ALTER TABLE jobs ADD CONSTRAINT fail_publication CHECK (terminal_at IS NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let failure = Err(infrastructure(InfrastructureReason::SandboxSetupFailed));
    assert!(
        job.publish(&pool, &failure, Some(8), Duration::ZERO)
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
    job.publish(&pool, &failure, Some(8), Duration::ZERO)
        .await
        .unwrap();
    let failed:bool=sqlx::query_scalar("SELECT verdict='internal_judge_error' AND state='failed' AND passed_tests IS NULL
        AND total_tests=8 AND infrastructure_error_code='sandbox_setup_failed' FROM submissions CROSS JOIN jobs").fetch_one(&pool).await.unwrap();
    assert!(failed);
    assert!(claim(&pool).await.unwrap().is_none());
}
