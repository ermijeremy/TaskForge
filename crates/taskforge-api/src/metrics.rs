use super::App;
use axum::{Json, extract::State};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use taskforge_metrics::Histogram;

const INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct Metrics {
    submissions: Mutex<Submissions>,
    queue: tokio::sync::Mutex<Option<(Instant, Option<Queue>)>>,
}

#[derive(Default, Serialize)]
struct Submissions {
    accepted_ms: Histogram,
    capacity: u64,
    validation: u64,
    size: u64,
    unavailable: u64,
}

impl Metrics {
    pub(super) fn record(&self, accepted: bool, category: Option<&str>, elapsed: Duration) {
        let mut s = self.submissions.lock().unwrap();
        match (accepted, category) {
            (true, _) => s.accepted_ms.observe(elapsed.as_secs_f64() * 1000.),
            (_, Some("capacity")) => s.capacity += 1,
            (_, Some("too_large")) => s.size += 1,
            (_, Some("unavailable")) => s.unavailable += 1,
            _ => s.validation += 1,
        }
    }
}

#[derive(Serialize, sqlx::FromRow)]
struct Queue {
    queued: i64,
    delayed: i64,
    owned: i64,
    expired: i64,
}

pub(super) async fn snapshot(State(app): State<App>) -> Json<Value> {
    // Coalesce concurrent scrapes including during a database outage.
    let mut cache = app.metrics.queue.lock().await;
    if cache.as_ref().is_none_or(|(t, _)| t.elapsed() >= INTERVAL) {
        let query = sqlx::query_as::<_, Queue>(
            "SELECT count(*) FILTER (WHERE state='queued') AS queued,
            count(*) FILTER (WHERE state='queued' AND available_at>now()) AS delayed,
            count(*) FILTER (WHERE state='running' AND lease_expires_at>now()) AS owned,
            count(*) FILTER (WHERE state='running' AND lease_expires_at<=now()) AS expired
            FROM jobs WHERE state IN ('queued','running')",
        )
        .fetch_one(&app.pool);
        let result = tokio::time::timeout(Duration::from_secs(1), query).await;
        *cache = Some((Instant::now(), result.ok().and_then(Result::ok)));
    }
    let (time, queue) = cache.as_ref().unwrap();
    Json(json!({
        "submissions": *app.metrics.submissions.lock().unwrap(),
        "queue": queue, "sample_age_ms": time.elapsed().as_millis(),
        "min_interval_ms": INTERVAL.as_millis(),
    }))
}
