//! Time as integer nanoseconds (UTC, since the Unix epoch).
//!
//! Domain code never reads the wall clock; it receives `now` from the `Clock` port
//! (`fta_spi::ports::Clock`) or from the simulated clock in backtests.

use std::fmt;

/// A point in time: UTC nanoseconds since 1970-01-01T00:00:00Z.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct Nanos(i64);

/// A signed span of time in nanoseconds.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct DurationNs(i64);

impl Nanos {
    /// The Unix epoch.
    pub const EPOCH: Self = Self(0);
    /// The latest representable instant (year 2262).
    pub const MAX: Self = Self(i64::MAX);

    /// From raw nanoseconds since the epoch.
    pub const fn from_raw(ns: i64) -> Self {
        Self(ns)
    }

    /// Raw nanoseconds since the epoch.
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// From whole seconds since the epoch, or `None` on overflow.
    pub const fn from_secs(secs: i64) -> Option<Self> {
        match secs.checked_mul(1_000_000_000) {
            Some(ns) => Some(Self(ns)),
            None => None,
        }
    }

    /// `self + d`, or `None` on overflow.
    pub const fn checked_add(self, d: DurationNs) -> Option<Self> {
        match self.0.checked_add(d.0) {
            Some(ns) => Some(Self(ns)),
            None => None,
        }
    }

    /// `self - d`, or `None` on overflow.
    pub const fn checked_sub(self, d: DurationNs) -> Option<Self> {
        match self.0.checked_sub(d.0) {
            Some(ns) => Some(Self(ns)),
            None => None,
        }
    }

    /// The span from `earlier` to `self` (negative if `earlier` is later), or `None` on overflow.
    pub const fn checked_since(self, earlier: Self) -> Option<DurationNs> {
        match self.0.checked_sub(earlier.0) {
            Some(ns) => Some(DurationNs(ns)),
            None => None,
        }
    }
}

impl DurationNs {
    /// Zero length.
    pub const ZERO: Self = Self(0);

    /// From raw nanoseconds.
    pub const fn from_nanos(ns: i64) -> Self {
        Self(ns)
    }

    /// From microseconds (saturating).
    pub const fn from_micros(us: i64) -> Self {
        Self(us.saturating_mul(1_000))
    }

    /// From milliseconds (saturating).
    pub const fn from_millis(ms: i64) -> Self {
        Self(ms.saturating_mul(1_000_000))
    }

    /// From seconds (saturating).
    pub const fn from_secs(s: i64) -> Self {
        Self(s.saturating_mul(1_000_000_000))
    }

    /// Raw nanoseconds.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Nanos {
    /// Formats as `<seconds>.<nanoseconds>s` since the epoch. RFC 3339 formatting is added in M1.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.div_euclid(1_000_000_000);
        let nanos = self.0.rem_euclid(1_000_000_000);
        write!(f, "{secs}.{nanos:09}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        let t = Nanos::from_secs(10).unwrap();
        let later = t.checked_add(DurationNs::from_millis(1500)).unwrap();
        assert_eq!(later.raw(), 11_500_000_000);
        assert_eq!(later.checked_since(t), Some(DurationNs::from_millis(1500)));
        assert_eq!(t.checked_since(later), Some(DurationNs::from_millis(-1500)));
        assert!(Nanos::MAX.checked_add(DurationNs::from_nanos(1)).is_none());
        assert!(Nanos::from_secs(i64::MAX).is_none());
    }

    #[test]
    fn display() {
        assert_eq!(Nanos::from_raw(1_500_000_000).to_string(), "1.500000000s");
        assert_eq!(Nanos::from_raw(-1).to_string(), "-1.999999999s");
    }
}
