mod metrics;
mod settings;
mod supervisor;

use serde_json::json;
use settings::Settings;
use sqlx::PgPool;
use std::{env, process::ExitCode, time::Duration};
use taskforge_db::{DatabaseConfig, DbError, check_schema};
use taskforge_execution::{ExecutionConfig, InfrastructureReason as Reason};
use taskforge_worker::{Attempt, Claim, Transition, infrastructure, recover_observed};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep_until, timeout},
};
use uuid::Uuid;

fn log(event: &str, worker: Uuid, attempt: Option<Attempt>, start: Instant, error: Option<&str>) {
    println!(
        "{}",
        json!({"event":event,"worker_id":worker,
        "job_id":attempt.map(|a|a.job_id),"submission_id":attempt.map(|a|a.submission_id),
        "attempt_token":attempt.map(|a|a.token),"attempt_number":attempt.map(|a|a.number),
        "attempt_worker_id":attempt.map(|a|a.worker_id),
        "duration_ms":start.elapsed().as_millis(),"error":error})
    );
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Online,
    Offline,
    Draining(Instant),
}

fn offline(control: &watch::Sender<Mode>) {
    control.send_if_modified(|m| {
        if *m == Mode::Online {
            *m = Mode::Offline;
            true
        } else {
            false
        }
    });
}

async fn cancellation(mut rx: watch::Receiver<Mode>) -> Reason {
    loop {
        let mode = *rx.borrow_and_update();
        match mode {
            Mode::Offline => return Reason::InternalFailure,
            Mode::Draining(end) => {
                sleep_until(end).await;
                return Reason::Cancelled;
            }
            Mode::Online => {
                if rx.changed().await.is_err() {
                    return Reason::Cancelled;
                }
            }
        }
    }
}

async fn heartbeats(
    pool: &PgPool,
    attempt: Attempt,
    settings: Settings,
    start: Instant,
) -> DbError {
    let mut next = start + settings.heartbeat;
    loop {
        sleep_until(next).await;
        // Budget from the start of the renewal, never the receipt of its reply.
        next = Instant::now() + settings.heartbeat;
        match timeout(
            settings.heartbeat,
            attempt.renew(pool, settings.policy.lease),
        )
        .await
        {
            Ok(Ok(())) => log(
                "lease_renewed",
                attempt.worker_id,
                Some(attempt),
                start,
                None,
            ),
            Ok(Err(error)) => return error,
            Err(_) => return DbError::Unavailable,
        }
    }
}

