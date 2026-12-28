//! Public HTTP boundary. No runner or sandbox initialization in this process.
mod metrics;
mod status;

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, MatchedPath, Path, Request, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{StatusCode as Code, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use taskforge_db::admission::{self, AdmissionError, AdmissionLimit, Submission};
use taskforge_execution::{PublicExample, problem::validate_id};
use uuid::Uuid;

#[derive(Clone)]
pub struct Settings {
    pub bind: SocketAddr,
    pub limit: AdmissionLimit,
    body_bytes: usize,
    source_bytes: usize,
    retry_seconds: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bind: ([127, 0, 0, 1], 8080).into(),
            limit: AdmissionLimit::default(),
            body_bytes: 96 * 1024,
            source_bytes: admission::MAX_SOURCE_BYTES,
            retry_seconds: 2,
        }
    }
}

impl Settings {
    pub fn from_env() -> Result<Self, &'static str> {
        fn number(name: &'static str, fallback: usize, max: usize) -> Result<usize, &'static str> {
            match std::env::var(name) {
                Ok(s) => s.parse().ok().filter(|n| (1..=max).contains(n)).ok_or(name),
                Err(std::env::VarError::NotPresent) => Ok(fallback),
                Err(_) => Err(name),
            }
        }
        let defaults = Self::default();
        let bind = match std::env::var("TASKFORGE_BIND") {
            Ok(addr) => addr
                .parse()
                .ok()
                .filter(|a: &SocketAddr| a.port() != 0)
                .ok_or("TASKFORGE_BIND")?,
            Err(std::env::VarError::NotPresent) => defaults.bind,
            Err(_) => return Err("TASKFORGE_BIND"),
        };
        let body_bytes = number(
            "TASKFORGE_BODY_BYTES",
            defaults.body_bytes,
            defaults.body_bytes,
        )?;
        let source_bytes = number(
            "TASKFORGE_SOURCE_BYTES",
            defaults.source_bytes,
            defaults.source_bytes,
        )?;
        if body_bytes <= source_bytes {
            return Err("TASKFORGE_BODY_BYTES");
        }
        Ok(Self {
            bind,
            limit: AdmissionLimit::from_env().map_err(|_| "TASKFORGE_ADMISSION_LIMIT")?,
            body_bytes,
            source_bytes,
            retry_seconds: number("TASKFORGE_RETRY_SECONDS", 2, 60)?,
        })
    }
}

#[derive(Clone)]
struct App {
    metrics: std::sync::Arc<metrics::Metrics>,
    pool: PgPool,
    settings: Settings,
}

pub fn router(pool: PgPool, settings: Settings) -> Router {
    let metrics = std::sync::Arc::new(metrics::Metrics::default());
    Router::new()
        .route("/metrics", get(metrics::snapshot))
        .route("/health/live", get(async || Json(json!({"status":"live"}))))
        .route("/health/ready", get(ready))
        .route("/problems", get(list))
        .route("/problems/{id}", get(problem))
        .route("/submissions", post(submit))
        .route("/submissions/{id}", get(status::read))
        .fallback(async || missing())
        .method_not_allowed_fallback(async || {
            ApiError(Code::METHOD_NOT_ALLOWED, "method", "Unsupported method")
        })
        .layer(DefaultBodyLimit::max(settings.body_bytes))
        .layer(middleware::from_fn_with_state(metrics.clone(), observe))
        .with_state(App {
            metrics,
            pool,
            settings,
        })
}

struct ApiError(Code, &'static str, &'static str);
#[derive(Clone)]
struct Category(&'static str);
#[derive(Clone)]
struct Identifiers {
    submission: Uuid,
    job: Option<Uuid>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.0,
            Json(json!({"error":{"code":self.1,"message":self.2}})),
        )
            .into_response();
        response.extensions_mut().insert(Category(self.1));
        response
    }
}
fn missing() -> ApiError {
    ApiError(Code::NOT_FOUND, "not_found", "Resource not found")
}
fn invalid() -> ApiError {
    ApiError(Code::BAD_REQUEST, "invalid_id", "Malformed identifier")
}
fn unavailable() -> ApiError {
    ApiError(
        Code::SERVICE_UNAVAILABLE,
        "unavailable",
        "Service unavailable",
    )
}
impl From<sqlx::Error> for ApiError {
    fn from(_: sqlx::Error) -> Self {
        unavailable()
    }
}

