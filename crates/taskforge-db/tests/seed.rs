//! Immutable catalog import acceptance tests.
use std::path::Path;

use serde_json::{Value, json};
use sqlx::PgPool;
use taskforge_db::{
    DbError, load_problem,
    seed::{seed_catalog, seed_problem},
};
use taskforge_execution::{Problem, load_problems};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/problems");

// PostgreSQL updates xmin even for an UPDATE that assigns unchanged values.
async fn revisions(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT id || ':' || xmin::text FROM problems
         UNION ALL
         SELECT problem_id || ':' || id || ':' || xmin::text FROM test_cases ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn catalog_round_trips_without_rewriting(pool: PgPool) {
    let directory = Path::new(FIXTURES);
    seed_catalog(&pool, directory).await.unwrap();
    let before = revisions(&pool).await;
    assert_eq!(before.len(), 33);
    seed_catalog(&pool, directory).await.unwrap();
    assert_eq!(revisions(&pool).await, before);

    let mut conn = pool.acquire().await.unwrap();
    let fixtures = load_problems(directory).unwrap();
    assert_eq!(fixtures.len(), 3);
    for fixture in fixtures {
        let stored = load_problem(&mut conn, &fixture.public().id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(json!(stored.public()), json!(fixture.public()));
        assert_eq!(stored.test_cases().len(), fixture.test_cases().len());
        for (a, b) in stored.test_cases().iter().zip(fixture.test_cases()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.position, b.position);
            assert_eq!(a.input, b.input);
            assert_eq!(a.expected_output, b.expected_output);
        }
    }
}

#[sqlx::test]
async fn changed_public_or_private_content_conflicts(pool: PgPool) {
    let path = Path::new(FIXTURES).join("sum-two-integers-v2.json");
    let original = Problem::load(&path).unwrap();
    seed_problem(&pool, &original).await.unwrap();
    let before = revisions(&pool).await;
    for pointer in ["/title", "/test_cases/7/expected_output"] {
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        *doc.pointer_mut(pointer).unwrap() = json!("changed");
        let changed = Problem::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert_eq!(
            seed_problem(&pool, &changed).await,
            Err(DbError::Conflict(original.public().id.clone()))
        );
        assert_eq!(revisions(&pool).await, before);
    }
}

#[sqlx::test]
async fn late_case_failure_rolls_back_the_whole_problem(pool: PgPool) {
    sqlx::query("ALTER TABLE test_cases ADD CHECK (position < 4)")
        .execute(&pool)
        .await
        .unwrap();
    let fixtures = load_problems(FIXTURES).unwrap();
    assert_eq!(seed_problem(&pool, &fixtures[0]).await, Err(DbError::Query));
    assert!(revisions(&pool).await.is_empty());
}

#[sqlx::test]
async fn concurrent_imports_share_one_complete_revision(pool: PgPool) {
    let problems = load_problems(FIXTURES).unwrap();
    let problem = &problems[0];
    let (first, second) = tokio::join!(seed_problem(&pool, problem), seed_problem(&pool, problem));
    first.unwrap();
    second.unwrap();
    assert_eq!(revisions(&pool).await.len(), 1 + problem.test_cases().len());
    let mut conn = pool.acquire().await.unwrap();
    let stored = load_problem(&mut conn, &problem.public().id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.public(), problem.public());
    assert_eq!(stored.test_cases(), problem.test_cases());
}