async fn execute(
    pool: PgPool,
    settings: Settings,
    id: u16,
    job: Claim,
    start: Instant,
    control: watch::Sender<Mode>,
    metrics: metrics::Metrics,
) -> u16 {
    let a = job.attempt;
    let worker = a.worker_id;
    let (cancel, mut rx) = oneshot::channel();
    let deadline = start + settings.policy.deadline;
    let mut total = None;
    let mut runner_start = None;
    let mut lost = false;
    let outcome = {
        let work = async {
            let loaded = tokio::select! {
                biased;
                _ = &mut rx => return Err(infrastructure(Reason::Cancelled)),
                result = job.problem(&pool) => result,
            };
            let problem = match loaded {
                Ok(p) => p,
                Err(DbError::InvalidProblem) => {
                    return Err(infrastructure(Reason::InvalidConfiguration));
                }
                Err(_) => {
                    offline(&control);
                    return Err(infrastructure(Reason::InternalFailure));
                }
            };
            total = Some(problem.test_cases().len() as i32);
            runner_start = Some(Instant::now());
            supervisor::evaluate(
                id,
                job.source(),
                &problem,
                deadline.saturating_duration_since(Instant::now()),
                rx,
            )
            .await
        };
        tokio::pin!(work);
        let result = tokio::select! {
            biased;
            _=sleep_until(deadline)=>Err(Reason::EvaluationDeadlineExceeded),
            reason=cancellation(control.subscribe())=>Err(reason),
            error=heartbeats(&pool,a,settings,start)=>{
                lost=error==DbError::LostOwnership;
                if !lost {offline(&control);}
                Err(Reason::InternalFailure)
            }
            result=&mut work=>Ok(result),
        };
        match result {
            Ok(outcome) => outcome,
            Err(reason) => {
                let _ = cancel.send(());
                // Wait for the trusted supervisor to exit before returning the permit.
                let _ = work.await;
                Err(infrastructure(reason))
            }
        }
    };
    let elapsed = runner_start.map(|t| t.elapsed());
    metrics.update(|counts| {
        if let Some(time) = elapsed {
            counts.evaluation_ms.observe(time.as_secs_f64() * 1000.);
        }
        if let Ok(result) = &outcome {
            let usage = result.fields().resources;
            if let Some(ms) = usage.cpu_time_ms {
                counts.test_cpu_ms.observe(ms as f64);
            }
            if let Some(ms) = usage.wall_time_ms {
                counts.test_wall_ms.observe(ms as f64);
            }
        }
    });
    if lost || *control.borrow() == Mode::Offline {
        log(
            "lease_lost",
            worker,
            Some(a),
            start,
            Some(if lost { "ownership" } else { "database" }),
        );
        return id;
    }
    // Private, bounded demonstration gate. Only the original owner waits.
    // Its heartbeats have stopped and the ordinary database fence still applies.
    #[cfg(feature = "demo")]
    if a.number == 1
        && outcome.is_ok()
        && let Some(path) = env::var_os("TASKFORGE_DEMO_GATE")
        && std::path::Path::new(&path).exists()
    {
        log("publication_paused", worker, Some(a), start, None);
        let _ = timeout(Duration::from_secs(15), async {
            while std::path::Path::new(&path).exists() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
    }
    let reason = outcome.as_ref().err().map(|e| json!(e.reason_code()));
    let category = reason.as_ref().and_then(|r| r.as_str());
    match a.publish_observed(&pool, &outcome, total, elapsed).await {
        Ok((transition, latency)) => {
            metrics.update(|counts| {
                counts.finish(transition, latency);
                if outcome
                    .as_ref()
                    .is_err_and(|e| e.reason_code() != Reason::Cancelled)
                {
                    counts.infrastructure_errors += 1;
                }
            });
            log(
                match transition {
                    Transition::Completed => "completed",
                    Transition::Requeued => "retry_scheduled",
                    Transition::Failed => "failed",
                },
                worker,
                Some(a),
                start,
                category,
            )
        }
        Err(DbError::LostOwnership) => log("lease_lost", worker, Some(a), start, Some("ownership")),
        Err(_) => {
            offline(&control);
            log(
                "publication_failed",
                worker,
                Some(a),
                start,
                Some("database"),
            );
        }
    }
    id
}

async fn serve(config: ExecutionConfig, settings: Settings) -> Result<(), &'static str> {
    let start = Instant::now();
    let worker = settings.policy.worker_id;
    let pool = DatabaseConfig::from_env()
        .map_err(|_| "database_config")?
        .connect()
        .await
        .map_err(|_| "database_unavailable")?;
    timeout(Duration::from_secs(8), check_schema(&pool))
        .await
        .map_err(|_| "database_timeout")?
        .map_err(|_| "schema_unavailable")?;
    let mut term = signal(SignalKind::terminate()).map_err(|_| "signal_setup")?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| "signal_setup")?;
    let range = config.sandbox().box_id_start..=config.sandbox().box_id_end;
    let _locks = range
        .clone()
        .map(|i| settings::lock(i, "worker"))
        .collect::<Result<Vec<_>, _>>()?;
    let supervisors = range
        .clone()
        .map(|i| settings::lock(i, "supervisor"))
        .collect::<Result<Vec<_>, _>>()?;
    tokio::task::spawn_blocking(move || taskforge_execution::check_readiness(&config))
        .await
        .map_err(|_| "readiness_task")?
        .map_err(|_| "sandbox_unavailable")?;
    drop(supervisors);
    let metrics = metrics::Metrics::listen(*range.start(), settings.slots).await?;
    let (control, _) = watch::channel(Mode::Online);
    let stop = control.clone();
    let signals = tokio::spawn(async move {
        tokio::select! {_=term.recv()=>(),_=interrupt.recv()=>()}
        stop.send_replace(Mode::Draining(Instant::now() + settings.drain));
    });
    let mut rx = control.subscribe();
    // A dedicated box ID is the local permit. Only a joined task gives it back.
    let mut idle: Vec<_> = range.take(settings.slots.into()).collect();
    let mut jobs = JoinSet::new();
    let mut scan = interval(settings.scan);
    scan.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut next = Instant::now();
    log("worker_ready", worker, None, start, None);
    loop {
        let mode = *rx.borrow_and_update();
        let draining = matches!(mode, Mode::Draining(_));
        if draining && jobs.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            _=rx.changed()=>continue,
            joined=jobs.join_next(),if !jobs.is_empty()=>{
                idle.push(joined.unwrap().map_err(|_|"slot_task")?);
                metrics.set_active(settings.slots-idle.len() as u16);
                next=Instant::now();
            }
            _=scan.tick(),if !draining=>{
                let now=Instant::now();
                if mode==Mode::Offline{
                    if jobs.is_empty() && matches!(timeout(settings.policy.lease.min(Duration::from_secs(5)),check_schema(&pool)).await,Ok(Ok(()))){
                        control.send_if_modified(|m|if *m==Mode::Offline{*m=Mode::Online;true}else{false});
                        log("database_restored",worker,None,now,None);
                    }
                    continue;
                }
                match timeout(settings.policy.lease.min(Duration::from_secs(5)),recover_observed(&pool)).await{
                    Ok(Ok(Some((attempt,state,latency))))=>{
                        metrics.update(|c|{c.expired+=1;c.finish(state,latency);});
                        log(if state==Transition::Failed{"expiry_failed"}else{"expiry_requeued"},worker,Some(attempt),now,Some("lease_expired"))},
                    Ok(Ok(None))=>(),
                    _=>{offline(&control);log("scan_failed",worker,None,now,Some("database"));}
                }
            }
            _=sleep_until(next),if mode==Mode::Online && !idle.is_empty()=>{
                let id=idle.pop().unwrap();
                let now=Instant::now();
                match timeout(settings.heartbeat,settings.policy.claim(&pool)).await{
                    Ok(Ok(Some(job)))=>{
                        metrics.set_active(settings.slots-idle.len() as u16);
                        metrics.update(|c|{
                            c.claims+=1;
                            if job.attempt.number==1 {c.first_queue_ms.observe(job.first_queue_ms);}
                            else {c.retries+=1;}
                        });
                        log("claimed",worker,Some(job.attempt),now,None);
                        jobs.spawn(execute(pool.clone(),settings,id,job,now,control.clone(),metrics.clone()));
                    }
                    other=>{
                        idle.push(id);
                        if !matches!(other,Ok(Ok(None))){
                            offline(&control);
                            log("claim_failed",worker,None,now,Some("database"));
                        }
                        let jitter=Uuid::new_v4().as_bytes()[0] as u32%11;
                        next=Instant::now()+settings.poll+settings.poll*jitter/100;
                    }
                }
            }
        }
    }
    signals.abort();
    log("worker_stopped", worker, None, start, None);
    Ok(())
}

async fn run() -> Result<(), &'static str> {
    let config =
        ExecutionConfig::load(env::var_os("TASKFORGE_REAL_CONFIG").ok_or("missing_config")?)
            .map_err(|_| "invalid_sandbox_config")?;
    if env::args().nth(1).as_deref() == Some("--supervise") {
        let id = env::args()
            .nth(2)
            .and_then(|s| s.parse().ok())
            .ok_or("missing_id")?;
        return supervisor::child(id, config).await;
    }
    let settings = Settings::load(&config)?;
    serve(config, settings).await
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    let start = Instant::now();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log("worker_failed", Uuid::nil(), None, start, Some(error));
            ExitCode::FAILURE
        }
    }
}