async fn observe(
    State(metrics): State<std::sync::Arc<metrics::Metrics>>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let id = Uuid::new_v4();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let submission = route.as_deref() == Some("/submissions") && request.method() == "POST";
    let mut response = tokio::time::timeout(Duration::from_secs(12), next.run(request))
        .await
        .unwrap_or_else(|_| unavailable().into_response());
    if submission {
        metrics.record(
            response.status() == Code::ACCEPTED,
            response.extensions().get::<Category>().map(|c| c.0),
            start.elapsed(),
        );
    }
    let ids = response.extensions().get::<Identifiers>();
    println!(
        "{}",
        json!({"event":"http_request","request_id":id,"route":route,
        "status":response.status().as_u16(),"duration_ms":start.elapsed().as_millis(),
        "error":response.extensions().get::<Category>().map(|c| c.0),
        "submission_id":ids.map(|i|i.submission),"job_id":ids.and_then(|i|i.job)})
    );
    response
        .headers_mut()
        .insert("x-request-id", id.to_string().parse().unwrap());
    response
}

async fn ready(State(app): State<App>) -> Result<impl IntoResponse, ApiError> {
    taskforge_db::check_schema(&app.pool)
        .await
        .map_err(|_| unavailable())?;
    Ok(Json(json!({"status":"ready"})))
}

#[derive(sqlx::FromRow, Serialize)]
struct Summary {
    id: String,
    title: String,
    description: String,
}

async fn list(State(app): State<App>) -> Result<Json<Vec<Summary>>, ApiError> {
    Ok(Json(
        sqlx::query_as("SELECT id,title,description FROM problems ORDER BY id")
            .fetch_all(&app.pool)
            .await?,
    ))
}

#[derive(sqlx::FromRow, Serialize)]
struct Details {
    id: String,
    title: String,
    description: String,
    input_format: String,
    output_format: String,
    examples: sqlx::types::Json<Vec<PublicExample>>,
    runtime: String,
    limits: sqlx::types::Json<taskforge_execution::ProblemLimits>,
}

async fn problem(
    State(app): State<App>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Details>, ApiError> {
    let Path(id) = path.map_err(|_| invalid())?;
    validate_id(&id).map_err(|_| invalid())?;
    let row = sqlx::query_as(
        "SELECT id,title,description,input_format,output_format,examples,runtime,
        jsonb_build_object('cpu_time_ms',cpu_time_ms,'wall_time_ms',wall_time_ms,
        'memory_bytes',memory_bytes,'output_bytes',output_bytes,'processes',processes) AS limits
        FROM problems WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(&app.pool)
    .await?;
    Ok(Json(row.ok_or_else(missing)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    problem_id: String,
    language: String,
    source: String,
}

async fn submit(
    State(app): State<App>,
    payload: Result<Json<Input>, JsonRejection>,
) -> Result<Response, ApiError> {
    let large = || {
        ApiError(
            Code::PAYLOAD_TOO_LARGE,
            "too_large",
            "Request or source exceeds its byte limit",
        )
    };
    let Json(input) = payload.map_err(|error| match error.status() {
        Code::PAYLOAD_TOO_LARGE => large(),
        Code::UNSUPPORTED_MEDIA_TYPE => ApiError(
            Code::UNSUPPORTED_MEDIA_TYPE,
            "media_type",
            "Expected application/json",
        ),
        _ => ApiError(Code::BAD_REQUEST, "invalid_json", "Invalid submission JSON"),
    })?;
    if input.source.len() > app.settings.source_bytes {
        return Err(large());
    }
    let submission = Submission::new(&input.problem_id, &input.language, &input.source).map_err(
        |e| match e {
            AdmissionError::InvalidProblemId => invalid(),
            AdmissionError::UnsupportedLanguage => {
                ApiError(Code::UNPROCESSABLE_ENTITY, "language", "Expected python")
            }
            AdmissionError::InvalidSource => ApiError(
                Code::UNPROCESSABLE_ENTITY,
                "source",
                "Expected nonblank text without NUL",
            ),
            AdmissionError::SourceTooLarge => large(),
            _ => unavailable(),
        },
    )?;
    taskforge_db::check_schema(&app.pool)
        .await
        .map_err(|_| unavailable())?;
    let id = match admission::admit(&app.pool, app.settings.limit, submission).await {
        Ok(id) => id,
        Err(AdmissionError::UnknownProblem) => return Err(missing()),
        Err(AdmissionError::AtCapacity) => {
            let error = ApiError(
                Code::SERVICE_UNAVAILABLE,
                "capacity",
                "Submission queue full",
            );
            return Ok((
                [(header::RETRY_AFTER, app.settings.retry_seconds.to_string())],
                error,
            )
                .into_response());
        }
        Err(_) => return Err(unavailable()),
    };
    let url = format!("/submissions/{id}");
    let mut response = (
        Code::ACCEPTED,
        [(header::LOCATION, url.clone())],
        Json(json!({"id":id,"status_url":url})),
    )
        .into_response();
    response.extensions_mut().insert(Identifiers {
        submission: id,
        job: None,
    });
    Ok(response)
}
