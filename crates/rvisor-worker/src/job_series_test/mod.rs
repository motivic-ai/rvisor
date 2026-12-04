use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{CgroupSeriesSample, SeriesClock};

mod halving_and_schedule;
mod sampling_and_retention;

struct FakeClock(Arc<AtomicU64>);

impl FakeClock {
    fn new(start_ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(start_ms)))
    }

    fn clock(&self) -> SeriesClock {
        let inner = Arc::clone(&self.0);
        Arc::new(move || inner.load(Ordering::Acquire))
    }

    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::Release);
    }
}

fn sample(cpu: Option<u64>, mem: Option<u64>, peak: Option<u64>) -> CgroupSeriesSample {
    CgroupSeriesSample {
        current_memory_bytes: mem,
        interval_peak_bytes: peak,
        cpu_usage_usec: cpu,
    }
}
