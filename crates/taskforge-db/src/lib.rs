//! Shared PostgreSQL boundary for trusted TaskForge processes.
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgConnection, PgPool};
use taskforge_execution::Problem;
use thiserror::Error;
use tokio::time::timeout;

pub mod admission;
pub mod seed;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);

/// Never forward connection strings, SQL errors, fixture contents or diagnostics.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DbError {
    #[error("invalid DATABASE_URL (expected a local PostgreSQL URL with a database name)")]
    InvalidUrl,
    #[error("TASKFORGE_DB_MAX_CONNECTIONS must be between 1 and 32")]
    InvalidPoolSize,
    #[error("TASKFORGE_DB_ACQUIRE_MS must be between 1 and 3000")]
    InvalidAcquireTimeout,
    #[error("database unavailable or connection timed out")]
    Unavailable,
    #[error("attempt no longer owns the job")]
    LostOwnership,
    #[error("database migration failed or timed out")]
    Migration,
    #[error("database query failed or timed out")]
    Query,
    #[error("stored problem failed validation")]
    InvalidProblem,
    #[error("could not load the active problem fixtures")]
    InvalidFixtures,
    #[error("problem {0} differs from the stored definition, use a new identifier")]
    Conflict(String),
}

// No Debug implementation: connect options contain credentials.
pub struct DatabaseConfig {
    options: PgConnectOptions,
    max_connections: u32,
    acquire_timeout: Duration,
}

impl DatabaseConfig {
    pub fn from_env() -> Result<Self, DbError> {
        let url = std::env::var("DATABASE_URL").map_err(|_| DbError::InvalidUrl)?;
        let max = match std::env::var("TASKFORGE_DB_MAX_CONNECTIONS") {
            Ok(value) => value.parse().map_err(|_| DbError::InvalidPoolSize)?,
            Err(std::env::VarError::NotPresent) => 5,
            Err(_) => return Err(DbError::InvalidPoolSize),
        };
        let mut config = Self::new(&url, max)?;
        match std::env::var("TASKFORGE_DB_ACQUIRE_MS") {
            Ok(value) => {
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| DbError::InvalidAcquireTimeout)?;
                if ms == 0 || Duration::from_millis(ms) > ACQUIRE_TIMEOUT {
                    return Err(DbError::InvalidAcquireTimeout);
                }
                config.acquire_timeout = Duration::from_millis(ms);
            }
            Err(std::env::VarError::NotPresent) => (),
            Err(_) => return Err(DbError::InvalidAcquireTimeout),
        }
        Ok(config)
    }

    pub fn new(url: &str, max_connections: u32) -> Result<Self, DbError> {
        if !(1..=32).contains(&max_connections) {
            return Err(DbError::InvalidPoolSize);
        }
        // Avoid driver warnings that can log unknown query parameters verbatim.
        if !(url.starts_with("postgres://") || url.starts_with("postgresql://"))
            || url.contains(['?', '#'])
            || url.chars().any(char::is_whitespace)
        {
            return Err(DbError::InvalidUrl);
        }
        let options: PgConnectOptions = url.parse().map_err(|_| DbError::InvalidUrl)?;
        if options.get_database().is_none_or(str::is_empty) || options.get_port() == 0 {
            return Err(DbError::InvalidUrl);
        }
        let options = options.disable_statement_logging().options([
            ("statement_timeout", "5000"),
            ("lock_timeout", "2000"),
            ("idle_in_transaction_session_timeout", "10000"),
        ]);
        Ok(Self {
            options,
            max_connections,
            acquire_timeout: ACQUIRE_TIMEOUT,
        })
    }

    /// Allow liveness and readiness probes while PostgreSQL starts.
    pub fn lazy_pool(self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(self.max_connections)
            .acquire_timeout(self.acquire_timeout)
            .connect_lazy_with(self.options)
    }

    pub async fn connect(self) -> Result<PgPool, DbError> {
        PgPoolOptions::new()
            .max_connections(self.max_connections)
            .acquire_timeout(self.acquire_timeout)
            .connect_with(self.options)
            .await
            .map_err(|_| DbError::Unavailable)
    }
}

pub async fn migrate(pool: &PgPool) -> Result<(), DbError> {
    // A failed migration may hold a session advisory lock. Don't recycle it.
    let mut connection = pool.acquire().await.map_err(|_| DbError::Unavailable)?;
    connection.close_on_drop();
    timeout(Duration::from_secs(30), MIGRATOR.run(&mut *connection))
        .await
        .map_err(|_| DbError::Migration)?
        .map_err(|_| DbError::Migration)
}

/// Trusted worker/seed read, usable inside the caller's transaction.
/// One snapshot, explicit ordering, and exactly the Phase 1 validation boundary.
pub async fn load_problem(conn: &mut PgConnection, id: &str) -> Result<Option<Problem>, DbError> {
    let query = sqlx::query_scalar::<_, serde_json::Value>(
        r#"SELECT jsonb_build_object(
              'schema_version', p.schema_version, 'id', p.id, 'title', p.title,
              'description', p.description, 'input_format', p.input_format,
              'output_format', p.output_format, 'examples', p.examples, 'runtime', p.runtime,
              'limits', jsonb_build_object(
                  'cpu_time_ms', p.cpu_time_ms, 'wall_time_ms', p.wall_time_ms,
                  'memory_bytes', p.memory_bytes, 'output_bytes', p.output_bytes,
                  'processes', p.processes),
              'test_cases', (SELECT jsonb_agg(to_jsonb(t) - 'problem_id' ORDER BY t.position)
                             FROM test_cases t WHERE t.problem_id = p.id)
           ) FROM problems p WHERE p.id = $1"#,
    )
    .bind(id);
    let document = timeout(Duration::from_secs(6), query.fetch_optional(conn))
        .await
        .map_err(|_| DbError::Query)?
        .map_err(|_| DbError::Query)?;
    document
        .map(|value| {
            let bytes = serde_json::to_vec(&value).map_err(|_| DbError::InvalidProblem)?;
            Problem::from_json(&bytes).map_err(|_| DbError::InvalidProblem)
        })
        .transpose()
}

/// Reject missing, dirty, edited or unexpected versions before serving work.
pub async fn check_schema(pool: &PgPool) -> Result<(), DbError> {
    let rows: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .map_err(|_| DbError::Unavailable)?;
    if rows.len() != MIGRATOR.iter().count()
        || rows
            .iter()
            .zip(MIGRATOR.iter())
            .any(|((version, ok, checksum), m)| {
                !ok || *version != m.version || checksum.as_slice() != m.checksum.as_ref()
            })
    {
        return Err(DbError::Migration);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_configuration_is_redacted() {
        for url in [
            "http://secret@localhost/db",
            "postgres://secret@localhost:bad/db",
            "postgres://localhost/db?key=secret",
            "",
        ] {
            assert!(matches!(
                DatabaseConfig::new(url, 1),
                Err(DbError::InvalidUrl)
            ));
        }
        for max in [0, 33] {
            assert!(matches!(
                DatabaseConfig::new("postgres://localhost/db", max),
                Err(DbError::InvalidPoolSize)
            ));
        }
    }
}
