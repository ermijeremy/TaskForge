use serde_json::json;
use std::{
    process::ExitCode,
    time::{Duration, Instant},
};
use taskforge_db::{DatabaseConfig, check_schema};
use taskforge_execution::{ExecutionConfig, InfrastructureReason, IsolateRunner};
use taskforge_worker::{Claim, Policy, infrastructure, recover_one};
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};

fn interval(key: &str, default: u64, min: u64, max: u64) -> Result<Duration, &'static str> {
    let n = match std::env::var(key) {
        Ok(s) => s.parse::<u64>().map_err(|_| "invalid_interval")?,
        Err(std::env::VarError::NotPresent) => default,
        Err(_) => return Err("invalid_interval"),
    };
    if !(min..=max).contains(&n) {
        return Err("invalid_interval");
    }
    Ok(Duration::from_millis(n))
}

fn log(event: &str, job: Option<&Claim>, start: Instant, error: Option<&str>) {
    println!(
        "{}",
        json!({"event":event,"job_id":job.map(|j|j.attempt.job_id),
        "submission_id":job.map(|j|j.attempt.submission_id),"duration_ms":start.elapsed().as_millis(),"error":error})
    );
}

async fn run() -> Result<(), &'static str> {
    let start = Instant::now();
    let policy = Policy::default();
    let poll = interval("TASKFORGE_POLL_MS", 500, 50, 60_000)?;
    let drain = interval("TASKFORGE_DRAIN_MS", 5000, 1, 120_000)?;
    let path = std::env::var_os("TASKFORGE_REAL_CONFIG").ok_or("missing_config")?;
    let config = ExecutionConfig::load(path).map_err(|_| "invalid_sandbox_config")?;
    let pool = DatabaseConfig::from_env()
        .map_err(|_| "invalid_database_config")?
        .connect()
        .await
        .map_err(|_| "database_unavailable")?;
    timeout(Duration::from_secs(8), check_schema(&pool))
        .await
        .map_err(|_| "database_timeout")?
        .map_err(|_| "schema_unavailable")?;
    let mut term = signal(SignalKind::terminate()).map_err(|_| "signal_setup")?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| "signal_setup")?;
    let stop = async {
        tokio::select! { _=term.recv()=>(), _=interrupt.recv()=>() }
    };
    tokio::pin!(stop);
    let runner = IsolateRunner::initialize(config)
        .await
        .map_err(|_| "sandbox_unavailable")?;
    log("worker_ready", None, start, None);
    let mut cleanup = Ok(());
    let mut runner = Some(runner);
    let result = loop {
        // Check shutdown before starting a claim. Never abandon a commit in flight.
        tokio::select! {biased; _=&mut stop=>break Ok(()), _=std::future::ready(())=>()}
        let now = Instant::now();
        if recover_one(&pool).await.is_err() {
            sleep(poll).await;
            continue;
        }
        let job = match policy.claim(&pool).await {
            Ok(Some(job)) => job,
            other => {
                if other.is_err() {
                    log("claim_failed", None, now, Some("database"));
                }
                let jitter = uuid::Uuid::new_v4().as_bytes()[0] as u32 % 11;
                tokio::select! {_=&mut stop=>break Ok(()),_=sleep(poll+poll*jitter/100)=>continue}
            }
        };
        log("claimed", Some(&job), now, None);
        let started = Instant::now();
        let mut stopping = false;
        let mut total = None;
        let completed = {
            let evaluation = async {
                let problem = job
                    .problem(&pool)
                    .await
                    .map_err(|_| infrastructure(InfrastructureReason::InvalidConfiguration))?;
                total = Some(problem.test_cases().len() as i32);
                runner
                    .as_ref()
                    .unwrap()
                    .evaluate_async(job.source(), &problem, problem.limits())
                    .await
            };
            tokio::pin!(evaluation);
            tokio::select! {
                outcome=&mut evaluation=>Some(outcome),
                _=&mut stop=>{
                    stopping=true;
                    timeout(drain,&mut evaluation).await.ok()
                }
            }
        };
        // Dropping the evaluation requests cancellation. Join cleanup before reporting it.
        let outcome = match completed {
            Some(outcome) => outcome,
            None => {
                cleanup = runner.take().unwrap().shutdown_async().await;
                Err(infrastructure(if cleanup.is_ok() {
                    InfrastructureReason::Cancelled
                } else {
                    InfrastructureReason::CleanupFailed
                }))
            }
        };
        if job
            .attempt
            .publish(&pool, &outcome, total, started.elapsed())
            .await
            .is_err()
        {
            log("publication_failed", Some(&job), started, Some("database"));
            break Err("publication_failed");
        }
        match outcome {
            Ok(_) => log("completed", Some(&job), started, None),
            Err(error) => log(
                "failed",
                Some(&job),
                started,
                json!(error.reason_code()).as_str(),
            ),
        }
        if stopping {
            break Ok(());
        }
    };
    if let Some(runner) = runner {
        cleanup = runner.shutdown_async().await;
    }
    cleanup.map_err(|_| "cleanup_failed")?;
    result
}

#[tokio::main]
async fn main() -> ExitCode {
    let started = Instant::now();
    let result = run().await;
    log("worker_stopped", None, started, result.err());
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
