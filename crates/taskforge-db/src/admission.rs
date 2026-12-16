//! Admission boundary shared by all API instances.
use std::{num::NonZeroU32, time::Duration};

use sqlx::{PgPool, Postgres, Transaction, types::Uuid};
use taskforge_execution::problem::validate_id;
use thiserror::Error;
use tokio::time::timeout;

/// Reserved exclusively for transaction-scoped admission locks in this database.
pub const ADMISSION_LOCK_KEY: i64 = i64::from_be_bytes(*b"TF-ADMIT");
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AdmissionError {
    #[error("TASKFORGE_ADMISSION_LIMIT must be a positive 32-bit integer")]
    InvalidLimit,
    #[error("invalid problem identifier")]
    InvalidProblemId,
    #[error("only python is supported")]
    UnsupportedLanguage,
    #[error("source exceeds 64 KiB")]
    SourceTooLarge,
    #[error("source must contain nonblank text without NUL bytes")]
    InvalidSource,
    #[error("unknown problem")]
    UnknownProblem,
    #[error("unfinished submission limit reached")]
    AtCapacity,
    #[error("admission unavailable")]
    Unavailable,
}

impl From<sqlx::Error> for AdmissionError {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionLimit(NonZeroU32);

impl Default for AdmissionLimit {
    fn default() -> Self {
        Self(NonZeroU32::new(1000).unwrap())
    }
}

impl AdmissionLimit {
    pub fn new(value: u32) -> Result<Self, AdmissionError> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or(AdmissionError::InvalidLimit)
    }

    pub fn from_env() -> Result<Self, AdmissionError> {
        match std::env::var("TASKFORGE_ADMISSION_LIMIT") {
            Ok(value) => Self::new(value.parse().map_err(|_| AdmissionError::InvalidLimit)?),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(_) => Err(AdmissionError::InvalidLimit),
        }
    }

    /// Matches the PostgreSQL count(*) type.
    pub fn get(self) -> i64 {
        self.0.get().into()
    }
}

/// No Debug or Serialize implementation. The source is private.
#[derive(Clone, Copy)]
pub struct Submission<'a> {
    problem_id: &'a str,
    source: &'a str,
}

impl<'a> Submission<'a> {
    pub fn new(
        problem_id: &'a str,
        language: &str,
        source: &'a str,
    ) -> Result<Self, AdmissionError> {
        validate_id(problem_id).map_err(|_| AdmissionError::InvalidProblemId)?;
        if language != "python" {
            return Err(AdmissionError::UnsupportedLanguage);
        }
        if source.len() > MAX_SOURCE_BYTES {
            return Err(AdmissionError::SourceTooLarge);
        }
        if source.trim().is_empty() || source.contains('\0') {
            return Err(AdmissionError::InvalidSource);
        }
        Ok(Self { problem_id, source })
    }

    pub fn problem_id(self) -> &'a str {
        self.problem_id
    }

    pub fn source(self) -> &'a str {
        self.source
    }
}

/// Returns a submission ID only after successful commit.
pub async fn admit(
    pool: &PgPool,
    limit: AdmissionLimit,
    submission: Submission<'_>,
) -> Result<Uuid, AdmissionError> {
    timeout(Duration::from_secs(8), async {
        let tx = begin_admission(pool).await?;
        admit_in_transaction(tx, limit, submission).await
    })
    .await
    .map_err(|_| AdmissionError::Unavailable)?
}

async fn begin_admission(pool: &PgPool) -> Result<Transaction<'static, Postgres>, AdmissionError> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    sqlx::query(
        "SELECT set_config('lock_timeout', '2s', true),
                set_config('statement_timeout', '5s', true),
                set_config('transaction_timeout', '7s', true)",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// Keep ownership through commit so cancellation drops the open transaction.
async fn admit_in_transaction(
    mut tx: Transaction<'_, Postgres>,
    limit: AdmissionLimit,
    submission: Submission<'_>,
) -> Result<Uuid, AdmissionError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMISSION_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    // READ COMMITTED needs a new statement snapshot after waiting for the lock.
    let (known, unfinished): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS (SELECT FROM problems WHERE id = $1),
                (SELECT count(*) FROM jobs WHERE state IN ('queued','running'))",
    )
    .bind(submission.problem_id())
    .fetch_one(&mut *tx)
    .await?;
    if !known {
        return Err(AdmissionError::UnknownProblem);
    }
    if unfinished >= limit.get() {
        return Err(AdmissionError::AtCapacity);
    }

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO submissions (problem_id, language, source)
         VALUES ($1, 'python', $2) RETURNING id",
    )
    .bind(submission.problem_id())
    .bind(submission.source())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO jobs (submission_id) VALUES ($1)")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_limit_boundaries() {
        assert_eq!(AdmissionLimit::default().get(), 1000);
        assert_eq!(AdmissionLimit::new(0), Err(AdmissionError::InvalidLimit));
        assert_eq!(AdmissionLimit::new(1).unwrap().get(), 1);
        assert_eq!(
            AdmissionLimit::new(u32::MAX).unwrap().get(),
            i64::from(u32::MAX)
        );
    }

    #[test]
    fn validate_before_opening_a_transaction() {
        for id in ["", "A", "a/b", "last-", "-first", &"a".repeat(65)] {
            assert_eq!(
                Submission::new(id, "python", "pass").err(),
                Some(AdmissionError::InvalidProblemId)
            );
        }
        for source in ["", "  \n", "x\0y"] {
            assert_eq!(
                Submission::new("sample", "python", source).err(),
                Some(AdmissionError::InvalidSource)
            );
        }
        assert_eq!(
            Submission::new("sample", "rust", "pass").err(),
            Some(AdmissionError::UnsupportedLanguage)
        );
        let mut source = "é".repeat(MAX_SOURCE_BYTES / 2);
        assert_eq!(
            Submission::new("sample", "python", &source)
                .unwrap()
                .source(),
            source
        );
        source.push(' ');
        assert_eq!(
            Submission::new("sample", "python", &source).err(),
            Some(AdmissionError::SourceTooLarge)
        );
    }
}

#[cfg(all(test, feature = "postgres-tests"))]
#[sqlx::test]
async fn admission_transaction_settings(pool: PgPool) {
    let mut tx = begin_admission(&pool).await.unwrap();
    let settings: (String, String, String, String) = sqlx::query_as(
        "SELECT current_setting('transaction_isolation'), current_setting('lock_timeout'),
                current_setting('statement_timeout'), current_setting('transaction_timeout')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        settings,
        (
            "read committed".into(),
            "2s".into(),
            "5s".into(),
            "7s".into()
        )
    );
    tx.rollback().await.unwrap();
}
