//! Fixed-size, cumulative millisecond histograms shared by both HTTP listeners.
use serde::Serialize;

#[derive(Serialize)]
pub struct Histogram {
    le_ms: [u64; 12],
    cumulative: [u64; 12],
    count: u64,
    sum_ms: f64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            le_ms: [1, 5, 10, 25, 50, 100, 250, 500, 1000, 3000, 10000, 60000],
            cumulative: [0; 12],
            count: 0,
            sum_ms: 0.0,
        }
    }
}

impl Histogram {
    pub fn observe(&mut self, ms: f64) {
        self.count += 1;
        self.sum_ms += ms;
        for (&limit, bucket) in self.le_ms.iter().zip(&mut self.cumulative) {
            *bucket += u64::from(ms <= limit as f64);
        }
    }
}

#[test]
fn inclusive_buckets_and_overflow() {
    let mut h = Histogram::default();
    for ms in [0., 5., 5.5, 61000.] {
        h.observe(ms);
    }
    assert_eq!(&h.cumulative[..3], &[1, 2, 3]);
    assert_eq!(h.count, 4);
    assert_eq!(h.sum_ms, 61010.5);
}
