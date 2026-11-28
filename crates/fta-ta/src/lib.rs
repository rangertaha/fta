//! Technical-analysis indicators (layer L1, MIT): `docs/design/03-data.md` §4.
//!
//! Every indicator has an **incremental** form (used by live agents) and a **batch** form (used by
//! the lab and backtests), and a test proves they produce identical values. MIT-licensed because
//! agents link it (ADR-0002). Indicators (SMA, EMA, RSI, ATR, Bollinger bands, MACD) arrive in M3.

/// An incremental indicator: feed one observation at a time.
pub trait Indicator {
    /// The observation type (e.g. a close price, or a bar).
    type Input;
    /// The output type.
    type Output;

    /// Feeds one observation; returns the current value once the indicator is warmed up.
    fn update(&mut self, input: Self::Input) -> Option<Self::Output>;

    /// Number of observations needed before `update` returns a value.
    fn warmup(&self) -> usize;

    /// Clears all state.
    fn reset(&mut self);
}
