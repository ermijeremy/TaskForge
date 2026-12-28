//! Select only public columns plus the job ID used for correlation.
use super::{ApiError, App, Identifiers, invalid, missing, unavailable};
use axum::{
    Json,
    extract::{Path, State, rejection::PathRejection},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Stored {
    job_id: Uuid,
    problem_id: String,
    state: String,
    accepted_at: DateTime<Utc>,
    first_started_at: Option<DateTime<Utc>>,
    terminal_at: Option<DateTime<Utc>>,
    verdict: Option<String>,
    passed_tests: Option<i32>,
    total_tests: Option<i32>,
    test_cpu_ms: Option<i64>,
    test_wall_ms: Option<i64>,
    peak_memory_bytes: Option<i64>,
    evaluation_wall_ms: Option<i64>,
}

#[derive(Serialize)]
struct Status {
    id: Uuid,
    problem_id: String,
    state: String,
    accepted_at: DateTime<Utc>,
    first_started_at: Option<DateTime<Utc>>,
    terminal_at: Option<DateTime<Utc>>,
    result: Option<Final>,
}

#[derive(Serialize)]
struct Final {
    verdict: String,
    passed_tests: i32,
    total_tests: i32,
    test_cpu_ms: Option<i64>,
    test_wall_ms: Option<i64>,
    peak_memory_bytes: Option<i64>,
    evaluation_wall_ms: Option<i64>,
}

pub(super) async fn read(
    State(app): State<App>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(raw) = path.map_err(|_| invalid())?;
    let id = Uuid::parse_str(&raw).map_err(|_| invalid())?;
    if !raw.eq_ignore_ascii_case(&id.to_string()) {
        return Err(invalid());
    }
    let row:Stored=sqlx::query_as(
        "SELECT j.id AS job_id,s.problem_id,j.state,s.accepted_at,j.first_started_at,j.terminal_at,
          s.verdict,s.passed_tests,s.total_tests,s.test_cpu_ms,s.test_wall_ms,s.peak_memory_bytes,s.evaluation_wall_ms
         FROM submissions s JOIN jobs j ON j.submission_id=s.id WHERE s.id=$1")
        .bind(id).fetch_optional(&app.pool).await?.ok_or_else(missing)?;
    let result = match row.state.as_str() {
        "queued" | "running" => None,
        "completed" | "failed" => {
            let verdict = row.verdict.ok_or_else(unavailable)?;
            if (row.state == "failed") != (verdict == "internal_judge_error") {
                return Err(unavailable());
            }
            Some(Final {
                verdict,
                passed_tests: row.passed_tests.ok_or_else(unavailable)?,
                total_tests: row.total_tests.ok_or_else(unavailable)?,
                test_cpu_ms: row.test_cpu_ms,
                test_wall_ms: row.test_wall_ms,
                peak_memory_bytes: row.peak_memory_bytes,
                evaluation_wall_ms: row.evaluation_wall_ms,
            })
        }
        _ => return Err(unavailable()),
    };
    let mut response = Json(Status {
        id,
        problem_id: row.problem_id,
        state: row.state,
        accepted_at: row.accepted_at,
        first_started_at: row.first_started_at,
        terminal_at: row.terminal_at,
        result,
    })
    .into_response();
    response.extensions_mut().insert(Identifiers {
        submission: id,
        job: Some(row.job_id),
    });
    Ok(response)
}
