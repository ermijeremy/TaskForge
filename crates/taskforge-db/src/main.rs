use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use taskforge_db::{DatabaseConfig, DbError, migrate, seed::seed_catalog};

#[derive(Parser)]
enum Command {
    /// Apply embedded SQLx migrations.
    Migrate,
    /// Load active Phase 1 fixtures into an already migrated database.
    Seed {
        #[arg(default_value = "fixtures/problems")]
        directory: PathBuf,
    },
}

async fn run(command: Command) -> Result<(), DbError> {
    let pool = DatabaseConfig::from_env()?.connect().await?;
    match command {
        Command::Migrate => migrate(&pool).await,
        Command::Seed { directory } => seed_catalog(&pool, &directory).await,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Command::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
