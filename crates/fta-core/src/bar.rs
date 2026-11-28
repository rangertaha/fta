//! OHLCV bars (`docs/design/03-data.md` §4.1: `md.bars`).

use crate::{DurationNs, InstrumentId, Nanos, Price, Qty};

/// A finished bar, labelled by its **open** time.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Bar {
    /// The instrument.
    pub instrument_id: InstrumentId,
    /// Open time of the bar (UTC ns).
    pub ts_event: Nanos,
    /// Bar length.
    pub interval: DurationNs,
    /// Open price.
    pub open: Price,
    /// High price.
    pub high: Price,
    /// Low price.
    pub low: Price,
    /// Close price.
    pub close: Price,
    /// Traded volume.
    pub volume: Qty,
}

impl Bar {
    /// When the bar closed (`ts_event + interval`): the earliest time its close is known.
    pub fn close_time(&self) -> Nanos {
        self.ts_event
            .checked_add(self.interval)
            .unwrap_or(Nanos::MAX)
    }
}
