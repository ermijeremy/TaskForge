//! Real database checks for the issue #21 transaction boundary.
use std::{sync::Arc, time::Duration};

use sqlx::{PgPool, postgres::PgPoolOptions};
use taskforge_db::admission::{
    ADMISSION_LOCK_KEY, AdmissionError, AdmissionLimit, Submission, admit,
};
use tokio::{sync::Barrier, task::JoinSet, time::timeout};

fn sample() -> Submission<'static> {
    Submission::new("sample", "python", "  print(1)\n").unwrap()
}

fn limit(n: u32) -> AdmissionLimit {
    AdmissionLimit::new(n).unwrap()
}

async fn counts(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM submissions), count(*),
                    count(*) FILTER (WHERE state IN ('queued','running')) FROM jobs",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn independent_pool(pool: &PgPool, max: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(Duration::from_secs(1))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

#[sqlx::test]
async fn exhausted_pool_has_a_bounded_failure(pool: PgPool) {
    let api = independent_pool(&pool, 1).await;
    let held = api.acquire().await.unwrap();
    let result = timeout(Duration::from_secs(2), admit(&api, limit(1), sample()))
        .await
        .unwrap();
    assert_eq!(result, Err(AdmissionError::Unavailable));
    drop(held);
    api.close().await;
    assert_eq!(counts(&pool).await, (0, 0, 0));
}

#[sqlx::test]
async fn unreachable_database_has_a_bounded_failure(pool: PgPool) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let options = (*pool.connect_options())
        .clone()
        .host("127.0.0.1")
        .port(listener.local_addr().unwrap().port());
    let api = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy_with(options);
    let result = timeout(Duration::from_secs(2), admit(&api, limit(1), sample()))
        .await
        .unwrap();
    assert_eq!(result, Err(AdmissionError::Unavailable));
    assert_eq!(counts(&pool).await, (0, 0, 0));
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn committed_pair_and_capacity_lifecycle(pool: PgPool) {
    let unknown = Submission::new("absent", "python", "pass").unwrap();
    assert_eq!(
        admit(&pool, limit(1), unknown).await,
        Err(AdmissionError::UnknownProblem)
    );
    assert_eq!(counts(&pool).await, (0, 0, 0));

    let id = admit(&pool, limit(1), sample()).await.unwrap();
    assert_eq!(counts(&pool).await, (1, 1, 1));
    let valid: bool = sqlx::query_scalar(
        "SELECT s.source = $2 AND s.problem_id = 'sample' AND s.language = 'python'
            AND s.verdict IS NULL AND j.state = 'queued' AND j.attempt_count = 0
            AND s.accepted_at = j.accepted_at AND j.available_at <= now()
         FROM submissions s JOIN jobs j ON j.submission_id = s.id WHERE s.id = $1",
    )
    .bind(id)
    .bind(sample().source())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(valid);
    sqlx::query("UPDATE jobs SET state='running', first_started_at=now(), attempt_count=1")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        admit(&pool, limit(1), sample()).await,
        Err(AdmissionError::AtCapacity)
    );
    assert_eq!(counts(&pool).await, (1, 1, 1));
    sqlx::raw_sql(
        "UPDATE submissions SET verdict='accepted', passed_tests=5, total_tests=5;
                   UPDATE jobs SET state='completed', terminal_at=now()",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_ne!(admit(&pool, limit(1), sample()).await.unwrap(), id);
    assert_eq!(counts(&pool).await, (2, 2, 1));
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn failed_job_insert_rolls_back_submission(pool: PgPool) {
    sqlx::query("ALTER TABLE jobs ADD CONSTRAINT reject_test_job CHECK (false)")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        admit(&pool, limit(1), sample()).await,
        Err(AdmissionError::Unavailable)
    );
    assert_eq!(counts(&pool).await, (0, 0, 0));
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn independent_instances_share_capacity(pool: PgPool) {
    let instances = [
        independent_pool(&pool, 4).await,
        independent_pool(&pool, 4).await,
    ];
    let gate = Arc::new(Barrier::new(16));
    let mut tasks = JoinSet::new();
    for i in 0..16 {
        let api = instances[i % 2].clone();
        let gate = gate.clone();
        tasks.spawn(async move {
            gate.wait().await;
            admit(&api, limit(3), sample()).await
        });
    }
    let mut accepted = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Ok(_) => accepted += 1,
            Err(AdmissionError::AtCapacity) => (),
            Err(other) => panic!("unexpected rejection: {other}"),
        }
    }
    assert_eq!(accepted, 3);
    assert_eq!(counts(&pool).await, (3, 3, 3));
    for api in instances {
        api.close().await;
    }
}

// Wait for actual lock contention. Avoid guessing how long the task takes to start.
async fn wait_for_blocked_query(blocker: &mut sqlx::PgConnection) {
    timeout(Duration::from_millis(1500), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("admission did not block on the expected lock");
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn waiter_counts_after_the_previous_commit(pool: PgPool) {
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMISSION_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    let api = pool.clone();
    let waiting = tokio::spawn(async move { admit(&api, limit(1), sample()).await });
    wait_for_blocked_query(&mut holder).await;
    sqlx::query(
        "WITH s AS (INSERT INTO submissions (problem_id, language, source)
                  VALUES ('sample','python','pass') RETURNING id)
                  INSERT INTO jobs (submission_id) SELECT id FROM s",
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap(), Err(AdmissionError::AtCapacity));
    assert_eq!(counts(&pool).await, (1, 1, 1));
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn held_lock_times_out_without_writes(pool: PgPool) {
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMISSION_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    let result = timeout(Duration::from_secs(4), admit(&pool, limit(1), sample()))
        .await
        .unwrap();
    assert_eq!(result, Err(AdmissionError::Unavailable));
    holder.rollback().await.unwrap();
    assert_eq!(counts(&pool).await, (0, 0, 0));
}

#[sqlx::test(fixtures("sample"))]
#[ignore = "issue #21 owner exercise"]
async fn cancellation_before_job_insert_rolls_back(pool: PgPool) {
    let mut holder = pool.begin().await.unwrap();
    // Allow the count, block INSERT on jobs after the submission insert.
    sqlx::query("LOCK TABLE jobs IN SHARE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let api = independent_pool(&pool, 1).await;
    let client = api.clone();
    let waiting = tokio::spawn(async move { admit(&client, limit(1), sample()).await });
    wait_for_blocked_query(&mut holder).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    holder.rollback().await.unwrap();
    // Reuse the sole connection after SQLx processes its queued rollback.
    assert_eq!(counts(&api).await, (0, 0, 0));
    admit(&api, limit(1), sample()).await.unwrap();
    api.close().await;
    assert_eq!(counts(&pool).await, (1, 1, 1));
}
