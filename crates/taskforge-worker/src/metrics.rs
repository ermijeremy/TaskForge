use axum::{Json, Router, routing::get};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    env,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Instant,
};
use taskforge_metrics::Histogram;
use taskforge_worker::Transition;

#[derive(Default, Serialize)]
pub struct Counts {
    pub claims: u64,
    pub retries: u64,
    pub expired: u64,
    pub infrastructure_errors: u64,
    pub exhausted: u64,
    pub completed: u64,
    pub first_queue_ms: Histogram,
    pub evaluation_ms: Histogram,
    pub test_cpu_ms: Histogram,
    pub test_wall_ms: Histogram,
    pub end_to_end_ms: Histogram,
}

impl Counts {
    pub fn finish(&mut self, state: Transition, latency: Option<f64>) {
        match state {
            Transition::Failed => self.exhausted += 1,
            Transition::Completed => self.completed += 1,
            Transition::Requeued => (),
        }
        if let Some(ms) = latency {
            self.end_to_end_ms.observe(ms);
        }
    }
}

struct Slots {
    start: Instant,
    changed: Instant,
    capacity: u16,
    active: u16,
    busy_seconds: f64,
    counts: Counts,
}

impl Slots {
    fn account(&mut self, now: Instant) {
        self.busy_seconds += (now - self.changed).as_secs_f64() * f64::from(self.active);
        self.changed = now;
    }
}

#[derive(Clone)]
pub struct Metrics(Arc<Mutex<Slots>>);

impl Metrics {
    fn new(capacity: u16) -> Self {
        let start = Instant::now();
        Self(Arc::new(Mutex::new(Slots {
            capacity,
            start,
            changed: start,
            active: 0,
            busy_seconds: 0.,
            counts: Counts::default(),
        })))
    }

    pub fn update(&self, f: impl FnOnce(&mut Counts)) {
        f(&mut self.0.lock().unwrap().counts);
    }

    pub fn set_active(&self, active: u16) {
        let mut slots = self.0.lock().unwrap();
        slots.account(Instant::now());
        slots.active = active;
    }

    fn snapshot(&self) -> Json<Value> {
        let mut s = self.0.lock().unwrap();
        let now = Instant::now();
        s.account(now);
        Json(
            json!({"slots":s.capacity,"active":s.active,"busy_slot_seconds":s.busy_seconds,
             "uptime_seconds":(now-s.start).as_secs_f64(),"counts":s.counts}),
        )
    }

    pub async fn listen(first: u16, capacity: u16) -> Result<Self, &'static str> {
        let bind = match env::var("TASKFORGE_METRICS_BIND") {
            Ok(addr) => addr.parse::<SocketAddr>().map_err(|_| "metrics_address")?,
            Err(env::VarError::NotPresent) => SocketAddr::from(([127, 0, 0, 1], 9100 + first)),
            Err(_) => return Err("metrics_address"),
        };
        if !bind.ip().is_loopback() || bind.port() == 0 {
            return Err("metrics_address");
        }
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|_| "metrics_bind")?;
        let metrics = Self::new(capacity);
        let state = metrics.clone();
        let router = Router::new().route("/metrics", get(move || async move { state.snapshot() }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(metrics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slot_seconds_integrate_each_interval_once() {
        let metrics = Metrics::new(2);
        let mut s = metrics.0.lock().unwrap();
        let start = s.start;
        s.active = 2;
        s.account(start + std::time::Duration::from_secs(3));
        s.active = 1;
        s.account(start + std::time::Duration::from_secs(5));
        assert_eq!(s.busy_seconds, 8.);
        assert_eq!(Metrics::new(2).snapshot().0["busy_slot_seconds"], 0.);
    }
}
