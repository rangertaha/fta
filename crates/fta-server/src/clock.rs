//! The system clock adapter for the `Clock` port: the one place that reads wall-clock time.

use fta_core::Nanos;
use fta_spi::ports::Clock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Wall-clock time in UTC nanoseconds, made **monotonic**: if the OS clock steps backwards (NTP
/// correction), readings hold at the last value instead of going back (the `Clock` contract).
#[derive(Debug, Default)]
pub struct SystemClock {
    last: AtomicI64,
}

impl Clock for SystemClock {
    #[allow(clippy::disallowed_methods)] // The adapter is the sanctioned source of wall-clock time.
    fn now(&self) -> Nanos {
        let raw = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
            Err(_) => 0,
        };
        let prev = self.last.fetch_max(raw, Ordering::SeqCst);
        Nanos::from_raw(prev.max(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_clock_contract() {
        let clock = SystemClock::default();
        fta_testkit::contract::clock(&clock);
        // Sanity: after 2020-01-01.
        assert!(clock.now() > Nanos::from_secs(1_577_836_800).unwrap());
    }
}
