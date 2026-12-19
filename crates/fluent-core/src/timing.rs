//! Application-side measurements. No phase claims to be the user's mouse
//! release or the first successful write of file payload to a device.
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransferTiming {
    pub preparation_ms: u64,
    pub queue_ms: u64,
    pub execution_ms: u64,
    pub verification_ms: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TransferClock {
    registered: Instant,
    queue: Option<Duration>,
    execution: Option<Instant>,
    verification: Option<Instant>,
}

impl TransferClock {
    pub(crate) fn new() -> Self {
        Self {
            registered: Instant::now(),
            queue: None,
            execution: None,
            verification: None,
        }
    }

    pub(crate) fn queued_for(&mut self, wait: Duration) {
        self.queue = Some(wait);
    }

    pub(crate) fn engine_start(&mut self) {
        // Relaunches and a failed FastCopy attempt count as preparation for
        // the final engine. No source or destination probing is needed here.
        self.execution = Some(Instant::now());
    }

    pub(crate) fn verifying(&mut self) {
        self.verification = Some(Instant::now());
    }

    pub(crate) fn execution_ms(&self) -> Option<u64> {
        let start = self.execution?;
        let end = self.verification.unwrap_or_else(Instant::now);
        Some(end.checked_duration_since(start)?.as_millis() as u64)
    }

    pub(crate) fn snapshot(&self) -> Option<TransferTiming> {
        let queue = self.queue?;
        let preparation = self
            .execution?
            .checked_duration_since(self.registered)?
            .checked_sub(queue)?;
        Some(TransferTiming {
            preparation_ms: preparation.as_millis() as u64,
            queue_ms: queue.as_millis() as u64,
            execution_ms: self.execution_ms()?,
            verification_ms: self.verification?.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_and_verification_do_not_reduce_reported_engine_speed() {
        let now = Instant::now();
        let mut clock = TransferClock::new();
        assert!(clock.snapshot().is_none());
        clock.registered = now - Duration::from_secs(12);
        clock.queue = Some(Duration::from_secs(8));
        clock.execution = Some(now - Duration::from_secs(3));
        clock.verification = Some(now - Duration::from_secs(1));
        let phases = clock.snapshot().unwrap();
        assert_eq!(phases.preparation_ms, 1000);
        assert_eq!(phases.queue_ms, 8000);
        assert_eq!(phases.execution_ms, 2000);
        assert!(phases.verification_ms >= 1000);
        clock.queue = None;
        assert!(clock.snapshot().is_none());
    }
}
