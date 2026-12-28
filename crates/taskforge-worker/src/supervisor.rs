//! Each attempt gets a trusted process outside the worker. The worker keeps
//! the input pipe open as a lifeline. EOF (including SIGKILL of the parent)
//! cancels the evaluation, while this process retains cleanup ownership.
use serde_json::{Value, json};
use std::{
    io::{BufRead, Read},
    process::Stdio,
    time::Duration,
};
use taskforge_execution::{
    EvaluationOutcome, EvaluationResultFields, ExecutionConfig, InfrastructureError,
    InfrastructureReason as Reason, IsolateRunner, Problem,
};
use taskforge_worker::infrastructure;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::oneshot,
};

pub async fn child(id: u16, config: ExecutionConfig) -> Result<(), &'static str> {
    let _lock = crate::settings::lock(id, "supervisor")?;
    let config = config.for_box(id).map_err(|_| "invalid_box")?;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(1024 * 1024)
        .read_line(&mut line)
        .map_err(|_| "input")?;
    if !line.ends_with('\n') {
        return Err("incomplete_input");
    }
    let (source, doc, budget): (String, Value, u64) =
        serde_json::from_str(&line).map_err(|_| "input")?;
    let problem =
        Problem::from_json(&serde_json::to_vec(&doc).map_err(|_| "input")?).map_err(|_| "input")?;
    let (stopped, stop) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_exact(&mut [0]);
        let _ = stopped.send(());
    });
    let deadline = tokio::time::Instant::now() + Duration::from_millis(budget);
    let result = match IsolateRunner::initialize(config).await {
        Err(error) => Err(error),
        Ok(runner) => {
            let outcome = tokio::select! {
                biased;
                _=stop=>Err(infrastructure(Reason::Cancelled)),
                _=tokio::time::sleep_until(deadline)=>Err(infrastructure(Reason::EvaluationDeadlineExceeded)),
                outcome=runner.evaluate_async(&source,&problem,problem.limits())=>outcome,
            };
            match runner.shutdown_async().await {
                Ok(()) => outcome,
                Err(error) => Err(error),
            }
        }
    };
    serde_json::to_writer(std::io::stdout(), &result).map_err(|_| "response")
}

// Keep the process and permit until cleanup and exit, including cancellation.
pub async fn evaluate(
    id: u16,
    source: &str,
    problem: &Problem,
    budget: Duration,
    mut cancel: oneshot::Receiver<()>,
) -> EvaluationOutcome {
    let mut doc = json!(problem.public());
    doc["test_cases"]=Value::Array(problem.test_cases().iter().map(|t|json!({
        "id":t.id,"position":t.position,"input":t.input,"expected_output":t.expected_output
    })).collect());
    let mut request = serde_json::to_vec(&(source, doc, budget.as_millis()))
        .map_err(|_| infrastructure(Reason::InternalFailure))?;
    request.push(b'\n');
    let launch = |_| infrastructure(Reason::SandboxSetupFailed);
    let mut child = Command::new(std::env::current_exe().map_err(launch)?)
        .arg("--supervise")
        .arg(id.to_string())
        .process_group(0)
        .env_clear()
        .env(
            "TASKFORGE_REAL_CONFIG",
            std::env::var_os("TASKFORGE_REAL_CONFIG").unwrap_or_default(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(launch)?;
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap().take(32768);
    let mut bytes = Vec::new();
    let exchange = async {
        input.write_all(&request).await?;
        output.read_to_end(&mut bytes).await
    };
    let received = tokio::select! {
        biased;
        _=&mut cancel=>false,
        result=exchange=>result.is_ok(),
    };
    drop(input);
    // Close the read end on cancellation so a response cannot block exit.
    drop(output);
    let status = child
        .wait()
        .await
        .map_err(|_| infrastructure(Reason::CleanupFailed))?;
    if !received {
        return Err(infrastructure(Reason::Cancelled));
    }
    if !status.success() {
        return Err(infrastructure(Reason::SandboxUnavailable));
    }
    let wire: Result<EvaluationResultFields, InfrastructureError> =
        serde_json::from_slice(&bytes).map_err(|_| infrastructure(Reason::InternalFailure))?;
    wire?
        .try_into()
        .map_err(|_| infrastructure(Reason::InternalFailure))
}
