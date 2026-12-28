use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use taskforge_api::{Settings, router};
use taskforge_db::{admission::AdmissionLimit, seed::seed_catalog};
use tower::ServiceExt;

async fn app(pool: &PgPool) -> Router {
    seed_catalog(
        pool,
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/problems").as_ref(),
    )
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.limit = AdmissionLimit::new(1).unwrap();
    router(pool.clone(), settings)
}
fn payload(source: &str) -> String {
    json!({"problem_id":"sum-two-integers-v2","language":"python","source":source}).to_string()
}
async fn call(api: &Router, path: &str, body: Option<String>, status: u16) -> (HeaderMap, Value) {
    let req = Request::builder()
        .uri(path)
        .method(if body.is_some() { "POST" } else { "GET" })
        .header("content-type", "application/json")
        .body(Body::from(body.unwrap_or_default()))
        .unwrap();
    let res = api.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    let bytes = to_bytes(body, 65536).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parts.status, status, "{value}");
    assert!(parts.headers.contains_key("x-request-id"));
    for private in [
        "secret_source",
        "secret_diagnostic",
        "expected_output",
        "test_cases",
        "postgres://",
    ] {
        assert!(!value.to_string().contains(private));
    }
    if status >= 400 {
        assert!(value["error"]["code"].is_string());
    }
    (parts.headers, value)
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn public_catalog_and_durable_status(pool: PgPool) {
    let api = app(&pool).await;
    for path in ["/health/live", "/health/ready"] {
        call(&api, path, None, 200).await;
    }
    assert_eq!(
        call(&api, "/problems", None, 200)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let detail = call(&api, "/problems/sum-two-integers-v2", None, 200)
        .await
        .1;
    assert_eq!(detail["limits"]["cpu_time_ms"], 1000);
    assert_eq!(detail["examples"][0]["output"], "5\n");
    let (headers, accepted) = call(&api, "/submissions", Some(payload("secret_source")), 202).await;
    let url = accepted["status_url"].as_str().unwrap();
    assert_eq!(headers["location"], url);
    let stored:String=sqlx::query_scalar("SELECT s.id::text FROM submissions s JOIN jobs j ON s.id=j.submission_id WHERE j.state='queued'").fetch_one(&pool).await.unwrap();
    assert_eq!(accepted["id"], stored);
    let queued = call(&api, url, None, 200).await.1;
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["result"], Value::Null);
    let (h, e) = call(&api, "/submissions", Some(payload("pass")), 503).await;
    assert_eq!(h["retry-after"], "2");
    assert_eq!(e["error"]["code"], "capacity");
    sqlx::raw_sql("UPDATE jobs SET state='completed',attempt_count=1,first_started_at=now(),terminal_at=now(),diagnostic='secret_diagnostic';
        UPDATE submissions SET verdict='accepted',passed_tests=8,total_tests=8,test_cpu_ms=0").execute(&pool).await.unwrap();
    let final_status = call(&api, url, None, 200).await.1;
    assert_eq!(final_status, call(&api, url, None, 200).await.1);
    assert_eq!(final_status["result"]["test_cpu_ms"], 0);
    assert!(final_status["result"]["peak_memory_bytes"].is_null());
    assert_eq!(final_status["result"]["verdict"], "accepted");
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn bad_requests_and_exact_boundaries(pool: PgPool) {
    let api = app(&pool).await;
    for (url, code) in [
        ("/problems/INVALID", 400),
        ("/problems/unknown", 404),
        ("/submissions/no", 400),
        ("/submissions/00000000-0000-0000-0000-000000000000", 404),
    ] {
        call(&api, url, None, code).await;
    }
    let source = "é".repeat(32768);
    let mut exact = payload(&source);
    exact.push_str(&" ".repeat(96 * 1024 - exact.len()));
    for (body, status, code) in [
        ("{".into(), 400, "invalid_json"),
        (payload("pass").replace("python", "rust"), 422, "language"),
        (
            payload("pass").replace("sum-two-integers-v2", "missing"),
            404,
            "not_found",
        ),
        (
            payload("pass").replace("sum-two-integers-v2", "!"),
            400,
            "invalid_id",
        ),
        (payload(" \t\n"), 422, "source"),
        (payload(&(source + "x")), 413, "too_large"),
        (exact.clone() + " ", 413, "too_large"),
    ] {
        assert_eq!(
            call(&api, "/submissions", Some(body), status).await.1["error"]["code"],
            code
        );
    }
    for key in ["limits", "executable", "test_cases"] {
        let mut body: Value = serde_json::from_str(&payload("secret_source")).unwrap();
        body[key] = json!("forbidden");
        call(&api, "/submissions", Some(body.to_string()), 400).await;
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM submissions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    call(&api, "/submissions", Some(exact), 202).await;
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn mismatch_or_outage_never_acknowledges(pool: PgPool) {
    let api = app(&pool).await;
    sqlx::query("UPDATE _sqlx_migrations SET version=version+99")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        call(&api, "/health/live", None, 200).await;
        call(&api, "/health/ready", None, 503).await;
        call(&api, "/submissions", Some(payload("pass")), 503).await;
        pool.close().await;
    }
}

#[sqlx::test(migrator = "taskforge_db::MIGRATOR")]
async fn aggregate_metrics_are_bounded_and_cached(pool: PgPool) {
    let api = app(&pool).await;
    let (_, job) = call(&api, "/submissions", Some(payload("secret_source")), 202).await;
    call(&api, "/submissions", Some(payload("pass")), 503).await;
    call(&api, "/submissions", Some("{".into()), 400).await;
    call(&api, "/submissions", Some(payload(&"x".repeat(65537))), 413).await;
    let (_, before) = call(&api, "/metrics", None, 200).await;
    assert_eq!(before["queue"]["queued"], 1);
    assert_eq!(before["submissions"]["accepted_ms"]["count"], 1);
    for name in ["validation", "capacity", "size"] {
        assert_eq!(before["submissions"][name], 1);
    }
    assert!(!before.to_string().contains(job["id"].as_str().unwrap()));
    sqlx::query("UPDATE jobs SET available_at=now()+interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&api, "/metrics", None, 200).await.1["queue"]["delayed"],
        0
    );
    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    assert_eq!(
        call(&api, "/metrics", None, 200).await.1["queue"]["delayed"],
        1
    );
}
